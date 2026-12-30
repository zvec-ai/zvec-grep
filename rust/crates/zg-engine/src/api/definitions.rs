//! Exact symbol lookup in an index or in source files.
use std::path::PathBuf;

pub use super::symbols::SymbolDefinition;
pub use crate::domain::GlobRule;
use serde::{Deserialize, Serialize};

pub use zg_code::find::{
    DEFAULT_DEFINITION_LIMIT, DefinitionMatch, DefinitionPreview, DefinitionResult,
    DefinitionSource, MAX_DEFINITION_LIMIT,
};

/// Locate exact symbols in the index or, when unindexed, by parsing matching source files.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DefinitionOptions {
    /// Workspace location. `None` uses the working directory.
    pub root: Option<PathBuf>,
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
    /// Returns an invalid-argument error for malformed symbols, globs or limits.
    pub fn validate(&self) -> crate::EngineResult<()> {
        self.lookup_options().validate()
    }

    /// The engine-independent options consumed by the shared source scan.
    pub(crate) fn lookup_options(&self) -> zg_code::find::DefinitionOptions {
        zg_code::find::DefinitionOptions {
            symbol: self.symbol.clone(),
            globs: self.globs.clone(),
            limit: self.limit,
            preview: self.preview,
        }
    }
}
