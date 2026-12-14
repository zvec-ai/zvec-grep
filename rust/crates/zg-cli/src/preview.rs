//! Shared source selection and text boundaries for CLI and MCP presentation.

use std::ops::Range;

use zg_engine::api::context::result::{ContentRange, ContextItem};

/// Source lines and the selected window, before numbering, markers or highlighting.
pub struct SourcePreview<'a> {
    pub lines: Vec<&'a str>,
    pub window: Range<usize>,
}

/// Rendered preview line together with its exact visible UTF-8 slice inside the source line.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoundedLine {
    pub text: String,
    pub visible_in_line: Range<usize>,
    pub truncated_before: bool,
    pub truncated_after: bool,
}

/// Compact preview lines paired with exact visible UTF-8 byte spans in `ContextItem::content`
/// so CLI and MCP can project accurate `preview_pages` after truncation (S07 / T17).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompactPreview {
    pub from: usize,
    pub total_lines: usize,
    pub truncated_before: bool,
    pub truncated_after: bool,
    pub lines: Vec<(usize, BoundedLine)>,
    pub visible_byte_spans: Vec<Range<usize>>,
}

/// Computes compact preview lines (`short` = 10-line bounded window with 160-char line capping,
/// `full` = all lines untruncated) together with their exact visible UTF-8 byte spans in `content`.
#[must_use]
pub fn compact_preview(item: &ContextItem, short: bool) -> CompactPreview {
    let max_lines = if short { 10 } else { usize::MAX };
    let first = item.content_range.start_line();
    let lines = lines_with_byte_offsets(&item.content);
    let total_lines = lines.len();
    let anchor = pdf_excerpt_position(item)
        .map_or_else(
            || {
                item.excerpt_range
                    .as_ref()
                    .unwrap_or(&item.range)
                    .start_line()
                    .zip(first)
                    .map_or(0, |(matched, first)| matched.saturating_sub(first))
            },
            |(line, _)| line,
        )
        .min(total_lines.saturating_sub(1));
    let from = if short {
        let matched_lines = pdf_excerpt_lines(item)
            .map(|range| range.len())
            .or_else(|| {
                item.excerpt_range
                    .as_ref()
                    .and_then(ContentRange::line_count)
            })
            .unwrap_or(1);
        // Surrounding context must not displace fragment lines within the limit.
        let before = 3.min(max_lines.saturating_sub(matched_lines));
        anchor.saturating_sub(before)
    } else {
        0
    };

    let mut rendered = Vec::new();
    let mut visible_byte_spans = Vec::new();
    let mut line_truncated_before = false;
    let mut line_truncated_after = false;

    for (offset, (line_start, line)) in lines.into_iter().enumerate().skip(from).take(max_lines) {
        let bounded = if short {
            short_source_line_with_span(item, offset, line)
        } else {
            BoundedLine {
                text: line.to_owned(),
                visible_in_line: 0..line.len(),
                truncated_before: false,
                truncated_after: false,
            }
        };
        line_truncated_before |= bounded.truncated_before;
        line_truncated_after |= bounded.truncated_after;
        let vis_start = line_start + bounded.visible_in_line.start;
        let vis_end = line_start + bounded.visible_in_line.end;
        if vis_start < vis_end {
            visible_byte_spans.push(vis_start..vis_end);
        }
        rendered.push((offset, bounded));
    }

    CompactPreview {
        from,
        total_lines,
        truncated_before: (short && from > 0) || line_truncated_before,
        truncated_after: (short && total_lines > from.saturating_add(max_lines))
            || line_truncated_after,
        lines: rendered,
        visible_byte_spans,
    }
}

/// Computes exact visible UTF-8 byte spans and truncation flag for a `PreviewMode::None`
/// single-line minimal preview (S07 / T17).
#[must_use]
pub fn minimal_preview_spans(item: &ContextItem) -> (Vec<Range<usize>>, bool) {
    let source = source_preview(item, Some(1));
    let offsets = split_lines_with_byte_offsets(&item.content);
    let mut spans = Vec::new();
    let mut truncated = source.window.start > 0 || source.window.end < source.lines.len();
    for offset in source.window {
        if let Some(&(line_start, line)) = offsets.get(offset) {
            let bounded = minimal_source_line_with_span(item, offset, line);
            truncated |= bounded.truncated_before || bounded.truncated_after;
            let s = line_start + bounded.visible_in_line.start;
            let e = line_start + bounded.visible_in_line.end;
            if s < e {
                spans.push(s..e);
            }
        }
    }
    (spans, truncated)
}

/// Matches `str::lines()` exactly while preserving each line's UTF-8 start byte offset in `content`.
fn lines_with_byte_offsets(content: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    for raw in content.split_inclusive('\n') {
        let stripped = raw
            .strip_suffix('\n')
            .map_or(raw, |line| line.strip_suffix('\r').unwrap_or(line));
        out.push((pos, stripped));
        pos += raw.len();
    }
    out
}

