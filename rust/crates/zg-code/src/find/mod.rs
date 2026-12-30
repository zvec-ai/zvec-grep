//! Exact symbol lookup in source files, without an index or storage.

mod definitions;
mod lookup;
pub mod native_path;
pub mod preview;
mod rust_modules;
mod symbols;

pub use definitions::{
    DEFAULT_DEFINITION_LIMIT, DefinitionMatch, DefinitionOptions, DefinitionPreview,
    DefinitionRank, DefinitionResult, DefinitionSource, MAX_DEFINITION_LIMIT, definition_rank,
    matches_relative_cpp, matches_scope, search_definitions,
};
pub use lookup::{
    MAX_SYMBOL_CHARS, compare_symbols, describe_symbol, dotted_symbol, lexical_scope, split_symbol,
    validate_symbol,
};
pub use preview::{apply_budget, capture};
pub use rust_modules::{enclosing_module, file_module, is_crate_root};
pub use symbols::SymbolDefinition;
