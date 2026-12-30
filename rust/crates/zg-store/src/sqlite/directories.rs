//! Directory rows in the shared SQLite tables database.

use std::any::Any;
use std::sync::{Mutex, MutexGuard};

use rusqlite::params;

use zg_code::{
    EngineResult,
    domain::{DirectoryId, DirectoryRecord, SourcePath},
};

use super::{Tables, corrupt, query_rows, read_only_error, sqlite_error};
use crate::directories::{DirectoriesTable, ids::DirectoryIds};
use crate::path::{decode_path, encode_path};

/// The directories table sharing the tables database connection.
pub(crate) struct Directories {
    tables: Tables,
    ids: Mutex<Option<DirectoryIds>>,
    read_only: bool,
}

impl Directories {
    pub(super) fn open(tables: Tables, read_only: bool) -> Self {
        Self {
            tables,
            ids: Mutex::new(None),
            read_only,
        }
    }

    fn loaded_ids(&self) -> EngineResult<MutexGuard<'_, Option<DirectoryIds>>> {
        let mut ids = self
            .ids
            .lock()
            .map_err(|_| corrupt("directory identity lock poisoned"))?;
        if ids.is_none() {
            let rows = {
                let connection = self.tables.lock()?;
                query_rows(
                    &connection,
                    "iterate directories",
                    "SELECT directory_id, path, parent_directory_id FROM directories",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<i64>>(2)?,
                        ))
                    },
                )?
            };
            let mut loaded = DirectoryIds::default();
            let mut parents = Vec::new();
            for (directory_id, path, parent) in rows {
                let id = DirectoryId::new(directory_id_of(directory_id)?);
                let relative_path = decode_path(&path)?;
                parents.push((relative_path.clone(), parent));
                loaded.claim(DirectoryRecord { id, relative_path })?;
            }
            for (path, parent) in parents {
                let parent = parent.map(directory_id_of).transpose()?;
                let expected = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .map(SourcePath::new)
                    .transpose()?
                    .map(|parent| loaded.get(&parent).map(DirectoryId::get));
                if expected.is_some_and(|id| id.is_none()) || expected.flatten() != parent {
                    return Err(corrupt(
                        "directory references a missing or inconsistent parent",
                    ));
                }
            }
            *ids = Some(loaded);
        }
        Ok(ids)
    }

    fn assert_writable(&self) -> EngineResult<()> {
        if self.read_only {
            Err(read_only_error())
        } else {
            Ok(())
        }
    }

    fn write_directory(&self, path: &SourcePath, ids: &DirectoryIds) -> EngineResult<()> {
        let id = ids
            .get(path)
            .ok_or_else(|| corrupt("unallocated directory"))?;
        let parent = path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .map(SourcePath::new)
            .transpose()?
            .map(|parent| {
                ids.get(&parent)
                    .ok_or_else(|| corrupt("unallocated parent directory"))
            })
            .transpose()?;
        let connection = self.tables.lock()?;
        connection
            .execute(
                "INSERT OR REPLACE INTO directories (directory_id, path, parent_directory_id) \
                 VALUES (?1, ?2, ?3)",
                params![
                    i64::from(id.get()),
                    encode_path(path)?,
                    parent.map(|id| i64::from(id.get())),
                ],
            )
            .map_err(|error| sqlite_error("write directory", &error))?;
        Ok(())
    }
}

impl DirectoriesTable for Directories {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn load(&self) -> EngineResult<()> {
        drop(self.loaded_ids()?);
        Ok(())
    }

    fn get(&self, path: &SourcePath) -> EngineResult<Option<DirectoryId>> {
        Ok(self
            .loaded_ids()?
            .as_ref()
            .expect("loaded directories")
            .get(path))
    }

    fn ensure(&self, path: &SourcePath) -> EngineResult<Vec<DirectoryId>> {
        self.assert_writable()?;
        let mut guard = self.loaded_ids()?;
        let ids = guard.as_mut().expect("loaded directories");
        let result = (|| {
            let missing = path
                .ancestors()
                .skip(1)
                .filter(|path| !path.as_os_str().is_empty())
                .map(SourcePath::new)
                .collect::<EngineResult<Vec<_>>>()?
                .into_iter()
                .filter(|path| ids.get(path).is_none())
                .collect::<Vec<_>>();
            let directory_ids = ids.resolve(path)?;
            // Each child is written after its parent. Empty directories are harmless,
            // so they can be retained if the subsequent file replacement fails.
            for path in missing.iter().rev() {
                self.write_directory(path, ids)?;
            }
            Ok(directory_ids)
        })();
        if result.is_err() {
            // A retry must reload the subset that actually reached the database.
            *guard = None;
        }
        result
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
            .map_err(|error| sqlite_error("optimize directories", &error))?;
        Ok(())
    }
}

fn directory_id_of(directory_id: i64) -> EngineResult<u32> {
    u32::try_from(directory_id).map_err(|_| corrupt("directory identity is outside the u32 range"))
}
