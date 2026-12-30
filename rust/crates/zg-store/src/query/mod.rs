//! Symbol-based queries over persisted relationships, shared with zg-lite.
//!
//! Query selection, ranking, and endpoint visibility live here on top of the
//! shared `IndexStore` snapshots. Admission (workspace discovery, locks, read
//! sessions, consent) stays with the callers: the full engine's pipelines
//! layer and zg-lite each implement their own.

pub mod api;
pub mod glob;
pub mod path_filter;
pub mod relationships;
pub mod symbol_input;
pub mod symbols;
