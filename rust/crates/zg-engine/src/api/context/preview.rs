//! Source boundaries shared by the compact renderer and appendix deduplication.

use std::ops::Range;

use super::result::ContentRange;

#[must_use]
pub fn compact_window(total: usize, anchor: usize, matched_lines: usize) -> Range<usize> {
    const MAX_LINES: usize = 10;
    let anchor = anchor.min(total.saturating_sub(1));
    let before = 3.min(MAX_LINES.saturating_sub(matched_lines));
    let start = anchor.saturating_sub(before);
    start..(start + MAX_LINES).min(total)
}

#[must_use]
pub fn source_line_offset(origin: &ContentRange, line: Option<usize>) -> usize {
    line.zip(origin.start_line())
        .map_or(0, |(line, first)| line.saturating_sub(first))
}

#[must_use]
pub fn text_excerpt_prefix(
    origin: &ContentRange,
    excerpt: Option<&ContentRange>,
    offset: usize,
) -> usize {
    match (origin, excerpt) {
        (
            ContentRange::Text {
                start_line: first,
                start_byte_column: first_column,
                ..
            },
            Some(ContentRange::Text {
                start_line,
                start_byte_column,
                ..
            }),
        ) if first.checked_add(offset) == Some(*start_line) => {
            start_byte_column.saturating_sub(if offset == 0 { *first_column } else { 0 })
        }
        _ => 0,
    }
}

/// Original bytes visible on a short source line, excluding truncation markers.
#[must_use]
pub fn short_line_range(line: &str, prefix_bytes: usize) -> Range<usize> {
    const SOURCE_CHARS: usize = 160;
    const PREFIX_CHARS: usize = 32;
    if let Some((end, _)) = line.char_indices().nth(SOURCE_CHARS) {
        let prefix = line.get(..prefix_bytes).unwrap_or_default();
        if prefix.is_empty() {
            return 0..end;
        }
        let start = prefix
            .char_indices()
            .rev()
            .nth(PREFIX_CHARS - 1)
            .map_or(0, |(start, _)| start);
        let end = line[prefix.len()..]
            .char_indices()
            .nth(SOURCE_CHARS)
            .map_or(line.len(), |(end, _)| prefix.len() + end);
        start..end
    } else {
        0..line.len()
    }
}
