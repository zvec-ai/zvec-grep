//! Source file rows in the shared SQLite tables database.

use std::{
    any::Any,
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
};

use rusqlite::{OptionalExtension, params, params_from_iter};

use zg_code::{
    EngineError, EngineResult,
    domain::{DirectoryId, FileId, FileIndexStatus, FileRecord, IndexLayout, SourcePath},
};

use super::{
    Tables, corrupt, encode_ancestor_ids, file_name_projection, query_rows, read_only_error,
    sqlite_error,
};
use crate::files::{FilesTable, codec, ids::FileIds};
use crate::path::{decode_path, encode_path, path_key};
use crate::types::StoredFileAttributes;

const PATH_LOOKUP_BATCH: usize = 256;
const FETCH_BATCH: usize = 256;

const FILE_COLUMNS: &str =
    "file_id, path_key, path, file_name, ancestor_directory_ids, modified_epoch_ms, payload";

/// The files table sharing the tables database connection.
pub(crate) struct Files {
    tables: Tables,
    ids: Option<FileIds>,
}

impl Files {
    /// # Errors
    /// Returns storage access and encoding failures, and rejects a database
    /// with stored files but no durable allocation sequence.
    pub(super) fn open(
        tables: Tables,
        layout: IndexLayout<'_>,
        read_only: bool,
    ) -> EngineResult<Self> {
        let files = Self { tables, ids: None };
        if read_only {
            return Ok(files);
        }
        // SQLite replaces the per-table collection that the sequence check
        // normally consults: stored rows without a sequence cannot allocate
        // new identities safely.
        if files.has_stored_rows()? && !layout.file_ids_path().exists() {
            return Err(EngineError::storage_failure(format!(
                "invalid file ID sequence {}: missing allocation sequence; rebuild the index",
                layout.file_ids_path().display()
            )));
        }
        let mut files = files;
        let mut ids = FileIds::open(layout)?;
        let paths = files.list_paths()?;
        ids.restore(paths)?;
        files.ids = Some(ids);
        Ok(files)
    }

    fn assert_writable(&self) -> EngineResult<()> {
        self.ids.as_ref().map(|_| ()).ok_or_else(read_only_error)
    }

    fn has_stored_rows(&self) -> EngineResult<bool> {
        let connection = self.tables.lock()?;
        let present: i64 = connection
            .query_row("SELECT EXISTS(SELECT 1 FROM files)", [], |row| row.get(0))
            .map_err(|error| sqlite_error("inspect source files", &error))?;
        Ok(present != 0)
    }
}

impl FilesTable for Files {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn list(&self) -> EngineResult<Vec<FileRecord>> {
        let connection = self.tables.lock()?;
        let rows = query_rows(
            &connection,
            "iterate source files",
            &format!("SELECT {FILE_COLUMNS} FROM files"),
            [],
            file_row,
        )?;
        let mut files = rows
            .into_iter()
            .map(decode_file_row)
            .collect::<EngineResult<Vec<_>>>()?;
        files.sort_by(|left, right| {
            left.relative_path()
                .cmp(right.relative_path())
                .then_with(|| left.id().cmp(&right.id()))
        });
        Ok(files)
    }

