//! Canonical entity rows in the shared SQLite tables database.

use std::any::Any;
use std::collections::HashMap;

use rusqlite::{Connection, params, params_from_iter};
use tokio_util::sync::CancellationToken;

use zg_code::{
    EngineError, EngineResult,
    domain::{CodeMetadata, Entity, EntityId, EntityMetadata, FileId, IndexedEntity},
};

use super::{Tables, corrupt, query_rows, sqlite_error};
use crate::entities::{EntitiesTable, codec};

const QUERY_BATCH: usize = 1024;

const ENTITY_COLUMNS: &str = "entity_id, file_id, metadata, payload";

/// The entities table sharing the tables database connection.
pub(crate) struct Entities {
    tables: Tables,
}

impl Entities {
    pub(super) fn open(tables: Tables) -> Self {
        Self { tables }
    }
}

impl EntitiesTable for Entities {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn insert(&self, entities: &[Entity]) -> EngineResult<()> {
        let rows = entity_values(entities)?;
        let mut connection = self.tables.lock()?;
        write_rows(&mut connection, &rows, None)
    }

    fn replace_file_rows(&self, file_id: FileId, entities: &[Entity]) -> EngineResult<()> {
        // Encode the replacement before any stored row is removed.
        let rows = entity_values(entities)?;
        let mut connection = self.tables.lock()?;
        write_rows(&mut connection, &rows, Some(file_id))
    }

    fn fetch(&self, ids: &[EntityId]) -> EngineResult<HashMap<EntityId, IndexedEntity>> {
        let connection = self.tables.lock()?;
        let mut entities = HashMap::with_capacity(ids.len());
        for batch in ids.chunks(QUERY_BATCH) {
            let keys: Vec<&str> = batch.iter().map(EntityId::as_str).collect();
            let placeholders = vec!["?"; keys.len()].join(", ");
            let sql = format!(
                "SELECT {ENTITY_COLUMNS} FROM entities WHERE entity_id IN ({placeholders})"
            );
            for row in query_rows(
                &connection,
                "fetch entities",
                &sql,
                params_from_iter(keys),
                entity_row,
            )? {
                let entity = decode_entity_row(&row)?;
                entities.insert(entity.id().clone(), entity);
            }
        }
        Ok(entities)
    }

    fn fetch_file_ids(&self, ids: &[EntityId]) -> EngineResult<HashMap<EntityId, FileId>> {
        let connection = self.tables.lock()?;
        let mut owners = HashMap::with_capacity(ids.len());
        for batch in ids.chunks(QUERY_BATCH) {
            let keys: Vec<&str> = batch.iter().map(EntityId::as_str).collect();
            let placeholders = vec!["?"; keys.len()].join(", ");
            let sql = format!(
                "SELECT entity_id, file_id FROM entities WHERE entity_id IN ({placeholders})"
            );
            for (entity_id, file_id) in query_rows(
                &connection,
                "fetch entity ownership",
                &sql,
                params_from_iter(keys),
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )? {
                owners.insert(
                    EntityId::from_string(entity_id),
                    FileId::new(file_id_of(file_id)?),
                );
            }
        }
        Ok(owners)
    }

