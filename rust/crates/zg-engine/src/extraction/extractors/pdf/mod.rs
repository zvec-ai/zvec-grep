//! PDF conversion produces transient Markdown plus provenance. Physical pages
//! constrain entity ranges within the recognized Markdown sections.

use crate::{
    EngineError,
    domain::{PdfSourceMap, PdfSourcePart},
    extraction::{
        ChunkOptions, ExtractedEntity,
        source_map::{SegmentSourceMap, SourceMap, SourcePart},
    },
};

mod assembly;
mod enhancement;
mod filter;
mod render;
mod service;
mod windows;
pub(in crate::extraction) use render::native_text;
pub(crate) use service::{PdfExtractionError, PdfExtractionPort, PdfExtractionService};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PdfMarkdownSource {
    pub text: String,
    pub source_map: PdfSourceMap,
    pub warnings: Vec<String>,
}

pub(crate) fn extract(
    source: &PdfMarkdownSource,
    options: ChunkOptions,
) -> Result<Vec<ExtractedEntity>, EngineError> {
    if source.text.trim().is_empty() && source.source_map.parts.is_empty() {
        return Ok(Vec::new());
    }
    source.source_map.validate(&source.text)?;
    windows::extract(source, options)
}

impl PdfMarkdownSource {
    fn entity_map(&self, range: std::ops::Range<usize>) -> Result<PdfSourceMap, EngineError> {
        // Limit the segment scan to blocks touching this window. The segment
        // map clips boundary blocks and rebases their offsets to the entity.
        let parts = self
            .source_map
            .parts_in(range.clone())
            .iter()
            .map(|part| SourcePart {
                text_range: part.range.clone(),
                location: &part.block,
            })
            .collect();
        let selected = SegmentSourceMap::new(&self.text, parts)?.map_range(range)?;
        let map = PdfSourceMap {
            markdown_start: self.source_map.markdown_start + selected.text_range().start,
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
        map.validate(selected.text())?;
        Ok(map)
    }
}

#[cfg(test)]
mod tests;
