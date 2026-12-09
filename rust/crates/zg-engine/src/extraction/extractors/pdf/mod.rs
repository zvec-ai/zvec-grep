//! PDF conversion produces transient Markdown plus provenance. Entity and
//! fragment extraction stays shared with ordinary Markdown documents.

use std::sync::Arc;

use crate::{
    EngineError,
    domain::{Content, FileFormat, PdfSourceMap, PdfSourcePart, Range},
    extraction::{
        ChunkOptions, ExtractedEntity, TextSource,
        source_map::{SegmentSourceMap, SourceMap, SourcePart},
    },
};

use super::markdown;

mod assembly;
mod enhancement;
mod filter;
mod render;
mod service;
#[cfg(test)]
pub(crate) use service::PdfExtractionError;
pub(crate) use service::{PdfExtractionPort, PdfExtractionService};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PdfMarkdownSource {
    pub text: TextSource,
    pub source_map: PdfSourceMap,
    pub warnings: Vec<String>,
}

pub(super) fn extract(
    source: &PdfMarkdownSource,
    options: ChunkOptions,
) -> Result<Vec<ExtractedEntity>, EngineError> {
    if !source.text.formats.contains(&FileFormat::Pdf) {
        return Err(EngineError::invalid_argument(
            "PDF extraction requires a PDF source",
        ));
    }
    if source.text.text.trim().is_empty() && source.source_map.parts.is_empty() {
        return Ok(Vec::new());
    }
    source.source_map.validate(&source.text.text)?;
    let markdown_source = TextSource {
        formats: vec![FileFormat::Markdown],
        ..source.text.clone()
    };
    let mut entities = markdown::extract(&markdown_source, options)?;
    let parts = source
        .source_map
        .parts
        .iter()
        .map(|part| SourcePart {
            text_range: part.range.clone(),
            location: &part.block,
        })
        .collect();
    let segments = SegmentSourceMap::new(&markdown_source.text, parts)?;
    for entity in &mut entities {
        let Range::Text(range) = &entity.source_range else {
            return Err(EngineError::internal(
                "Markdown entity has no text coordinates",
            ));
        };
        let Content::Text(text) = &entity.content else {
            return Err(EngineError::internal(
                "Markdown entity has non-text content",
            ));
        };
        // Select the entity and rebase its source parts to entity-local offsets.
        let selected = segments.map_range(range.start_byte_offset()..range.end_byte_offset())?;
        let map = PdfSourceMap {
            markdown_start: source.source_map.markdown_start + selected.text_range().start,
            text_len: selected.text().len(),
            parts: selected
                .parts()
                .iter()
                .map(|part| PdfSourcePart {
                    range: part.text_range.clone(),
                    block: part.location.clone(),
                })
                .collect(),
        };
        map.validate(text)?;
        entity.source_range = Range::Pdf(map.locate(0..text.len())?.into());
        entity.source_map = Some(Arc::new(map));
    }
    Ok(entities)
}

#[cfg(test)]
mod tests;
