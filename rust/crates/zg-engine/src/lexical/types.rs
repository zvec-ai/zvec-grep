use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub(crate) use super::matches::LexicalMatch;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct LexicalSearchRequest {
    #[serde(skip)]
    pub signal: Option<tokio_util::sync::CancellationToken>,
    pub root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub patterns: Vec<String>,
    pub pattern_files: Vec<PathBuf>,
    pub paths: Vec<PathBuf>,
    /// An empty preselected file list means no files, rather than the whole root.
    #[serde(skip)]
    pub paths_selected: bool,
    /// Let the coordinator search extracted sources through an available index.
    #[serde(skip)]
    pub defer_extracted_sources: bool,
    pub limit: Option<usize>,
    pub options: LexicalOptions,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct LexicalOptions {
    pub matching: crate::api::context::options::RgOptions,
    pub hidden: bool,
    pub no_ignore: bool,
    pub follow: bool,
    pub globs: Vec<String>,
    pub insensitive_globs: Vec<String>,
    pub file_types: Vec<String>,
    pub excluded_file_types: Vec<String>,
    pub ignore_files: Vec<PathBuf>,
    pub max_depth: Option<usize>,
    pub max_file_size_bytes: Option<u64>,
    pub modified_after_epoch_ms: Option<u64>,
    pub modified_before_epoch_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct LexicalDiagnostics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_non_utf8_paths: Option<std::num::NonZeroUsize>,
    pub backend: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub ignored_directories: Vec<PathBuf>,
    pub missing_paths: Vec<PathBuf>,
    pub searched_paths: Vec<PathBuf>,
    pub limit: Option<usize>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct LexicalSearchReply {
    pub root: PathBuf,
    pub coverage: LexicalCoverage,
    pub matches: Vec<LexicalMatch>,
    /// Sources deferred to the coordinator for indexed text or raw fallback.
    pub extracted_paths: Vec<PathBuf>,
    pub diagnostics: LexicalDiagnostics,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LexicalCoverage {
    Exhaustive,
    Truncated,
}
