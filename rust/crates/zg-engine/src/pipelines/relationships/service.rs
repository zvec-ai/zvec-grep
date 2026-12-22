//! Open the indexed workspace and read a consistent relationship snapshot off the async workers.

use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::{
    EngineError, EngineResult,
    api::relationships::{
        DefinitionOptions, DefinitionResult, Direction, RelationshipOptions, RelationshipResult,
    },
    domain::IndexDescriptor,
    lexical::LexicalSearchService,
    pipelines::{
        indexing::service::WorkspaceIndexService,
        read_access::{ReadSource, acquire_read_source},
    },
    storage::{
        IndexStore,
        read_session::{ReadSessionCache, ReadSessionLease},
    },
    utils::{directory_exists, resolve_directory},
    workspace::{find_nearest_workspace, lock::LockWait, manifest::read_workspace_manifest},
};

use super::pipeline;

pub(crate) async fn query(
    indexing: &WorkspaceIndexService,
    options: &RelationshipOptions,
    read_sessions: Option<&ReadSessionCache>,
    direction: Direction,
) -> EngineResult<RelationshipResult> {
    options.validate()?;
    let read = SymbolRead {
        root: options.root.as_deref(),
        signal: options.signal.as_ref(),
        lock_timeout_ms: options.lock_timeout_ms,
        require_graph: true,
    };
    let request = options.clone();
    read_index(indexing, read, read_sessions, move |storage| {
        pipeline::query_symbols(storage, &request, direction)
    })
    .await?
    .ok_or_else(missing_index)
}

pub(crate) async fn find_definition(
    indexing: &WorkspaceIndexService,
    lexical: &LexicalSearchService,
    options: &DefinitionOptions,
    read_sessions: Option<&ReadSessionCache>,
) -> EngineResult<DefinitionResult> {
    options.validate()?;
    let read = SymbolRead {
        root: options.root.as_deref(),
        signal: options.signal.as_ref(),
        lock_timeout_ms: options.lock_timeout_ms,
        require_graph: false,
    };
    let request = options.clone();
    if let Some(result) = read_index(indexing, read, read_sessions, move |storage| {
        pipeline::definitions(storage, &request)
    })
    .await?
    {
        return Ok(result);
    }
    let root = resolve_directory(options.root.as_deref())?;
    super::unindexed::search(lexical, &root, options).await
}

struct SymbolRead<'a> {
    root: Option<&'a Path>,
    signal: Option<&'a CancellationToken>,
    lock_timeout_ms: Option<u64>,
    require_graph: bool,
}

async fn read_index<T: Send + 'static>(
    indexing: &WorkspaceIndexService,
    read: SymbolRead<'_>,
    read_sessions: Option<&ReadSessionCache>,
    query: impl FnOnce(&IndexStore) -> EngineResult<T> + Send + 'static,
) -> EngineResult<Option<T>> {
    let wait = LockWait::new(read.signal, read.lock_timeout_ms)?;
    wait.check_cancelled()?;
    let requested = resolve_directory(read.root)?;
    // Only an unconfigured index allows a source scan. Propagate incompatible
    // manifests, failed reads and indexes that disappear during admission.
    let Some((source_root, layout)) = find_nearest_workspace(&requested)? else {
        return Ok(None);
    };
    let Some(workspace) = read_workspace_manifest(&source_root, &layout)?
        .filter(crate::domain::Workspace::index_enabled)
    else {
        return Ok(None);
    };
    // Reject disabled workspaces before waiting for a reader or borrowing a writer.
    // Storage still uses the current configuration after admission, since a rebuild may intervene.
    if read.require_graph
        && !workspace
            .index()
            .descriptor()
            .is_some_and(IndexDescriptor::graph)
    {
        return Err(workspace_error(
            EngineError::unsupported("graph support is disabled")
                .with_help("Rebuild the index with `zg --index --rebuild --graph`."),
            &source_root,
        ));
    }
    let source = acquire_read_source(
        &source_root,
        &layout,
        &wait,
        "relationships",
        Some(&indexing.writers),
        |_| Ok(Some(())),
    )
    .await?;
    let read_sessions = read_sessions.cloned();
    // The blocking task owns admission and storage leases. Aborting the async
    // caller must not release them while native reads are still running.
    let result = tokio::task::spawn_blocking(move || {
        let run = |storage: &IndexStore| {
            query(storage).map_err(|error| workspace_error(error, &source_root))
        };
        let _lock = match source {
            ReadSource::Writer { lease, .. } => return run(&lease.session.storage),
            ReadSource::Read(lock) => lock,
        };
        let workspace =
            read_workspace_manifest(&source_root, &layout)?.ok_or_else(missing_index)?;
        if !workspace.index_enabled() || !directory_exists(workspace.layout().index_dir())? {
            return Err(missing_index());
        }
        let storage = ReadSessionLease::for_workspace(&workspace, read_sessions.as_ref())?;
        let result = run(storage.storage());
        let close = storage.close();
        let result = result?;
        close?;
        Ok(result)
    })
    .await
    .map_err(|error| EngineError::internal(format!("symbol query worker failed: {error}")))??;
    wait.check_cancelled()?;
    Ok(Some(result))
}

fn workspace_error(error: EngineError, root: &Path) -> EngineError {
    let help = error
        .help()
        .map(|help| format!("{help} Run this command in workspace '{}'.", root.display()));
    let error = if let Some(help) = help {
        error.with_help(help)
    } else {
        error
    };
    error.with_workspace_root(root)
}

fn missing_index() -> EngineError {
    EngineError::not_found("workspace index is unavailable; run `zg --index` first")
}
