//! Compile path globs into storage predicates only when they preserve file-selection semantics.

pub use zg_store::query::path_filter::{all, any, negate, resolve_glob_filter};

// Compile checks are asserted only by the indexed-search pipeline tests.
#[cfg(test)]
pub use zg_store::query::path_filter::compile_path_filter;
