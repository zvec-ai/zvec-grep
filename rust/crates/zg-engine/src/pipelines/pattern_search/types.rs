use std::{path::PathBuf, sync::Arc};

use crate::api::context::result::RgDiagnostics;

pub(crate) use super::matches::PatternMatch;

#[derive(Clone, Debug, Default)]
pub(crate) struct PatternSearchRequest {
    pub signal: Option<tokio_util::sync::CancellationToken>,
    pub root: Option<PathBuf>,
    pub revision: Option<String>,
    /// Filter repository-relative paths before reading Git blobs.
    pub revision_file_filter: Option<fn(&std::path::Path) -> bool>,
    /// Retain selected relative paths even when their contents do not match.
    pub collect_paths: Option<fn(&std::path::Path) -> bool>,
    pub patterns: Vec<String>,
    pub paths: Vec<PathBuf>,
    /// An empty preselected file list means no files, rather than the whole root.
    pub paths_selected: bool,
    pub limit: Option<usize>,
    pub options: ScanOptions,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct ScanOptions {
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
}

/// Only retain the compiled query when this walk found deferred documents.
pub(crate) struct DeferredSources {
    pub paths: Vec<PathBuf>,
    pub plan: Arc<ripgrep::Plan>,
}

pub(crate) struct PatternSearchReply {
    pub root: PathBuf,
    pub revision_tree: Option<Box<zg_pattern::revision::RevisionTree>>,
    pub collected_paths: Vec<PathBuf>,
    pub matches: Vec<PatternMatch>,
    pub deferred: Option<DeferredSources>,
    pub diagnostics: RgDiagnostics,
}
