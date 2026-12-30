//! Search projection rows in the shared SQLite tables database.

use std::{
    any::Any,
    collections::{BTreeSet, HashMap, HashSet},
};

use rusqlite::{OptionalExtension, params, params_from_iter};

use zg_code::{
    EngineError, EngineResult,
    domain::{
        CodeMetadata, CollectionKind, DirectoryId, Entity, EntityId, EntityMetadata, FileId,
        FileRecord, IndexField,
    },
    utils::replace_nul_with_space,
};

use super::{
    Tables, corrupt, encode_ancestor_ids, file_name_projection, filter, query_rows, sqlite_error,
};
use crate::fragments::FragmentsTable;
use crate::types::{
    DirectoryResolver, IndexedFragment, StorageSearchFilter, StorageSearchHit, StorageSearchPath,
};

const QUERY_BATCH: usize = 1024;

const INSERT_FRAGMENT: &str = "INSERT OR REPLACE INTO fragments \
     (document_id, kind, file_id, entity_id, file_name, ancestor_directory_ids, symbol_name, symbol_type, fts_text) \
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)";

/// The fragments table sharing the tables database connection.
pub(crate) struct Fragments {
    tables: Tables,
}

impl Fragments {
    pub(super) fn open(tables: Tables) -> Self {
        Self { tables }
    }
}

impl FragmentsTable for Fragments {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn replace_file_rows(
        &self,
        file: &FileRecord,
        entities: &[Entity],
        entries: &[IndexedFragment],
        directories: &[DirectoryId],
    ) -> EngineResult<()> {
        // Encode the replacement before any stored row is removed.
        let rows = prepare(file, entities, entries, directories)?;
        let mut connection = self.tables.lock()?;
        let transaction = connection
            .transaction()
            .map_err(|error| sqlite_error("begin fragment write", &error))?;
        transaction
            .execute(
                "DELETE FROM fragments WHERE file_id = ?1",
                params![i64::from(file.id().get())],
            )
            .map_err(|error| sqlite_error("delete source fragments", &error))?;
        for row in &rows {
            transaction
                .execute(
                    INSERT_FRAGMENT,
                    params![
                        row.document_id,
                        row.kind,
                        row.file_id,
                        row.entity_id,
                        row.file_name,
                        row.ancestor_directory_ids,
                        row.symbol_name,
                        row.symbol_type,
                        row.fts_text,
                    ],
                )
                .map_err(|error| sqlite_error("write fragments", &error))?;
        }
        transaction
            .commit()
            .map_err(|error| sqlite_error("commit fragment write", &error))
    }

    fn validate_ownership(&self, entries: &[IndexedFragment], file_id: FileId) -> EngineResult<()> {
        let connection = self.tables.lock()?;
        for batch in entries.chunks(QUERY_BATCH) {
            let keys: Vec<&str> = batch
                .iter()
                .map(|entry| entry.fragment_id.as_str())
                .collect();
            let placeholders = vec!["?"; keys.len()].join(", ");
            let sql =
                format!("SELECT file_id FROM fragments WHERE document_id IN ({placeholders})");
            for owner in query_rows(
                &connection,
                "fetch fragment ownership",
                &sql,
                params_from_iter(keys),
                |row| row.get::<_, i64>(0),
            )? {
                if u32::try_from(owner)
                    .map_err(|_| corrupt("fragment ownership is outside the u32 range"))?
                    != file_id.get()
                {
                    return Err(EngineError::invalid_argument(
                        "entity or fragment ID is already owned by another file",
                    ));
                }
            }
        }
        Ok(())
    }

    fn delete_file(&self, file_id: FileId) -> EngineResult<()> {
        let connection = self.tables.lock()?;
        connection
            .execute(
                "DELETE FROM fragments WHERE file_id = ?1",
                params![i64::from(file_id.get())],
            )
            .map_err(|error| sqlite_error("delete source fragments", &error))?;
        Ok(())
    }

    fn count(&self) -> EngineResult<u64> {
        let connection = self.tables.lock()?;
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM fragments", [], |row| row.get(0))
            .map_err(|error| sqlite_error("count fragments", &error))?;
        u64::try_from(count).map_err(|_| EngineError::storage_failure("fragment count exceeds u64"))
    }

