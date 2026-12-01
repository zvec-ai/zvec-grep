//! Retain Python module dictionaries that the symbol walk skips.
mod catalog_labels;
mod class_forward;

use tree_sitter::Node;

use super::{
    CodeMetadata, EntityMetadata, ExtractedEntity, FileFormat, SymbolType, TextSource,
    append_code_entity, named_children, resolve_adapter,
};

pub(super) fn append(
    source: &TextSource,
    root: Node<'_>,
    format: FileFormat,
    max_chars: usize,
    overlap_chars: usize,
    output: &mut Vec<ExtractedEntity>,
) {
    if format != FileFormat::Python {
        return;
    }
    let Some(adapter) = resolve_adapter(format) else {
        return;
    };
    // Direct children only. Function and class entities already own their bodies.
    let mut tables = Vec::new();
    for node in named_children(root) {
        if node.kind() == "expression_statement"
            && let Some(name) = python_table_binding(node)
        {
            tables.push((node, name));
        }
    }
    let forwarded = class_forward::forwarded(&tables, root, &source.text);
    for (node, name) in tables {
        let metadata = EntityMetadata::Code(CodeMetadata {
            symbol_name: Some(source.text[name.byte_range()].to_owned()),
            symbol_type: Some(SymbolType::Value),
            is_literal_table: true,
            language: Some(adapter.language()),
            is_exported: adapter.is_exported(node, false),
            documentation: adjacent_documentation(node, &source.text),
            ..CodeMetadata::default()
        });
        append_code_entity(
            source,
            node,
            metadata,
            max_chars,
            overlap_chars,
            |text, max, overlap| {
                if forwarded.contains(&name.id())
                    && let Some(labels) = catalog_labels::fragments(node, &source.text, max)
                {
                    labels
                } else {
                    super::text_fragments(text, max, overlap)
                }
            },
            output,
        );
    }
}

fn python_table_binding(statement: Node<'_>) -> Option<Node<'_>> {
    let assignment = statement.named_child(0)?;
    if assignment.kind() != "assignment" || statement.has_error() {
        return None;
    }
    let name = assignment.child_by_field_name("left")?;
    if assignment
        .child_by_field_name("type")
        .is_some_and(contains_call)
    {
        return None;
    }
    let value = unparenthesize(assignment.child_by_field_name("right")?)?;
    (name.kind() == "identifier"
        && value.kind() == "dictionary"
        && has_entry(value, "pair")
        && is_table_data(value))
    .then_some(name)
}

fn unparenthesize(mut node: Node<'_>) -> Option<Node<'_>> {
    while node.kind() == "parenthesized_expression" {
        node = node
            .named_children(&mut node.walk())
            .find(|child| !child.is_extra())?;
    }
    Some(node)
}

fn has_entry(node: Node<'_>, kind: &str) -> bool {
    node.named_children(&mut node.walk())
        .any(|child| child.kind() == kind)
}

fn is_table_data(root: Node<'_>) -> bool {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "comment" | "true" | "false" | "identifier" | "none" | "integer" | "float" => {}
            "string" if !has_entry(node, "interpolation") => {}
            "attribute" if is_name_reference(node) => {}
            "dictionary"
            | "pair"
            | "tuple"
            | "list"
            | "set"
            | "parenthesized_expression"
            | "concatenated_string"
            | "unary_operator" => pending.extend(named_children(node)),
            _ => return false,
        }
    }
    true
}

fn contains_call(root: Node<'_>) -> bool {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        if node.kind() == "call" {
            return true;
        }
        pending.extend(node.named_children(&mut node.walk()));
    }
    false
}

fn is_name_reference(mut node: Node<'_>) -> bool {
    loop {
        let next = match node.kind() {
            "identifier" => return true,
            "attribute" => node.child_by_field_name("object"),
            "parenthesized_expression" => unparenthesize(node),
            _ => return false,
        };
        let Some(child) = next else { return false };
        node = child;
    }
}

// A blank line or a trailing comment on the previous declaration breaks attachment.
fn adjacent_documentation(node: Node<'_>, source: &str) -> Option<String> {
    let mut next_row = node.start_position().row;
    let mut comments = Vec::new();
    let mut sibling = node.prev_named_sibling();
    while let Some(item) = sibling {
        if item.kind() != "comment" || item.end_position().row + 1 != next_row {
            break;
        }
        let start = item.start_byte();
        let line = &source[start - item.start_position().column..start];
        if !line.trim().is_empty() {
            break;
        }
        comments.push(super::adapter::clean_comment_text(
            &source[item.byte_range()],
        ));
        next_row = item.start_position().row;
        sibling = item.prev_named_sibling();
    }
    comments.reverse();
    let doc = comments.join("\n");
    (!doc.is_empty()).then_some(doc)
}
