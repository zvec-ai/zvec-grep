//! Extracts searchable entities and their source locations from file contents.

mod chunking;
mod embedding_input;
mod extractors;
mod sectioning;
mod service;
mod source_map;
#[cfg(test)]
mod tests;
mod types;

// Extraction service.
pub(crate) use service::ExtractionOperation;
pub(crate) use service::ExtractionRequest;
pub(crate) use service::ExtractionService;
pub(crate) use service::PrepareOutcome;
#[cfg(test)]
pub(crate) use service::supports;
pub(crate) use service::supports_path;

// Extraction inputs and results.
pub(crate) use extractors::extract;
#[cfg(test)]
pub(crate) use extractors::word::{
    WordExtractionPort, WordExtractionService, WordPrepareOutcome,
};
pub(crate) use extractors::word::bind_occurrence_section_ids;
pub(crate) use types::ChunkOptions;
pub(crate) use types::ExtractedBlob;
pub(crate) use types::ExtractedEntity;
pub(crate) use types::ExtractedFragment;
pub(crate) use types::ExtractionOutput;
pub(crate) use types::TextSource;

// Embedding inputs.
#[cfg(test)]
pub(crate) use embedding_input::vector_content_for_fragment;
pub(crate) use embedding_input::vector_content_for_fragment_with_prefix;

// Code outlines.
pub(crate) use extractors::code::code_outline;

// File-local graphs and name resolution.
pub(crate) use extractors::code::graph::FILE_SCOPE_INDEX;
pub(crate) use extractors::code::graph::PYTHON_NONE_TYPE;
pub(crate) use extractors::code::graph::PYTHON_UNBOUND_TYPE;
pub(crate) use extractors::code::graph::PartitionedGraph;

// Helpers shared by the format-specific extractors.
use embedding_input::chunk_options_for_metadata;

// Test support.
#[cfg(test)]
pub(crate) use extractors::code::graph::{Constructs, PendingNameRef, ResolvedNameEdge};
#[cfg(test)]
pub(crate) use extractors::extract_pdf;
#[cfg(test)]
pub(crate) use extractors::extract_word;
#[cfg(test)]
pub(crate) use extractors::word::{
    WordPaginationResult, WordPaginatorPort, WordPreparedSource, align_document_with_page_texts,
};
#[cfg(test)]
pub(crate) use extractors::pdf::{PdfExtractionError, PdfExtractionPort, PdfMarkdownSource};
#[cfg(test)]
pub(crate) use tests::{extract_for_indexing, extract_without_graph};
#[cfg(test)]
use tests::{test_content, test_metadata, test_source};
