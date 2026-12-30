//! SQLite persistence for directed code relationships and pending references.
//!
//! Canonical nodes and file metadata remain in zvec; SQLite holds relationships,
//! including pending references. Each file replacement is atomic within SQLite;
//! the indexing coordinator owns consistency with zvec.
//! Callers must serialize reference reads, resolution and writeback with file updates.
//! This module does not resolve names, run FTS, or manage workspace locks.
//! `IndexStore` owns the connection and coordinates file replacement.

mod invalidation;
mod pending;
mod reader;
mod schema;
mod types;
mod writer;

use rusqlite::{Connection, OpenFlags};
use std::{path::Path, time::Duration};
pub use types::*;

/// Errors at the graph persistence boundary.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("SQLite graph operation failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid graph metadata: {0}")]
    Json(#[from] serde_json::Error),
    #[error("graph filesystem operation failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid graph input: {0}")]
    InvalidInput(&'static str),
    #[error("unexpected graph database owner (application {application_id}); rebuild the index")]
    UnsupportedSchema { application_id: i64 },
    #[error("graph database has an incompatible edges schema; rebuild the index")]
    IncompleteSchema,
    #[error("refusing to initialize an unrelated SQLite database")]
    ForeignDatabase,
}

/// Result of a graph storage operation.
pub type Result<T> = std::result::Result<T, Error>;

/// Only creation can initialize a database or create its parent directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenMode {
    Create,
    ReadOnly,
    ReadWrite,
}

/// Owns one connection. Writes require exclusive Rust access; readers and writers
/// in separate connections use SQLite transactions and a five-second busy timeout.
/// Drop closes the connection; `close` additionally reports close errors.
pub struct SqliteGraphStorage {
    connection: Connection,
}

impl SqliteGraphStorage {
    /// Reports whether the edges table holds no rows.
    ///
    /// # Errors
    /// Returns SQLite query failures.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self
            .connection
            .query_row("SELECT NOT EXISTS (SELECT 1 FROM edges)", [], |row| {
                row.get(0)
            })?)
    }

    /// Checks a snapshot before the write path recomputes it under the store
    /// lock; nameless references are dropped by the write itself.
    ///
    /// # Errors
    /// Returns invalid-input or validation failures from the write path.
    pub fn validate_snapshot(file_id: u32, graph: &zg_code::domain::FileGraphResult) -> Result<()> {
        writer::validate(&format!("f{file_id}"), graph, &[]).map(|_| ())
    }

    /// Opens an existing database, or initializes one in creation mode.
    ///
    /// # Errors
    /// Rejects missing databases outside creation mode, incompatible schemas,
    /// unrelated databases, and SQLite/I/O errors.
    pub fn open(path: &Path, mode: OpenMode) -> Result<Self> {
        if path.as_os_str().is_empty() {
            return Err(Error::InvalidInput("database path is empty"));
        }
        let flags = match mode {
            OpenMode::ReadOnly => OpenFlags::SQLITE_OPEN_READ_ONLY,
            OpenMode::ReadWrite => OpenFlags::SQLITE_OPEN_READ_WRITE,
            OpenMode::Create => {
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    std::fs::create_dir_all(parent)?;
                }
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
            }
        };
        Self::configure(Connection::open_with_flags(path, flags)?, mode)
    }

    /// Creates an isolated writable graph, primarily for tests.
    ///
    /// # Errors
    /// Returns SQLite initialization errors.
    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        Self::configure(Connection::open_in_memory()?, OpenMode::Create)
    }

    fn configure(mut connection: Connection, mode: OpenMode) -> Result<Self> {
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "foreign_keys", true)?;
        if mode == OpenMode::ReadOnly {
            schema::validate(&connection)?;
        } else {
            schema::initialize(&mut connection, mode == OpenMode::Create)?;
            connection.pragma_update(None, "journal_mode", "WAL")?;
            connection.pragma_update(None, "synchronous", "FULL")?;
        }
        Ok(Self { connection })
    }

    /// Closes the connection. The value cannot be used after closing.
    ///
    /// # Errors
    /// Reports SQLite close failures.
    pub fn close(self) -> Result<()> {
        self.connection.close().map_err(|(_, error)| error.into())
    }
}

fn nonempty(value: &str) -> Result<()> {
    if value.trim().is_empty() {
        Err(Error::InvalidInput("ID or reference name is empty"))
    } else {
        Ok(())
    }
}

fn decode_enum<T: serde::de::DeserializeOwned>(value: String) -> rusqlite::Result<T> {
    serde_json::from_value(serde_json::Value::String(value)).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn decode_metadata(value: &str) -> rusqlite::Result<Metadata> {
    serde_json::from_str(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

#[cfg(test)]
mod tests;
