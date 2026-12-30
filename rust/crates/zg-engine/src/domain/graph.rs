//! Graph records after the indexer binds parser-local ordinals to fragment IDs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{EdgeProvenance, GraphEdgeKind, PreprocessorDirective, SymbolType, TextRange};

/// An edge with a bound source and target.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct FileEdge {
    pub kind: GraphEdgeKind,
    pub source: String,
    pub target: String,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub provenance: EdgeProvenance,
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// Status of a persisted pending reference.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingRefStatus {
    Pending,
    Resolved,
    Failed,
}

/// A reference that could not be resolved within its own file.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PendingRef {
    pub owner_id: String,
    pub ref_name: String,
    pub receiver_name: Option<String>,
    pub ref_kind: GraphEdgeKind,
    pub arity: Option<usize>,
    pub line: usize,
    pub column: usize,
    pub status: PendingRefStatus,
    pub metadata: BTreeMap<String, serde_json::Value>,
}

/// A graph node derived from an indexed entity fragment.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileGraphNode {
    pub id: String,
    pub kind: SymbolType,
    pub name: Option<String>,
    /// `scope::name` breadcrumb joined with `::`, or the bare name.
    pub qualified_name: String,
    /// Extent of the entity in its source, absent when the entity carries no
    /// text range (a whole-file or byte-only range has no coordinates).
    pub range: Option<TextRange>,
    pub signature: Option<String>,
    pub doc: Option<String>,
    pub arity: Option<usize>,
    pub visibility: Option<String>,
    pub is_exported: bool,
    /// Pure declaration without a body (C/C++ prototypes, in-class member
    /// declarations); definitions shadow them in name-based binding.
    pub is_declaration: bool,
}

/// Per-file graph ready for persistence.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct FileGraphResult {
    pub nodes: Vec<FileGraphNode>,
    pub edges: Vec<FileEdge>,
    pub pending_refs: Vec<PendingRef>,
    /// C/C++ preprocessor directives in source order, empty for every other
    /// language. The resolver replays them to learn which names a translation
    /// unit had already spelled as macros at a given line.
    pub directives: Vec<PreprocessorDirective>,
}