    fn projected_fragments(&self, keys: &[&str]) -> EngineResult<HashSet<String>> {
        let connection = self.tables.lock()?;
        let mut projected = HashSet::new();
        for batch in keys.chunks(QUERY_BATCH) {
            let placeholders = vec!["?"; batch.len()].join(", ");
            let sql =
                format!("SELECT document_id FROM fragments WHERE document_id IN ({placeholders})");
            for document_id in query_rows(
                &connection,
                "fetch diagnostic fragment identities",
                &sql,
                params_from_iter(batch.iter()),
                |row| row.get::<_, String>(0),
            )? {
                projected.insert(document_id);
            }
        }
        Ok(projected)
    }

    fn flush(&self) -> EngineResult<()> {
        // Every statement commits durably; there is no write buffer to drain.
        Ok(())
    }

    fn needs_optimize(&self) -> EngineResult<bool> {
        // SQLite keeps query plans in the database; row cleanup needs no
        // background index building.
        Ok(false)
    }

    fn optimize(&self) -> EngineResult<()> {
        let connection = self.tables.lock()?;
        connection
            .execute_batch("PRAGMA optimize")
            .map_err(|error| sqlite_error("optimize fragments", &error))?;
        Ok(())
    }

    fn search_fts(
        &self,
        query: &str,
        limit: usize,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<StorageSearchHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        // Tokenized full-text search needs the native analyzer; this
        // case-insensitive scan keeps best-effort recall (symbol suggestions)
        // working without it. The query splits on non-alphanumeric separators
        // so scoped names like "lib/view" match any token the way the native
        // tokenizer would; wildcards in the tokens match literally, and rows
        // whose symbol name contains the longest token rank first so the
        // caller's bounded recall keeps the relevant definitions.
        let query = replace_nul_with_space(query).into_owned();
        let tokens = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|token| !token.is_empty())
            .collect::<Vec<_>>();
        let contains = |pattern: &str| {
            format!(
                " LIKE {} ESCAPE '\\' COLLATE NOCASE",
                filter::quote(pattern)
            )
        };
        let wrapped = |text: &str| format!("%{}%", filter::like_literal(text));
        let mut sql = String::from(
            "SELECT document_id, entity_id, file_id FROM fragments WHERE kind = ?1 AND (",
        );
        if tokens.is_empty() {
            sql.push_str("fts_text");
            sql.push_str(&contains(&wrapped(&query)));
        } else {
            let matches = tokens
                .iter()
                .map(|token| format!("fts_text{}", contains(&wrapped(token))))
                .collect::<Vec<_>>()
                .join(" OR ");
            sql.push_str(&matches);
        }
        sql.push(')');
        if let Some(where_clause) = filter::build_where(filter, resolve_directory)? {
            sql.push_str(" AND (");
            sql.push_str(&where_clause);
            sql.push(')');
        }
        let ranked = tokens
            .iter()
            .max_by_key(|token| token.chars().count())
            .copied()
            .unwrap_or_default();
        // Shorter documents carry a higher token density, approximating the
        // native ranking where compact definitions surface before long files.
        sql.push_str(" ORDER BY CASE WHEN symbol_name = ");
        sql.push_str(&filter::quote(ranked));
        sql.push_str(" COLLATE NOCASE THEN 0 WHEN symbol_name ");
        sql.push_str(&contains(&wrapped(ranked)));
        sql.push_str(" THEN 1 ELSE 2 END, length(fts_text), document_id LIMIT ?2");
        let connection = self.tables.lock()?;
        let rows = query_rows(
            &connection,
            "search fragment text",
            &sql,
            params![
                CollectionKind::Text.as_str(),
                i64::try_from(limit).map_err(|_| EngineError::invalid_argument(
                    "full-text search limit exceeds i64"
                ))?
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )?;
        rows.into_iter()
            .map(|(document_id, entity_id, file_id)| {
                let file_id = u32::try_from(file_id)
                    .map_err(|_| corrupt("fragment ownership is outside the u32 range"))?;
                Ok(StorageSearchHit {
                    collection: CollectionKind::Text,
                    document_id,
                    entity_id: EntityId::from_string(entity_id),
                    file_id: FileId::new(file_id),
                    path: StorageSearchPath::Fts,
                    score: 0.0,
                })
            })
            .collect()
    }

