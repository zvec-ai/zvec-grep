//! Bound joined grep output without counting a large match as multiple records.
use std::ops::Range;

use super::Selection;
use crate::{
    extraction::MAX_SECTION_ENTITY_CHARS,
    utils::{take_utf16, utf16_len},
};

pub(super) struct Preview<'a> {
    pub span: Range<usize>,
    pub hits: &'a [Selection],
    pub content: &'a str,
}

impl Preview<'_> {
    pub fn clip(&self, span: &Range<usize>) -> Range<usize> {
        span.start.max(self.span.start)..span.end.min(self.span.end)
    }
}

/// Keep ordinary matches intact, dropping distant context first. Only a
/// match that exceeds the budget itself is continued in the next preview.
pub(super) fn bounded<'a>(
    content: &'a str,
    origin: usize,
    mut hits: &'a [Selection],
) -> Vec<Preview<'a>> {
    let mut views = Vec::new();
    let slice = |start: usize, end: usize| &content[start - origin..end - origin];
    let end = origin + content.len();
    let mut cursor = origin;
    while let Some(first) = hits.first() {
        let mut start = cursor.max(first.context.start);
        let mut stop = start + take_utf16(slice(start, end), MAX_SECTION_ENTITY_CHARS).len();
        if first.span.end > stop {
            // Walk back from the hit, so even a very long line costs only
            // one bounded scan per preview. Never split a surrogate pair.
            let matched = slice(first.span.start, first.span.end);
            let units = utf16_len(matched);
            if units > MAX_SECTION_ENTITY_CHARS {
                cursor = first.span.start;
                while cursor < first.span.end {
                    let content =
                        take_utf16(slice(cursor, first.span.end), MAX_SECTION_ENTITY_CHARS);
                    let next = cursor + content.len();
                    views.push(Preview {
                        span: cursor..next,
                        hits: &hits[..1],
                        content,
                    });
                    cursor = next;
                }
                hits = &hits[1..];
                continue;
            }
            let mut spare = (MAX_SECTION_ENTITY_CHARS - units) / 2;
            let prefix = slice(start, first.span.start);
            start = first.span.start;
            for ch in prefix.chars().rev() {
                if ch.len_utf16() > spare {
                    break;
                }
                spare -= ch.len_utf16();
                start -= ch.len_utf8();
            }
            stop = start + take_utf16(slice(start, end), MAX_SECTION_ENTITY_CHARS).len();
        }
        let count = hits.partition_point(|hit| hit.span.end <= stop);
        let (included, remaining) = hits.split_at(count);
        if let Some(next) = remaining.first() {
            stop = stop.min(next.span.start);
        }
        stop = stop.min(
            included
                .iter()
                .map(|hit| hit.context.end)
                .max()
                .expect("matched context"),
        );
        views.push(Preview {
            span: start..stop,
            hits: included,
            content: slice(start, stop),
        });
        cursor = stop;
        hits = remaining;
    }
    views
}
