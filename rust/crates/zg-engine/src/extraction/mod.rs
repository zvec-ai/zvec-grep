//! Deterministic source extraction used by indexing and direct search.

mod chunking;
mod embedding_input;
mod extractors;
mod preparation;
mod source_map;
#[cfg(test)]
mod tests;
mod types;

pub(crate) use embedding_input::vector_content_for_fragment;
pub(crate) use extractors::code::code_outline;
pub(crate) use extractors::code::graph::{
    FILE_SCOPE_INDEX, PYTHON_NONE_TYPE, PYTHON_UNBOUND_TYPE, PartitionedGraph,
};
pub(crate) use preparation::{
    ExtractionError, ExtractionOperation, ExtractionPort, ExtractionRequest, ExtractionService,
};
pub(crate) use types::{
    ChunkOptions, ExtractedEntity, ExtractedEntityFragment, ExtractionOutput, ImageSource, Source,
    SourceKind, TextSource, source_kind,
};

use crate::EngineError;
use embedding_input::chunk_options_for_metadata;
use types::validate_formats;

#[cfg(test)]
pub(crate) use extractors::code::graph::{Constructs, PendingNameRef, ResolvedNameEdge};
#[cfg(test)]
pub(crate) use extractors::pdf::{PdfExtractionError, PdfExtractionPort, PdfMarkdownSource};
#[cfg(test)]
pub(crate) use tests::{extract_for_indexing, extract_without_graph};
#[cfg(test)]
use tests::{test_content, test_metadata, test_source};

/// Extract entities for direct search, skipping file-local graph collection.
pub(crate) fn extract<'source>(
    source: impl Into<Source<'source>>,
    options: ChunkOptions,
) -> Result<Vec<ExtractedEntity>, EngineError> {
    Ok(extractors::extract(source, options, false)?.fragments)
}
