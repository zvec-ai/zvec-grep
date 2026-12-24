//! Workspace discovery, extraction, embedding, and storage orchestration.

use crate::{
    domain::{FileCategory, FileFormat},
    extraction,
};

pub(crate) mod embedding_policy;
mod fts;
mod graph_assembly;
pub(crate) mod graph_resolver;
mod input_budget;
mod model_progress;
pub(crate) mod pipeline;
mod preprocessor;
pub(crate) mod service;
pub(crate) mod setup;
pub(crate) mod storage;

#[cfg(test)]
mod resolution_tests;

fn supports_text_indexing(path: &std::path::Path, formats: &[FileFormat]) -> bool {
    !FileCategory::Image.matches_any(formats) && extraction::supports_path(path, formats)
}
