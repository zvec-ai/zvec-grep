//! Use source scans only for unindexed, single-direction call queries.
use super::{pipeline, unindexed};
use crate::{
    EngineError, EngineResult,
    api::relationships::{Direction, RelationshipOptions, RelationshipResult},
    domain::{GraphEdgeKind, IndexDescriptor},
    pipelines::{
        indexing::service::WorkspaceIndexService,
        pattern_search::PatternSearchService,
        symbols::storage::{SymbolRead, missing_index, read_index},
    },
    storage::read_session::ReadSessionCache,
    utils::resolve_directory,
};

pub(crate) async fn query(
    indexing: &WorkspaceIndexService,
    pattern: &PatternSearchService,
    options: &RelationshipOptions,
    read_sessions: Option<&ReadSessionCache>,
    direction: Direction,
) -> EngineResult<RelationshipResult> {
    options.validate()?;
    let calls =
        direction != Direction::Both && options.kinds.as_deref() == Some(&[GraphEdgeKind::Calls]);
    if options.revision.is_some() && !calls {
        return Err(EngineError::invalid_argument(
            "--rev requires callers or callees",
        ));
    }
    if options.revision.is_none() {
        let read = SymbolRead {
            operation: "relationships",
            root: options.root.as_deref(),
            signal: options.signal.as_ref(),
            lock_timeout_ms: options.lock_timeout_ms,
        };
        let request = options.clone();
        if let Some(result) = read_index(
            indexing,
            read,
            read_sessions,
            |descriptor| {
                if calls {
                    Ok(descriptor.is_some_and(IndexDescriptor::graph))
                } else {
                    require_graph(descriptor).map(|()| true)
                }
            },
            move |storage| pipeline::query_symbols(storage, &request, direction),
        )
        .await?
        {
            return Ok(result);
        }
    }
    if !calls {
        return Err(missing_index());
    }
    let root = resolve_directory(options.root.as_deref())?;
    unindexed::query(pattern, root, options, direction).await
}

fn require_graph(descriptor: Option<&IndexDescriptor>) -> EngineResult<()> {
    if !descriptor.is_some_and(IndexDescriptor::graph) {
        return Err(EngineError::unsupported("graph support is disabled")
            .with_help("Rebuild the index with `zg --index --rebuild --graph`."));
    }
    Ok(())
}
