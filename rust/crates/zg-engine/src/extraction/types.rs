//! Prepared inputs and indexing options for extraction.

use std::path::Path;

use super::PartitionedGraph;
use crate::EngineError;
use crate::domain::{
    Content, EntityMetadata, EntitySourceMap, FileDerivedStatus, FileFormat, MediaOccurrence,
    Range, WordFieldOrigin,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TextSource<'a> {
    pub relative_path: &'a Path,
    pub formats: &'a [FileFormat],
    pub text: &'a str,
}

pub(super) fn validate_formats(formats: &[FileFormat]) -> Result<(), EngineError> {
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
pub(crate) struct ChunkOptions {
    pub max_chunk_chars: Option<usize>,
    pub chunk_overlap_chars: Option<usize>,
}

/// One retrieval fragment inside an [`ExtractedEntity`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExtractedFragment {
    pub range: Range,
    pub field_origin: Option<WordFieldOrigin>,
    /// Optional retrieval-only prefix prepended during vector embedding (e.g. Word logical table header).
    pub vector_prefix: Option<String>,
}

impl ExtractedFragment {
    pub(crate) const fn from_range(range: Range) -> Self {
        Self {
            range,
            field_origin: None,
            vector_prefix: None,
        }
    }
}

/// One semantic entity with complete source content and its retrieval ranges.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExtractedEntity {
    pub source_range: Range,
    /// Optional provenance over the complete entity text, shared by its fragments.
    pub source_map: Option<EntitySourceMap>,
    pub content: Content,
    pub metadata: Option<EntityMetadata>,
    /// Full content or UTF-8 byte offsets in the owning entity's text.
    pub fragments: Vec<ExtractedFragment>,
}

/// Persisted external blob produced during extraction (written to `.zvec-grep/index/blobs` before publish).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExtractedBlob {
    pub sha256: String,
    pub bytes: Vec<u8>,
}

/// Searchable entities, an optional file-local code graph, and optional decoupled media records.
///
/// Code extraction can collect edges while walking the syntax tree. Indexing
/// assigns entity IDs and assembles the resulting partition into a
/// [`crate::domain::graph::FileGraphResult`] for storage. Document extractors
/// (such as Word) also attach file-level derivation metadata, content-addressed
/// media blobs, and occurrence records that are published alongside entities.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExtractionOutput {
    pub fragments: Vec<ExtractedEntity>,
    pub graph: Option<PartitionedGraph>,
    pub derivation_fingerprint: Option<String>,
    pub derived_status: Option<FileDerivedStatus>,
    pub media_occurrences: Vec<MediaOccurrence>,
    pub media_blobs: Vec<ExtractedBlob>,
}

impl ExtractionOutput {
    pub(crate) fn simple(fragments: Vec<ExtractedEntity>, graph: Option<PartitionedGraph>) -> Self {
        Self {
            fragments,
            graph,
            derivation_fingerprint: None,
            derived_status: None,
            media_occurrences: Vec::new(),
            media_blobs: Vec::new(),
        }
    }
}

#[cfg(test)]
impl ExtractedEntity {
    pub(crate) fn source_range(&self) -> &Range {
        &self.source_range
    }
}
