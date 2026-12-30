//! Use the index when configured and scan source files only when unindexed.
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
};

pub(crate) async fn find_definition(
    indexing: &WorkspaceIndexService,
    pattern: &PatternSearchService,
    options: &DefinitionOptions,
    read_sessions: Option<&ReadSessionCache>,
) -> EngineResult<DefinitionResult> {
    options.validate()?;
    let read = SymbolRead {
        operation: "find_definition",
        root: options.root.as_deref(),
        signal: options.signal.as_ref(),
        lock_timeout_ms: options.lock_timeout_ms,
    };
    let request = options.clone();
    let indexed = read_index(
        indexing,
        read,
        read_sessions,
        |_| Ok(()),
        move |storage| indexed::search(storage, &request),
    )
    .await?;
    if let Some(mut result) = indexed {
        preview::apply_budget(&mut result.matches, options.preview);
        Ok(result)
    } else {
        unindexed::search(pattern, options).await
    }
}