/// Matches `split_lines()` while preserving each line's UTF-8 start byte offset in `content`.
fn split_lines_with_byte_offsets(content: &str) -> Vec<(usize, &str)> {
    let mut out = lines_with_byte_offsets(content);
    if content.is_empty() || content.ends_with('\n') {
        out.push((content.len(), ""));
    }
    out
}

/// Selects all lines, a single matched line, or a bounded excerpt with context.
pub fn source_preview(item: &ContextItem, max_lines: Option<usize>) -> SourcePreview<'_> {
    let lines: Vec<_> = if item.content.is_empty() {
        Vec::new()
    } else {
        split_lines(&item.content).collect()
    };
    let anchor = pdf_excerpt_position(item).map_or_else(
        || {
            item.excerpt_range
                .as_ref()
                .and_then(ContentRange::start_line)
                .zip(item.content_range.start_line())
                .map_or(0, |(line, first)| line.saturating_sub(first))
        },
        |(line, _)| line,
    );
    let matched_lines = item
        .excerpt_range
        .as_ref()
        .and_then(ContentRange::line_count)
        .unwrap_or(1);
    let window = select_window(lines.len(), anchor, matched_lines, max_lines);
    SourcePreview { lines, window }
}

pub(crate) fn pdf_excerpt_position(item: &ContextItem) -> Option<(usize, usize)> {
    let origin = match &item.content_range {
        ContentRange::Pdf {
            start_byte_offset, ..
        }
        | ContentRange::Word {
            start_byte_offset, ..
        } => *start_byte_offset,
        _ => return None,
    };
    let matched = match item.excerpt_range.as_ref()? {
        ContentRange::Pdf {
            start_byte_offset, ..
        }
        | ContentRange::Word {
            start_byte_offset, ..
        } => *start_byte_offset,
        _ => return None,
    };
    let prefix = item.content.get(..matched.checked_sub(origin)?)?;
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count();
    let column = prefix.len() - prefix.rfind('\n').map_or(0, |index| index + 1);
    Some((line, column))
}

/// Match the complete boundary lines returned for Markdown fragments, while
/// retaining the full PDF/Word entity for full/detail presentation.
pub(crate) fn pdf_excerpt_lines(item: &ContextItem) -> Option<Range<usize>> {
    let origin = match &item.content_range {
        ContentRange::Pdf {
            start_byte_offset, ..
        }
        | ContentRange::Word {
            start_byte_offset, ..
        } => *start_byte_offset,
        _ => return None,
    };
    let (start, end) = match item.excerpt_range.as_ref()? {
        ContentRange::Pdf {
            start_byte_offset,
            end_byte_offset,
            ..
        }
        | ContentRange::Word {
            start_byte_offset,
            end_byte_offset,
            ..
        } => (*start_byte_offset, *end_byte_offset),
        _ => return None,
    };
    let excerpt = item
        .content
        .get(start.checked_sub(origin)?..end.checked_sub(origin)?)?;
    let (first, _) = pdf_excerpt_position(item)?;
    let count = excerpt.bytes().filter(|byte| *byte == b'\n').count()
        + usize::from(!excerpt.is_empty() && !excerpt.ends_with('\n'));
    Some(first..first + count)
}

fn select_window(
    total: usize,
    anchor: usize,
    matched_lines: usize,
    max_lines: Option<usize>,
) -> Range<usize> {
    let limit = max_lines.unwrap_or(total).min(total);
    if limit == 0 || limit == total {
        return 0..limit;
    }
    let anchor = if anchor < total { anchor } else { 0 };
    let before = if limit == 1 || matched_lines >= limit {
        0
    } else {
        2
    };
    let start = anchor.saturating_sub(before).min(total - limit);
    start..start + limit
}

pub fn split_lines(content: &str) -> impl Iterator<Item = &str> {
    // Preserve the final empty source line, matching the Node.js formatter.
    content
        .split_inclusive('\n')
        .map(|line| {
            line.strip_suffix('\n')
                .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line))
        })
        .chain((content.is_empty() || content.ends_with('\n')).then_some(""))
}

/// Keep the fragment's 160-character budget independently of restored line
/// prefixes. Add at most 32 prefix characters and mark any omitted context.
pub(crate) fn short_source_line_with_span(
    item: &ContextItem,
    offset: usize,
    line: &str,
) -> BoundedLine {
    bounded_source_line_with_span(item, offset, line, truncate_chars_with_end)
}

/// The single-line summary keeps its existing UTF-16 budget while using the
/// same evidence window as the compact preview.
pub(crate) fn minimal_source_line(item: &ContextItem, offset: usize, line: &str) -> String {
    minimal_source_line_with_span(item, offset, line).text
}

pub(crate) fn minimal_source_line_with_span(
    item: &ContextItem,
    offset: usize,
    line: &str,
) -> BoundedLine {
    bounded_source_line_with_span(item, offset, line, truncate_utf16_with_end)
}

