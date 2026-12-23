//! Search for the literal name, then confirm exact definitions in the syntax tree.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
};
use zg_pattern::revision::{BlobRead, RevisionTree};

use super::{
    DefinitionRank, check_cancelled, definition_rank, matches_relative_cpp, matches_scope, preview,
};
use crate::pipelines::symbols::{
    lookup::{compare_symbols, describe_symbol, dotted_symbol, split_symbol},
    rust_modules::{file_module, is_crate_root},
};
use crate::{
    EngineError, EngineResult,
    api::{
        context::options::{RgGlob, RgOptions},
        definitions::{
            DEFAULT_DEFINITION_LIMIT, DefinitionMatch, DefinitionOptions, DefinitionPreview,
            DefinitionResult, SymbolDefinition,
        },
    },
    domain::{CodeMetadata, Content, EntityMetadata, FileFormat, formats_for_path},
    extraction::{
        ChunkOptions, TextSource, extract, rust_file_modules, supports_symbol_extraction,
    },
    pipelines::pattern_search::{
        PatternSearchService,
        types::{PatternMatch, PatternSearchRequest, ScanOptions},
    },
    utils::decode_text,
};

const MAX_FILES: usize = 128;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub(super) async fn search(
    pattern: &PatternSearchService,
    root: &Path,
    options: &DefinitionOptions,
) -> EngineResult<DefinitionResult> {
    let symbol = options.symbol.trim().to_owned();
    let literal = split_symbol(&symbol);
    let dotted = dotted_symbol(&symbol, &literal.0);
    // A literal dotted name also contains its final component.
    let name = &dotted.as_ref().unwrap_or(&literal).0;
    let request = candidate_request(name, options);
    let reply = pattern.search(root, &request).await?;
    let mut files = reply.matches;
    let mut scan = SourceScan {
        root: root.to_owned(),
        revision_tree: reply.revision_tree,
        incomplete: reply.diagnostics.skipped_non_utf8_paths.is_some(),
        visited: 0,
        bytes: Vec::new(),
        modules: HashMap::new(),
    };
    let limit = options.limit.unwrap_or(DEFAULT_DEFINITION_LIMIT);
    let mode = options.preview;
    let signal = options.signal.clone().unwrap_or_default().child_token();
    let _guard = signal.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        if scan.revision_tree.is_some() {
            // Match the checkout's component order before breaking priority ties
            // and spending the shared budget on candidates and Rust owners.
            files.sort_by(|a, b| a.relative_path().cmp(b.relative_path()));
        } else {
            files.retain(|file| is_code_candidate(file.relative_path()));
        }
        prioritize_candidates(&mut files, dotted.as_ref().unwrap_or(&literal));
        let mut matches = Vec::new();
        let mut qualified = Vec::new();
        let mut relative = Vec::new();

        for file in files {
            check_cancelled(Some(&signal))?;
            if scan.visited == MAX_FILES {
                scan.incomplete = true;
                break;
            }
            let Some(text) = scan.read(file.relative_path())? else {
                continue;
            };
            let formats = formats_for_path(file.relative_path());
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
                let out = if scan.is_match(file.relative_path(), &code, &literal)? {
                    &mut matches
                } else if let Some(query) = &dotted
                    && scan.is_match(file.relative_path(), &code, query)?
                {
                    &mut qualified
                } else if matches_relative_cpp(&code, &symbol) {
                    &mut relative
                } else {
                    continue;
                };
                if let Some(symbol) =
                    describe_symbol(&code, file.relative_path(), &entity.source_range)
                {
                    insert_match(out, limit, symbol, code, &entity.content, mode);
                }
            }
        }
        check_cancelled(Some(&signal))?;
        let matches = [matches, qualified, relative]
            .into_iter()
            .find(|group| !group.is_empty())
            .unwrap_or_default();
        let truncated = matches.len() > limit;
        let matches = matches
            .into_iter()
            .take(limit)
            .map(|(_, item)| item)
            .collect();
        Ok(DefinitionResult {
            matches,
            indexed: false,
            commit: scan.revision_tree.as_deref().map(RevisionTree::commit_id),
            truncated,
            scan_incomplete: scan.incomplete,
        })
    })
    .await
    .map_err(|error| EngineError::internal(format!("source lookup worker failed: {error}")))?
}

// Keep one extra location to detect truncation. A later body can outrank a declaration.
fn insert_match(
    matches: &mut Vec<(DefinitionRank, DefinitionMatch)>,
    limit: usize,
    symbol: SymbolDefinition,
    code: CodeMetadata,
    content: &Content,
    mode: DefinitionPreview,
) {
    let rank = definition_rank(&code);
    let position = matches.partition_point(|(other, item)| {
        other
            .cmp(&rank)
            .then_with(|| compare_symbols(&item.symbol, &symbol))
            .is_le()
    });
    if position > limit {
        return;
    }
    let item = DefinitionMatch {
        symbol,
        declaration: code.is_declaration,
        signature: code.signature,
        source: preview::capture(mode, code.is_declaration, content),
    };
    matches.insert(position, (rank, item));
    matches.truncate(limit + 1);
}

