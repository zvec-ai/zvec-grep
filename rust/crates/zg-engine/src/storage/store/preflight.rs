//! Consent-preflight inspection of a published index, kept with the full
//! engine because it depends on workspace admission and recovery state.

use crate::{
    EngineError, EngineResult, domain::WorkspaceLayout,
    storage::types::WorkspaceIndexStorageOptions, utils::file_exists,
};
use zg_code::domain::IndexLayout;
use zg_store::store::IndexStore;
use zg_store::zvec::WAL_RECOVERY_REQUIRED;

/// Read the published state for consent preflight without creating files or
/// recovering WAL.
pub(crate) trait InspectPublished {
    /// A busy index is inspected again by the operation holding workspace
    /// admission.
    fn inspect_published<T>(
        layout: &WorkspaceLayout,
        inspect: impl FnOnce(&Self) -> EngineResult<T>,
    ) -> EngineResult<Option<T>>;
}

impl InspectPublished for IndexStore {
    fn inspect_published<T>(
        layout: &WorkspaceLayout,
        inspect: impl FnOnce(&Self) -> EngineResult<T>,
    ) -> EngineResult<Option<T>> {
        let inspect_state = || {
            use crate::workspace::lock::{LockMode, try_acquire_existing_file_lock};
            let lock_path = layout.workspace_lock_path();
            if !file_exists(lock_path)? {
                return Ok(None);
            }
            let _access = try_acquire_existing_file_lock(
                lock_path,
                LockMode::Shared,
                "inspect published index",
            )?;
            if !file_exists(&IndexLayout::new(layout.index_dir()).lock_path())?
                || crate::workspace::index::needs_recovery(layout)?
            {
                return Ok(None);
            }
            let storage = Self::open_with(
                WorkspaceIndexStorageOptions::ReadOnly {
                    storage_path: layout.index_dir().to_owned(),
                    graph_enabled: false,
                },
                true,
            )?;
            inspect(&storage).map(Some)
        };
        match inspect_state() {
            Err(error)
                if matches!(
                    error.code(),
                    EngineError::NOT_FOUND
                        | EngineError::RESOURCE_BUSY
                        | EngineError::RESOURCE_CLOSED
                        | WAL_RECOVERY_REQUIRED
                ) =>
            {
                Ok(None)
            }
            result => result,
        }
    }
}