    fn list_paths(&self) -> EngineResult<Vec<(FileId, PathBuf)>> {
        let connection = self.tables.lock()?;
        let rows = query_rows(
            &connection,
            "iterate source paths",
            "SELECT file_id, path FROM files",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        rows.into_iter().map(decode_path_row).collect()
    }

    fn lookup_paths(&self, paths: &HashSet<PathBuf>) -> EngineResult<Vec<(FileId, PathBuf)>> {
        let requested = paths
            .iter()
            .map(|path| {
                let path = SourcePath::new(path)?;
                Ok((key_of(&path)?, path))
            })
            .collect::<EngineResult<BTreeMap<_, _>>>()?;
        let keys = requested.keys().cloned().collect::<Vec<_>>();
        let mut found = BTreeMap::new();
        let mut found_keys = HashSet::new();
        let connection = self.tables.lock()?;
        for batch in keys.chunks(PATH_LOOKUP_BATCH) {
            // One row per path is valid; the extra row exposes duplicate identities
            // instead of silently truncating an overfull result.
            let placeholders = vec!["?"; batch.len()].join(", ");
            let sql = format!(
                "SELECT file_id, path, path_key FROM files WHERE path_key IN ({placeholders})"
            );
            for (file_id, path, key) in query_rows(
                &connection,
                "query exact source paths",
                &sql,
                params_from_iter(batch.iter()),
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )? {
                let (id, path) = decode_path_row((file_id, path))?;
                if batch
                    .binary_search_by(|expected| expected.as_str().cmp(key.as_str()))
                    .is_err()
                    || requested.get(&key).map(SourcePath::as_path) != Some(path.as_path())
                {
                    return Err(corrupt("source path query returned a conflicting identity"));
                }
                if found.insert(id, path).is_some() || !found_keys.insert(key) {
                    return Err(corrupt("source path query returned duplicate identities"));
                }
            }
        }
        Ok(found.into_iter().collect())
    }

    fn list_attributes(&self) -> EngineResult<Vec<StoredFileAttributes>> {
        let connection = self.tables.lock()?;
        let rows = query_rows(
            &connection,
            "iterate source attributes",
            "SELECT file_id, path, modified_epoch_ms FROM files",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            },
        )?;
        rows.into_iter().map(decode_attributes_row).collect()
    }

    fn resolve_ids(&mut self, paths: &[PathBuf]) -> EngineResult<Vec<FileId>> {
        self.ids
            .as_mut()
            .ok_or_else(read_only_error)?
            .resolve(paths)
    }

    fn validate(&self, file: &FileRecord) -> EngineResult<()> {
        self.ids
            .as_ref()
            .ok_or_else(read_only_error)?
            .validate(file)
    }

    fn has_non_unicode_file_names(&self) -> EngineResult<bool> {
        if let Some(ids) = &self.ids {
            return Ok(ids.has_non_unicode_file_names());
        }
        let connection = self.tables.lock()?;
        let present: i64 = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM files WHERE file_name = '')",
                [],
                |row| row.get(0),
            )
            .map_err(|error| sqlite_error("check native file names", &error))?;
        Ok(present != 0)
    }

    fn fetch(&self, ids: &[FileId]) -> EngineResult<HashMap<FileId, FileRecord>> {
        let connection = self.tables.lock()?;
        let mut files = HashMap::with_capacity(ids.len());
        for batch in ids.chunks(FETCH_BATCH) {
            let keys = batch
                .iter()
                .map(|id| i64::from(id.get()))
                .collect::<Vec<_>>();
            let placeholders = vec!["?"; keys.len()].join(", ");
            let sql = format!("SELECT {FILE_COLUMNS} FROM files WHERE file_id IN ({placeholders})");
            for file in query_rows(
                &connection,
                "fetch source files",
                &sql,
                params_from_iter(keys),
                file_row,
            )?
            .into_iter()
            .map(decode_file_row)
            .collect::<EngineResult<Vec<_>>>()?
            {
                files.insert(file.id(), file);
            }
        }
        Ok(files)
    }

    fn put(&self, file: &FileRecord, directories: &[DirectoryId]) -> EngineResult<()> {
        self.validate(file)?;
        let connection = self.tables.lock()?;
        connection
            .execute(
                "INSERT OR REPLACE INTO files \
                 (file_id, path_key, path, file_name, ancestor_directory_ids, modified_epoch_ms, payload) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    i64::from(file.id().get()),
                    key_of(file.relative_path())?,
                    encode_path(file.relative_path())?,
                    file_name_projection(file),
                    encode_ancestor_ids(directories)?,
                    modified_row(file)?,
                    codec::encode_file(file)?,
                ],
            )
            .map_err(|error| sqlite_error("write source file", &error))?;
        Ok(())
    }

    fn mark_deleting(&self, id: FileId) -> EngineResult<()> {
        self.assert_writable()?;
        let connection = self.tables.lock()?;
        let payload: Option<String> = connection
            .query_row(
                "SELECT payload FROM files WHERE file_id = ?1",
                params![i64::from(id.get())],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| sqlite_error("fetch deleting source file", &error))?;
        let Some(payload) = payload else {
            return Ok(());
        };
        let mut file = codec::decode_file(&payload)?;
        file.set_index_status(FileIndexStatus::Deleting)?;
        connection
            .execute(
                "UPDATE files SET payload = ?1 WHERE file_id = ?2",
                params![codec::encode_file(&file)?, i64::from(id.get())],
            )
            .map_err(|error| sqlite_error("mark source file for deletion", &error))?;
        Ok(())
    }

    fn delete(&mut self, id: FileId) -> EngineResult<()> {
        self.assert_writable()?;
        {
            let connection = self.tables.lock()?;
            connection
                .execute(
                    "DELETE FROM files WHERE file_id = ?1",
                    params![i64::from(id.get())],
                )
                .map_err(|error| sqlite_error("delete source file", &error))?;
        }
        self.ids
            .as_mut()
            .expect("writable file identities")
            .remove(id);
        Ok(())
    }

    fn flush(&self) -> EngineResult<()> {
        self.assert_writable()?;
        // Every statement commits durably; there is no write buffer to drain.
        Ok(())
    }

    fn optimize(&self) -> EngineResult<()> {
        self.assert_writable()?;
        let connection = self.tables.lock()?;
        connection
            .execute_batch("PRAGMA optimize")
            .map_err(|error| sqlite_error("optimize source files", &error))?;
        Ok(())
    }
}

