//! Text and code share BM25 and FP16 vectors. The image collection stores only vector projections.

use std::any::Any;
use std::collections::{BTreeSet, HashMap, HashSet};

use super::types::{DirectoryResolver, IndexedFragment, StorageSearchFilter, StorageSearchHit};
use zg_code::{
    EngineError, EngineResult,
    domain::{CollectionKind, DirectoryId, Entity, EntityId, FileId, FileRecord},
};

/// Backend-neutral operations on the search projection tables. The concrete
/// implementation owns the storage engine; callers hold it as a trait object
/// through the store state. Search filters arrive in their structured form
/// together with a directory resolver so each backend applies them through its
/// own query dialect.
pub trait FragmentsTable: Send + Sync {
    /// Exposes the concrete table for tests and maintenance commands.
    fn as_any(&self) -> &dyn Any;

    /// Replace one file's search projections: encode the replacement, delete
    /// the previous rows, then write. Encoding happens before any stored row
    /// is removed, so a failure leaves the previous rows intact.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn replace_file_rows(
        &self,
        file: &FileRecord,
        entities: &[Entity],
        entries: &[IndexedFragment],
        directories: &[DirectoryId],
    ) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn validate_ownership(&self, entries: &[IndexedFragment], file_id: FileId) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn delete_file(&self, file_id: FileId) -> EngineResult<()>;

    /// Count live search projections without loading text or embedding vectors.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn count(&self) -> EngineResult<u64>;

    /// Read only the identities of live projections for a diagnostic's watched files.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn projected_fragments(&self, keys: &[&str]) -> EngineResult<HashSet<String>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn flush(&self) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn needs_optimize(&self) -> EngineResult<bool>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn optimize(&self) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn search_fts(
        &self,
        query: &str,
        limit: usize,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<StorageSearchHit>>;

    /// Collect matching text entities, independent of fragment count.
    /// The existing hashed symbol-name projection preserves exact case and literals.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn find_symbol_entity_ids(
        &self,
        name: &str,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<EntityId>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn search_vector(
        &self,
        kind: CollectionKind,
        vector: &[f32],
        limit: usize,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<StorageSearchHit>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn filtered_kinds(
        &self,
        kinds: &[CollectionKind],
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<BTreeSet<CollectionKind>>;
}

#[must_use]
pub fn empty_filter(filter: Option<&StorageSearchFilter>) -> bool {
    filter.is_some_and(|filter| {
        filter.file_ids.as_ref().is_some_and(Vec::is_empty)
            || filter.entity_ids.as_ref().is_some_and(Vec::is_empty)
            || filter.symbol_names.as_ref().is_some_and(Vec::is_empty)
            || filter.symbol_types.as_ref().is_some_and(Vec::is_empty)
    })
}

/// Every canonical fragment has exactly one projection, and its entity has one model.
/// # Errors
/// Returns storage access or encoding failures.
pub fn validate_projections(entities: &[Entity], entries: &[IndexedFragment]) -> EngineResult<()> {
    let expected = entities
        .iter()
        .flat_map(|entity| {
            entity
                .fragments()
                .iter()
                .map(move |fragment| (&fragment.id, entity.id()))
        })
        .collect::<HashMap<_, _>>();
    let mut seen = HashSet::new();
    let mut models = HashMap::new();
    for entry in entries {
        if expected.get(&entry.fragment_id).copied() != Some(&entry.entity_id) {
            return Err(EngineError::invalid_argument(
                "search projection does not reference its canonical entity fragment",
            ));
        }
        if !seen.insert(&entry.fragment_id) {
            return Err(EngineError::invalid_argument(
                "canonical fragment has more than one search projection",
            ));
        }
        if models
            .insert(&entry.entity_id, &entry.model)
            .is_some_and(|previous| previous != &entry.model)
        {
            return Err(EngineError::invalid_argument(
                "all fragments of an entity must use one embedding model",
            ));
        }
    }
    if expected.len() != seen.len() {
        return Err(EngineError::invalid_argument(
            "every canonical fragment requires a search projection",
        ));
    }
    Ok(())
}

/// Native zvec-backed implementation.
#[cfg(feature = "zvec")]
pub mod native;
#[cfg(feature = "zvec")]
pub use native::Fragments;
