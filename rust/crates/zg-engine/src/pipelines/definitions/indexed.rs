//! Select bounded groups in the index before loading definition payloads.
use super::{check_cancelled, definition_rank, matches_relative_cpp, matches_scope, preview};
use crate::{
    EngineResult,
    api::definitions::{
        DEFAULT_DEFINITION_LIMIT, DefinitionMatch, DefinitionOptions, DefinitionResult,
    },
    domain::{EntityId, EntityMetadata, FileRecord},
    pipelines::symbols::{
        lookup::{
            compare_symbols, describe, load_symbols, select_exact, symbol_filter, visit_symbols,
        },
        storage::SymbolStorage,
    },
    storage::{ReadView, types::StorageSearchFilter},
};
use std::{collections::BTreeMap, ops::ControlFlow};

pub(super) fn search(
    storage: &impl SymbolStorage,
    options: &DefinitionOptions,
) -> EngineResult<DefinitionResult> {
    check_cancelled(options.signal.as_ref())?;
    let filter = symbol_filter(storage, &options.globs)?;
    let limit = options.limit.unwrap_or(DEFAULT_DEFINITION_LIMIT);
    storage.read_snapshot(|view| {
        check_cancelled(options.signal.as_ref())?;
        let (_, _, groups) = select_exact(&options.symbol, |name, scope| {
            definition_groups(view, name, scope, &filter, options, limit)
        })?;
        load_definitions(view, groups, limit, options)
    })
}

fn definition_groups(
    view: &ReadView<'_>,
    name: &str,
    scope: Option<&str>,
    filter: &StorageSearchFilter,
    options: &DefinitionOptions,
    limit: usize,
) -> EngineResult<Vec<(FileRecord, Vec<EntityId>)>> {
    let mut groups = BTreeMap::new();
    let mut relative = BTreeMap::new();
    visit_symbols(
        view,
        name,
        scope,
        Some(filter),
        || check_cancelled(options.signal.as_ref()),
        |code, scope| matches_scope(code, scope) || matches_relative_cpp(code, &options.symbol),
        |id, file, code| {
            let groups = if matches_relative_cpp(code, &options.symbol) {
                &mut relative
            } else {
                &mut groups
            };
            let key = (definition_rank(code), file.relative_path().clone());
            let (_, ids) = groups
                .entry(key)
                .or_insert_with(|| (file.clone(), Vec::new()));
            ids.push(id.clone());
            // Each group has at least one candidate. One extra group is
            // enough to tell whether the result was truncated.
            if groups.len() > limit + 1 {
                groups.pop_last();
            }
            ControlFlow::Continue(())
        },
    )?;
    if groups.is_empty() {
        groups = relative;
    }
    Ok(groups.into_values().collect())
}

fn load_definitions(
    view: &ReadView<'_>,
    groups: Vec<(FileRecord, Vec<EntityId>)>,
    limit: usize,
    options: &DefinitionOptions,
) -> EngineResult<DefinitionResult> {
    let truncated = groups.iter().map(|(_, ids)| ids.len()).sum::<usize>() > limit;
    // Lines live in the entity payload. Only load files that can still
    // contribute a result, including ties in the file at the cutoff.
    let mut matches = Vec::new();
    for (file, ids) in groups {
        let start = matches.len();
        for batch in ids.chunks(128) {
            check_cancelled(options.signal.as_ref())?;
            let selected = batch.iter().map(|id| (id.clone(), file.clone())).collect();
            for stored in load_symbols(view, selected)? {
                if let Some(EntityMetadata::Code(code)) = stored.entity.metadata()
                    && let Some(symbol) = describe(&stored)
                {
                    matches.push(DefinitionMatch {
                        symbol,
                        declaration: code.is_declaration,
                        signature: code.signature.clone(),
                        source: preview::capture(
                            options.preview,
                            code.is_declaration,
                            stored.entity.content(),
                        ),
                    });
                }
            }
            matches[start..].sort_by(|a, b| compare_symbols(&a.symbol, &b.symbol));
            matches.truncate(limit);
        }
        if matches.len() == limit {
            break;
        }
    }
    Ok(DefinitionResult {
        matches,
        indexed: true,
        commit: None,
        truncated,
        scan_incomplete: false,
    })
}
