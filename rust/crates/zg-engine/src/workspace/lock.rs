//! Facade: file locks and workspace admission live in the `zg-store` crate,
//! shared with zg-lite.
//!
//! The engine installs its read-cache eviction and storage-relocation hooks
//! through the wrappers below so every engine lock observes cached read
//! sessions and registered storage locations exactly as before the move.

use std::path::Path;

use tokio_util::sync::CancellationToken;
use zg_code::EngineError;
use zg_store::workspace::domain::WorkspaceLayout;
use zg_store::workspace::lock as shared;

pub(crate) use shared::{LockGuard, LockMode, LockWait};

pub(crate) use shared::{
    can_retain_read_cache, try_acquire_existing_file_lock, try_acquire_file_lock,
};

fn install_engine_hooks() {
    shared::install_read_cache_evictor(crate::storage::read_session::release_for_write);
    shared::install_relocation_check(crate::workspace::location::ensure_current);
}

/// [`LockWait::new`] with the engine's lock hooks installed before use.
pub(crate) fn lock_wait(
    signal: Option<&CancellationToken>,
    timeout_ms: Option<u64>,
) -> Result<LockWait<'_>, EngineError> {
    install_engine_hooks();
    LockWait::new(signal, timeout_ms)
}

/// [`shared::try_acquire_workspace_read`] with the engine's hooks installed.
pub(crate) fn try_acquire_workspace_read(
    source_root: &Path,
    layout: &WorkspaceLayout,
    operation: &str,
) -> Result<Option<LockGuard>, EngineError> {
    install_engine_hooks();
    shared::try_acquire_workspace_read(source_root, layout, operation)
}

#[cfg(test)]
pub(crate) fn acquire_workspace_lock(
    layout: &WorkspaceLayout,
    mode: LockMode,
    operation: &str,
) -> Result<LockGuard, EngineError> {
    install_engine_hooks();
    shared::acquire_workspace_lock(layout, mode, operation)
}
