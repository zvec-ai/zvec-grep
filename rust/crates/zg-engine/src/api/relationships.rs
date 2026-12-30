//! Symbol-based queries over persisted directed relationships.

pub use super::symbols::SymbolDefinition;
pub use zg_store::query::api::{
    Direction, GlobRule, GraphEdgeKind, MAX_RELATIONSHIP_EDGES, MAX_SYMBOL_MATCHES,
    RelationshipEdge, RelationshipOptions, RelationshipResult, SymbolRelationships,
};
pub use zg_store::query::symbol_input::MAX_SYMBOL_CHARS as MAX_RELATIONSHIP_SYMBOL_CHARS;
