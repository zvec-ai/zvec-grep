use tree_sitter::Node;

use super::text_fragments;
use crate::{
    domain::{ByteRange, Range},
    extraction::ExtractedEntityFragment,
    utils::utf16_len,
};

pub(super) fn container_fragments(
    source: &str,
    container: Node<'_>,
    entity_start: usize,
    entity_end: usize,
    max_chars: usize,
    overlap_chars: usize,
) -> Vec<ExtractedEntityFragment> {
    let content = &source[entity_start..entity_end];
    if !over_budget(content, max_chars) {
        return vec![ExtractedEntityFragment { range: Range::Full }];
    }

    let mut fragments = Vec::new();
    let mut group_start = 0;
    let mut group_chars = 0;
    let mut previous = 0;
    // Consecutive boundaries partition the original text, including the binding,
    // delimiters and comments between elements. Pack whole pieces while they fit.
    let mut append = |absolute_end: usize| {
        let end = absolute_end - entity_start;
        let piece = &content[previous..end];
        let chars = utf16_len(piece);
        if chars > max_chars - group_chars {
            push_group(content, group_start, previous, &mut fragments);
            group_start = previous;
            group_chars = 0;
        }
        if chars > max_chars {
            let offset = previous as u64;
            for fragment in text_fragments(piece, max_chars, overlap_chars) {
                let Range::Byte(range) = fragment.range else {
                    unreachable!("oversized text is split into byte ranges");
                };
                fragments.push(byte_fragment(
                    offset + range.start_offset(),
                    offset + range.end_offset(),
                ));
            }
            group_start = end;
        } else {
            group_chars += chars;
        }
        previous = end;
    };
    visit_boundaries(source, container, max_chars, &mut append);
    append(entity_end);
    push_group(content, group_start, content.len(), &mut fragments);
    fragments
}

fn visit_boundaries(source: &str, node: Node<'_>, max_chars: usize, emit: &mut impl FnMut(usize)) {
    let is_container = |node: Node<'_>| {
        matches!(
            node.kind(),
            "dictionary" | "list" | "set" | "tuple" | "expression_list"
        )
    };
    let container = is_container(node);
    for child in node
        .named_children(&mut node.walk())
        .filter(|n| !n.is_extra())
    {
        // A dictionary pair stays together if it fits. Inside an oversized pair
        // or expression, look for containers in either its key or its value.
        if container || is_container(child) {
            emit(child.start_byte());
            if over_budget(&source[child.byte_range()], max_chars) {
                visit_boundaries(source, child, max_chars, emit);
            }
            emit(child.end_byte());
        } else {
            visit_boundaries(source, child, max_chars, emit);
        }
    }
}

fn over_budget(text: &str, max_chars: usize) -> bool {
    // One UTF-16 unit needs at most three UTF-8 bytes. Avoid rescanning large
    // nested values at every level of the syntax tree.
    text.len() > max_chars
        && (text.len() > max_chars.saturating_mul(3)
            || text.encode_utf16().nth(max_chars).is_some())
}

fn push_group(
    content: &str,
    start: usize,
    end: usize,
    fragments: &mut Vec<ExtractedEntityFragment>,
) {
    if !content[start..end].trim().is_empty() {
        fragments.push(byte_fragment(start as u64, end as u64));
    }
}

fn byte_fragment(start: u64, end: u64) -> ExtractedEntityFragment {
    ExtractedEntityFragment {
        range: Range::Byte(ByteRange::new(start, end).expect("ordered Python source offsets")),
    }
}
