//! Per-operation resolver access; no store lock escapes these methods.
//!
//! The indexing service must recover unfinished files and retain its workspace
//! write lock from the first reference/candidate read through the last writeback.
//! Individual calls do not protect a resolution from intervening file updates.
//!
//! Entity names, ownership and paths are read from zvec, the canonical store;
//! graph.sqlite holds edges alone. One sweep reads them into
//! [`ResolutionSnapshot`] instead of maintaining duplicate SQLite tables, and
//! answers every writeback visibility check from that same snapshot: the
//! caller's workspace write lock freezes visibility for the whole sweep, so
//! re-reading endpoints from zvec per page would only repeat the snapshot.

use std::collections::HashSet;

use tokio_util::sync::CancellationToken;

use super::{IndexStore, StoreState, graph_disabled, graph_error};
use zg_code::{
    EngineError, EngineResult,
    domain::{
        FileId,
        resolution::{PathIndex, ResolutionSnapshot, SymbolIndex},
    },
};

use crate::graph::{DeclaredBinding, ImportReference, PendingRefPage, Resolution, ResolutionStats};
use crate::types::ResolutionCandidate;

impl IndexStore {
    /// One consistent read of every resolver input that lives outside the
    /// graph. Build it once per sweep; writeback revalidates visibility
    /// against this same snapshot. The entity projection dominates the read
    /// and honors `signal`, so a pass cancelled while the snapshot builds
    /// returns the cancellation instead of filling an index it will discard.
    ///
    /// # Errors
    pub fn resolution_snapshot(
        &self,
        signal: Option<&CancellationToken>,
    ) -> EngineResult<ResolutionSnapshot> {
        self.read(|state| {
            let paths = PathIndex::from_files(state.files.list()?);
            let symbols =
                SymbolIndex::from_projection(state.entities.list_symbol_projection(signal)?);
            let imports = graph(state)?.resolved_imports().map_err(graph_error)?;
            Ok(ResolutionSnapshot::new(paths, symbols, imports))
        })
    }

    /// Read one bounded page, hiding refs whose source file is not Indexed.
    /// A filtered-out page may be empty while `next_cursor` still advances.
    /// Visibility is answered from the sweep's snapshot: the caller's
    /// workspace write lock keeps it current for the whole pass.
    /// Requires writable storage and the outer workspace write lock.
    ///
    /// # Errors
    pub fn list_pending_refs(
        &self,
        limit: usize,
        cursor: i64,
        snapshot: &ResolutionSnapshot,
    ) -> EngineResult<PendingRefPage> {
        self.write(|state| {
            let mut page = state
                .graph
                .as_ref()
                .map_err(|_| graph_disabled())?
                .list_pending_refs(limit, cursor)
                .map_err(graph_error)?;
            page.refs
                .retain(|r| snapshot.visible_file_id(&r.reference.owner_id) == Some(r.file_id));
            Ok(page)
        })
    }

    /// Return every visible exact-name definition, deduplicated across fragments/models.
    /// The resolver selects scope, language and other constraints from metadata.
    /// No search-result cap may be used to infer uniqueness.
    #[cfg_attr(not(test), allow(dead_code))]
    ///
    /// # Errors
    pub fn find_resolution_candidates(&self, name: &str) -> EngineResult<Vec<ResolutionCandidate>> {
        if name.trim().is_empty() {
            return Err(EngineError::invalid_argument(
                "reference name must not be empty",
            ));
        }
        self.read(|state| {
            let ids = state
                .fragments
                .find_symbol_entity_ids(name, None, &|path| state.directories.get(path))?;
            let mut result = Vec::new();
            for batch in ids.chunks(128) {
                let mut metadata = state.entities.fetch_code_metadata(batch)?;
                let file_ids = metadata
                    .values()
                    .map(|(file_id, _)| *file_id)
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>();
                let files = state.files.fetch(&file_ids)?;
                for id in batch {
                    if let Some((file_id, metadata)) = metadata.remove(id)
                        && metadata.symbol_name.as_deref() == Some(name)
                        && let Some(file) = files.get(&file_id)
                        && file.index_status().is_indexed()
                    {
                        result.push(ResolutionCandidate {
                            entity_id: id.clone(),
                            file: file.clone(),
                            metadata,
                        });
                    }
                }
            }
            Ok(result)
        })
    }

