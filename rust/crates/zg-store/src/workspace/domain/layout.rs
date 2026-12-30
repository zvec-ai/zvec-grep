use std::path::{Path, PathBuf};

use zg_code::{EngineError, EngineResult};

use crate::utils::{directory_exists, file_exists};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceLayout {
    /// Directory containing workspace data.
    storage_dir: PathBuf,
    /// Saved workspace settings and index metadata.
    manifest_path: PathBuf,
    /// Currently published index.
    index_dir: PathBuf,
    /// Staging and recovery data for index builds.
    temp_dir: PathBuf,
    /// Build state used to recover interrupted publication.
    build_record_path: PathBuf,
    /// Manifest prepared for the new index.
    staged_manifest_path: PathBuf,
    /// Index being built before publication.
    staged_index_dir: PathBuf,
    /// Previous index kept for rollback.
    backup_index_dir: PathBuf,
    /// Lock files coordinating index access.
    locks_dir: PathBuf,
    /// Coordinates shared reads and exclusive writes.
    workspace_lock_path: PathBuf,
    /// Blocks new readers while writers are waiting or active.
    write_intent_lock_path: PathBuf,
    /// Ensures cached index handles are closed before writes.
    read_cache_lock_path: PathBuf,
    /// Encryption key for saved model API keys.
    credentials_key_path: PathBuf,
    /// Saved remote embedding authorization grants.
    authorization_path: PathBuf,
    /// Serializes updates to authorization grants.
    authorization_lock_path: PathBuf,
}

impl WorkspaceLayout {
    /// Layout at the default storage location. Explicit storage registration
    /// and relocation checks stay with the full engine's discovery.
    ///
    /// # Errors
    /// Returns an error when the source root is not absolute or the storage directory is invalid.
    #[allow(clippy::unnecessary_debug_formatting)] // Keep control characters in paths escaped.
    pub fn new(source_root: &Path) -> EngineResult<Self> {
        if !source_root.is_absolute() {
            return Err(EngineError::invalid_argument(format!(
                "workspace source root {source_root:?} must be an absolute path",
            )));
        }
        Self::at(source_root.join(".zvec-grep"))
    }

    /// Layout at an explicit storage directory.
    ///
    /// # Errors
    /// Returns an error when the directory is missing or is not a plain directory.
    pub fn at(storage_dir: PathBuf) -> EngineResult<Self> {
        directory_exists(&storage_dir)?;
        let temp_dir = storage_dir.join("temp");
        let locks_dir = storage_dir.join("locks");
        Ok(Self {
            manifest_path: storage_dir.join("manifest.json"),
            index_dir: storage_dir.join("index"),
            build_record_path: temp_dir.join("build.json"),
            staged_manifest_path: temp_dir.join("manifest.json"),
            staged_index_dir: temp_dir.join("new"),
            backup_index_dir: temp_dir.join("old"),
            workspace_lock_path: locks_dir.join("home"),
            write_intent_lock_path: locks_dir.join("write-intent"),
            read_cache_lock_path: locks_dir.join("read-cache"),
            credentials_key_path: storage_dir.join("credentials.key"),
            authorization_path: storage_dir.join("authorization.json"),
            authorization_lock_path: storage_dir.join("authorization.lock"),
            storage_dir,
            temp_dir,
            locks_dir,
        })
    }

    #[must_use]
    pub fn storage_dir(&self) -> &Path {
        &self.storage_dir
    }

    #[must_use]
    pub fn manifest_path(&self) -> &Path {
        &self.manifest_path
    }

    #[must_use]
    pub fn index_dir(&self) -> &Path {
        &self.index_dir
    }

    #[must_use]
    pub fn temp_dir(&self) -> &Path {
        &self.temp_dir
    }

    #[must_use]
    pub fn build_record_path(&self) -> &Path {
        &self.build_record_path
    }

    #[must_use]
    pub fn staged_manifest_path(&self) -> &Path {
        &self.staged_manifest_path
    }

    #[must_use]
    pub fn staged_index_dir(&self) -> &Path {
        &self.staged_index_dir
    }

    #[must_use]
    pub fn backup_index_dir(&self) -> &Path {
        &self.backup_index_dir
    }

    #[must_use]
    pub fn locks_dir(&self) -> &Path {
        &self.locks_dir
    }

    #[must_use]
    pub fn workspace_lock_path(&self) -> &Path {
        &self.workspace_lock_path
    }

    #[must_use]
    pub fn write_intent_lock_path(&self) -> &Path {
        &self.write_intent_lock_path
    }

    #[must_use]
    pub fn read_cache_lock_path(&self) -> &Path {
        &self.read_cache_lock_path
    }

    #[must_use]
    pub fn credentials_key_path(&self) -> &Path {
        &self.credentials_key_path
    }

    #[must_use]
    pub fn authorization_path(&self) -> &Path {
        &self.authorization_path
    }

    #[must_use]
    pub fn authorization_lock_path(&self) -> &Path {
        &self.authorization_lock_path
    }

    /// Whether a published manifest exists.
    ///
    /// # Errors
    /// Returns an error when the filesystem cannot be queried.
    pub fn has_manifest(&self) -> EngineResult<bool> {
        file_exists(self.manifest_path())
    }

    /// Whether a staged build record exists.
    ///
    /// # Errors
    /// Returns an error when the filesystem cannot be queried.
    pub fn has_build_record(&self) -> EngineResult<bool> {
        Ok(directory_exists(self.temp_dir())? && file_exists(self.build_record_path())?)
    }

    /// Whether any published or staged index data exists.
    ///
    /// # Errors
    /// Returns an error when the filesystem cannot be queried.
    pub fn has_index_data(&self) -> EngineResult<bool> {
        let mut found = file_exists(self.manifest_path())?;
        found |= directory_exists(self.index_dir())?;
        if directory_exists(self.temp_dir())? {
            for path in [self.build_record_path(), self.staged_manifest_path()] {
                found |= file_exists(path)?;
            }
            for path in [self.staged_index_dir(), self.backup_index_dir()] {
                found |= directory_exists(path)?;
            }
        }
        Ok(found)
    }
}
