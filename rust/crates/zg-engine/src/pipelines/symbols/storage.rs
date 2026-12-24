//! Admit symbol queries to an existing index and manage the read session.
use crate::{
    EngineError, EngineResult,
    domain::{FileId, IndexDescriptor},
    pipelines::{
        indexing::service::WorkspaceIndexService,
        read_access::{ReadSource, acquire_read_source},
    },
    storage::{
        IndexStore, ReadView,
        read_session::{ReadSessionCache, ReadSessionLease},
    },
    utils::{directory_exists, resolve_directory},
    workspace::{find_nearest_workspace, lock::LockWait, manifest::read_workspace_manifest},
};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

/// The pipeline chooses which reads must share a snapshot; each call releases the lock.
pub(crate) trait SymbolStorage {
    fn list_file_paths(&self) -> EngineResult<Vec<(FileId, PathBuf)>>;
    fn has_non_unicode_file_names(&self) -> EngineResult<bool>;
    fn read_snapshot<T>(
        &self,
        operation: impl FnOnce(&ReadView<'_>) -> EngineResult<T>,
    ) -> EngineResult<T>;
}

impl SymbolStorage for IndexStore {
    fn list_file_paths(&self) -> EngineResult<Vec<(FileId, PathBuf)>> {
        self.list_file_paths()
    }
    fn has_non_unicode_file_names(&self) -> EngineResult<bool> {
        self.has_non_unicode_file_names()
    }
    fn read_snapshot<T>(
        &self,
        operation: impl FnOnce(&ReadView<'_>) -> EngineResult<T>,
    ) -> EngineResult<T> {
        self.read_snapshot(operation)
    }
}

pub(crate) struct SymbolRead<'a> {
    pub(crate) operation: &'static str,
    pub(crate) root: Option<&'a Path>,
    pub(crate) signal: Option<&'a CancellationToken>,
    pub(crate) lock_timeout_ms: Option<u64>,
}

pub(crate) async fn read_index<T: Send + 'static>(
    indexing: &WorkspaceIndexService,
    read: SymbolRead<'_>,
    read_sessions: Option<&ReadSessionCache>,
    use_index: impl FnOnce(Option<&IndexDescriptor>) -> EngineResult<bool>,
    query: impl FnOnce(&IndexStore) -> EngineResult<T> + Send + 'static,
) -> EngineResult<Option<T>> {
    let wait = LockWait::new(read.signal, read.lock_timeout_ms)?;
    wait.check_cancelled()?;
    let requested = resolve_directory(read.root)?;
    // A missing or explicitly disabled feature allows a source scan. Propagate incompatible
    // manifests, failed reads and indexes that disappear during admission.
    let Some((source_root, layout)) = find_nearest_workspace(&requested)? else {
        return Ok(None);
    };
    let Some(workspace) = read_workspace_manifest(&source_root, &layout)?
        .filter(crate::domain::Workspace::index_enabled)
    else {
        return Ok(None);
    };
    // Check query requirements before waiting on the workspace lock.
    if !use_index(workspace.index().descriptor())
        .map_err(|error| workspace_error(error, &source_root))?
    {
        return Ok(None);
    }
    let source = acquire_read_source(
        &source_root,
        &layout,
        &wait,
        read.operation,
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

pub(crate) fn missing_index() -> EngineError {
    EngineError::not_found("workspace index is unavailable; run `zg --index` first")
}
