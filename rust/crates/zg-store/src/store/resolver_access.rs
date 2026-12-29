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

use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::{IndexStore, StoreState, graph_disabled, graph_error};
use zg_code::{
    EngineError, EngineResult,
    domain::{
        FileId, FileIndexStatus, FileRecord,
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

    /// Refreshes `snapshot.imports` from committed `resolved` import edges
    /// without re-reading canonical symbols from zvec. Called between
    /// convergence passes so subsequent passes observe newly resolved import
    /// scopes identically to a follow-up sweep.
    pub(crate) fn refresh_snapshot_imports(
        &self,
        snapshot: &mut ResolutionSnapshot,
    ) -> EngineResult<()> {
        let imports = self.read(|state| graph(state)?.resolved_imports().map_err(graph_error))?;
        snapshot.refresh_imports(imports);
        Ok(())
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

    /// Whether any cross-file reference has already resolved or failed.
    ///
    /// # Errors
    pub fn has_completed_references(&self) -> EngineResult<bool> {
        self.read(|state| {
            graph(state)?
                .has_completed_references()
                .map_err(graph_error)
        })
    }

    /// Returns whether a full resolution sweep has completed since the most
    /// recent graph mutation, canonical file-store change, or requeue.
    ///
    /// # Errors
    pub fn has_completed_sweep(
        &self,
        cached_files_digest: Option<&str>,
        signal: Option<&CancellationToken>,
    ) -> EngineResult<bool> {
        self.read(|state| {
            let Ok(graph) = state.graph.as_ref() else {
                return Ok(true);
            };
            let computed;
            let files_digest = if let Some(digest) = cached_files_digest {
                digest
            } else {
                computed = files_watermark_digest(&state.files.list()?, signal)?;
                computed.as_str()
            };
            graph
                .has_completed_sweep_with_files_digest(files_digest)
                .map_err(graph_error)
        })
    }

    /// Persists that a full resolution sweep finished for the current graph
    /// and canonical file-store state, atomically updating or clearing one
    /// companion resolver-state entry.
    ///
    /// # Errors
    pub fn mark_sweep_complete_with_state(
        &self,
        companion: Option<(&str, Option<&str>)>,
        signal: Option<&CancellationToken>,
    ) -> EngineResult<()> {
        self.write(|state| {
            let files_digest = files_watermark_digest(&state.files.list()?, signal)?;
            let Ok(graph) = state.graph.as_mut() else {
                return Ok(());
            };
            graph
                .mark_sweep_complete_with_state(&files_digest, companion)
                .map_err(graph_error)
        })
    }

    /// Removes the sweep-completion marker so an interrupted sweep always
    /// resumes on the next pass.
    ///
    /// # Errors
    pub fn clear_sweep_complete(&self) -> EngineResult<()> {
        self.write(|state| {
            let Ok(graph) = state.graph.as_mut() else {
                return Ok(());
            };
            graph.clear_sweep_complete().map_err(graph_error)
        })
    }

    /// Atomically updates a language layout fingerprint, invalidates
    /// `sweep_complete`, and optionally requeues resolved/failed references for
    /// `language`.
    ///
    /// # Errors
    pub fn update_language_layout_state(
        &self,
        language: &str,
        key: &str,
        value: &str,
        requeue_language: bool,
    ) -> EngineResult<usize> {
        self.write(|state| {
            state
                .graph
                .as_mut()
                .map_err(|_| graph_disabled())?
                .update_language_layout_state(language, key, value, requeue_language)
                .map_err(graph_error)
        })
    }

    /// Atomically requeues resolved/failed references for `languages`,
    /// invalidates `sweep_complete`, and updates or removes one resolver-state
    /// entry.
    ///
    /// # Errors
    pub fn requeue_languages_and_update_state(
        &self,
        languages: &[&str],
        key: &str,
        value: Option<&str>,
    ) -> EngineResult<usize> {
        self.write(|state| {
            state
                .graph
                .as_mut()
                .map_err(|_| graph_disabled())?
                .requeue_languages_and_update_state(languages, key, value)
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

fn check_cancelled(signal: Option<&CancellationToken>) -> EngineResult<()> {
    if signal.is_some_and(CancellationToken::is_cancelled) {
        Err(EngineError::cancelled("indexing was cancelled"))
    } else {
        Ok(())
    }
}

/// Computes a deterministic SHA-256 digest over canonical file-store state
/// (file id, normalized path, indexing status, entity count, and content hash)
/// so an older binary replacing or clearing a file without emitting graph
/// edges or `zg_stale_names` still invalidates `sweep_complete`.
///
/// # Errors
pub fn files_watermark_digest(
    files: &[FileRecord],
    signal: Option<&CancellationToken>,
) -> EngineResult<String> {
    check_cancelled(signal)?;
    let mut ordered: Vec<&FileRecord> = files.iter().collect();
    ordered.sort_by_key(|file| file.id().get());
    let mut hasher = Sha256::new();
    for file in ordered {
        check_cancelled(signal)?;
        hasher.update(file.id().get().to_le_bytes());
        let path = file
            .relative_path()
            .as_path()
            .to_string_lossy()
            .replace('\\', "/");
        hasher.update((path.len() as u64).to_le_bytes());
        hasher.update(path.as_bytes());
        let (status_tag, entity_count): (u8, u64) = match file.index_status() {
            FileIndexStatus::NotIndexed => (0, 0),
            FileIndexStatus::Indexed { entity_count, .. } => (1, *entity_count),
            FileIndexStatus::Skipped => (2, 0),
            FileIndexStatus::Deleting => (3, 0),
            FileIndexStatus::Failed { .. } => (4, 0),
        };
        hasher.update([status_tag]);
        hasher.update(entity_count.to_le_bytes());
        match file.snapshot().content_hash.as_deref() {
            Some(hash) => {
                hasher.update([1_u8]);
                hasher.update((hash.len() as u64).to_le_bytes());
                hasher.update(hash.as_bytes());
            }
            None => hasher.update([0_u8]),
        }
    }
    Ok(hex::encode(hasher.finalize()))
}