    /// Recheck current pending rows and both endpoints before one atomic graph writeback.
    /// This catches missing/hidden endpoints, not changes to name uniqueness: callers
    /// must retain the outer workspace write lock throughout lookup and computation,
    /// which also keeps the snapshot's visibility answers current.
    ///
    /// # Errors
    pub fn apply_resolutions(
        &self,
        resolutions: &[Resolution],
        snapshot: &ResolutionSnapshot,
    ) -> EngineResult<ResolutionStats> {
        self.write(|state| {
            let ids = resolutions.iter().map(|r| r.ref_id).collect::<Vec<_>>();
            let refs = state
                .graph
                .as_ref()
                .map_err(|_| graph_disabled())?
                .get_pending_refs(&ids)
                .map_err(graph_error)?;
            let eligible = refs
                .iter()
                .filter(|r| snapshot.visible_file_id(&r.reference.owner_id) == Some(r.file_id))
                .map(|r| r.id)
                .collect::<HashSet<_>>();
            let valid = resolutions
                .iter()
                .filter(|r| {
                    eligible.contains(&r.ref_id) && snapshot.visible_file_id(&r.target_id).is_some()
                })
                .cloned()
                .collect::<Vec<_>>();
            let mut stats = state
                .graph
                .as_mut()
                .map_err(|_| graph_disabled())?
                .apply_resolutions(&valid)
                .map_err(graph_error)?;
            stats.stale += resolutions.len() - valid.len();
            Ok(stats)
        })
    }

    /// Import statements of one Indexed file, pending or resolved.
    ///
    /// # Errors
    pub fn import_references(&self, file_id: u32) -> EngineResult<Vec<ImportReference>> {
        self.read(|state| {
            if !is_indexed(state, file_id)? {
                return Ok(Vec::new());
            }
            graph(state)?
                .import_references(file_id)
                .map_err(graph_error)
        })
    }

    /// The preprocessor directives of one Indexed file, in source order.
    ///
    /// # Errors
    pub fn preprocessor_directives(
        &self,
        file_id: u32,
    ) -> EngineResult<Vec<zg_code::domain::PreprocessorDirective>> {
        self.read(|state| {
            if !is_indexed(state, file_id)? {
                return Ok(Vec::new());
            }
            graph(state)?
                .preprocessor_directives(file_id)
                .map_err(graph_error)
        })
    }

    /// Names of the bare calls one file still leaves pending, the watch set of
    /// the macro replay.
    ///
    /// # Errors
    pub fn pending_call_names(&self, file_id: u32) -> EngineResult<Vec<String>> {
        self.read(|state| {
            if !is_indexed(state, file_id)? {
                return Ok(Vec::new());
            }
            graph(state)?
                .pending_call_names(file_id)
                .map_err(graph_error)
        })
    }

    /// Type bindings one entity declares, the resolver's receiver evidence.
    ///
    /// # Errors
    pub fn declared_bindings(&self, owner_id: &str) -> EngineResult<Vec<DeclaredBinding>> {
        self.read(|state| {
            graph(state)?
                .declared_bindings(owner_id)
                .map_err(graph_error)
        })
    }

    /// Inheritance evidence of one class entity: the base entity IDs whose
    /// extends/implements edges have resolved, plus the base names still
    /// pending. The resolver merges both views against its snapshot, so a
    /// pending base name binds only when it is workspace-unique there.
    ///
    /// # Errors
    pub fn inheritance_bases(&self, entity_id: &str) -> EngineResult<(Vec<String>, Vec<String>)> {
        self.read(|state| {
            graph(state)?
                .inheritance_bases(entity_id)
                .map_err(graph_error)
        })
    }

    /// Direct parent entity containing `entity_id` via a `contains` edge.
    ///
    /// # Errors
    pub fn containing_entity(&self, entity_id: &str) -> EngineResult<Option<String>> {
        self.read(|state| {
            graph(state)?
                .containing_entity(entity_id)
                .map_err(graph_error)
        })
    }

