//! Dispatches prepared sources to their format-specific extractors.

pub(super) mod code;
mod image;
mod markdown;
pub(super) mod pdf;
mod plain_text;

use super::{ChunkOptions, ExtractedEntity, ExtractionOutput, Source, types::has_category};
use crate::{
    EngineError,
    domain::{Content, FileCategory, FileFormat, Range},
};

/// Extract entities for direct search, skipping file-local graph collection.
pub(crate) fn extract<'source>(
    source: impl Into<Source<'source>>,
    options: ChunkOptions,
) -> Result<Vec<ExtractedEntity>, EngineError> {
    Ok(extract_output(source, options, false)?.fragments)
}

pub(super) fn extract_output<'source>(
    source: impl Into<Source<'source>>,
    options: ChunkOptions,
    collect_graph: bool,
) -> Result<ExtractionOutput, EngineError> {
    let source = source.into();
    let source_text = match &source {
        Source::Text(source) => Some(source.text.as_str()),
        Source::Image(_) | Source::Pdf(_) => None,
    };
    let output = match source {
        Source::Pdf(source) => Ok(ExtractionOutput {
            fragments: pdf::extract(source, options)?,
            graph: None,
        }),
        Source::Text(source) if is_code_source(&source.formats) => {
            code::extract(source, options, collect_graph)
        }
        Source::Image(source) => Ok(ExtractionOutput {
            fragments: image::extract(source),
            graph: None,
        }),
        Source::Text(source) if source.formats.contains(&FileFormat::Markdown) => {
            Ok(ExtractionOutput {
                fragments: markdown::extract(source, options)?,
                graph: None,
            })
        }
        Source::Text(source) => Ok(ExtractionOutput {
            fragments: plain_text::extract(source, options)?,
            graph: None,
        }),
    }?;
    if let Some(source_text) = source_text {
        for entity in &output.fragments {
            if let Range::Text(range) = &entity.source_range {
                let original = crate::utils::slice_text(
                    source_text,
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
    }
    Ok(output)
}

pub(super) fn is_code_source(formats: &[FileFormat]) -> bool {
    !has_category(formats, FileCategory::Data) && has_category(formats, FileCategory::Code)
}
