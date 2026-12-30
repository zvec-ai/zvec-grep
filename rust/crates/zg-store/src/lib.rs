//! Persistent index collections shared by the engine and zg-lite.
//!
//! The files, directories, entities, and fragments tables run behind
//! backend-neutral traits with two engines: native zvec collections, or one
//! bundled-SQLite database (`sqlite`). Graph edges live in the sibling
//! `zg-graph` crate. Cross-store consistency is maintained purely by write
//! ordering (see the engine's `IndexStore`).

pub mod directories;
pub mod entities;
pub mod files;
pub mod fragments;
pub mod fts_languages;
#[cfg(feature = "zvec")]
mod fts_validation;
pub mod indexing;
pub mod path;
pub mod query;
pub mod record;
pub mod resolver;
mod sqlite;
pub mod store;
pub mod types;
pub mod utils;
pub mod workspace;
#[cfg(feature = "zvec")]
pub mod zvec;
use std::path::PathBuf;

use zg_code::{EngineError, EngineResult};

// Graph persistence is provided by the sibling `zg-graph` crate; the alias
// keeps in-crate paths such as `crate::graph::Direction` working.
pub use zg_graph as graph;

/// Returns the path of the user-level config file.
///
/// # Errors
/// Returns an error when the user home directory cannot be determined.
pub fn global_config_path() -> EngineResult<PathBuf> {
    zg_pattern::selection::global_config_path()
        .ok_or_else(|| EngineError::invalid_argument("Cannot determine user home directory"))
}
