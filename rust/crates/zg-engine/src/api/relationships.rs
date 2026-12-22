//! Symbol-based queries over persisted directed relationships.

use std::path::{Path, PathBuf};

use super::native_path;

pub use crate::domain::{Direction, GlobRule, GraphEdgeKind};

use serde::{Deserialize, Serialize};

/// Maximum number of exact definitions in a relationship query.
pub const MAX_SYMBOL_MATCHES: usize = 10;
/// Maximum returned edges per matched definition.
pub const MAX_RELATIONSHIP_EDGES: usize = 50;
/// Maximum length of a relationship symbol query in characters.
pub const MAX_RELATIONSHIP_SYMBOL_CHARS: usize = 1024;

/// Reads an existing workspace index without loading models or refreshing it.
/// Requires a workspace indexed with [`crate::api::index::IndexOptions::graph_indexing`].
/// Each matched definition and its edges are read from one consistent store snapshot.
/// Different matches may reflect different indexing moments; roots changed since selection are skipped.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelationshipOptions {
    /// Workspace location. `None` uses the working directory.
    pub root: Option<PathBuf>,
    /// Symbol name, optionally qualified as `scope::name` or `scope.name`.
    /// `::name` selects only top-level definitions; plain `name` matches any scope.
    /// Literal symbol names take precedence over dotted qualification.
    /// A trailing dot is part of the literal name.
    /// Absolute qualified paths such as `::ns::name` are equivalent to `ns::name`.
    /// Missing or unrepresentable exact definitions may return similarly named suggestions without edges.
    /// Queries exceeding [`MAX_SYMBOL_MATCHES`] indexed definitions fail; narrow the scope or use `globs`.
    pub symbol: String,
    /// Edge types to include. `None` selects all types; an empty list selects none.
    /// `callers` and `callees` always override this with `Calls`.
    pub kinds: Option<Vec<GraphEdgeKind>>,
    /// Ordered workspace-relative glob rules, using the same semantics as indexed search.
    /// Filter definitions and suggestions; edge source files remain unrestricted.
    pub globs: Vec<GlobRule>,
    /// Maximum returned edges per matched symbol; defaults to 20, capped at [`MAX_RELATIONSHIP_EDGES`].
    pub limit: Option<usize>,
    /// Maximum workspace lock wait in milliseconds; defaults to 30 seconds.
    pub lock_timeout_ms: Option<u64>,
    /// Runtime-only cooperative cancellation.
    #[serde(skip)]
    pub signal: Option<tokio_util::sync::CancellationToken>,
}

impl RelationshipOptions {
    /// Validate query parameters before opening storage or contacting a daemon.
    ///
    /// # Errors
    /// Returns an invalid-argument error for an empty/overlong symbol, invalid glob, or out-of-range limit.
    pub fn validate(&self) -> crate::EngineResult<()> {
        validate_symbol(&self.symbol, &self.globs)?;
        if self.limit == Some(0) {
            return Err(crate::EngineError::invalid_argument(
                "relationship limit must be positive",
            ));
        }
        if self
            .limit
            .is_some_and(|limit| limit > MAX_RELATIONSHIP_EDGES)
        {
            return Err(crate::EngineError::invalid_argument(format!(
                "relationship limit must not exceed {MAX_RELATIONSHIP_EDGES}",
            )));
        }
        Ok(())
    }
}

/// Default number of source locations returned by a definition lookup.
pub const DEFAULT_DEFINITION_LIMIT: usize = 10;
/// Maximum number of source locations returned by a definition lookup.
pub const MAX_DEFINITION_LIMIT: usize = 50;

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
        validate_symbol(&self.symbol, &self.globs)?;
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

fn validate_symbol(symbol: &str, globs: &[GlobRule]) -> crate::EngineResult<()> {
    let symbol = symbol.trim();
    if symbol.is_empty() || symbol.chars().count() > MAX_RELATIONSHIP_SYMBOL_CHARS {
        return Err(crate::EngineError::invalid_argument(format!(
            "symbol must contain between 1 and {MAX_RELATIONSHIP_SYMBOL_CHARS} characters",
        )));
    }
    if symbol.ends_with("::") {
        return Err(crate::EngineError::invalid_argument(
            "expected a symbol name after '::', e.g. 'Foo::bar'",
        ));
    }
    crate::file_selection::GlobMatcher::new(Path::new(""), globs)?;
    Ok(())
}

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

/// One exact source location, which can be a body or a declaration.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionMatch {
    #[serde(flatten)]
    pub symbol: SymbolDefinition,
    pub declaration: bool,
    pub signature: Option<String>,
}

/// The exact source locations found for a symbol lookup.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionResult {
    pub matches: Vec<DefinitionMatch>,
    /// Whether additional matches were omitted by the limit.
    pub truncated: bool,
    /// The on-demand scan could not inspect every candidate within its budget.
    #[serde(default)]
    pub scan_incomplete: bool,
}

/// One resolved edge. `symbol` describes the opposite endpoint when available.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelationshipEdge {
    pub kind: GraphEdgeKind,
    /// Direction relative to the matched definition; self-loops are `Both`.
    pub direction: Direction,
    /// Workspace-relative source endpoint file, even without symbol metadata.
    #[serde(with = "native_path")]
    pub file_path: PathBuf,
    pub symbol: Option<SymbolDefinition>,
    /// One-based source location of the relationship, when available.
    pub line: Option<usize>,
    /// Zero-based byte column.
    pub column: Option<usize>,
}

/// One matched definition and its resolved edges, preserving distinct source locations.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolRelationships {
    #[serde(flatten)]
    pub symbol: SymbolDefinition,
    /// Whether additional visible edges were omitted by the per-symbol limit.
    pub truncated: bool,
    pub edges: Vec<RelationshipEdge>,
}

/// Exact relationship matches, or suggestions to retry when no definition matched.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelationshipResult {
    pub matches: Vec<SymbolRelationships>,
    /// No usable exact definition matched; these similarly named definitions carry no edges.
    /// At most five best-effort suggestions, not an exhaustive list of similar symbols.
    pub suggestions: Vec<SymbolDefinition>,
}
