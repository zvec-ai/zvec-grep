//! Bind extracted records to storage entities in extraction-ordinal space.

use zg_code::{
    EngineError,
    domain::{
        Entity, EntityFragment, EntityId, FileFormat, FileId, FileRecord, FragmentId,
        content_has_value,
    },
    extraction::ExtractedEntity,
};

/// Picks the language that owns walk-time graph collection for a source path.
#[must_use]
pub fn graph_language(formats: &[FileFormat]) -> FileFormat {
    formats
        .iter()
        .copied()
        .find(|format| {
            matches!(
                format,
                FileFormat::Rust
                    | FileFormat::TypeScript
                    | FileFormat::JavaScript
                    | FileFormat::Python
                    | FileFormat::Go
                    | FileFormat::Java
                    | FileFormat::Kotlin
                    | FileFormat::C
                    | FileFormat::Cpp
            )
        })
        .unwrap_or(FileFormat::Unknown)
}

/// Entities bound for one file, kept in extraction-ordinal space.
///
/// `ordinals[ordinal]` names the bound entity an extraction record produced.
/// A record whose content names nothing indexable leaves `None` there, so the
/// walk-time graph, which addresses entities by ordinal, still reaches its
/// entity even after a neighbour left the file.
pub struct BoundEntities {
    /// The entities the file carries, in extraction order minus empty records.
    pub entities: Vec<Entity>,
    ordinals: Vec<Option<usize>>,
}

impl BoundEntities {
    /// The entity an extraction ordinal bound, if binding kept it.
    #[must_use]
    pub fn get(&self, ordinal: usize) -> Option<&Entity> {
        self.ordinals
            .get(ordinal)?
            .and_then(|index| self.entities.get(index))
    }

    /// Extraction records the file does not carry because they were empty.
    fn dropped(&self) -> usize {
        self.ordinals.iter().filter(|slot| slot.is_none()).count()
    }

    #[cfg(test)]
    pub(crate) fn for_tests(entities: Vec<Entity>) -> Self {
        let ordinals = (0..entities.len()).map(Some).collect();
        Self { entities, ordinals }
    }
}

/// Bind extracted records for one indexed file, logging dropped records.
///
/// # Errors
/// Returns the binding error.
pub fn bind_indexed_entities(
    file: &FileRecord,
    extracted: Vec<ExtractedEntity>,
) -> Result<BoundEntities, EngineError> {
    let bound = bind_entities(file.id(), extracted)?;
    if bound.dropped() > 0 {
        tracing::debug!(
            path = %file.relative_path().display(),
            dropped = bound.dropped(),
            "entities without indexable content left the file"
        );
    }
    Ok(bound)
}

/// Whether an extracted record carries indexable content and fragments.
#[must_use]
pub fn is_indexable_entity(entity: &ExtractedEntity) -> bool {
    content_has_value(&entity.content) && !entity.fragments.is_empty()
}

/// Bind extracted records into storage entities under one file id.
///
/// # Errors
/// Returns an invalid-argument error when fragment ordinals exceed `u32`
/// or an entity cannot be constructed from the extracted record.
pub fn bind_entities(
    file_id: FileId,
    extracted: Vec<ExtractedEntity>,
) -> Result<BoundEntities, EngineError> {
    let mut entities = Vec::with_capacity(extracted.len());
    let mut ordinals = Vec::with_capacity(extracted.len());
    for entity in extracted {
        // Content with nothing to index cannot be an entity, and failing the
        // whole file for it would hide every other entity. The hole keeps the
        // ordinal of everything after it intact.
        if !is_indexable_entity(&entity) {
            ordinals.push(None);
            continue;
        }
        let id = EntityId::new_with_source_map(
            file_id,
            &entity.content,
            &entity.source_range,
            entity.source_map.as_deref(),
        )?;
        let fragments = entity
            .fragments
            .into_iter()
            .enumerate()
            .map(|(ordinal, range)| {
                let ordinal = u32::try_from(ordinal).map_err(|_| {
                    EngineError::invalid_argument("fragment ordinal exceeds u32 limits")
                })?;
                Ok(EntityFragment {
                    id: FragmentId::new(&id, ordinal),
                    range,
                })
            })
            .collect::<Result<Vec<_>, EngineError>>()?;
        entities.push(
            Entity::new(
                id,
                file_id,
                entity.source_range,
                entity.content,
                entity.metadata,
                fragments,
            )?
            .with_source_map(entity.source_map)?,
        );
        ordinals.push(Some(entities.len() - 1));
    }
    Ok(BoundEntities { entities, ordinals })
}