    fn fetch_code_metadata(
        &self,
        ids: &[EntityId],
    ) -> EngineResult<HashMap<EntityId, (FileId, CodeMetadata)>> {
        let connection = self.tables.lock()?;
        let mut owners = HashMap::new();
        for batch in ids.chunks(QUERY_BATCH) {
            let keys: Vec<&str> = batch.iter().map(EntityId::as_str).collect();
            let placeholders = vec!["?"; keys.len()].join(", ");
            let sql = format!(
                "SELECT entity_id, file_id, metadata FROM entities WHERE entity_id IN ({placeholders})"
            );
            for (entity_id, file_id, metadata) in query_rows(
                &connection,
                "fetch symbol metadata",
                &sql,
                params_from_iter(keys),
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )? {
                if let Some(EntityMetadata::Code(metadata)) = decode_metadata(metadata.as_deref())?
                {
                    owners.insert(
                        EntityId::from_string(entity_id),
                        (FileId::new(file_id_of(file_id)?), metadata),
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
        // Canonical bodies and fragments stay unread; only ownership and
        // metadata leave the table.
        let connection = self.tables.lock()?;
        let rows = query_rows(
            &connection,
            "iterate symbol metadata",
            "SELECT entity_id, file_id, metadata FROM entities",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )?;
        let mut projection = Vec::with_capacity(rows.len());
        for (entity_id, file_id, metadata) in rows {
            if signal.is_some_and(CancellationToken::is_cancelled) {
                return Err(EngineError::cancelled("graph resolution was cancelled"));
            }
            let metadata = match decode_metadata(metadata.as_deref())? {
                Some(EntityMetadata::Code(metadata)) => Some(metadata),
                _ => None,
            };
            projection.push((entity_id, FileId::new(file_id_of(file_id)?), metadata));
        }
        Ok(projection)
    }

    fn list_ids_for_file(&self, file_id: FileId) -> EngineResult<Vec<String>> {
        let connection = self.tables.lock()?;
        query_rows(
            &connection,
            "list source entity IDs",
            "SELECT entity_id FROM entities WHERE file_id = ?1",
            params![i64::from(file_id.get())],
            |row| row.get::<_, String>(0),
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
        let connection = self.tables.lock()?;
        connection
            .execute(
                "DELETE FROM entities WHERE file_id = ?1",
                params![i64::from(file_id.get())],
            )
            .map_err(|error| sqlite_error("delete source entities", &error))?;
        Ok(())
    }

    fn flush(&self) -> EngineResult<()> {
        // Every statement commits durably; there is no write buffer to drain.
        Ok(())
    }

    fn optimize(&self) -> EngineResult<()> {
        let connection = self.tables.lock()?;
        connection
            .execute_batch("PRAGMA optimize")
            .map_err(|error| sqlite_error("optimize entities", &error))?;
        Ok(())
    }
}

/// An encoded entity row: `(entity_id, file_id, metadata, payload)`.
type EncodedEntityRow = (String, i64, Option<String>, String);

/// Encode the full replacement before any existing rows are removed.
fn entity_values(entities: &[Entity]) -> EngineResult<Vec<EncodedEntityRow>> {
    entities
        .iter()
        .map(|entity| {
            let metadata = entity
                .metadata()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|error| corrupt(format!("encode entity metadata: {error}")))?;
            Ok((
                entity.id().as_str().to_owned(),
                i64::from(entity.file_id().get()),
                metadata,
                codec::encode_entity(entity)?,
            ))
        })
        .collect()
}

/// Write encoded rows in one transaction, optionally replacing a file's rows
/// atomically so a failure leaves the previous rows intact.
fn write_rows(
    connection: &mut Connection,
    rows: &[EncodedEntityRow],
    replace_file: Option<FileId>,
) -> EngineResult<()> {
    let transaction = connection
        .transaction()
        .map_err(|error| sqlite_error("begin entity write", &error))?;
    if let Some(file_id) = replace_file {
        transaction
            .execute(
                "DELETE FROM entities WHERE file_id = ?1",
                params![i64::from(file_id.get())],
            )
            .map_err(|error| sqlite_error("delete source entities", &error))?;
    }
    for (entity_id, file_id, metadata, payload) in rows {
        transaction
            .execute(
                "INSERT OR REPLACE INTO entities (entity_id, file_id, metadata, payload) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![entity_id, file_id, metadata, payload],
            )
            .map_err(|error| sqlite_error("write entities", &error))?;
    }
    transaction
        .commit()
        .map_err(|error| sqlite_error("commit entity write", &error))
}

struct EntityRow {
    entity_id: String,
    file_id: i64,
    metadata: Option<String>,
    payload: String,
}

fn entity_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EntityRow> {
    Ok(EntityRow {
        entity_id: row.get(0)?,
        file_id: row.get(1)?,
        metadata: row.get(2)?,
        payload: row.get(3)?,
    })
}

fn decode_entity_row(row: &EntityRow) -> EngineResult<IndexedEntity> {
    let metadata = decode_metadata(row.metadata.as_deref())?;
    let entity = codec::decode_entity(&row.payload, metadata.as_ref())?;
    if entity.id().as_str() != row.entity_id || entity.file_id().get() != file_id_of(row.file_id)? {
        return Err(corrupt("entity identity differs from its index fields"));
    }
    Ok(entity)
}

fn decode_metadata(json: Option<&str>) -> EngineResult<Option<EntityMetadata>> {
    json.map(serde_json::from_str)
        .transpose()
        .map_err(|error| corrupt(format!("invalid entity metadata: {error}")))
}

fn file_id_of(file_id: i64) -> EngineResult<u32> {
    u32::try_from(file_id).map_err(|_| corrupt("entity ownership is outside the u32 range"))
}
