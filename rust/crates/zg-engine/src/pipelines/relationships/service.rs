//! Read call relationships from a graph-enabled index.
use super::pipeline;
use crate::{
    EngineError, EngineResult,
    api::relationships::{Direction, RelationshipOptions, RelationshipResult},
    domain::IndexDescriptor,
    pipelines::{
        indexing::service::WorkspaceIndexService,
        symbols::storage::{SymbolRead, missing_index, read_index},
    },
    storage::read_session::ReadSessionCache,
};

pub(crate) async fn query(
    indexing: &WorkspaceIndexService,
    options: &RelationshipOptions,
    read_sessions: Option<&ReadSessionCache>,
    direction: Direction,
) -> EngineResult<RelationshipResult> {
    options.validate()?;
    let read = SymbolRead {
        operation: "relationships",
        root: options.root.as_deref(),
        signal: options.signal.as_ref(),
        lock_timeout_ms: options.lock_timeout_ms,
    };
    let request = options.clone();
    read_index(
        indexing,
        read,
        read_sessions,
        require_graph,
        move |storage| pipeline::query_symbols(storage, &request, direction),
    )
    .await?
    .ok_or_else(missing_index)
}

fn require_graph(descriptor: Option<&IndexDescriptor>) -> EngineResult<()> {
    if !descriptor.is_some_and(IndexDescriptor::graph) {
        return Err(EngineError::unsupported("graph support is disabled")
            .with_help("Rebuild the index with `zg --index --rebuild --graph`."));
    }
    Ok(())
}
