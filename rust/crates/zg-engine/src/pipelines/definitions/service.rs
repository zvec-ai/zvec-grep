//! Explicit Git revisions bypass index admission, including workspace locks.
use super::{indexed, preview, unindexed};
use crate::{
    EngineResult,
    api::definitions::{DefinitionOptions, DefinitionResult},
    pipelines::{
        indexing::service::WorkspaceIndexService,
        pattern_search::PatternSearchService,
        symbols::storage::{SymbolRead, read_index},
    },
    storage::read_session::ReadSessionCache,
    utils::resolve_directory,
};

pub(crate) async fn find_definition(
    indexing: &WorkspaceIndexService,
    pattern: &PatternSearchService,
    options: &DefinitionOptions,
    read_sessions: Option<&ReadSessionCache>,
) -> EngineResult<DefinitionResult> {
    options.validate()?;
    let indexed = if options.revision.is_some() {
        None
    } else {
        let read = SymbolRead {
            operation: "find_definition",
            root: options.root.as_deref(),
            signal: options.signal.as_ref(),
            lock_timeout_ms: options.lock_timeout_ms,
        };
        let request = options.clone();
        read_index(
            indexing,
            read,
            read_sessions,
            |_| Ok(true),
            move |storage| indexed::search(storage, &request),
        )
        .await?
    };
    let mut result = if let Some(result) = indexed {
        result
    } else {
        let root = resolve_directory(options.root.as_deref())?;
        unindexed::search(pattern, &root, options).await?
    };
    preview::apply_budget(&mut result.matches, options.preview);
    Ok(result)
}
