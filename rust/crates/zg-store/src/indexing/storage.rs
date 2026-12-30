//! Storage operations used by indexing, with a small seam for pipeline tests.

use std::path::PathBuf;

use zg_code::{
    EngineResult,
    domain::{Entity, FileGraphResult, FileId, FileRecord},
};

use crate::store::IndexStore;
use crate::types::IndexedFragment;

/// Write-path seam over the shared `IndexStore` for index pipelines.
pub trait IndexStorage: Send + Sync {
    /// Whether writes may carry a walk-time graph.
    fn graph_enabled(&self) -> bool;
    /// Whether the opened store rejects writes.
    fn is_read_only(&self) -> bool;
    /// List every indexed file record.
    ///
    /// # Errors
    /// Returns a storage read failure.
    fn list_files(&self) -> EngineResult<Vec<FileRecord>>;
    /// Resolve storage ids for workspace-relative paths.
    ///
    /// # Errors
    /// Returns a storage read failure.
    fn resolve_file_ids(&self, paths: &[PathBuf]) -> EngineResult<Vec<FileId>>;
    /// Replace one file's entities, fragments, and walk-time graph.
    ///
    /// # Errors
    /// Returns a storage write failure.
    fn replace_file(
        &self,
        file: &FileRecord,
        entities: &[Entity],
        entries: &[IndexedFragment],
        graph: &FileGraphResult,
    ) -> EngineResult<()>;
    /// Record the scanned snapshot of an unchanged file.
    ///
    /// # Errors
    /// Returns a storage write failure.
    fn update_file_snapshot(&self, file: &FileRecord) -> EngineResult<()>;
    /// Mark a file as failed with a reason.
    ///
    /// # Errors
    /// Returns a storage write failure.
    fn mark_file_failed(&self, file: &FileRecord, error: &str) -> EngineResult<()>;
    /// Mark a file as skipped.
    ///
    /// # Errors
    /// Returns a storage write failure.
    fn mark_file_skipped(&self, file: &FileRecord) -> EngineResult<()>;
    /// Delete a file and its records.
    ///
    /// # Errors
    /// Returns a storage write failure.
    fn delete_file(&self, file_id: FileId) -> EngineResult<()>;
    /// Flush buffered writes and checkpoints.
    ///
    /// # Errors
    /// Returns a storage write failure.
    fn finalize_writes(&self) -> EngineResult<()>;
}

impl IndexStorage for IndexStore {
    fn graph_enabled(&self) -> bool {
        self.graph_enabled()
    }

    fn is_read_only(&self) -> bool {
        self.is_read_only()
    }

    fn list_files(&self) -> EngineResult<Vec<FileRecord>> {
        self.list_files()
    }

    fn resolve_file_ids(&self, paths: &[PathBuf]) -> EngineResult<Vec<FileId>> {
        self.resolve_file_ids(paths)
    }

    fn replace_file(
        &self,
        file: &FileRecord,
        entities: &[Entity],
        entries: &[IndexedFragment],
        graph: &FileGraphResult,
    ) -> EngineResult<()> {
        self.replace_file_with_graph(file, entities, entries, graph)
    }

    fn update_file_snapshot(&self, file: &FileRecord) -> EngineResult<()> {
        self.update_file_snapshot(file)
    }

    fn mark_file_failed(&self, file: &FileRecord, error: &str) -> EngineResult<()> {
        self.mark_file_failed(file, error)
    }

    fn mark_file_skipped(&self, file: &FileRecord) -> EngineResult<()> {
        self.mark_file_skipped(file)
    }

    fn delete_file(&self, file_id: FileId) -> EngineResult<()> {
        self.delete_file(file_id)
    }

    fn finalize_writes(&self) -> EngineResult<()> {
        self.finalize_writes()
    }
}
