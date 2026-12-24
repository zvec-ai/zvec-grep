//! Symbol-based queries over persisted relationships or on-demand call sites.

use std::path::PathBuf;

pub use super::symbols::{MAX_SYMBOL_CHARS as MAX_RELATIONSHIP_SYMBOL_CHARS, SymbolDefinition};
use super::{native_path, symbols::validate_symbol};

pub use crate::domain::{Direction, GlobRule, GraphEdgeKind};

use serde::{Deserialize, Serialize};

/// Maximum number of exact definitions in a relationship query.
pub const MAX_SYMBOL_MATCHES: usize = 10;
/// Maximum returned edges per matched definition.
pub const MAX_RELATIONSHIP_EDGES: usize = 50;

/// Single-direction calls can also be resolved from source without a graph.
/// Other relationship queries require a graph-enabled index.
/// Each matched definition and its edges are read from one consistent store snapshot.
/// Different matches may reflect different indexing moments; roots changed since selection are skipped.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelationshipOptions {
    /// Workspace location. `None` uses the working directory.
    pub root: Option<PathBuf>,
    /// Pin a single Git revision for callers or callees, bypassing the index.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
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
        if let Some(rev) = &self.revision {
            zg_pattern::revision::validate_revision(rev)?;
        }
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
    /// Present only for on-demand source queries. Indexed responses keep their wire shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_scan: Option<SourceScanInfo>,
    pub matches: Vec<SymbolRelationships>,
    /// No usable exact definition matched; these similarly named definitions carry no edges.
    /// At most five best-effort suggestions, not an exhaustive list of similar symbols.
    pub suggestions: Vec<SymbolDefinition>,
}

/// Scope of an on-demand call query. A complete scan still excludes unresolved calls.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceScanInfo {
    /// Full commit id for a pinned tree, absent for the working directory.
    pub commit: Option<String>,
    /// Candidate files were skipped independently of the result limit.
    pub incomplete: bool,
}