fn bounded_source_line_with_span(
    item: &ContextItem,
    offset: usize,
    line: &str,
    truncate: fn(&str, usize) -> (String, usize, bool),
) -> BoundedLine {
    const SOURCE_CHARS: usize = 160;
    const PREFIX_CHARS: usize = 32;
    let (ordinary, ordinary_end, ordinary_truncated) = truncate(line, SOURCE_CHARS);
    if !ordinary_truncated {
        return BoundedLine {
            text: ordinary,
            visible_in_line: 0..line.len(),
            truncated_before: false,
            truncated_after: false,
        };
    }
    let prefix_bytes = match (&item.excerpt_range, &item.content_range) {
        (
            Some(ContentRange::Text {
                start_line,
                start_byte_column,
                ..
            }),
            ContentRange::Text {
                start_line: first,
                start_byte_column: first_column,
                ..
            },
        ) if first.checked_add(offset) == Some(*start_line) => {
            start_byte_column.saturating_sub(if offset == 0 { *first_column } else { 0 })
        }
        (
            Some(ContentRange::Pdf { .. } | ContentRange::Word { .. }),
            ContentRange::Pdf { .. } | ContentRange::Word { .. },
        ) => pdf_excerpt_position(item)
            .filter(|(line, _)| *line == offset)
            .map_or(0, |(_, column)| column),
        _ => 0,
    };
    // Invalid or mismatched coordinates retain the normal line-prefix preview.
    let prefix = line.get(..prefix_bytes).unwrap_or_default();
    if prefix.is_empty() {
        return BoundedLine {
            text: ordinary,
            visible_in_line: 0..ordinary_end,
            truncated_before: false,
            truncated_after: true,
        };
    }
    let start = prefix
        .char_indices()
        .rev()
        .nth(PREFIX_CHARS - 1)
        .map_or(0, |(start, _)| start);
    let mut text = if start == 0 {
        String::new()
    } else {
        "...".to_owned()
    };
    text.push_str(&prefix[start..]);
    let (tail_text, tail_end, tail_truncated) = truncate(&line[prefix.len()..], SOURCE_CHARS);
    text.push_str(&tail_text);
    BoundedLine {
        text,
        visible_in_line: start..(prefix.len() + tail_end),
        truncated_before: start > 0,
        truncated_after: tail_truncated,
    }
}

fn truncate_chars_with_end(line: &str, max: usize) -> (String, usize, bool) {
    let mut cut_byte = line.len();
    let mut truncated = false;
    for (count, (byte_idx, _)) in line.char_indices().enumerate() {
        if count == max {
            cut_byte = byte_idx;
            truncated = true;
            break;
        }
    }
    if truncated {
        (format!("{}...", &line[..cut_byte]), cut_byte, true)
    } else {
        (line.to_owned(), line.len(), false)
    }
}

/// Applies the Node.js UTF-16 length limit without splitting a Unicode scalar.
#[must_use]
pub fn truncate_utf16(value: &str, max: usize) -> String {
    truncate_utf16_with_end(value, max).0
}

fn truncate_utf16_with_end(value: &str, max: usize) -> (String, usize, bool) {
    if value.encode_utf16().count() <= max {
        return (value.to_owned(), value.len(), false);
    }
    let mut units = 0usize;
    let mut cut_byte = 0usize;
    for (byte_idx, character) in value.char_indices() {
        units += character.len_utf16();
        if units < max {
            cut_byte = byte_idx + character.len_utf8();
        } else {
            break;
        }
    }
    (format!("{}...", &value[..cut_byte]), cut_byte, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_boundaries_preserve_empty_lines_and_only_strip_cr_before_lf() {
        assert_eq!(split_lines("").collect::<Vec<_>>(), [""]);
        assert_eq!(
            split_lines("a\r\n\r\nb\r\n").collect::<Vec<_>>(),
            ["a", "", "b", ""]
        );
        assert_eq!(split_lines("a\nb\r").collect::<Vec<_>>(), ["a", "b\r"]);
    }

    #[test]
    fn windows_keep_matches_in_view_and_bound_context() {
        for (total, anchor, matched, limit, expected) in [
            (0, 0, 1, Some(10), 0..0),
            (5, 3, 1, Some(10), 0..5),
            (20, 8, 1, Some(10), 6..16),
            (20, 8, 10, Some(10), 8..18),
            (20, 19, 1, Some(10), 10..20),
            (20, 20, 1, Some(10), 0..10),
            (20, 8, 1, Some(1), 8..9),
            (20, 20, 1, Some(1), 0..1),
            (20, 8, 1, None, 0..20),
        ] {
            assert_eq!(select_window(total, anchor, matched, limit), expected);
        }
    }

    #[test]
    fn truncation_counts_utf16_without_splitting_surrogate_pairs() {
        let exact = format!("{}😀", "a".repeat(158));
        assert_eq!(truncate_utf16(&exact, 160), exact);
        assert_eq!(
            truncate_utf16(&format!("{exact}b"), 160),
            format!("{}...", "a".repeat(158))
        );
        assert_eq!(
            truncate_utf16(&format!("{}😀bc", "a".repeat(157)), 160),
            format!("{}😀...", "a".repeat(157))
        );
    }
}
