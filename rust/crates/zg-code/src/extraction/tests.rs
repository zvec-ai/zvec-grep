//! Extraction test helpers for code and plain-text sources.

use super::{ChunkOptions, ExtractedEntity, ExtractionOutput, TextSource, extract_text};
use crate::domain::{Content, EntityMetadata, FileFormat};

pub(crate) fn extract_for_indexing(
    source: TextSource<'_>,
    options: ChunkOptions,
) -> Result<ExtractionOutput, crate::EngineError> {
    extract_text(source, options, true)
}

#[allow(dead_code)]
pub(crate) fn extract_without_graph(
    source: TextSource<'_>,
    options: ChunkOptions,
) -> Result<ExtractionOutput, crate::EngineError> {
    extract_text(source, options, false)
}

pub(crate) fn test_source<'a>(
    formats: &'a [FileFormat],
    relative_path: &'a str,
    text: &'a str,
) -> TextSource<'a> {
    TextSource {
        relative_path: std::path::Path::new(relative_path),
        formats,
        text,
    }
}

pub(crate) fn test_metadata(entity: &ExtractedEntity) -> Option<&EntityMetadata> {
    entity.metadata.as_ref()
}

pub(crate) fn test_content(entity: &ExtractedEntity) -> Content {
    entity.content.clone()
}
