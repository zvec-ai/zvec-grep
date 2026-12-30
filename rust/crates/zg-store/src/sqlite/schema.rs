//! Tables database identity, structure, and connection configuration.

use std::{path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags};
use zg_code::{EngineError, EngineResult};

use super::sqlite_error;

/// Distinguishes the tables database from the sibling graph database and from
/// unrelated SQLite files. Identity only: format compatibility is governed by
/// the workspace index version, exactly as for zvec collections.
const APPLICATION_ID: u32 = 0x5A47_5453;

const TABLES: &str = "CREATE TABLE IF NOT EXISTS directories (
    directory_id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    parent_directory_id INTEGER REFERENCES directories (directory_id)
);
CREATE TABLE IF NOT EXISTS files (
    file_id INTEGER PRIMARY KEY,
    path_key TEXT NOT NULL UNIQUE,
    path TEXT NOT NULL,
    file_name TEXT NOT NULL,
    ancestor_directory_ids TEXT NOT NULL,
    modified_epoch_ms INTEGER,
    payload TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS entities (
    entity_id TEXT PRIMARY KEY,
    file_id INTEGER NOT NULL,
    metadata TEXT,
    payload TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS fragments (
    document_id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    file_id INTEGER NOT NULL,
    entity_id TEXT NOT NULL,
    file_name TEXT NOT NULL,
    ancestor_directory_ids TEXT NOT NULL,
    symbol_name TEXT,
    symbol_type TEXT,
    fts_text TEXT NOT NULL
);";

const INDEXES: &str = "CREATE INDEX IF NOT EXISTS entities_file_id ON entities (file_id);
CREATE INDEX IF NOT EXISTS fragments_file_id ON fragments (file_id);
CREATE INDEX IF NOT EXISTS fragments_symbol_name ON fragments (symbol_name);
CREATE INDEX IF NOT EXISTS fragments_kind ON fragments (kind);";

const REQUIRED_TABLES: [&str; 4] = ["directories", "files", "entities", "fragments"];

/// Opens and configures the database, initializing an empty file in write mode.
///
/// # Errors
/// Returns IO or SQLite failures, and rejects a database with an unrelated
/// identity, foreign tables, or missing tables.
pub(super) fn open(path: &Path, read_only: bool) -> EngineResult<Connection> {
    let flags = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    };
    let mut connection =
        Connection::open_with_flags(path, flags).map_err(|error| open_error(path, &error))?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|error| sqlite_error("configure tables database timeout", &error))?;
    connection
        .pragma_update(None, "foreign_keys", true)
        .map_err(|error| sqlite_error("enable tables database foreign keys", &error))?;
    if read_only {
        validate(&connection)?;
    } else {
        initialize(&mut connection)?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(|error| sqlite_error("set tables database journal mode", &error))?;
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(|error| sqlite_error("set tables database durability", &error))?;
    }
    Ok(connection)
}

fn open_error(path: &Path, error: &rusqlite::Error) -> EngineError {
    EngineError::storage_failure(format!(
        "cannot open tables database {}: {error}",
        path.display()
    ))
}

fn application_id(connection: &Connection) -> EngineResult<i64> {
    connection
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .map_err(|error| sqlite_error("read tables database identity", &error))
}

/// Creates the schema in a database this backend did not write before, and
/// backfills any missing index in one it did.
fn initialize(connection: &mut Connection) -> EngineResult<()> {
    let id = application_id(connection)?;
    if id == 0 {
        let foreign: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
                [],
                |row| row.get(0),
            )
            .map_err(|error| sqlite_error("inspect tables database", &error))?;
        if foreign != 0 {
            return Err(EngineError::storage_failure(
                "tables database holds unrelated tables; rebuild the index",
            ));
        }
        let transaction = connection
            .transaction()
            .map_err(|error| sqlite_error("begin tables database creation", &error))?;
        transaction
            .execute_batch(TABLES)
            .map_err(|error| sqlite_error("create tables database schema", &error))?;
        transaction
            .execute_batch(INDEXES)
            .map_err(|error| sqlite_error("create tables database indexes", &error))?;
        transaction
            .pragma_update(None, "application_id", i64::from(APPLICATION_ID))
            .map_err(|error| sqlite_error("mark tables database identity", &error))?;
        transaction
            .commit()
            .map_err(|error| sqlite_error("commit tables database creation", &error))?;
        return Ok(());
    }
    if u32::try_from(id) != Ok(APPLICATION_ID) {
        return Err(EngineError::storage_failure(
            "tables database holds an unsupported storage format; rebuild the index",
        ));
    }
    // Old databases only miss indexes, which a write-mode open can backfill.
    connection
        .execute_batch(INDEXES)
        .map_err(|error| sqlite_error("backfill tables database indexes", &error))?;
    Ok(())
}

fn validate(connection: &Connection) -> EngineResult<()> {
    let id = application_id(connection)?;
    if id == 0 {
        return Err(EngineError::storage_failure(
            "tables database is uninitialized; rebuild the index",
        ));
    }
    if u32::try_from(id) != Ok(APPLICATION_ID) {
        return Err(EngineError::storage_failure(
            "tables database holds an unsupported storage format; rebuild the index",
        ));
    }
    for table in REQUIRED_TABLES {
        let present: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )
            .map_err(|error| sqlite_error("inspect tables database schema", &error))?;
        if present != 1 {
            return Err(EngineError::storage_failure(format!(
                "tables database is missing its {table} table; rebuild the index"
            )));
        }
    }
    Ok(())
}