    fn find_symbol_entity_ids(
        &self,
        name: &str,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<EntityId>> {
        let mut sql = String::from(
            "SELECT DISTINCT entity_id FROM fragments WHERE kind = ?1 AND symbol_name = ?2",
        );
        if let Some(where_clause) = filter::build_where(filter, resolve_directory)? {
            sql.push_str(" AND (");
            sql.push_str(&where_clause);
            sql.push(')');
        }
        let connection = self.tables.lock()?;
        let ids = query_rows(
            &connection,
            "find symbol entities",
            &sql,
            params![CollectionKind::Text.as_str(), name],
            |row| row.get::<_, String>(0),
        )?;
        Ok(ids.into_iter().map(EntityId::from_string).collect())
    }

    fn search_vector(
        &self,
        kind: CollectionKind,
        vector: &[f32],
        limit: usize,
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<Vec<StorageSearchHit>> {
        let _ = (kind, vector, limit, filter, resolve_directory);
        Err(EngineError::unsupported(
            "vector search is unavailable in the SQLite backend",
        ))
    }

    fn filtered_kinds(
        &self,
        kinds: &[CollectionKind],
        filter: Option<&StorageSearchFilter>,
        resolve_directory: DirectoryResolver<'_>,
    ) -> EngineResult<BTreeSet<CollectionKind>> {
        let where_clause = filter::build_where(filter, resolve_directory)?;
        let mut populated = BTreeSet::new();
        let connection = self.tables.lock()?;
        for &kind in kinds {
            let mut sql = String::from("SELECT 1 FROM fragments WHERE kind = ?1");
            if let Some(where_clause) = &where_clause {
                sql.push_str(" AND (");
                sql.push_str(where_clause);
                sql.push(')');
            }
            sql.push_str(" LIMIT 1");
            let present: Option<i64> = connection
                .query_row(&sql, params![kind.as_str()], |row| row.get(0))
                .optional()
                .map_err(|error| sqlite_error("check collection coverage", &error))?;
            if present.is_some() {
                populated.insert(kind);
            }
        }
        Ok(populated)
    }
}

struct FragmentRow {
    document_id: String,
    kind: String,
    file_id: i64,
    entity_id: String,
    file_name: String,
    ancestor_directory_ids: String,
    symbol_name: Option<String>,
    symbol_type: Option<String>,
    fts_text: String,
}

/// Encode the entire replacement before any stored rows are changed.
fn prepare(
    file: &FileRecord,
    entities: &[Entity],
    entries: &[IndexedFragment],
    directories: &[DirectoryId],
) -> EngineResult<Vec<FragmentRow>> {
    let owners = entities
        .iter()
        .map(|entity| {
            let fields = entity
                .metadata()
                .map(metadata_fields)
                .transpose()?
                .unwrap_or_default();
            Ok((entity.id(), (entity, fields)))
        })
        .collect::<EngineResult<HashMap<_, _>>>()?;
    let fragments = entities
        .iter()
        .flat_map(Entity::fragments)
        .map(|fragment| (&fragment.id, fragment))
        .collect::<HashMap<_, _>>();
    let mut rows = Vec::with_capacity(entries.len());
    for entry in entries {
        let (owner, fields) = owners.get(&entry.entity_id).ok_or_else(|| {
            EngineError::invalid_argument("search projection references a missing entity")
        })?;
        let fragment = fragments.get(&entry.fragment_id).ok_or_else(|| {
            EngineError::invalid_argument("search projection references a missing fragment")
        })?;
        rows.push(FragmentRow {
            document_id: fragment.id.as_str().to_owned(),
            kind: CollectionKind::from(owner.content().kind())
                .as_str()
                .to_owned(),
            file_id: i64::from(owner.file_id().get()),
            entity_id: owner.id().as_str().to_owned(),
            file_name: file_name_projection(file),
            ancestor_directory_ids: encode_ancestor_ids(directories)?,
            symbol_name: fields.0.clone(),
            symbol_type: fields.1.clone(),
            fts_text: replace_nul_with_space(&entry.fts_text).into_owned(),
        });
    }
    Ok(rows)
}

/// SQLite stores the raw values zvec hashes, so exact name matching happens
/// directly in SQL.
fn metadata_fields(metadata: &EntityMetadata) -> EngineResult<(Option<String>, Option<String>)> {
    let value = serde_json::to_value(metadata)
        .map_err(|error| corrupt(format!("encode entity metadata: {error}")))?;
    Ok((
        index_string(&value, CodeMetadata::SYMBOL_NAME)?,
        index_string(&value, CodeMetadata::SYMBOL_TYPE)?,
    ))
}

fn index_string(value: &serde_json::Value, field: IndexField) -> EngineResult<Option<String>> {
    let Some(raw) = value.get(field.name()).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let text = raw.as_str().ok_or_else(|| {
        corrupt(format!(
            "metadata index field {:?} must be a string",
            field.name()
        ))
    })?;
    Ok(Some(text.to_owned()))
}
