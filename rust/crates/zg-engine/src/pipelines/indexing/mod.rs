//! Workspace discovery, extraction, embedding, and storage orchestration.

use crate::{
    domain::{FileCategory, FileFormat},
    extraction,
};

pub(crate) mod embedding_policy;
pub(crate) mod graph_resolver;
mod input_budget;
mod model_progress;
pub(crate) mod pipeline;
pub(crate) mod service;
pub(crate) mod setup;

// Shared write-path helpers (binding, graph assembly, FTS, storage seam)
// live in zg-store::indexing and stay reachable under their engine paths.
pub(crate) use zg_store::indexing::{bind, fts, graph_assembly, storage};

#[cfg(test)]
mod resolution_tests;

fn supports_text_indexing(formats: &[FileFormat]) -> bool {
    !FileCategory::Image.matches_any(formats) && extraction::supports(formats)
}