    /// Reads one resolver-owned state entry persisted across sweeps.
    ///
    /// # Errors
    pub fn resolver_state(&self, key: &str) -> EngineResult<Option<String>> {
        self.read(|state| graph(state)?.resolver_state(key).map_err(graph_error))
    }

    /// Persists one resolver-owned state entry across sweeps.
    ///
    /// # Errors
    pub fn set_resolver_state(&self, key: &str, value: &str) -> EngineResult<()> {
        self.write(|state| {
            state
                .graph
                .as_mut()
                .map_err(|_| graph_disabled())?
                .set_resolver_state(key, value)
                .map_err(graph_error)
        })
    }

    /// Deletes one resolver-owned state entry.
    ///
    /// # Errors
    pub fn delete_resolver_state(&self, key: &str) -> EngineResult<()> {
        self.write(|state| {
            state
                .graph
                .as_mut()
                .map_err(|_| graph_disabled())?
                .delete_resolver_state(key)
                .map_err(graph_error)
        })
    }

    /// Requeues every resolved or failed reference for `language`.
    ///
    /// # Errors
    pub fn requeue_language_resolutions(&self, language: &str) -> EngineResult<usize> {
        self.write(|state| {
            state
                .graph
                .as_mut()
                .map_err(|_| graph_disabled())?
                .requeue_language_resolutions(language)
                .map_err(graph_error)
        })
    }

    /// Terminate pending references whose specifier addresses no workspace
    /// module. Only visible rows change, so hidden files stay queued.
    ///
    /// # Errors
    /// # Panics
    pub fn apply_failures(
        &self,
        failures: &[i64],
        snapshot: &ResolutionSnapshot,
    ) -> EngineResult<usize> {
        self.write(|state| {
            let eligible = eligible_ref_ids(state, failures, snapshot)?;
            let valid = failures
                .iter()
                .filter(|id| eligible.contains(id))
                .copied()
                .collect::<Vec<_>>();
            state
                .graph
                .as_mut()
                .expect("writable graph")
                .apply_failures(&valid)
                .map_err(graph_error)
        })
    }

    /// Record ambiguity candidates for still-pending visible rows. Entries
    /// whose candidates are hidden are dropped: they describe a workspace the
    /// resolver could not see completely.
    ///
    /// # Errors
    /// # Panics
    pub fn record_candidates(
        &self,
        entries: &[(i64, Vec<String>)],
        snapshot: &ResolutionSnapshot,
    ) -> EngineResult<usize> {
        self.write(|state| {
            let ids = entries.iter().map(|(id, _)| *id).collect::<Vec<_>>();
            let eligible = eligible_ref_ids(state, &ids, snapshot)?;
            let valid = entries
                .iter()
                .filter(|(id, candidates)| {
                    eligible.contains(id)
                        && !candidates.is_empty()
                        && candidates
                            .iter()
                            .all(|id| snapshot.visible_file_id(id).is_some())
                })
                .map(|(id, candidates)| (*id, candidates.as_slice()))
                .collect::<Vec<_>>();
            state
                .graph
                .as_mut()
                .expect("writable graph")
                .record_candidates(&valid)
                .map_err(graph_error)
        })
    }
}

fn graph(state: &StoreState) -> EngineResult<&super::super::graph::SqliteGraphStorage> {
    state.graph.as_ref().map_err(|_| graph_disabled())
}

fn is_indexed(state: &StoreState, file_id: u32) -> EngineResult<bool> {
    let id = FileId::new(file_id);
    let mut files = state.files.fetch(&[id])?;
    Ok(files
        .remove(&id)
        .is_some_and(|file| file.index_status().is_indexed()))
}

/// Pending rows that still exist and whose owning file is Indexed.
fn eligible_ref_ids(
    state: &StoreState,
    ids: &[i64],
    snapshot: &ResolutionSnapshot,
) -> EngineResult<HashSet<i64>> {
    let refs = graph(state)?.get_pending_refs(ids).map_err(graph_error)?;
    Ok(refs
        .iter()
        .filter(|r| snapshot.visible_file_id(&r.reference.owner_id) == Some(r.file_id))
        .map(|r| r.id)
        .collect())
}
