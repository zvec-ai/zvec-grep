//! Extracts searchable entities and their source locations from file contents.
//!
//! This crate owns code and plain-text extraction. The full engine additionally
//! extracts Markdown, PDF and image sources; its dispatcher selects this
//! extraction for code sources and its own extractors otherwise.

pub mod chunking;
pub mod code;
mod embedding_input;
pub mod plain_text;
mod types;

// Extraction inputs and results.
pub use types::{ChunkOptions, ExtractedEntity, ExtractionOutput, TextSource};
// Shared format validation for the engine's extractor dispatch.
pub use types::validate_formats;

// Embedding inputs.
pub use embedding_input::{
    chunk_options_for_metadata, chunk_options_for_metadata_with_path, normalized_code_path,
    vector_content_for_fragment, vector_content_for_fragment_with_path,
};

// Code outlines and file modules.
pub use code::{code_outline, rust_file_modules, supports_symbol_extraction};

// File-local graphs and name resolution.
pub use code::graph::{
    Constructs, FILE_SCOPE_INDEX, PendingNameRef, PYTHON_NONE_TYPE, PYTHON_UNBOUND_TYPE,
    PartitionedGraph, ResolvedNameEdge,
};

use crate::{EngineError, utils::slice_text};
use crate::domain::{Content, FileCategory, FileFormat, Range};

/// Extract entities for direct search, skipping file-local graph collection.
///
/// # Errors
/// Returns an error when the formats are invalid or extraction fails.
pub fn extract(
    source: TextSource<'_>,
    options: ChunkOptions,
) -> Result<Vec<ExtractedEntity>, EngineError> {
    Ok(extract_text(source, options, false)?.fragments)
}

/// Extracts entities, optionally collecting the file-local graph.
///
/// # Errors
/// Returns an error when the formats are invalid or extraction fails.
pub fn extract_text(
    source: TextSource<'_>,
    options: ChunkOptions,
    collect_graph: bool,
) -> Result<ExtractionOutput, EngineError> {
    types::validate_formats(source.formats)?;
    let output = if is_code_source(source.formats) {
        code::extract(&source, options, collect_graph)?
    } else {
        // Markdown, PDF and image sources are extracted by the full engine.
        ExtractionOutput {
            fragments: plain_text::extract(source.text, options)?,
            graph: None,
        }
    };
    for entity in &output.fragments {
        if let Range::Text(range) = &entity.source_range {
            let original = slice_text(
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

#[must_use]
pub fn is_code_source(formats: &[FileFormat]) -> bool {
    !FileCategory::Data.matches_any(formats) && FileCategory::Code.matches_any(formats)
}

#[cfg(test)]
mod tests;

// Test support for code and plain-text extraction.
#[cfg(test)]
pub(crate) use tests::{
    extract_for_indexing, extract_without_graph, test_content, test_metadata, test_source,
};
