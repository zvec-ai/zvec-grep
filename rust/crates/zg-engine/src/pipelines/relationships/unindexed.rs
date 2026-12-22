//! Search for the literal name, then confirm exact definitions in the syntax tree.
use std::{io::Read, path::Path};

use super::pipeline::{
    check_cancelled, compare_symbols, definition_rank, describe_symbol, dotted_symbol,
    matches_scope, split_symbol,
};
use crate::{
    EngineError, EngineResult,
    api::{
        context::options::{RgGlob, RgOptions},
        relationships::{
            DEFAULT_DEFINITION_LIMIT, DefinitionMatch, DefinitionOptions, DefinitionResult,
        },
    },
    domain::{CodeMetadata, EntityMetadata, FileCategory, FileFormat},
    extraction::{ChunkOptions, TextSource, extract},
    lexical::{
        LexicalSearchService,
        types::{LexicalMatch, LexicalOptions, LexicalSearchRequest},
    },
    utils::decode_text,
};

const MAX_FILES: usize = 128;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub(super) async fn search(
    lexical: &LexicalSearchService,
    root: &Path,
    options: &DefinitionOptions,
) -> EngineResult<DefinitionResult> {
    let symbol = options.symbol.trim();
    let literal = split_symbol(symbol);
    let dotted = dotted_symbol(symbol, &literal.0);
    // A literal dotted name also contains its final component.
    let name = &dotted.as_ref().unwrap_or(&literal).0;
    let request = candidate_request(name, options);
    let reply = lexical.search(root, &request).await?;
    let mut files = reply.matches;
    let mut scan_incomplete = reply.diagnostics.skipped_non_utf8_paths.is_some();
    let limit = options.limit.unwrap_or(DEFAULT_DEFINITION_LIMIT);
    let signal = options.signal.clone().unwrap_or_default().child_token();
    let _guard = signal.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        prioritize_candidates(&mut files, dotted.as_ref().unwrap_or(&literal));
        let mut matches = Vec::new();
        let mut fallback = Vec::new();
        let mut parsed = 0;
        for file in files {
            check_cancelled(Some(&signal))?;
            let formats = FileFormat::from_path(file.absolute_path())?;
            if !FileCategory::Code.matches_any(&formats) {
                continue;
            }
            if parsed == MAX_FILES {
                scan_incomplete = true;
                break;
            }
            parsed += 1;
            let Some(bytes) = read_candidate(&file)? else {
                scan_incomplete = true;
                continue;
            };
            let Some(text) = decode_text(&bytes, true) else {
                scan_incomplete = true;
                continue;
            };
            // Qt translation catalogs also use .ts. Parsing their XML as
            // TypeScript produces costly error recovery and spurious symbols.
            if formats.contains(&FileFormat::TypeScript) && text.trim_start().starts_with("<?xml") {
                continue;
            }
            let source = TextSource {
                relative_path: file.relative_path(),
                formats: &formats,
                text: &text,
            };
            for entity in extract(source, ChunkOptions::default())? {
                let Some(EntityMetadata::Code(code)) = entity.metadata else {
                    continue;
                };
                let out = if is_match(&code, &literal) {
                    &mut matches
                } else if dotted.as_ref().is_some_and(|query| is_match(&code, query)) {
                    &mut fallback
                } else {
                    continue;
                };
                if let Some(symbol) =
                    describe_symbol(&code, file.relative_path(), &entity.source_range)
                {
                    out.push((
                        definition_rank(&code),
                        DefinitionMatch {
                            symbol,
                            declaration: code.is_declaration,
                            signature: code.signature,
                        },
                    ));
                }
            }
            // A body in a later file can outrank an earlier declaration.
            for group in [&mut matches, &mut fallback] {
                group.sort_by(|(a, left), (b, right)| {
                    a.cmp(b)
                        .then_with(|| compare_symbols(&left.symbol, &right.symbol))
                });
                group.truncate(limit + 1);
            }
        }
        check_cancelled(Some(&signal))?;
        if matches.is_empty() {
            matches = fallback;
        }
        let truncated = matches.len() > limit;
        let matches = matches
            .into_iter()
            .take(limit)
            .map(|(_, item)| item)
            .collect();
        Ok(DefinitionResult {
            matches,
            truncated,
            scan_incomplete,
        })
    })
    .await
    .map_err(|error| EngineError::internal(format!("source lookup worker failed: {error}")))?
}

fn is_match(code: &CodeMetadata, (name, scope): &(String, Option<String>)) -> bool {
    code.symbol_name.as_ref() == Some(name)
        && scope
            .as_ref()
            .is_none_or(|scope| matches_scope(code, scope, true))
}

fn read_candidate(file: &LexicalMatch) -> EngineResult<Option<Vec<u8>>> {
    let path = file.absolute_path();
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|input| input.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| EngineError::from_io(format!("reading {}", path.display()), &error))?;
    Ok((bytes.len() as u64 <= MAX_FILE_BYTES).then_some(bytes))
}

fn candidate_request(name: &str, options: &DefinitionOptions) -> LexicalSearchRequest {
    LexicalSearchRequest {
        signal: options.signal.clone(),
        patterns: vec![name.to_owned()],
        defer_extracted_sources: true,
        options: LexicalOptions {
            matching: RgOptions {
                fixed_strings: true,
                word_regexp: name.chars().all(|c| c.is_alphanumeric() || c == '_'),
                // A use or import can precede the declaration in its own file.
                max_count: Some(2),
                glob_rules: options
                    .globs
                    .iter()
                    .map(|rule| RgGlob {
                        pattern: rule.pattern.clone(),
                        case_insensitive: rule.case_insensitive,
                    })
                    .collect(),
                ..RgOptions::default()
            },
            ..LexicalOptions::default()
        },
        ..LexicalSearchRequest::default()
    }
}

// Common names can match thousands of uses before their definition in path order.
// Hints change which files get parsed, never which entities qualify as definitions.
fn prioritize_candidates(files: &mut Vec<LexicalMatch>, (name, scope): &(String, Option<String>)) {
    // Lexical results are ordered by path and position. Keep one hint per file.
    files.dedup_by(|later, first| {
        if later.relative_path() != first.relative_path() {
            return false;
        }
        if looks_like_declaration(later.content(), name) {
            std::mem::swap(first, later);
        }
        true
    });
    if files.len() <= MAX_FILES {
        return;
    }
    let normalize = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let symbol = normalize(name);
    let owner = scope
        .as_deref()
        .and_then(|s| s.rsplit("::").next())
        .map(normalize);
    files.sort_by_cached_key(|file| {
        let stem = file
            .relative_path()
            .file_stem()
            .and_then(|s| s.to_str())
            .map(normalize);
        let named = stem.is_some_and(|stem| stem == symbol || owner.as_ref() == Some(&stem));
        (!named, !looks_like_declaration(file.content(), name))
    });
}

fn looks_like_declaration(line: &str, name: &str) -> bool {
    let Some((before, after)) = line.split_once(name) else {
        return false;
    };
    matches!(
        before.split_whitespace().next_back(),
        Some(
            "class"
                | "struct"
                | "interface"
                | "enum"
                | "trait"
                | "type"
                | "fn"
                | "def"
                | "function"
                | "func"
                | "void"
        )
    ) || (before.ends_with(char::is_whitespace) && after.starts_with('(') && after.contains('{'))
}
