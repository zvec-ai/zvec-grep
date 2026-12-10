//! Prepared inputs and indexing options for extraction.

use std::path::Path;

use super::{PartitionedGraph, extractors::pdf::PdfMarkdownSource};
use crate::EngineError;
use crate::domain::{Content, EntityMetadata, FileFormat, ImageContent, Range};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TextSource<'a> {
    pub relative_path: &'a Path,
    pub formats: &'a [FileFormat],
    pub text: &'a str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ImageSource {
    pub content: ImageContent,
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

pub(crate) enum Source<'source> {
    Text(TextSource<'source>),
    Image(&'source ImageSource),
    Pdf(&'source PdfMarkdownSource),
}

impl<'source> From<&'source PdfMarkdownSource> for Source<'source> {
    fn from(source: &'source PdfMarkdownSource) -> Self {
        Self::Pdf(source)
    }
}

impl<'source> From<TextSource<'source>> for Source<'source> {
    fn from(source: TextSource<'source>) -> Self {
        Self::Text(source)
    }
}

impl<'source> From<&'source ImageSource> for Source<'source> {
    fn from(source: &'source ImageSource) -> Self {
        Self::Image(source)
    }
}

/// Chunk limits count UTF-16 code units, independently of UTF-8 text storage.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ChunkOptions {
    pub max_chunk_chars: Option<usize>,
    pub chunk_overlap_chars: Option<usize>,
}

/// One semantic entity with complete source content and its retrieval ranges.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExtractedEntity {
    pub index: usize,
    pub source_range: Range,
    /// Optional provenance over the complete entity text, shared by its fragments.
    pub source_map: Option<std::sync::Arc<crate::domain::PdfSourceMap>>,
    pub content: Content,
    pub metadata: Option<EntityMetadata>,
    pub fragments: Vec<ExtractedEntityFragment>,
}

/// Full content or UTF-8 byte offsets in the owning entity's text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExtractedEntityFragment {
    pub range: Range,
}

/// Searchable entities and an optional file-local code graph.
///
/// Code extraction can collect edges while walking the syntax tree. Indexing
/// assigns entity IDs and assembles the resulting partition into a
/// [`crate::domain::graph::FileGraphResult`] for storage.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExtractionOutput {
    pub fragments: Vec<ExtractedEntity>,
    pub graph: Option<PartitionedGraph>,
}

#[cfg(test)]
impl ExtractedEntity {
    pub(crate) fn index(&self) -> usize {
        self.index
    }
    pub(crate) fn source_range(&self) -> &Range {
        &self.source_range
    }
}
