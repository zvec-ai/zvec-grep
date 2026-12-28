//! Shared source coordinates for continuous Markdown and PDF windows.
use std::{borrow::Cow, ops::Range};

use zg_code::domain::{Content, Entity, EntityMetadata};

/// Whether an entity is a document window (Markdown section or PDF page).
#[must_use]
pub fn is_document<I>(entity: &Entity<I>) -> bool {
    entity.source_map().is_some() || matches!(entity.metadata(), Some(EntityMetadata::Markdown(_)))
}

/// A retry may drop the overlap without breaking the source line. Sections
/// stay separate because Markdown excludes the LF before each new heading,
/// leaving a gap even for identical titles. Never synthesize missing bytes.
/// Returned spans are relative to the start of the first window.
#[must_use]
pub fn continuous_text<'a, I>(
    first: &Entity<I>,
    text: &'a str,
    following: &[Entity<I>],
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
        if start > text.len()
            || next.file_id() != first.file_id()
            || next.source_map().is_some() != first.source_map().is_some()
            || next.metadata() != first.metadata()
        {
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
