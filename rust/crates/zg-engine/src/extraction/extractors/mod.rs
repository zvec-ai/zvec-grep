//! Dispatches prepared sources to their format-specific extractors.

pub(super) mod code;
mod image;
mod markdown;
pub(super) mod pdf;
mod plain_text;
pub(super) mod word;

pub(super) use image::extract as extract_image;
pub(crate) use markdown::MAX_SECTION_ENTITY_CHARS;
pub(crate) use pdf::extract as extract_pdf;
pub(crate) use word::extract as extract_word;

use super::{ChunkOptions, ExtractedEntity, ExtractionOutput, TextSource, types::validate_formats};
use crate::{
    EngineError,
    domain::{Content, FileCategory, FileFormat, Range},
};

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
        code::extract(&source, options, collect_graph)?
    } else {
        let fragments = if source.formats.contains(&FileFormat::Markdown) {
            markdown::extract(source.text, options)?
        } else {
            plain_text::extract(source.text, options)?
        };
        ExtractionOutput::simple(fragments, None)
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

pub(super) fn is_code_source(formats: &[FileFormat]) -> bool {
    !FileCategory::Data.matches_any(formats) && FileCategory::Code.matches_any(formats)
}
