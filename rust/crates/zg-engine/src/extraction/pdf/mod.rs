//! PDF conversion produces transient Markdown plus provenance. Physical pages
//! constrain entity ranges within the recognized Markdown sections.

use crate::{
    EngineError,
    domain::{FileFormat, PdfSourceMap},
};

use super::{ChunkOptions, ExtractedEntity, TextSource};

mod assembly;
mod enhancement;
mod filter;
mod render;
mod service;
mod windows;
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
    windows::extract(source, options)
}

#[cfg(test)]
mod tests;
