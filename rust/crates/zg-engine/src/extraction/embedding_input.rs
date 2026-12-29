//! Builds embedding inputs and reserves chunk space for the metadata prefix.

use std::path::Path;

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
    vector_content_for_fragment_with_path(content, metadata, None, max_chars)
}

#[cfg(test)]
pub(crate) fn vector_content_for_fragment_with_path(
    content: &Content,
    metadata: Option<&EntityMetadata>,
    code_path: Option<&Path>,
    max_chars: Option<usize>,
) -> Vec<Content> {
    vector_content_for_fragment_with_prefix(content, metadata, code_path, None, max_chars)
}

pub(crate) fn vector_content_for_fragment_with_prefix(
    content: &Content,
    metadata: Option<&EntityMetadata>,
    code_path: Option<&Path>,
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
    let metadata_text = vector_metadata_text(metadata, code_path, metadata_budget(max_chars));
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
    chunk_options_for_metadata_with_path(max_chunk_chars, chunk_overlap_chars, metadata, None)
}

pub(super) fn chunk_options_for_metadata_with_path(
    max_chunk_chars: usize,
    chunk_overlap_chars: usize,
    metadata: Option<&EntityMetadata>,
    code_path: Option<&Path>,
) -> (usize, usize) {
    let metadata_text =
        vector_metadata_text(metadata, code_path, metadata_budget(Some(max_chunk_chars)));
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

pub(crate) fn normalized_code_path(path: &Path) -> Option<String> {
    let text = path.to_string_lossy().replace('\\', "/");
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn vector_metadata_text(
    metadata: Option<&EntityMetadata>,
    code_path: Option<&Path>,
    max_chars: Option<usize>,
) -> String {
    let file_line = code_path
        .and_then(normalized_code_path)
        .map(|value| format!("file: {value}"));
    let lines = match metadata {
        Some(EntityMetadata::Code(CodeMetadata {
            symbol_type,
            symbol_name,
            scope,
            signature,
            documentation,
            ..
        })) => vec![
            match (symbol_type, symbol_name) {
                (Some(kind), Some(name)) => Some(format!("symbol: {} {name}", kind.as_str())),
                (Some(kind), None) => Some(format!("symbol: {}", kind.as_str())),
                (None, Some(name)) => Some(format!("symbol: {name}")),
                (None, None) => None,
            },
            file_line,
            scope.as_ref().map(|value| format!("scope: {value}")),
            signature
                .as_ref()
                .map(|value| format!("signature: {}", collapse_whitespace(value))),
            documentation
                .as_ref()
                .map(|value| format!("doc: {}", collapse_whitespace(value))),
        ],
        Some(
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
            }),
        ) => vec![
            heading.as_ref().map(|value| format!("heading: {value}")),
            level.map(|value| format!("heading_level: {value}")),
            scope.as_ref().map(|value| format!("scope: {value}")),
        ],
        None => vec![file_line],
    };

    let text = lines.into_iter().flatten().collect::<Vec<_>>().join("\n");
    if text.is_empty() {
        return text;
    }
    max_chars.map_or(text.clone(), |limit| fit_text_to_chars(&text, limit))
}

fn metadata_budget(max_chars: Option<usize>) -> Option<usize> {
    max_chars.map(|value| value / 4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::SymbolType;

    #[test]
    fn code_path_adds_normalized_file_header_without_affecting_text() {
        let code_meta = EntityMetadata::Code(CodeMetadata {
            symbol_type: Some(SymbolType::Function),
            symbol_name: Some("verify".into()),
            scope: None,
            signature: None,
            documentation: None,
            visibility: None,
            language: None,
            arity: None,
            is_exported: false,
            is_declaration: false,
            is_conditional: false,
            has_rust_path_override: false,
            package: None,
            has_internal_linkage: false,
            declares_type: false,
            alias_of: None,
            object_members: Vec::new(),
            overwritten_by: None,
            exported_as: Vec::new(),
        });
        let with_path = vector_content_for_fragment_with_path(
            &Content::Code("fn verify() {}".into()),
            Some(&code_meta),
            Some(Path::new(r"crates\auth\src\verify.rs")),
            Some(512),
        );
        let Content::Code(rendered) = &with_path[0] else {
            panic!("expected code content");
        };
        assert!(rendered.starts_with("symbol: function verify\nfile: crates/auth/src/verify.rs\n"));

        let metadata_free_code = vector_content_for_fragment_with_path(
            &Content::Code("// fallback body".into()),
            None,
            Some(Path::new(r"crates\auth\src\fallback.rs")),
            Some(512),
        );
        assert_eq!(
            metadata_free_code,
            vec![Content::Code(
                "file: crates/auth/src/fallback.rs\n// fallback body".into()
            )]
        );

        let without_path = vector_content_for_fragment_with_path(
            &Content::Text("plain document".into()),
            None,
            None,
            Some(512),
        );
        assert_eq!(without_path, vec![Content::Text("plain document".into())]);

        let markdown_meta = EntityMetadata::Markdown(MarkdownMetadata {
            heading: Some("Overview".into()),
            level: Some(1),
            scope: None,
        });
        let markdown = vector_content_for_fragment_with_path(
            &Content::Text("markdown body".into()),
            Some(&markdown_meta),
            None,
            Some(512),
        );
        assert_eq!(
            markdown,
            vec![Content::Text(
                "heading: Overview\nheading_level: 1\nmarkdown body".into()
            )]
        );
    }

    #[test]
    fn chunk_options_reserve_space_for_normalized_code_path() {
        let path = Path::new(r"crates\auth\src\verify.rs");
        let max_chars = 128;
        let (content_max, overlap) =
            chunk_options_for_metadata_with_path(max_chars, 20, None, Some(path));
        let expected_prefix = "file: crates/auth/src/verify.rs\n";
        assert_eq!(content_max, max_chars - utf16_len(expected_prefix));
        assert_eq!(overlap, 20);

        let body = "x".repeat(content_max);
        let rendered = vector_content_for_fragment_with_path(
            &Content::Code(body),
            None,
            Some(path),
            Some(max_chars),
        );
        let [Content::Code(rendered)] = rendered.as_slice() else {
            panic!("expected code content");
        };
        assert!(rendered.starts_with(expected_prefix));
        assert_eq!(utf16_len(rendered), max_chars);
    }
}
