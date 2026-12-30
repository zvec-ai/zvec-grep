//! Canonical entities, content, metadata, and fragment selectors.
use std::any::Any;
use std::collections::HashMap;

use tokio_util::sync::CancellationToken;

use zg_code::{
    EngineResult,
    domain::{CodeMetadata, Entity, EntityId, FileId, IndexedEntity},
};
pub(crate) mod codec;

/// Backend-neutral operations on the canonical entity table. The concrete
/// implementation owns the storage engine; callers hold it as a trait object
/// through the store state.
pub trait EntitiesTable: Send + Sync {
    /// Exposes the concrete table for tests and maintenance commands.
    fn as_any(&self) -> &dyn Any;

    /// Encode and store entities without removing previous rows. Fixture
    /// writers use this to persist partial replacements that simulate an
    /// interrupted pass.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn insert(&self, entities: &[Entity]) -> EngineResult<()>;

    /// Replace one file's entity rows: encode the replacement, delete the
    /// previous rows, then write. Encoding happens before any stored row is
    /// removed, so a failure leaves the previous rows intact.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn replace_file_rows(&self, file_id: FileId, entities: &[Entity]) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn fetch(&self, ids: &[EntityId]) -> EngineResult<HashMap<EntityId, IndexedEntity>>;

    /// Fetch endpoint identity and ownership without loading content or metadata.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn fetch_file_ids(&self, ids: &[EntityId]) -> EngineResult<HashMap<EntityId, FileId>>;

    /// Read code metadata and ownership without loading canonical bodies.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn fetch_code_metadata(
        &self,
        ids: &[EntityId],
    ) -> EngineResult<HashMap<EntityId, (FileId, CodeMetadata)>>;

    /// Every entity projected as `(entity_id, file_id, metadata)` for the
    /// resolver's workspace snapshot, with `None` metadata for entities that
    /// carry no code metadata: ownership must cover every endpoint, while the
    /// name index reads only the metadata-bearing ones. Canonical bodies and
    /// fragments stay unread. The scan is long on a large workspace, so
    /// `signal` interrupts it between documents: the caller discards the
    /// partial projection instead of scanning past a cancelled pass.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn list_symbol_projection(
        &self,
        signal: Option<&CancellationToken>,
    ) -> EngineResult<Vec<(String, FileId, Option<CodeMetadata>)>>;

    /// Read every canonical ID before replacing or deleting a file's entities.
    /// The caller must hold the store lock throughout this read and the update.
    /// Full query batches are split into disjoint indexed ranges so a retrieval
    /// limit cannot silently omit IDs needed to invalidate incoming graph edges.
    /// # Errors
    /// Returns storage access or encoding failures.
    fn list_ids_for_file(&self, file_id: FileId) -> EngineResult<Vec<String>>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn validate_ownership(&self, entities: &[Entity], file_id: FileId) -> EngineResult<()>;

    /// # Errors
    /// Returns storage access or encoding failures.
    fn delete_file(&self, file_id: FileId) -> EngineResult<()>;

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
pub use native::Entities;
