//! Canonical entities, content, metadata, and fragment selectors.
use std::any::Any;
use std::collections::HashMap;

use tokio_util::sync::CancellationToken;
use zvec_rust::{Collection, CollectionSchema, DataType, Doc};

use zg_code::{
    EngineError, EngineResult,
    domain::{CodeMetadata, Entity, EntityId, EntityMetadata, FileId, IndexLayout, IndexedEntity},
};

use super::zvec::{
    WRITE_BATCH, collect_entity_ids, corrupt, doc_key, fetch_map, native, open_collection, scalar,
    string_field, u32_field, write_docs,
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

pub struct Entities {
    collection: Collection,
}

impl Entities {
    /// Exposes the underlying collection for tests and maintenance commands.
    #[must_use]
    pub fn collection(&self) -> &Collection {
        &self.collection
    }

    /// # Errors
    /// Returns storage access or encoding failures.
    pub fn open(layout: IndexLayout<'_>, read_only: bool) -> EngineResult<Self> {
        Ok(Self {
            collection: open_collection(&layout.entities_dir(), &schema()?, read_only)?,
        })
    }

    /// Encode the full replacement before any existing records are removed.
    /// The storage write entry point validates ownership.
    /// # Errors
    /// Returns storage access or encoding failures.
    pub fn prepare(entities: &[Entity]) -> EngineResult<Vec<Doc>> {
        entities.iter().map(encode_doc).collect()
    }

    /// # Errors
    /// Returns storage access or encoding failures.
    pub fn write(&self, docs: &[Doc]) -> EngineResult<()> {
        write_docs(
            &self.collection,
            docs,
            "write entities and canonical fragments",
        )
    }
}

impl EntitiesTable for Entities {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn insert(&self, entities: &[Entity]) -> EngineResult<()> {
        self.write(&Self::prepare(entities)?)
    }

    fn replace_file_rows(&self, file_id: FileId, entities: &[Entity]) -> EngineResult<()> {
        // Encode the replacement before any stored row is removed.
        let docs = Self::prepare(entities)?;
        self.delete_file(file_id)?;
        self.write(&docs)
    }

    fn fetch(&self, ids: &[EntityId]) -> EngineResult<HashMap<EntityId, IndexedEntity>> {
        let keys = ids
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect::<Vec<_>>();
        fetch_map(&self.collection, &keys)?
            .into_values()
            .map(|doc| decode_doc(&doc).map(|entity| (entity.id().clone(), entity)))
            .collect()
    }

    fn fetch_file_ids(&self, ids: &[EntityId]) -> EngineResult<HashMap<EntityId, FileId>> {
        let mut owners = HashMap::with_capacity(ids.len());
        for batch in ids.chunks(WRITE_BATCH) {
            let keys: Vec<_> = batch.iter().map(EntityId::as_str).collect();
            for doc in native(
                self.collection
                    .fetch_with_options(&keys, Some(&["entity_id", "file_id"]), false),
                "fetch entity ownership",
            )? {
                let id = string_field(&doc, "entity_id")?;
                if doc_key(&doc)? != id {
                    return Err(corrupt("entity identity differs from its index fields"));
                }
                owners.insert(
                    EntityId::from_string(id),
                    FileId::new(u32_field(&doc, "file_id")?),
                );
            }
        }
        Ok(owners)
    }

    fn fetch_code_metadata(
        &self,
        ids: &[EntityId],
    ) -> EngineResult<HashMap<EntityId, (FileId, CodeMetadata)>> {
        let mut owners = HashMap::new();
        for batch in ids.chunks(WRITE_BATCH) {
            let keys: Vec<_> = batch.iter().map(EntityId::as_str).collect();
            for doc in native(
                self.collection.fetch_with_options(
                    &keys,
                    Some(&["entity_id", "file_id", "metadata"]),
                    false,
                ),
                "fetch symbol metadata",
            )? {
                let id = string_field(&doc, "entity_id")?;
                if doc_key(&doc)? != id {
                    return Err(corrupt("entity identity differs from its index fields"));
                }
                if let Some(EntityMetadata::Code(metadata)) = decode_metadata(&doc)? {
                    owners.insert(
                        EntityId::from_string(id),
                        (FileId::new(u32_field(&doc, "file_id")?), metadata),
                    );
                }
            }
        }
        Ok(owners)
    }

    fn list_symbol_projection(
        &self,
        signal: Option<&CancellationToken>,
    ) -> EngineResult<Vec<(String, FileId, Option<CodeMetadata>)>> {
        let iterator = native(
            self.collection
                .iter_with_options(Some(&["entity_id", "file_id", "metadata"]), false),
            "iterate symbol metadata",
        )?;
        let mut projection = Vec::new();
        for doc in iterator {
            if signal.is_some_and(CancellationToken::is_cancelled) {
                return Err(EngineError::cancelled("graph resolution was cancelled"));
            }
            let doc = native(doc, "read symbol metadata")?;
            let id = string_field(&doc, "entity_id")?;
            if doc_key(&doc)? != id {
                return Err(corrupt("entity identity differs from its index fields"));
            }
            let metadata = match decode_metadata(&doc)? {
                Some(EntityMetadata::Code(metadata)) => Some(metadata),
                _ => None,
            };
            projection.push((id, FileId::new(u32_field(&doc, "file_id")?), metadata));
        }
        Ok(projection)
    }

    fn list_ids_for_file(&self, file_id: FileId) -> EngineResult<Vec<String>> {
        collect_entity_ids(
            &self.collection,
            &format!("file_id = {}", file_id.get()),
            |doc| {
                if u32_field(doc, "file_id")? != file_id.get() {
                    return Err(corrupt("entity query returned another file's record"));
                }
                if doc_key(doc)? != string_field(doc, "entity_id")? {
                    return Err(corrupt("entity identity differs from its index fields"));
                }
                Ok(())
            },
        )
    }

    fn validate_ownership(&self, entities: &[Entity], file_id: FileId) -> EngineResult<()> {
        let ids = entities
            .iter()
            .map(|entity| entity.id().clone())
            .collect::<Vec<_>>();
        for owner in self.fetch_file_ids(&ids)?.into_values() {
            if owner != file_id {
                return Err(EngineError::invalid_argument(
                    "entity or fragment ID is already owned by another file",
                ));
            }
        }
        Ok(())
    }

    fn delete_file(&self, file_id: FileId) -> EngineResult<()> {
        native(
            self.collection
                .delete_by_filter(&format!("file_id = {}", file_id.get())),
            "delete source entities",
        )
    }

    fn flush(&self) -> EngineResult<()> {
        native(self.collection.flush(), "flush entities")
    }

    fn optimize(&self) -> EngineResult<()> {
        native(self.collection.optimize(), "optimize entities")
    }
}

fn schema() -> EngineResult<CollectionSchema> {
    let mut schema = native(CollectionSchema::new("entities"), "create entities schema")?;
    scalar(&mut schema, "file_id", DataType::Uint32, false, true)?;
    scalar(&mut schema, "entity_id", DataType::String, false, true)?;
    scalar(&mut schema, "payload", DataType::String, false, false)?;
    scalar(&mut schema, "metadata", DataType::String, true, false)?;
    Ok(schema)
}

fn encode_doc(entity: &Entity) -> EngineResult<Doc> {
    let mut doc = native(Doc::new(), "create canonical entity record")?;
    doc.set_pk(entity.id().as_str());
    native(
        doc.add_u32("file_id", entity.file_id().get()),
        "encode entity file",
    )?;
    native(
        doc.add_string("entity_id", entity.id().as_str()),
        "encode entity identity",
    )?;
    native(
        doc.add_string("payload", &codec::encode_entity(entity)?),
        "encode canonical entity",
    )?;
    if let Some(metadata) = entity.metadata() {
        let value = serde_json::to_value(metadata)
            .map_err(|error| corrupt(format!("encode entity metadata: {error}")))?;
        let json = serde_json::to_string(&value)
            .map_err(|error| corrupt(format!("encode entity metadata: {error}")))?;
        native(doc.add_string("metadata", &json), "encode entity metadata")?;
    }
    Ok(doc)
}

fn decode_doc(doc: &Doc) -> EngineResult<IndexedEntity> {
    let metadata = decode_metadata(doc)?;
    let entity = codec::decode_entity(&string_field(doc, "payload")?, metadata.as_ref())?;
    if doc_key(doc)? != entity.id().as_str()
        || u32_field(doc, "file_id")? != entity.file_id().get()
        || string_field(doc, "entity_id")? != entity.id().as_str()
    {
        return Err(corrupt("entity identity differs from its index fields"));
    }
    Ok(entity)
}

fn decode_metadata(doc: &Doc) -> EngineResult<Option<EntityMetadata>> {
    if !doc.has_field("metadata") || doc.is_field_null("metadata") {
        return Ok(None);
    }
    let json = string_field(doc, "metadata")?;
    serde_json::from_str(&json)
        .map(Some)
        .map_err(|error| corrupt(format!("invalid entity metadata: {error}")))
}

#[cfg(test)]
mod tests;
