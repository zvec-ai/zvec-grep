//! Use the index when configured and scan source files only when unindexed.
use super::{indexed, unindexed};
use crate::{
    EngineResult,
    api::definitions::{DefinitionOptions, DefinitionResult},
    pattern::PatternSearchService,
    pipelines::{
        indexing::service::WorkspaceIndexService,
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
    let read = SymbolRead {
        root: options.root.as_deref(),
        signal: options.signal.as_ref(),
        lock_timeout_ms: options.lock_timeout_ms,
    };
    let request = options.clone();
    if let Some(result) = read_index(
        indexing,
        read,
        read_sessions,
        |_| Ok(()),
        move |storage| indexed::search(storage, &request),
    )
    .await?
    {
        return Ok(result);
    }
    let root = resolve_directory(options.root.as_deref())?;
    unindexed::search(pattern, &root, options).await
}
