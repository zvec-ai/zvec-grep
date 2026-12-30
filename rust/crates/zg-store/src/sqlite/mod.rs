//! SQLite backend for the four index tables.
//!
//! One bundled-SQLite database holds the file, directory, entity, and
//! fragment tables, replacing the per-table zvec collections. The graph keeps
//! its own database under either backend. Write methods commit immediately,
//! so `flush` is a no-op and a crash never loses an accepted write; the
//! store-level write ordering still provides the cross-table consistency
//! contract. Vector search and native full-text search stay zvec-only: this
//! backend answers the lexical and graph paths the standalone CLI uses.

mod directories;
mod entities;
mod files;
mod filter;
mod fragments;
mod schema;

use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::{Connection, Params};
use zg_code::{
    EngineError, EngineResult,
    domain::{DirectoryId, FileRecord, IndexLayout},
};

#[cfg(test)]
mod tests;

/// The four SQLite tables over one shared connection.
pub(crate) struct Tables {
    connection: Arc<Mutex<Connection>>,
}

impl Clone for Tables {
    fn clone(&self) -> Self {
        Self {
            connection: Arc::clone(&self.connection),
        }
    }
}

impl Tables {
    /// Locks the shared connection. The store-level lock already serializes
    /// table access; this guard only makes `Connection` shareable as
    /// `Send + Sync`.
    fn lock(&self) -> EngineResult<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| EngineError::internal("tables database lock was poisoned"))
    }
}

/// Opens the four tables sharing one database file under the index root.
///
/// # Errors
/// Returns storage access failures, or rejects a database with an
/// unrelated identity or missing tables.
pub(crate) fn open_tables(
    layout: IndexLayout<'_>,
    read_only: bool,
) -> EngineResult<(
    files::Files,
    directories::Directories,
    entities::Entities,
    fragments::Fragments,
)> {
    let connection = schema::open(&layout.tables_db_path(), read_only)?;
    let tables = Tables {
        connection: Arc::new(Mutex::new(connection)),
    };
    Ok((
        files::Files::open(tables.clone(), layout, read_only)?,
        directories::Directories::open(tables.clone(), read_only),
        entities::Entities::open(tables.clone()),
        fragments::Fragments::open(tables),
    ))
}

/// Maps a SQLite failure onto a storage engine error.
pub(super) fn sqlite_error(action: &str, error: &rusqlite::Error) -> EngineError {
    EngineError::storage_failure(format!("cannot {action}: {error}"))
}

/// A consistency failure in stored rows, mirroring the zvec backend's checks.
pub(super) fn corrupt(message: impl Into<String>) -> EngineError {
    EngineError::storage_failure(message.into())
}

fn read_only_error() -> EngineError {
    EngineError::invalid_argument("cannot modify read-only index storage")
}

/// Runs a query and collects every mapped row.
///
/// # Errors
/// Returns storage access failures.
pub(super) fn query_rows<T>(
    connection: &Connection,
    action: &str,
    sql: &str,
    params: impl Params,
    read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> EngineResult<Vec<T>> {
    let mut statement = connection
        .prepare(sql)
        .map_err(|error| sqlite_error(action, &error))?;
    let rows = statement
        .query_map(params, read)
        .map_err(|error| sqlite_error(action, &error))?;
    rows.map(|row| row.map_err(|error| sqlite_error(action, &error)))
        .collect()
}

/// The Unicode file-name projection; non-Unicode names store an empty string
/// so readers can detect them without loading payloads.
pub(super) fn file_name_projection(file: &FileRecord) -> String {
    file.relative_path()
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_owned()
}

/// Ancestor directory identities as the JSON array the path filter reads.
///
/// # Errors
/// Returns encoding failures.
pub(super) fn encode_ancestor_ids(directories: &[DirectoryId]) -> EngineResult<String> {
    serde_json::to_string(&directories.iter().map(|id| id.get()).collect::<Vec<_>>())
        .map_err(|error| corrupt(format!("encode ancestor directories: {error}")))
}
