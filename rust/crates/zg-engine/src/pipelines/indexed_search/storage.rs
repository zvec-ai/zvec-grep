//! Read operations used by indexed search, independently of indexing writes.

use std::{collections::HashSet, path::PathBuf};

use crate::{
    EngineError, EngineResult,
    domain::FileId,
    storage::{
        IndexStore, IndexedSourceFile,
        types::{StorageSearchFilter, StorageSearchHit, StoredFileAttributes, StoredSearchData},
    },
};

pub(crate) trait SearchStorage: Send + Sync {
    fn list_file_paths(&self) -> EngineResult<Vec<(FileId, PathBuf)>>;
    fn list_file_attributes(&self) -> EngineResult<Vec<StoredFileAttributes>>;
    fn has_non_unicode_file_names(&self) -> EngineResult<bool>;
    fn has_indexed_fragments(&self) -> EngineResult<bool> {
        Ok(true)
    }
    /// Return the workspace's recorded [`FtsConfig`] when available so Word FTS evidence
    /// verification and shared-evidence aggregation honor the exact index analyzer (D03 / D22).
    fn fts_config(&self) -> Option<crate::domain::FtsConfig> {
        None
    }
    /// Return the subset of `file_ids` corresponding to Phase-1 Word (`.docx`) files by primary-key
    /// lookup without scanning all workspace paths or decoding entity payloads (D27).
    fn filter_word_file_ids(&self, file_ids: &[FileId]) -> EngineResult<HashSet<FileId>> {
        let wanted: HashSet<FileId> = file_ids.iter().copied().collect();
        Ok(self
            .list_file_paths()?
            .into_iter()
            .filter(|(id, path)| {
                wanted.contains(id) && crate::domain::is_phase1_supported_docx_path(path)
            })
            .map(|(id, _)| id)
            .collect())
    }
    fn load_search_hits(&self, hits: &[StorageSearchHit]) -> EngineResult<StoredSearchData>;
    fn indexed_sources(&self, _paths: &HashSet<PathBuf>) -> EngineResult<Vec<IndexedSourceFile>> {
        Err(EngineError::unsupported(
            "stage index observation unavailable",
        ))
    }
    fn search_fts(
        &self,
        query: &str,
        limit: usize,
        filter: Option<&StorageSearchFilter>,
    ) -> EngineResult<Vec<StorageSearchHit>>;
    fn search_vector(
        &self,
        model: &str,
        vector: &[f32],
        limit: usize,
        filter: Option<&StorageSearchFilter>,
    ) -> EngineResult<Vec<StorageSearchHit>>;
}

impl SearchStorage for IndexStore {
    fn list_file_paths(&self) -> EngineResult<Vec<(FileId, PathBuf)>> {
        self.list_file_paths()
    }

    fn list_file_attributes(&self) -> EngineResult<Vec<StoredFileAttributes>> {
        self.list_file_attributes()
    }

    fn has_non_unicode_file_names(&self) -> EngineResult<bool> {
        self.has_non_unicode_file_names()
    }

    fn has_indexed_fragments(&self) -> EngineResult<bool> {
        Ok(self.count_fragments()? > 0)
    }

    fn fts_config(&self) -> Option<crate::domain::FtsConfig> {
        self.fts_config()
    }

    fn filter_word_file_ids(&self, file_ids: &[FileId]) -> EngineResult<HashSet<FileId>> {
        if file_ids.is_empty() {
            return Ok(HashSet::new());
        }
        self.read_snapshot(|view| {
            let files = view.fetch_files(file_ids)?;
            Ok(files
                .into_iter()
                .filter(|(_, file)| {
                    crate::domain::is_phase1_supported_docx_path(file.relative_path().as_path())
                })
                .map(|(id, _)| id)
                .collect())
        })
    }

    fn load_search_hits(&self, hits: &[StorageSearchHit]) -> EngineResult<StoredSearchData> {
        self.load_search_hits(hits)
    }

    fn indexed_sources(&self, paths: &HashSet<PathBuf>) -> EngineResult<Vec<IndexedSourceFile>> {
        self.indexed_sources(paths)
    }

    fn search_fts(
        &self,
        query: &str,
        limit: usize,
        filter: Option<&StorageSearchFilter>,
    ) -> EngineResult<Vec<StorageSearchHit>> {
        self.search_fts(query, limit, filter)
    }

    fn search_vector(
        &self,
        model: &str,
        vector: &[f32],
        limit: usize,
        filter: Option<&StorageSearchFilter>,
    ) -> EngineResult<Vec<StorageSearchHit>> {
        self.search_vector(model, vector, limit, filter)
    }
}
