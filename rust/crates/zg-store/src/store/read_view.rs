//! Storage read primitives, optionally grouped under one store lock.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use super::{IndexStore, StoreState, graph_error};
use zg_code::{
    EngineError, EngineResult,
    domain::{CodeMetadata, EntityId, FileEdge, FileId, FileRecord, GraphEdgeKind, IndexedEntity},
};

use crate::fragments;
use crate::graph::Direction;
use crate::types::{StorageSearchFilter, StorageSearchHit};

impl IndexStore {
    /// Read several tables without an in-process write between operations.
    /// Callers choose bounded groups of dependent reads, not an entire multi-result
    /// query. A graph edge and all of its endpoint reads must stay in one callback.
    /// The caller retains the workspace lock or writer lease for cross-process protection.
    /// Use only the view inside the callback: `IndexStore` methods would reacquire its mutex.
    ///
    /// # Errors
    pub fn read_snapshot<T>(
        &self,
        operation: impl FnOnce(&ReadView<'_>) -> EngineResult<T>,
    ) -> EngineResult<T> {
        self.read(|state| {
            operation(&ReadView {
                state,
                after_edge_read: None,
                entity_file_reads: None,
                after_entity_file_read: None,
            })
        })
    }
}

/// Reads borrowing a locked store; query selection and ranking belong to the caller.
pub struct ReadView<'a> {
    state: &'a StoreState,
    after_edge_read: Option<&'a dyn Fn(&str)>,
    entity_file_reads: Option<&'a std::cell::Cell<usize>>,
    after_entity_file_read: Option<&'a dyn Fn()>,
}

impl ReadView<'_> {
    /// Observe reads inside the held snapshot for deterministic concurrency tests.
    pub fn observe_reads<'a>(
        &'a self,
        after_edge_read: &'a dyn Fn(&str),
        entity_file_reads: &'a std::cell::Cell<usize>,
        after_entity_file_read: Option<&'a dyn Fn()>,
    ) -> ReadView<'a> {
        ReadView {
            state: self.state,
            after_edge_read: Some(after_edge_read),
            entity_file_reads: Some(entity_file_reads),
            after_entity_file_read,
        }
    }

    ///
    /// # Errors
    pub fn find_symbol_entity_ids(
        &self,
        name: &str,
        filter: Option<&StorageSearchFilter>,
    ) -> EngineResult<Vec<EntityId>> {
        if fragments::empty_filter(filter) {
            return Ok(Vec::new());
        }
        let filter = fragments::build_filter(filter, &|path| self.state.directories.get(path))?;
        self.state
            .fragments
            .find_symbol_entity_ids(name, filter.as_deref())
    }

    ///
    /// # Errors
    pub fn fetch_code_metadata(
        &self,
        ids: &[EntityId],
    ) -> EngineResult<HashMap<EntityId, (FileId, CodeMetadata)>> {
        self.state.entities.fetch_code_metadata(ids)
    }

    /// Enumerate a file's complete entities without ranked-search limits.
    ///
    /// # Errors
    pub fn entities_for_file(&self, file_id: FileId) -> EngineResult<Vec<IndexedEntity>> {
        let ids = self
            .state
            .entities
            .list_ids_for_file(file_id)?
            .into_iter()
            .map(EntityId::from_string)
            .collect::<Vec<_>>();
        Ok(self.state.entities.fetch(&ids)?.into_values().collect())
    }

    ///
    /// # Errors
    pub fn fetch_entities(
        &self,
        ids: &[EntityId],
    ) -> EngineResult<HashMap<EntityId, IndexedEntity>> {
        self.state.entities.fetch(ids)
    }

    ///
    /// # Errors
    pub fn visible_endpoint_files(
        &self,
        ids: &[EntityId],
    ) -> EngineResult<HashMap<EntityId, FileRecord>> {
        if let Some(reads) = self.entity_file_reads {
            reads.set(reads.get() + 1);
        }
        let files = visible_endpoint_files(self.state, ids)?;
        if let Some(after_read) = self.after_entity_file_read {
            after_read();
        }
        Ok(files)
    }

    /// Query the exact native path index without allocating a new file identity.
    ///
    /// # Errors
    pub fn file_id_for_path(&self, relative: &Path) -> EngineResult<Option<FileId>> {
        Ok(self
            .state
            .files
            .lookup_paths(&HashSet::from([relative.to_owned()]))?
            .first()
            .map(|(id, _)| *id))
    }

    ///
    /// # Errors
    pub fn fetch_files(&self, ids: &[FileId]) -> EngineResult<HashMap<FileId, FileRecord>> {
        self.state.files.fetch(ids)
    }

    ///
    /// # Errors
    pub fn ensure_graph(&self) -> EngineResult<()> {
        self.state
            .graph
            .as_ref()
            .map(|_| ())
            .map_err(|error| EngineError::from_report(error.clone()))
    }

    ///
    /// # Errors
    pub fn neighborhood<T>(
        &self,
        id: &str,
        direction: Direction,
        kinds: Option<&[GraphEdgeKind]>,
        read: impl FnOnce(&mut dyn Iterator<Item = EngineResult<FileEdge>>) -> EngineResult<T>,
    ) -> EngineResult<T> {
        self.state
            .graph
            .as_ref()
            .map_err(|error| EngineError::from_report(error.clone()))?
            .scan_neighborhood(id, direction, kinds, |rows| {
                let mut rows = rows.map(|row| {
                    let edge = row.map_err(graph_error)?;
                    if let Some(after_read) = self.after_edge_read {
                        after_read(id);
                    }
                    Ok(edge)
                });
                read(&mut rows)
            })
            .map_err(graph_error)?
    }

    ///
    /// # Errors
    pub fn search_fts(
        &self,
        query: &str,
        limit: usize,
        filter: Option<&StorageSearchFilter>,
    ) -> EngineResult<Vec<StorageSearchHit>> {
        if limit == 0 || fragments::empty_filter(filter) {
            return Ok(Vec::new());
        }
        let filter = fragments::build_filter(filter, &|path| self.state.directories.get(path))?;
        self.state
            .fragments
            .search_fts(query, limit, filter.as_deref())
    }
}

/// Resolve endpoint ownership and Indexed visibility under the caller's store lock.
/// File endpoints use only the canonical `f{file_id}` spelling, including files without entities.
pub fn visible_endpoint_files(
    state: &StoreState,
    ids: &[EntityId],
) -> EngineResult<HashMap<EntityId, FileRecord>> {
    let mut owners = state.entities.fetch_file_ids(ids)?;
    for id in ids {
        if let Some(file_id) = id
            .as_str()
            .strip_prefix('f')
            .and_then(|id| id.parse::<u32>().ok())
            && id.as_str() == format!("f{file_id}")
        {
            owners.insert(id.clone(), FileId::new(file_id));
        }
    }
    let file_ids = owners
        .values()
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let files = state.files.fetch(&file_ids)?;
    Ok(owners
        .into_iter()
        .filter_map(|(id, file_id)| {
            files
                .get(&file_id)
                .filter(|file| file.index_status().is_indexed())
                .map(|file| (id, file.clone()))
        })
        .collect())
}
