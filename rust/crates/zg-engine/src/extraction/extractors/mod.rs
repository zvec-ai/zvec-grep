//! Dispatches prepared sources to their format-specific extractors.
//!
//! Code and plain-text extraction are shared through [`zg_code::extraction`];
//! this module keeps the engine-owned Markdown, PDF and image extractors and
//! selects between them.

mod image;
mod markdown;
pub(super) mod pdf;

pub(super) use image::extract as extract_image;
pub(crate) use markdown::MAX_SECTION_ENTITY_CHARS;
pub(crate) use pdf::extract as extract_pdf;

use super::{ChunkOptions, ExtractedEntity, ExtractionOutput, TextSource};
use crate::{
    EngineError,
    domain::{Content, FileFormat, Range},
};
pub(super) use zg_code::extraction::is_code_source;
use zg_code::extraction::validate_formats;

/// Extract entities for direct search, skipping file-local graph collection.
pub(crate) fn extract(
    source: TextSource<'_>,
    options: ChunkOptions,
) -> Result<Vec<ExtractedEntity>, EngineError> {
    Ok(extract_text(source, options, false)?.fragments)
}

pub(super) fn extract_text(
    source: TextSource<'_>,
    options: ChunkOptions,
    collect_graph: bool,
) -> Result<ExtractionOutput, EngineError> {
    validate_formats(source.formats)?;
    let output = if is_code_source(source.formats) {
        zg_code::extraction::code::extract(&source, options, collect_graph)?
    } else if source.formats.contains(&FileFormat::Markdown) {
        ExtractionOutput {
            fragments: markdown::extract(source.text, options)?,
            graph: None,
        }
    } else {
        ExtractionOutput {
            fragments: zg_code::extraction::plain_text::extract(source.text, options)?,
            graph: None,
        }
    };
    for entity in &output.fragments {
        if let Range::Text(range) = &entity.source_range {
            let original = crate::utils::slice_text(
                source.text,
                range.start_byte_offset(),
                range.end_byte_offset(),
            )?;
            if !matches!(&entity.content, Content::Text(content) | Content::Code(content) if content == original)
            {
                return Err(EngineError::internal(
                    "entity content differs from its source range",
                ));
            }
        }
    }
    Ok(output)
}