struct FileRow {
    file_id: i64,
    path_key: String,
    path: String,
    modified_epoch_ms: Option<i64>,
    payload: String,
}

fn file_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileRow> {
    // Column order matches FILE_COLUMNS; file_name and ancestor_directory_ids
    // are not needed to reconstruct a FileRecord.
    Ok(FileRow {
        file_id: row.get(0)?,
        path_key: row.get(1)?,
        path: row.get(2)?,
        modified_epoch_ms: row.get(5)?,
        payload: row.get(6)?,
    })
}

fn decode_file_row(row: FileRow) -> EngineResult<FileRecord> {
    let attributes = decode_attributes_row((row.file_id, row.path, row.modified_epoch_ms))?;
    let file = codec::decode_file(&row.payload)?;
    if attributes.id != file.id()
        || attributes.relative_path != file.relative_path().as_path()
        || attributes.modified_epoch_ms != file.snapshot().modified_epoch_ms
        || row.path_key != key_of(file.relative_path())?
    {
        return Err(corrupt("file attributes differ from their stored payload"));
    }
    Ok(file)
}

fn decode_path_row((file_id, path): (i64, String)) -> EngineResult<(FileId, PathBuf)> {
    Ok((
        FileId::new(file_id_of(file_id)?),
        decode_path(&path)?.into_path_buf(),
    ))
}

fn decode_attributes_row(
    (file_id, path, modified): (i64, String, Option<i64>),
) -> EngineResult<StoredFileAttributes> {
    Ok(StoredFileAttributes {
        id: FileId::new(file_id_of(file_id)?),
        relative_path: decode_path(&path)?.into_path_buf(),
        modified_epoch_ms: modified
            .map(u64::try_from)
            .transpose()
            .map_err(|_| corrupt("file modification time is outside the u64 range"))?,
    })
}

fn file_id_of(file_id: i64) -> EngineResult<u32> {
    u32::try_from(file_id).map_err(|_| corrupt("file identity is outside the u32 range"))
}

fn key_of(path: &SourcePath) -> EngineResult<String> {
    path_key(path)
}

fn modified_row(file: &FileRecord) -> EngineResult<Option<i64>> {
    file.snapshot()
        .modified_epoch_ms
        .map(i64::try_from)
        .transpose()
        .map_err(|_| EngineError::storage_failure("file modification time is out of range"))
}
