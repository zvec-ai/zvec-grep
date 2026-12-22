//! Canonical entities, content, metadata, and fragment selectors.
use std::collections::HashMap;

use tokio_util::sync::CancellationToken;
use zvec_rust::{Collection, CollectionSchema, DataType, Doc};

use crate::{
    EngineError, EngineResult,
    domain::{
        CodeMetadata, Content, Entity, EntityId, EntityMetadata, FileId, ImageContent,
        ImageSummary, IndexLayout,
    },
};

use super::zvec::{
    WRITE_BATCH, collect_entity_ids, corrupt, doc_key, fetch_map, native, open_collection, scalar,
    string_field, u32_field, write_docs,
};

mod codec;

pub(super) struct Entities {
    collection: Collection,
}

impl Entities {
    #[cfg(test)]
    pub(super) fn collection(&self) -> &Collection {
        &self.collection
    }

    pub(super) fn open(layout: IndexLayout<'_>, read_only: bool) -> EngineResult<Self> {
        Ok(Self {
            collection: open_collection(&layout.entities_dir(), &schema()?, read_only)?,
        })
    }

    /// Encode the full replacement before any existing records are removed.
    /// The storage write entry point validates ownership.
    pub(super) fn prepare(entities: &[Entity]) -> EngineResult<Vec<Doc>> {
        entities.iter().map(encode_doc).collect()
    }

    pub(super) fn write(&self, docs: &[Doc]) -> EngineResult<()> {
        write_docs(
            &self.collection,
            docs,
            "write entities and canonical fragments",
        )
    }

    pub(super) fn fetch(&self, ids: &[EntityId]) -> EngineResult<HashMap<EntityId, Entity>> {
        let keys = ids
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect::<Vec<_>>();
        fetch_map(&self.collection, &keys)?
            .into_values()
            .map(|doc| decode_doc(&doc).map(|entity| (entity.id().clone(), entity)))
            .collect()
    }

    /// Exclude the encoded original at the storage boundary, even for mixed results.
    pub(super) fn fetch_for_search(
        &self,
        ids: &[EntityId],
    ) -> EngineResult<HashMap<EntityId, Entity<ImageSummary>>> {
        let mut entities = HashMap::with_capacity(ids.len());
        for batch in ids.chunks(WRITE_BATCH) {
            let keys = batch.iter().map(EntityId::as_str).collect::<Vec<_>>();
            for doc in native(
                self.collection.fetch_with_options(
                    &keys,
                    Some(&["file_id", "entity_id", "payload", "metadata"]),
                    false,
                ),
                "fetch searchable entity fields",
            )? {
                // Zvec can return an omitted nullable field as an explicit null.
                debug_assert!(!doc.has_field("image_data") || doc.is_field_null("image_data"));
                let entity = decode_fields(&doc, Ok)?;
                entities.insert(entity.id().clone(), entity);
            }
        }
        Ok(entities)
    }

    /// Fetch endpoint identity and ownership without loading content or metadata.
    pub(super) fn fetch_file_ids(
        &self,
        ids: &[EntityId],
    ) -> EngineResult<HashMap<EntityId, FileId>> {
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

    /// Read code metadata and ownership without loading canonical bodies.
    pub(super) fn fetch_code_metadata(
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

    /// Every entity projected as `(entity_id, file_id, metadata)` for the
    /// resolver's workspace snapshot, with `None` metadata for entities that
    /// carry no code metadata: ownership must cover every endpoint, while the
    /// name index reads only the metadata-bearing ones. Canonical bodies and
    /// fragments stay unread. The scan is long on a large workspace, so
    /// `signal` interrupts it between documents: the caller discards the
    /// partial projection instead of scanning past a cancelled pass.
    pub(super) fn list_symbol_projection(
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

    /// Read every canonical ID before replacing or deleting a file's entities.
    /// The caller must hold the store lock throughout this read and the update.
    /// Full query batches are split into disjoint indexed ranges so a retrieval
    /// limit cannot silently omit IDs needed to invalidate incoming graph edges.
    pub(super) fn list_ids_for_file(&self, file_id: FileId) -> EngineResult<Vec<String>> {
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

    pub(super) fn validate_ownership(
        &self,
        entities: &[Entity],
        file_id: FileId,
    ) -> EngineResult<()> {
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

    pub(super) fn delete_file(&self, file_id: FileId) -> EngineResult<()> {
        native(
            self.collection
                .delete_by_filter(&format!("file_id = {}", file_id.get())),
            "delete source entities",
        )
    }

    pub(super) fn flush(&self) -> EngineResult<()> {
        native(self.collection.flush(), "flush entities")
    }

    pub(super) fn optimize(&self) -> EngineResult<()> {
        native(self.collection.optimize(), "optimize entities")
    }
}

fn schema() -> EngineResult<CollectionSchema> {
    let mut schema = native(CollectionSchema::new("entities"), "create entities schema")?;
    scalar(&mut schema, "file_id", DataType::Uint32, false, true)?;
    scalar(&mut schema, "entity_id", DataType::String, false, true)?;
    scalar(&mut schema, "payload", DataType::String, false, false)?;
    scalar(&mut schema, "metadata", DataType::String, true, false)?;
    scalar(&mut schema, "image_data", DataType::Binary, true, false)?;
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
    if let Content::Image(image) = entity.content() {
        native(
            doc.add_binary("image_data", image.data()),
            "store image bytes",
        )?;
    }
    if let Some(metadata) = entity.metadata() {
        let value = serde_json::to_value(metadata)
            .map_err(|error| corrupt(format!("encode entity metadata: {error}")))?;
        let json = serde_json::to_string(&value)
            .map_err(|error| corrupt(format!("encode entity metadata: {error}")))?;
        native(doc.add_string("metadata", &json), "encode entity metadata")?;
    }
    Ok(doc)
}

fn decode_doc(doc: &Doc) -> EngineResult<Entity> {
    decode_fields(doc, |summary| {
        let data = native(doc.get_binary("image_data"), "read image bytes")?
            .ok_or_else(|| corrupt("missing original image"))?;
        if data.len() != summary.byte_len {
            return Err(corrupt("image size disagrees with stored bytes"));
        }
        ImageContent::new(data, summary.format)
    })
}

fn decode_fields<I>(
    doc: &Doc,
    image: impl FnOnce(ImageSummary) -> EngineResult<I>,
) -> EngineResult<Entity<I>> {
    let metadata = decode_metadata(doc)?;
    let entity = codec::decode_entity(&string_field(doc, "payload")?, metadata.as_ref(), image)?;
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
