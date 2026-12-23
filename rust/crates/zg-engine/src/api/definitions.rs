//! Exact symbol lookup in an index or in source files.
use std::path::PathBuf;

pub use super::symbols::SymbolDefinition;
use super::symbols::validate_symbol;
pub use crate::domain::GlobRule;
use serde::{Deserialize, Serialize};

/// Default number of source locations returned by a definition lookup.
pub const DEFAULT_DEFINITION_LIMIT: usize = 10;
/// Maximum number of source locations returned by a definition lookup.
pub const MAX_DEFINITION_LIMIT: usize = 50;

/// Controls source output independently of the number of locations.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DefinitionPreview {
    None,
    #[default]
    Short,
    Full,
}

/// Locate exact symbols in the index or, when unindexed, by parsing matching source files.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DefinitionOptions {
    /// Workspace location. `None` uses the working directory.
    pub root: Option<PathBuf>,
    /// Search a single Git commit instead of the index or working files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// Exact name or qualification such as `scope::name`, `scope.name` or `::name`.
    pub symbol: String,
    /// Ordered workspace-relative glob rules.
    pub globs: Vec<GlobRule>,
    /// Maximum number of returned locations.
    pub limit: Option<usize>,
    /// Include bounded snippets, complete entities within budget, or signatures only.
    pub preview: DefinitionPreview,
    /// Maximum workspace lock wait in milliseconds; defaults to 30 seconds.
    pub lock_timeout_ms: Option<u64>,
    /// Runtime-only cooperative cancellation.
    #[serde(skip)]
    pub signal: Option<tokio_util::sync::CancellationToken>,
}

impl DefinitionOptions {
    /// Validate lookup parameters before opening storage or contacting a daemon.
    ///
    /// # Errors
    /// Returns an invalid-argument error for malformed symbols, globs, revisions or limits.
    pub fn validate(&self) -> crate::EngineResult<()> {
        validate_symbol(&self.symbol, &self.globs)?;
        if let Some(revision) = &self.revision {
            zg_pattern::revision::validate_revision(revision)?;
        }
        if self
            .limit
            .is_some_and(|limit| !(1..=MAX_DEFINITION_LIMIT).contains(&limit))
        {
            return Err(crate::EngineError::invalid_argument(format!(
                "definition limit must be between 1 and {MAX_DEFINITION_LIMIT}",
            )));
        }
        Ok(())
    }
}

/// Source from the same entity as the reported location.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DefinitionSource {
    Complete(String),
    /// A prefix ending at a line boundary.
    Truncated(String),
    /// The first line or complete entity exceeded its byte budget.
    Omitted,
}

/// One exact source location, which can be a body or a declaration.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionMatch {
    #[serde(flatten)]
    pub symbol: SymbolDefinition,
    pub declaration: bool,
    pub signature: Option<String>,
    pub source: Option<DefinitionSource>,
}

/// The exact source locations found for a symbol lookup.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionResult {
    pub matches: Vec<DefinitionMatch>,
    /// Locations and source came from the stored snapshot.
    pub indexed: bool,
    /// Full commit ID for Git lookups, even when no definitions matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Whether additional matches were omitted by the limit.
    pub truncated: bool,
    /// The on-demand scan could not inspect every candidate within its budget.
    #[serde(default)]
    pub scan_incomplete: bool,
}
