use std::{collections::HashMap, ops::Range};

use tree_sitter::Node;

use super::{CodeEntity, text_fragments};
use crate::{
    domain::{ByteRange, CodeProjection, Range as SourceRange},
    extraction::ExtractedEntityFragment,
};

/// Resolve ownership only among entities emitted by this walk. Qualified
/// names can describe an out-of-line definition and are not ownership edges.
pub(super) fn direct_children<'t>(entities: &[CodeEntity<'t>]) -> Vec<Vec<Node<'t>>> {
    let mut by_node = HashMap::with_capacity(entities.len());
    for (index, entity) in entities.iter().enumerate() {
        by_node
            .entry(entity.node.id())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(index));
    }
    let mut children = vec![Vec::new(); entities.len()];
    for entity in entities {
        let node = entity.node;
        let mut ancestor = node.parent();
        while let Some(parent) = ancestor {
            if let Some(owner) = by_node.get(&parent.id()) {
                if let Some(index) = *owner
                    && !node.has_error()
                    && !parent.has_error()
                    && parent.start_byte() <= node.start_byte()
                    && node.end_byte() <= parent.end_byte()
                    && by_node[&node.id()].is_some()
                {
                    children[index].push(node);
                }
                break;
            }
            ancestor = parent.parent();
        }
    }
    children
}

/// Select only a positively identified implementation. Wrappers retain all
/// text around it (decorators, templates, declaration suffixes and fields).
fn implementation(node: Node<'_>) -> Option<Node<'_>> {
    let declaration = match node.kind() {
        "decorated_definition" => node.child_by_field_name("definition")?,
        "pair" | "variable_declarator" | "field_definition" | "public_field_definition" => {
            let value = node.child_by_field_name("value")?;
            match value.kind() {
                "arrow_function" | "function_expression" | "generator_function" => value,
                _ => return None,
            }
        }
        "field_declaration" => node.child_by_field_name("type")?,
        _ => node,
    };
    match declaration.kind() {
        "abstract_class_declaration"
        | "annotation_type_declaration"
        | "arrow_function"
        | "class"
        | "class_declaration"
        | "class_definition"
        | "class_specifier"
        | "constructor_declaration"
        | "enum_declaration"
        | "enum_item"
        | "enum_specifier"
        | "function_declaration"
        | "function_definition"
        | "function_expression"
        | "function_item"
        | "generator_function"
        | "generator_function_declaration"
        | "impl_item"
        | "interface_declaration"
        | "method_declaration"
        | "method_definition"
        | "mod_item"
        | "record_declaration"
        | "struct_item"
        | "struct_specifier"
        | "trait_declaration"
        | "trait_item"
        | "union_item"
        | "union_specifier" => declaration.child_by_field_name("body"),
        _ => None,
    }
}

fn python_docstring<'t>(body: Node<'t>, source: &str, origin: usize) -> Option<Node<'t>> {
    if !matches!(
        body.parent()?.kind(),
        "function_definition" | "class_definition"
    ) || body.kind() != "block"
    {
        return None;
    }
    let mut cursor = body.walk();
    let statement = body
        .named_children(&mut cursor)
        .find(|child| !child.is_extra())?;
    if statement.kind() != "expression_statement" {
        return None;
    }
    let mut literal = statement.named_child(0)?;
    while literal.kind() == "parenthesized_expression" {
        literal = literal.named_child(0)?;
    }
    let plain_string = |node: Node<'_>| {
        node.kind() == "string"
            && source
                .get(node.start_byte() - origin..node.end_byte() - origin)
                .is_some_and(|raw| {
                    raw.trim_start_matches(['r', 'R', 'u', 'U'])
                        .starts_with(['"', '\''])
                })
    };
    let mut cursor = literal.walk();
    (plain_string(literal)
        || (literal.kind() == "concatenated_string"
            && literal.named_children(&mut cursor).all(plain_string)))
    .then_some(literal)
}

fn omitted(node: Node<'_>, source: &str, origin: usize) -> Option<Range<usize>> {
    let body = implementation(node)?;
    let start = if let Some(doc) = python_docstring(body, source, origin) {
        let start = doc.start_byte().checked_sub(origin)?;
        let literal = source.get(start..doc.end_byte().checked_sub(origin)?)?;
        let mut kept = 0;
        for line in literal.split_inclusive('\n') {
            if line.trim().is_empty() {
                break;
            }
            kept += line.len();
        }
        start + kept.min(crate::utils::take_utf16(literal, 320).len())
    } else if matches!(
        node.kind(),
        "function_item" | "mod_item" | "impl_item" | "trait_item"
    ) && let Some(first) = body
        .named_child(0)
        .filter(|n| n.child_by_field_name("inner").is_some())
    {
        let mut last = first;
        while let Some(next) = last
            .next_named_sibling()
            .filter(|n| n.child_by_field_name("inner").is_some())
        {
            last = next;
        }
        let begin = first.start_byte() - origin;
        begin + comment_paragraph_len(source.get(begin..last.end_byte() - origin)?)
    } else if node.kind() == "function_definition"
        && let Some(initializers) = body
            .prev_named_sibling()
            .filter(|n| n.kind() == "field_initializer_list")
    {
        initializers.start_byte().checked_sub(origin)?
    } else {
        body.start_byte().checked_sub(origin)?
    };
    let end = body.end_byte().checked_sub(origin)?;
    (start < end && end <= source.len()).then_some(start..end)
}

