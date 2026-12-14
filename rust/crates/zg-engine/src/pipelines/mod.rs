//! Index construction, indexed search, and direct source search workflows.

pub(crate) mod direct_search;
pub(crate) mod indexed_search;
pub(crate) mod indexing;
pub(crate) mod path_search;
pub(crate) mod relationships;

mod freshness;
pub(crate) mod read_access;
