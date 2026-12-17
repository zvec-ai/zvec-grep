//! Shared source coordinates for overlapping Markdown and PDF windows.
use std::{borrow::Cow, ops::Range};

use crate::domain::{Content, Entity, EntityMetadata};

pub(super) fn is_document(entity: &Entity) -> bool {
    entity.source_map().is_some() || matches!(entity.metadata(), Some(EntityMetadata::Markdown(_)))
}

/// Join only verified overlaps in source order. Adjacent sections are separate
/// even when their titles and text are identical. The returned ranges describe
/// the following windows in the joined text; the first one starts at zero.
pub(super) fn overlapping_text<'a>(
    first: &Entity,
    text: &'a str,
    following: &[Entity],
) -> (Cow<'a, str>, Vec<Range<usize>>) {
    let mut text = Cow::Borrowed(text);
    let mut spans = Vec::new();
    let Some((origin, _)) = first.source_byte_offsets().filter(|_| is_document(first)) else {
        return (text, spans);
    };
    for next in following {
        let (Some((offset, _)), Content::Text(body)) = (next.source_byte_offsets(), next.content())
        else {
            break;
        };
        let Some(start) = offset
            .checked_sub(origin)
            .and_then(|n| usize::try_from(n).ok())
        else {
            break;
        };
        if start >= text.len() || next.file_id() != first.file_id() || !is_document(next) {
            break;
        }
        let shared = (text.len() - start).min(body.len());
        if text.as_bytes()[start..start + shared] != body.as_bytes()[..shared] {
            break;
        }
        if shared < body.len() {
            text.to_mut().push_str(&body[shared..]);
        }
        spans.push(start..start + body.len());
    }
    (text, spans)
}
