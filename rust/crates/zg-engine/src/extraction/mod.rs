//! Extracts searchable entities and their source locations from file contents.
//!
//! Code and plain-text extraction live in [`zg_code::extraction`]; this module
//! re-exports them and dispatches Markdown, PDF and image sources to the
//! engine-owned extractors.

mod extractors;
pub(crate) mod image;
mod service;
mod source_map;
#[cfg(test)]
mod tests;

// Extraction service.
pub(crate) use service::ExtractionOperation;
pub(crate) use service::ExtractionRequest;
pub(crate) use service::ExtractionService;
pub(crate) use service::Preparation;
pub(crate) use service::preview_fragments;
pub(crate) use service::supports;

// Shared extraction entry points and format-specific budgets.
pub(crate) use extractors::{MAX_SECTION_ENTITY_CHARS, extract};

// Extraction inputs and results.
pub(crate) use zg_code::extraction::{ChunkOptions, ExtractedEntity, ExtractionOutput, TextSource};

// Text chunking shared with the Markdown and PDF extractors.
pub(crate) use zg_code::extraction::chunking;

// Embedding inputs.
#[cfg(test)]
pub(crate) use zg_code::extraction::vector_content_for_fragment;
pub(crate) use zg_code::extraction::{
    chunk_options_for_metadata, normalized_code_path, vector_content_for_fragment_with_path,
};

// Code outlines.
pub(crate) use zg_code::extraction::code_outline;

// File-local graphs and name resolution.
pub(crate) use zg_code::extraction::{
    FILE_SCOPE_INDEX, PYTHON_NONE_TYPE, PYTHON_UNBOUND_TYPE, PartitionedGraph,
};

// Test support.
#[cfg(test)]
pub(crate) use extractors::extract_pdf;
#[cfg(test)]
pub(crate) use extractors::pdf::{PdfExtractionError, PdfExtractionPort, PdfMarkdownSource};
#[cfg(test)]
pub(crate) use tests::{extract_for_indexing, extract_without_graph};
#[cfg(test)]
pub(crate) use tests::{test_content, test_metadata, test_source};
#[cfg(test)]
pub(crate) use zg_code::extraction::{Constructs, PendingNameRef, ResolvedNameEdge};
