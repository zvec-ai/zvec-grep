use tree_sitter::Node;

use super::{
    CodeMetadata, Content, EntityMetadata, ExtractedEntity, Range, SymbolType, TextRange,
    TextSource, chunk_options_for_metadata, python_chunks::container_fragments, text,
    text_fragments,
};
use crate::{domain::Language, utils::utf16_len};

pub(super) fn append_module_variables(
    root: Node<'_>,
    source: &TextSource,
    max_chars: usize,
    overlap_chars: usize,
    output: &mut Vec<ExtractedEntity>,
) {
    for statement in root.named_children(&mut root.walk()) {
        if statement.kind() != "expression_statement" {
            continue;
        }
        let mut next = statement.named_child(0);
        while let Some(assignment) = next.filter(|node| node.kind() == "assignment") {
            let Some(target) = assignment.child_by_field_name("left") else {
                break;
            };
            append_binding(
                target,
                Some(assignment),
                source,
                max_chars,
                overlap_chars,
                output,
            );
            // In a = b = value, only b owns the initializer's source.
            next = assignment.child_by_field_name("right");
        }
    }
}

fn append_binding(
    target: Node<'_>,
    assignment: Option<Node<'_>>,
    source: &TextSource,
    max_chars: usize,
    overlap_chars: usize,
    output: &mut Vec<ExtractedEntity>,
) {
    match target.kind() {
        "identifier" if !target.is_missing() => {}
        "pattern_list" | "tuple_pattern" | "list_pattern" | "list_splat_pattern" => {
            // An unpacked name does not own the source of the whole right-hand side.
            for child in target.named_children(&mut target.walk()) {
                append_binding(child, None, source, max_chars, overlap_chars, output);
            }
            return;
        }
        _ => return,
    }

    let bytes = source.text.as_bytes();
    let metadata = EntityMetadata::Code(CodeMetadata {
        symbol_type: Some(SymbolType::Value),
        symbol_name: Some(text(target, bytes).to_owned()),
        language: Some(Language::Python),
        is_exported: true,
        ..CodeMetadata::default()
    });
    let (max_chars, overlap_chars) =
        chunk_options_for_metadata(max_chars, overlap_chars, Some(&metadata));
    let value = assignment
        .and_then(|node| node.child_by_field_name("right"))
        .map(unparenthesized);
    let container = value.filter(|node| {
        matches!(
            node.kind(),
            "dictionary" | "list" | "set" | "tuple" | "expression_list"
        )
    });
    let end = assignment
        .filter(|&owner| {
            container.is_some()
                || value.is_some_and(|node| keep_scalar(node, owner, bytes, max_chars))
        })
        .unwrap_or(target);
    let range = TextRange::from_coordinates(
        target.start_byte(),
        end.end_byte(),
        target.start_position().row + 1,
        end.end_position().row + 1,
        target.start_position().column,
        end.end_position().column,
    )
    .expect("parser coordinates refer to source text");
    let content = &source.text[target.start_byte()..end.end_byte()];
    let fragments = match container {
        Some(container) => container_fragments(
            &source.text,
            container,
            target.start_byte(),
            end.end_byte(),
            max_chars,
            overlap_chars,
        ),
        None => text_fragments(content, max_chars, overlap_chars),
    };
    output.push(ExtractedEntity {
        index: output.len(),
        source_range: Range::Text(range),
        source_map: None,
        content: Content::Text(content.to_owned()),
        metadata: Some(metadata),
        fragments,
    });
}

fn unparenthesized(mut value: Node<'_>) -> Node<'_> {
    while value.kind() == "parenthesized_expression" {
        let Some(inner) = value
            .named_children(&mut value.walk())
            .find(|n| !n.is_extra())
        else {
            break;
        };
        value = inner;
    }
    value
}

fn keep_scalar(value: Node<'_>, assignment: Node<'_>, source: &[u8], max_chars: usize) -> bool {
    match value.kind() {
        "integer" | "float" | "true" | "false" | "none" => true,
        "unary_operator" => {
            value
                .child_by_field_name("operator")
                .is_some_and(|op| matches!(op.kind(), "+" | "-"))
                && value
                    .child_by_field_name("argument")
                    .map(unparenthesized)
                    .is_some_and(|n| matches!(n.kind(), "integer" | "float"))
        }
        "string" => {
            assignment.start_position().row == assignment.end_position().row
                && value.named_child(0).is_some_and(|start| {
                    // f-strings and template strings can contain executable expressions.
                    !text(start, source)
                        .bytes()
                        .any(|b| matches!(b.to_ascii_lowercase(), b'f' | b't'))
                })
                && utf16_len(text(assignment, source)) <= max_chars
        }
        _ => false,
    }
}
