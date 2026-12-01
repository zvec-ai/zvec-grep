//! Prepared inputs and indexing options for extraction.

use super::graph::PartitionedGraph;
use crate::domain::{Content, EntityMetadata, FileFormat, ImageContent, Range, SourcePath};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TextSource {
    pub relative_path: SourcePath,
    pub formats: Vec<FileFormat>,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ImageSource {
    pub content: ImageContent,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum SourceKind {
    Text,
    Pdf,
    Image(FileFormat),
}

pub(crate) enum Source<'source> {
    Text(&'source TextSource),
    Image(&'source ImageSource),
    Pdf(&'source super::pdf::PdfMarkdownSource),
}

impl<'source> From<&'source super::pdf::PdfMarkdownSource> for Source<'source> {
    fn from(source: &'source super::pdf::PdfMarkdownSource) -> Self {
        Self::Pdf(source)
    }
}

impl<'source> From<&'source TextSource> for Source<'source> {
    fn from(source: &'source TextSource) -> Self {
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
    /// Source selectors for a discontiguous code chunk. Its representative
    /// source span is also available through the ordinary entity-relative range.
    pub projection: Option<Box<crate::domain::CodeProjection>>,
    pub range: Range,
}

/// Per-source extraction result: search fragments plus an optional code graph.
///
/// The graph is produced by the code path once the walk-time edge collection
/// and file-local partition are implemented; every other source kind returns
/// `None`. The partitioned graph is assembled into the persistence-ready
/// [`crate::domain::graph::FileGraphResult`] by the indexing pipeline, which
/// owns entity-ID minting.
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