struct SourceScan {
    root: PathBuf,
    revision_tree: Option<Box<RevisionTree>>,
    visited: usize,
    bytes: Vec<u8>,
    incomplete: bool,
    modules: HashMap<PathBuf, HashSet<String>>,
}

impl SourceScan {
    fn read(&mut self, path: &Path) -> EngineResult<Option<Cow<'_, str>>> {
        if self.visited == MAX_FILES {
            // A missing owner needs no scan slot. Local owners are checked in declares.
            self.incomplete |= match &self.revision_tree {
                Some(tree) => tree.is_file(path)?,
                None => true,
            };
            return Ok(None);
        }
        if let Some(tree) = &self.revision_tree {
            match tree.read_blob(path, MAX_FILE_BYTES)? {
                BlobRead::Missing => return Ok(None),
                BlobRead::TooLarge => {
                    self.visited += 1;
                    self.incomplete = true;
                    return Ok(None);
                }
                BlobRead::Data(bytes) => self.bytes = bytes,
            }
        } else {
            let path = self.root.join(path);
            self.bytes.clear();
            std::fs::File::open(&path)
                .and_then(|input| input.take(MAX_FILE_BYTES + 1).read_to_end(&mut self.bytes))
                .map_err(|error| {
                    EngineError::from_io(format!("reading {}", path.display()), &error)
                })?;
        }
        self.visited += 1;
        let text = if self.bytes.len() as u64 <= MAX_FILE_BYTES {
            decode_text(&self.bytes, true)
        } else {
            None
        };
        self.incomplete |= text.is_none();
        Ok(text)
    }

    fn is_match(
        &mut self,
        file: &Path,
        code: &CodeMetadata,
        (name, scope): &(String, Option<String>),
    ) -> EngineResult<bool> {
        if code.symbol_name.as_ref() != Some(name) {
            return Ok(false);
        }
        let Some(scope) = scope else {
            return Ok(true);
        };
        if matches_scope(code, scope) {
            return Ok(true);
        }
        let Some(module) = file_module(code, scope) else {
            return Ok(false);
        };
        self.matches_module(file, module)
    }

    fn matches_module(&mut self, file: &Path, module: &str) -> EngineResult<bool> {
        if module.is_empty() {
            return Ok(is_crate_root(file));
        }

        // Verify every component against the candidate before using it as a path.
        let mut base = if file.ends_with("mod.rs") {
            file.parent().expect("module parent").to_owned()
        } else {
            file.with_extension("")
        };
        for name in module.rsplit("::") {
            if base.file_name().is_none_or(|part| part != name) {
                return Ok(false);
            }
            base.pop();
        }
        let mut owners = [base.join("lib.rs"), base.join("main.rs")];
        let mut pending = String::new();
        for name in module.split("::") {
            base.push(name);
            if !pending.is_empty() {
                pending.push_str("::");
            }
            pending.push_str(name);
            // An inline parent keeps its children in the same declaring file.
            if self.declares(&owners[0], &pending)? || self.declares(&owners[1], &pending)? {
                pending.clear();
                owners = [base.with_extension("rs"), base.join("mod.rs")];
            }
        }
        Ok(pending.is_empty())
    }

    fn declares(&mut self, owner: &Path, module: &str) -> EngineResult<bool> {
        if let Some(names) = self.modules.get(owner) {
            return Ok(names.contains(module));
        }
        // A parent may not mention the target symbol or match its glob. Read
        // it only to verify ownership, within the same file and byte limits.
        let mut names = HashSet::new();
        if (self.revision_tree.is_some() || regular_file(&self.root.join(owner))?)
            && let Some(text) = self.read(owner)?
        {
            names = rust_file_modules(&text)?;
        }
        let declared = names.contains(module);
        self.modules.insert(owner.to_owned(), names);
        Ok(declared)
    }
}

fn regular_file(path: &Path) -> EngineResult<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(EngineError::from_io(
            format!("reading {}", path.display()),
            &e,
        )),
    }
}

fn is_code_candidate(path: &Path) -> bool {
    supports_symbol_extraction(&formats_for_path(path))
}

fn candidate_request(name: &str, options: &DefinitionOptions) -> PatternSearchRequest {
    PatternSearchRequest {
        revision: options.revision.clone(),
        revision_file_filter: Some(is_code_candidate),
        signal: options.signal.clone(),
        patterns: vec![name.to_owned()],
        options: ScanOptions {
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
            ..ScanOptions::default()
        },
        ..PatternSearchRequest::default()
    }
}

// Common names can match thousands of uses before their definition in path order.
// Hints change which files get parsed, never which entities qualify as definitions.
fn prioritize_candidates(files: &mut Vec<PatternMatch>, (name, scope): &(String, Option<String>)) {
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
