//! Prepared inputs and indexing options for extraction.

use std::path::Path;

use super::PartitionedGraph;
use crate::EngineError;
use crate::domain::{Content, EntityMetadata, FileFormat, Range};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextSource<'a> {
    pub relative_path: &'a Path,
    pub formats: &'a [FileFormat],
    pub text: &'a str,
}

/// Checks that the format list is non-empty, deduplicated, and unambiguous.
///
/// # Errors
/// Returns an invalid-argument error for an invalid format list.
pub fn validate_formats(formats: &[FileFormat]) -> Result<(), EngineError> {
    if formats.is_empty()
        || (formats.len() > 1 && formats.contains(&FileFormat::Unknown))
        || formats
            .iter()
            .enumerate()
            .any(|(index, format)| formats[..index].contains(format))
    {
        return Err(EngineError::invalid_argument(
            "source formats must be non-empty and unique; unknown must stand alone",
        ));
    }
    Ok(())
}

/// Chunk limits count UTF-16 code units, independently of UTF-8 text storage.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChunkOptions {
    pub max_chunk_chars: Option<usize>,
    pub chunk_overlap_chars: Option<usize>,
}

/// One semantic entity with complete source content and its retrieval ranges.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedEntity {
    pub source_range: Range,
    /// Optional provenance over the complete entity text, shared by its fragments.
    pub source_map: Option<std::sync::Arc<crate::domain::PdfSourceMap>>,
    pub content: Content,
    pub metadata: Option<EntityMetadata>,
    /// Full content or UTF-8 byte offsets in the owning entity's text.
    pub fragments: Vec<Range>,
}

/// Searchable entities and an optional file-local code graph.
///
/// Code extraction can collect edges while walking the syntax tree. Indexing
/// assigns entity IDs and assembles the resulting partition into a
/// [`crate::domain::graph::FileGraphResult`] for storage.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtractionOutput {
    pub fragments: Vec<ExtractedEntity>,
    pub graph: Option<PartitionedGraph>,
}

// Shared with the full engine's extractor tests, which compare entities
// against their source ranges.
#[allow(dead_code)]
impl ExtractedEntity {
    #[must_use]
    pub fn source_range(&self) -> &Range {
        &self.source_range
    }
}
