//! Exact symbol selection, Rust module scoping, and the shared storage trait.

pub mod lookup;
pub mod rust_modules;

use std::path::PathBuf;

use zg_code::{EngineResult, domain::FileId};

use crate::store::{IndexStore, ReadView};

pub use lookup::{
    compare_symbols, describe, lexical_scope, load_symbols, select_exact, symbol_filter,
    visit_symbols,
};

/// The pipeline chooses which reads must share a snapshot; each call releases the lock.
pub trait SymbolStorage {
    /// List every indexed file with its storage id for glob fallback filters.
    ///
    /// # Errors
    /// Returns an error when the storage cannot be read.
    fn list_file_paths(&self) -> EngineResult<Vec<(FileId, PathBuf)>>;
    /// Whether any indexed file name cannot be represented as UTF-8.
    ///
    /// # Errors
    /// Returns an error when the storage cannot be read.
    fn has_non_unicode_file_names(&self) -> EngineResult<bool>;
    /// Run one operation while holding a consistent store snapshot.
    ///
    /// # Errors
    /// Returns the operation's error or a storage failure.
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
