//! Refine extraction ranges before fragment IDs and projections are assigned.

use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::{
    EngineError,
    domain::{ByteRange, Content, ContentKind, Range, content_has_value},
    extraction::{ExtractedEntity, vector_metadata_text},
    models::{IndexChunker, ModelError},
    utils::slice_text,
};

pub(super) fn is_indexable(entity: &ExtractedEntity) -> bool {
    content_has_value(&entity.content) && !entity.fragments.is_empty()
}

/// Keep entity content, source offsets, graph ordinals and PDF maps intact.
/// Limits follow the same flattened fragment order as the storage projections.
pub(super) fn refine(
    entities: &mut [ExtractedEntity],
    relative_path: &Path,
    chunker: &dyn IndexChunker,
    max_chars: Option<usize>,
    signal: Option<&CancellationToken>,
) -> Result<Vec<usize>, EngineError> {
    let mut limits = Vec::new();
    for entity in entities.iter_mut().filter(|entity| is_indexable(entity)) {
        let (Content::Text(text) | Content::Code(text)) = &entity.content else {
            return Err(EngineError::unsupported(
                "Token chunking requires text or code",
            ));
        };
        let code_path = (entity.content.kind() == ContentKind::Code).then_some(relative_path);
        let mut prefix = vector_metadata_text(entity.metadata.as_ref(), code_path, max_chars);
        if !prefix.is_empty() {
            prefix.push('\n');
        }
        for original in std::mem::take(&mut entity.fragments) {
            let (base, body) = match original {
                Range::Full => (0, text.as_str()),
                Range::Byte(range) => {
                    let start = usize::try_from(range.start_offset()).map_err(|_| {
                        EngineError::invalid_argument("fragment start exceeds platform limits")
                    })?;
                    let end = usize::try_from(range.end_offset()).map_err(|_| {
                        EngineError::invalid_argument("fragment end exceeds platform limits")
                    })?;
                    (range.start_offset(), slice_text(text, start, end)?)
                }
                _ => {
                    return Err(EngineError::invalid_argument(
                        "Expected an entity-relative fragment",
                    ));
                }
            };
            let pieces = chunker
                .split(&prefix, body, signal)
                .map_err(ModelError::into_engine_error)?;
            if pieces.is_empty() {
                return Err(EngineError::internal(
                    "Missing token chunks for indexed text",
                ));
            }
            for (bytes, tokens) in pieces {
                // Splitting a long run of whitespace can yield an input
                // rejected by embedding validation. Keep it in the source.
                if slice_text(body, bytes.start, bytes.end)?.trim().is_empty() {
                    continue;
                }
                if tokens == 0 || tokens > chunker.max_padded_tokens() {
                    return Err(EngineError::internal(
                        "Token chunk exceeds the batch budget",
                    ));
                }
                let range = if bytes == (0..body.len()) {
                    original.clone()
                } else {
                    Range::Byte(ByteRange::new(
                        base + bytes.start as u64,
                        base + bytes.end as u64,
                    )?)
                };
                entity.fragments.push(range);
                limits.push(chunker.max_padded_tokens() / tokens);
            }
        }
    }
    Ok(limits)
}
