//! Index construction, indexed search, and direct source search workflows.

pub(crate) mod definitions;
pub(crate) mod direct_search;
pub(crate) mod indexed_search;
pub(crate) mod indexing;
pub(crate) mod path_search;
pub(crate) mod pattern_search;
pub(crate) mod relationships;
pub(crate) mod symbols;

mod document;
mod freshness;
mod fts;
pub(crate) mod read_access;
