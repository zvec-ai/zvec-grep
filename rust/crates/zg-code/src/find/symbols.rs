//! Symbol source locations in workspace-relative coordinates.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use super::native_path;

/// A definition in workspace-relative source coordinates.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolDefinition {
    pub name: String,
    #[serde(with = "native_path")]
    pub file_path: PathBuf,
    pub start_line: usize,
    pub end_line: usize,
}