/// Documentation immediately before a method lies outside its syntax node.
/// Keep its first paragraph in the parent. Leave trailing comments on parent
/// statements and comments separated from the declaration by code untouched.
fn preceding_doc_tail(node: Node<'_>, source: &str, origin: usize) -> Option<Range<usize>> {
    let mut current = node;
    let mut end = None;
    while let Some(comment) = current.prev_named_sibling() {
        if !matches!(
            comment.kind(),
            "comment" | "line_comment" | "block_comment" | "documentation_comment"
        ) || comment.child_by_field_name("inner").is_some()
        {
            break;
        }
        let start = comment.start_byte().checked_sub(origin)?;
        let stop = comment.end_byte().checked_sub(origin)?;
        if !source
            .get(stop..current.start_byte().checked_sub(origin)?)?
            .trim()
            .is_empty()
            || !source.get(..start)?.rsplit('\n').next()?.trim().is_empty()
        {
            break;
        }
        end.get_or_insert(stop);
        current = comment;
    }
    let end = end?;
    let start = current.start_byte().checked_sub(origin)?;
    let docs = source.get(start..end)?;
    let keep = start + comment_paragraph_len(docs);
    (keep < end).then_some(keep..end)
}

fn comment_paragraph_len(docs: &str) -> usize {
    let mut seen_text = false;
    let mut length = 0;
    for line in docs.split_inclusive('\n') {
        let words = line.trim().trim_matches(['/', '*', '#', '!']).trim();
        if seen_text && words.is_empty() {
            break;
        }
        seen_text |= !words.is_empty();
        length += line.len();
    }
    length.min(crate::utils::take_utf16(docs, 320).len())
}

pub(super) fn fragments(
    owner: Node<'_>,
    children: &[Node<'_>],
    source: &str,
    max: usize,
    overlap: usize,
) -> Vec<ExtractedEntityFragment> {
    let mut omissions = Vec::new();
    for &child in children {
        if let Some(body) = omitted(child, source, owner.start_byte()) {
            omissions.extend(preceding_doc_tail(child, source, owner.start_byte()));
            omissions.push(body);
        }
    }
    omissions.sort_unstable_by_key(|span| span.start);
    if omissions.is_empty() || omissions.windows(2).any(|pair| pair[0].end > pair[1].start) {
        return text_fragments(source, max, overlap);
    }
    let mut text = String::new();
    let mut mapping = Vec::new();
    let mut cursor = 0;
    for omitted in omissions
        .into_iter()
        .chain(std::iter::once(source.len()..source.len()))
    {
        if cursor < omitted.start {
            if !text.is_empty() {
                text.push('\n');
            }
            let start = text.len();
            text.push_str(&source[cursor..omitted.start]);
            mapping.push((start..text.len(), cursor));
        }
        cursor = omitted.end;
    }
    text_fragments(&text, max, overlap)
        .into_iter()
        .map(|fragment| {
            let bounds = fragment
                .range
                .byte_offsets()
                .map_or(0..text.len(), |(start, end)| {
                    usize::try_from(start).expect("chunk indexes in-memory text")
                        ..usize::try_from(end).expect("chunk indexes in-memory text")
                });
            let first = mapping.partition_point(|(part, _)| part.end <= bounds.start);
            let mut spans = Vec::new();
            let mut chunk = bounds.end..bounds.start;
            for (part, src) in mapping[first..]
                .iter()
                .take_while(|(part, _)| part.start < bounds.end)
            {
                let start = part.start.max(bounds.start);
                let end = part.end.min(bounds.end);
                chunk.start = chunk.start.min(start);
                chunk.end = chunk.end.max(end);
                spans.push(src + (start - part.start)..src + (end - part.start));
            }
            let first = spans
                .iter()
                .find(|span| !source[(*span).clone()].trim().is_empty())
                .expect("chunker skips whitespace");
            ExtractedEntityFragment {
                range: SourceRange::Byte(
                    ByteRange::new(first.start as u64, first.end as u64)
                        .expect("ordered source span"),
                ),
                projection: Some(Box::new(CodeProjection { chunk, spans })),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::{
        domain::{Content, FileFormat},
        extraction::{ChunkOptions, extract_without_graph, test_source},
    };

    #[test]
    fn formatted_strings_are_implementation_and_rust_inner_docs_reach_the_stub() {
        for (format, path, text, doc) in [
            (
                FileFormat::Python,
                "codec.py",
                "class Outer:\n    def nested(self): f'{private_marker()}'",
                None,
            ),
            (
                FileFormat::Rust,
                "codec.rs",
                "impl Outer { fn nested() {\n//! Public contract\n//!\n//! More details\nprivate_marker(); } }",
                Some("Public contract"),
            ),
        ] {
            let source = test_source(format, path, text);
            let entities = extract_without_graph(&source, ChunkOptions::default())
                .expect("extracted")
                .fragments;
            let owner = &entities[0];
            let Content::Code(text) = &owner.content else {
                panic!("code")
            };
            let body = owner.fragments[0]
                .projection
                .as_ref()
                .expect("parent projection")
                .text(text);
            assert!(!body.contains("private_marker"));
            if let Some(doc) = doc {
                assert!(body.contains(doc));
                assert!(!body.contains("More details"));
            }
        }
    }

    #[test]
    fn rust_inner_documentation_before_the_first_child_belongs_to_the_owner() {
        let source = test_source(
            FileFormat::Rust,
            "codec.rs",
            "mod api {\n//! First paragraph.\n//!\n//! Outer detail.\nfn run() { private_marker(); }\n}",
        );
        let entities = extract_without_graph(&source, ChunkOptions::default())
            .expect("extracted")
            .fragments;
        let owner = &entities[0];
        let Content::Code(text) = &owner.content else {
            panic!("code")
        };
        let projected = owner.fragments[0]
            .projection
            .as_ref()
            .expect("projected module")
            .text(text);
        assert!(projected.contains("Outer detail."));
        assert!(!projected.contains("private_marker"));
    }
}
