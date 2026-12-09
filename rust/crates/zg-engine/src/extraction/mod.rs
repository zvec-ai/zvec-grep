//! Extracts searchable entities and their source locations from file contents.

mod chunking;
mod embedding_input;
mod extractors;
mod preparation;
mod source_map;
#[cfg(test)]
mod tests;
mod types;

// Source classification.
pub(crate) use types::SourceKind;
pub(crate) use types::source_kind;

// File preparation.
pub(crate) use preparation::ExtractionError;
pub(crate) use preparation::ExtractionOperation;
pub(crate) use preparation::ExtractionPort;
pub(crate) use preparation::ExtractionRequest;
pub(crate) use preparation::ExtractionService;

// Extraction inputs and results.
pub(crate) use extractors::extract;
pub(crate) use types::ChunkOptions;
pub(crate) use types::ExtractedEntity;
pub(crate) use types::ExtractedEntityFragment;
pub(crate) use types::ExtractionOutput;
pub(crate) use types::ImageSource;
pub(crate) use types::Source;
pub(crate) use types::TextSource;

// Embedding inputs.
pub(crate) use embedding_input::vector_content_for_fragment;

// Code outlines.
pub(crate) use extractors::code::code_outline;

// File-local graphs and name resolution.
pub(crate) use extractors::code::graph::FILE_SCOPE_INDEX;
pub(crate) use extractors::code::graph::PYTHON_NONE_TYPE;
pub(crate) use extractors::code::graph::PYTHON_UNBOUND_TYPE;
pub(crate) use extractors::code::graph::PartitionedGraph;

// Helpers shared by the format-specific extractors.
use embedding_input::chunk_options_for_metadata;
use types::validate_formats;

// Test support.
#[cfg(test)]
pub(crate) use extractors::code::graph::{Constructs, PendingNameRef, ResolvedNameEdge};
#[cfg(test)]
pub(crate) use extractors::pdf::{PdfExtractionError, PdfExtractionPort, PdfMarkdownSource};
#[cfg(test)]
pub(crate) use tests::{extract_for_indexing, extract_without_graph};
#[cfg(test)]
use tests::{test_content, test_metadata, test_source};
