//! Directory identities and their parent relationships.

use std::any::Any;

use zg_code::{
    EngineResult,
    domain::{DirectoryId, SourcePath},
};

pub(crate) mod ids;

/// Backend-neutral operations on the directory table. The concrete
/// implementation owns the storage engine; callers hold it as a trait object
/// through the store state.
pub trait DirectoriesTable: Send + Sync {
    /// Exposes the concrete table for tests and maintenance commands.
    fn as_any(&self) -> &dyn Any;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn load(&self) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    /// # Panics
    /// Panics when internal invariants are violated.
    fn get(&self, path: &SourcePath) -> EngineResult<Option<DirectoryId>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    /// # Panics
    /// Panics when internal invariants are violated.
    fn ensure(&self, path: &SourcePath) -> EngineResult<Vec<DirectoryId>>;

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
pub use native::Directories;
