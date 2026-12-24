//! Search for the literal name, then confirm exact definitions in the syntax tree.
use super::{DefinitionRank, check_cancelled, definition_rank, matches_relative_cpp, preview};
use crate::pipelines::symbols::{
    lookup::{compare_symbols, describe_symbol, dotted_symbol, split_symbol},
    source::{MAX_FILES, SourceScan, candidate_request, is_code_candidate, prioritize_candidates},
};
use crate::{
    EngineError, EngineResult,
    api::definitions::{
        DEFAULT_DEFINITION_LIMIT, DefinitionMatch, DefinitionOptions, DefinitionPreview,
        DefinitionResult, SymbolDefinition,
    },
    domain::{CodeMetadata, Content, EntityMetadata, FileFormat, formats_for_path},
    extraction::{ChunkOptions, TextSource, extract},
    pipelines::pattern_search::PatternSearchService,
};
use std::path::Path;
use zg_pattern::revision::RevisionTree;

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
    let request = candidate_request(
        name,
        options.revision.clone(),
        options.signal.clone(),
        &options.globs,
    );
    let reply = pattern.search(root, &request).await?;
    let (mut scan, mut files) = SourceScan::new(root, reply);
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
