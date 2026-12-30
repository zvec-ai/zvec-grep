//! Source file identities, snapshots, and indexing status.

use std::{
    any::Any,
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use super::types::StoredFileAttributes;
use zg_code::{
    EngineResult,
    domain::{DirectoryId, FileId, FileRecord},
};

pub(crate) mod codec;
pub(crate) mod ids;

/// Backend-neutral operations on the source file table. The concrete
/// implementation owns the storage engine; callers hold it as a trait object
/// through the store state.
pub trait FilesTable: Send + Sync {
    /// Exposes the concrete table for tests and maintenance commands.
    fn as_any(&self) -> &dyn Any;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn list(&self) -> EngineResult<Vec<FileRecord>>;

    /// Enumerate complete native paths without loading file snapshots or status.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn list_paths(&self) -> EngineResult<Vec<(FileId, PathBuf)>>;

    /// Look up existing native paths through the exact-path index, without allocating IDs.
    /// # Errors
    /// Returns storage access or encoding failures.
    /// # Panics
    /// Panics when internal invariants are violated.
    fn lookup_paths(&self, paths: &HashSet<PathBuf>) -> EngineResult<Vec<(FileId, PathBuf)>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn list_attributes(&self) -> EngineResult<Vec<StoredFileAttributes>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn resolve_ids(&mut self, paths: &[PathBuf]) -> EngineResult<Vec<FileId>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn validate(&self, file: &FileRecord) -> EngineResult<()>;

    /// Readers query the native index without loading the entire identity map.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn has_non_unicode_file_names(&self) -> EngineResult<bool>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn fetch(&self, ids: &[FileId]) -> EngineResult<HashMap<FileId, FileRecord>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn put(&self, file: &FileRecord, directories: &[DirectoryId]) -> EngineResult<()>;

    /// Preserve every query projection while recording a resumable deletion.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn mark_deleting(&self, id: FileId) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    /// # Panics
    /// Panics when internal invariants are violated.
    fn delete(&mut self, id: FileId) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn flush(&self) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn optimize(&self) -> EngineResult<()>;
}

/// Native zvec-backed implementation.
#[cfg(feature = "zvec")]
pub mod native;
#[cfg(feature = "zvec")]
pub use native::Files;
