//! Builds embedding inputs and reserves chunk space for the metadata prefix.

use crate::{
    domain::{CodeMetadata, Content, EntityMetadata, MarkdownMetadata, WordMetadata},
    utils::{collapse_whitespace, take_utf16, utf16_len},
};

#[cfg(test)]
pub(crate) fn vector_content_for_fragment(
    content: &Content,
    metadata: Option<&EntityMetadata>,
    max_chars: Option<usize>,
) -> Vec<Content> {
    vector_content_for_fragment_with_prefix(content, metadata, None, max_chars)
}

pub(crate) fn vector_content_for_fragment_with_prefix(
    content: &Content,
    metadata: Option<&EntityMetadata>,
    fragment_prefix: Option<&str>,
    max_chars: Option<usize>,
) -> Vec<Content> {
    // Visual projections (`Content::Image` / `Content::MediaRef`) MUST stay single-element
    // inputs without `[Text(meta), Image]` fusion per v2.2 §5.3 (Qwen3-VL contract).
    if matches!(content, Content::Image(_) | Content::MediaRef(_)) {
        return vec![content.clone()];
    }

    let mut contents = vec![content.clone()];
    let mut prefix_parts = Vec::new();
    let metadata_text = vector_metadata_text(metadata, metadata_budget(max_chars));
    if !metadata_text.is_empty() {
        prefix_parts.push(metadata_text);
    }
    if let Some(extra) = fragment_prefix
        && !extra.trim().is_empty()
    {
        let extra_budget = metadata_budget(max_chars);
        let fitted = extra_budget.map_or_else(
            || extra.trim().to_owned(),
            |limit| fit_text_to_chars(extra.trim(), limit),
        );
        if !fitted.is_empty() {
            prefix_parts.push(fitted);
        }
    }

    if !prefix_parts.is_empty() {
        let combined_prefix = prefix_parts.join("\n");
        if let Some(Content::Text(text) | Content::Code(text)) = contents.first_mut() {
            *text = format!("{combined_prefix}\n{text}");
        }
    }
    contents
}

pub(super) fn chunk_options_for_metadata(
    max_chunk_chars: usize,
    chunk_overlap_chars: usize,
    metadata: Option<&EntityMetadata>,
) -> (usize, usize) {
    let metadata_text = vector_metadata_text(metadata, metadata_budget(Some(max_chunk_chars)));
    let separator_chars = usize::from(!metadata_text.is_empty());
    let content_max = max_chunk_chars
        .saturating_sub(utf16_len(&metadata_text) + separator_chars)
        .max(1);
    let overlap = chunk_overlap_chars.min(content_max.saturating_sub(1));
    (content_max, overlap)
}

fn fit_text_to_chars(value: &str, max_chars: usize) -> String {
    if utf16_len(value) <= max_chars {
        return value.to_owned();
    }
    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }
    let prefix = take_utf16(value, max_chars - 3).trim_end();
    format!("{prefix}...")
}

fn vector_metadata_text(metadata: Option<&EntityMetadata>, max_chars: Option<usize>) -> String {
    let Some(metadata) = metadata else {
        return String::new();
    };

    let lines = match metadata {
        EntityMetadata::Code(CodeMetadata {
            symbol_type,
            symbol_name,
            scope,
            signature,
            documentation,
            ..
        }) => vec![
            match (symbol_type, symbol_name) {
                (Some(kind), Some(name)) => Some(format!("symbol: {} {name}", kind.as_str())),
                (Some(kind), None) => Some(format!("symbol: {}", kind.as_str())),
                (None, Some(name)) => Some(format!("symbol: {name}")),
                (None, None) => None,
            },
            scope.as_ref().map(|value| format!("scope: {value}")),
            signature
                .as_ref()
                .map(|value| format!("signature: {}", collapse_whitespace(value))),
            documentation
                .as_ref()
                .map(|value| format!("doc: {}", collapse_whitespace(value))),
        ],
        EntityMetadata::Markdown(MarkdownMetadata {
            heading,
            level,
            scope,
        })
        | EntityMetadata::Word(WordMetadata {
            heading,
            level,
            scope,
            ..
        }) => vec![
            heading.as_ref().map(|value| format!("heading: {value}")),
            level.map(|value| format!("heading_level: {value}")),
            scope.as_ref().map(|value| format!("scope: {value}")),
        ],
    };

    let text = lines.into_iter().flatten().collect::<Vec<_>>().join("\n");
    max_chars.map_or(text.clone(), |limit| fit_text_to_chars(&text, limit))
}

fn metadata_budget(max_chars: Option<usize>) -> Option<usize> {
    max_chars.map(|value| value / 4)
}
