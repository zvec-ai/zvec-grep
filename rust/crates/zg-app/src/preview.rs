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

/// Source byte anchor and window provenance for a single [`CompactPreview`] line (S07 / S08).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompactLineMeta {
    /// Starting UTF-8 byte offset of the raw source line inside `ContextItem::content`.
    pub line_start_in_content: usize,
    /// Zero-based window index inside `ContextItem::visible_content_windows()`.
    pub window_index: usize,
}

/// Compact preview lines paired with exact visible UTF-8 byte spans in `ContextItem::content`
/// so CLI and MCP can project accurate `preview_pages` after truncation (S07 / T17 / S08).
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct CompactPreview {
    pub from: usize,
    pub total_lines: usize,
    pub truncated_before: bool,
    pub truncated_after: bool,
    pub truncated_between_windows: bool,
    pub lines_truncated_after: bool,
    pub lines: Vec<(usize, BoundedLine)>,
    pub line_meta: Vec<CompactLineMeta>,
    pub visible_byte_spans: Vec<Range<usize>>,
}

impl CompactPreview {
    /// Total visible UTF-8 source bytes covered by all lines in this preview.
    #[must_use]
    pub fn total_visible_source_bytes(&self) -> usize {
        self.lines
            .iter()
            .map(|(_, bounded)| bounded.visible_in_line.len())
            .sum()
    }

    /// Cumulative visible UTF-8 source byte counts at every complete line boundary (`[0, l0, l0+l1, ...]`).
    #[must_use]
    pub fn line_boundary_source_bytes(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.lines.len() + 1);
        out.push(0);
        let mut acc = 0usize;
        for (_, bounded) in &self.lines {
            acc = acc.saturating_add(bounded.visible_in_line.len());
            out.push(acc);
        }
        out
    }

    /// Structurally truncate this preview to at most `max_source_bytes` of visible UTF-8 source
    /// bytes, preserving char boundaries, dropping trailing lines/windows wholesale, and
    /// recomputing exact `visible_byte_spans` so callers can re-project `preview_pages` (S07 / S08).
    #[must_use]
    pub fn truncate_to_source_bytes(&self, item: &ContextItem, max_source_bytes: usize) -> Self {
        if max_source_bytes >= self.total_visible_source_bytes() {
            return self.clone();
        }
        if max_source_bytes == 0 {
            return Self {
                from: self.from,
                total_lines: self.total_lines,
                truncated_before: self.truncated_before,
                truncated_after: true,
                truncated_between_windows: false,
                lines_truncated_after: !self.lines.is_empty(),
                lines: Vec::new(),
                line_meta: Vec::new(),
                visible_byte_spans: Vec::new(),
            };
        }

        let mut new_lines = Vec::new();
        let mut new_meta = Vec::new();
        let mut visible_byte_spans = Vec::new();
        let mut used = 0usize;
        let mut lines_truncated_after = self.lines_truncated_after;

        for (idx, ((offset, bounded), meta)) in
            self.lines.iter().zip(self.line_meta.iter()).enumerate()
        {
            if used >= max_source_bytes {
                lines_truncated_after = true;
                break;
            }
            let src_start = meta.line_start_in_content + bounded.visible_in_line.start;
            let src_end = meta.line_start_in_content + bounded.visible_in_line.end;
            let seg_len = src_end.saturating_sub(src_start);
            if used.saturating_add(seg_len) <= max_source_bytes {
                new_lines.push((*offset, bounded.clone()));
                new_meta.push(*meta);
                if src_start < src_end {
                    visible_byte_spans.push(src_start..src_end);
                }
                used = used.saturating_add(seg_len);
                continue;
            }

            let rem = max_source_bytes - used;
            if let Some(source_seg) = item.content.get(src_start..src_end) {
                let mut keep_len = rem.min(source_seg.len());
                while keep_len > 0 && !source_seg.is_char_boundary(keep_len) {
                    keep_len -= 1;
                }
                if keep_len > 0 {
                    let prefix = if bounded.truncated_before { "..." } else { "" };
                    let text = format!("{prefix}{}...", &source_seg[..keep_len]);
                    let vis_start = bounded.visible_in_line.start;
                    let new_bounded = BoundedLine {
                        text,
                        visible_in_line: vis_start..(vis_start + keep_len),
                        truncated_before: bounded.truncated_before,
                        truncated_after: true,
                    };
                    new_lines.push((*offset, new_bounded));
                    new_meta.push(*meta);
                    visible_byte_spans.push(src_start..(src_start + keep_len));
                    if idx + 1 < self.lines.len() {
                        lines_truncated_after = true;
                    }
                } else {
                    lines_truncated_after = true;
                }
            } else {
                lines_truncated_after = true;
            }
            break;
        }

        let has_multiple_windows = new_meta
            .windows(2)
            .any(|pair| pair[0].window_index != pair[1].window_index);

        Self {
            from: self.from,
            total_lines: self.total_lines,
            truncated_before: self.truncated_before,
            truncated_after: true,
            truncated_between_windows: self.truncated_between_windows && has_multiple_windows,
            lines_truncated_after,
            lines: new_lines,
            line_meta: new_meta,
            visible_byte_spans,
        }
    }
}

/// Computes compact preview lines (`short` = 10-line bounded window with 160-char line capping,
/// `full` = all lines untruncated) together with their exact visible UTF-8 byte spans in `content`.
#[must_use]
pub fn compact_preview(item: &ContextItem, short: bool) -> CompactPreview {
    compact_preview_after_prefix(item, short, 0)
}

/// Exclude lines already shown in the header before applying the line budget.
/// Keep all source offsets relative to the original content for page projection.
#[allow(clippy::too_many_lines)]
pub(crate) fn compact_preview_after_prefix(
    item: &ContextItem,
    short: bool,
    prefix_lines: usize,
) -> CompactPreview {
    let max_lines = if short { 10 } else { usize::MAX };
    if !item.content_windows.is_empty() {
        let mut rendered = Vec::new();
        let mut line_meta = Vec::new();
        let mut visible_byte_spans = Vec::new();
        let mut line_truncated_before = false;
        let mut line_truncated_after = false;
        let mut total_window_lines = 0usize;
        let mut first_win_start: Option<usize> = None;
        let mut last_win_end: Option<usize> = None;
        let mut prev_win_end: Option<usize> = None;
        let mut has_window_gap = false;

        for (win_idx, (_, byte_range, window_text)) in item.visible_content_windows().enumerate() {
            if first_win_start.is_none() {
                first_win_start = Some(byte_range.start);
            }
            if let Some(prev_end) = prev_win_end
                && byte_range.start > prev_end
            {
                has_window_gap = true;
            }
            prev_win_end = Some(byte_range.end);
            last_win_end = Some(byte_range.end);

            let base_line_offset = item
                .content
                .get(..byte_range.start)
                .map_or(0, |prefix| prefix.bytes().filter(|&b| b == b'\n').count());
            for (rel_idx, (rel_start, line)) in
                lines_with_byte_offsets(window_text).into_iter().enumerate()
            {
                if byte_range.start == 0 && rel_idx < prefix_lines {
                    continue;
                }
                total_window_lines += 1;
                if rendered.len() >= max_lines {
                    continue;
                }
                let offset = base_line_offset + rel_idx;
                let line_start = byte_range.start + rel_start;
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
                line_meta.push(CompactLineMeta {
                    line_start_in_content: line_start,
                    window_index: win_idx,
                });
            }
        }

        let dropped_trailing_lines = short && total_window_lines > rendered.len();
        let truncated_before = first_win_start.is_some_and(|s| s > 0) || line_truncated_before;
        let truncated_after = last_win_end.is_some_and(|e| e < item.content.len())
            || dropped_trailing_lines
            || line_truncated_after;
        let has_multiple_windows = line_meta
            .windows(2)
            .any(|pair| pair[0].window_index != pair[1].window_index);

        return CompactPreview {
            from: 0,
            total_lines: total_window_lines,
            truncated_before,
            truncated_after,
            truncated_between_windows: has_window_gap && has_multiple_windows,
            lines_truncated_after: dropped_trailing_lines,
            lines: rendered,
            line_meta,
            visible_byte_spans,
        };
    }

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
        anchor.saturating_sub(before).max(prefix_lines)
    } else {
        0
    };

    let mut rendered = Vec::new();
    let mut line_meta = Vec::new();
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
        line_meta.push(CompactLineMeta {
            line_start_in_content: line_start,
            window_index: 0,
        });
    }

    let dropped_trailing_lines = short && total_lines > from.saturating_add(max_lines);

    CompactPreview {
        from,
        total_lines,
        truncated_before: (short && from > prefix_lines) || line_truncated_before,
        truncated_after: dropped_trailing_lines || line_truncated_after,
        truncated_between_windows: false,
        lines_truncated_after: dropped_trailing_lines,
        lines: rendered,
        line_meta,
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

    #[test]
    fn compact_preview_truncation_preserves_utf8_boundaries_and_recomputes_window_spans() {
        use std::path::PathBuf;
        use zg_engine::api::context::result::{
            ContextItemKind, ContextItemStatus, ContextPageSpan, LocalPageLocation, MatchedBy,
            WordPageCompleteness, WordPageLocatorMethod,
        };

        let p8 = "第八页中文内容";
        let p9 = "第九页后续内容";
        let content = format!("{p8}\n{p9}");
        let range = ContentRange::Word {
            verified_pages: vec![8, 9],
            coarse_evidence_pages: Vec::new(),
            completeness: WordPageCompleteness::Complete,
            unavailable_reasons: Vec::new(),
            start_byte_offset: 0,
            end_byte_offset: content.len(),
        };
        let item = ContextItem {
            kind: ContextItemKind::IndexedEntity,
            rank: 1,
            absolute_path: PathBuf::from("/ws/cn.docx"),
            relative_path: PathBuf::from("cn.docx"),
            range: range.clone(),
            excerpt_range: None,
            content_range: range,
            match_ranges: Vec::new(),
            content_windows: Vec::new(),
            pdf_boxes: Vec::new(),
            source_page_spans: vec![
                ContextPageSpan {
                    start_byte: 0,
                    end_byte: p8.len(),
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![8],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
                ContextPageSpan {
                    start_byte: p8.len() + 1,
                    end_byte: content.len(),
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![9],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
            ],
            media: Vec::new(),
            retrieval_evidence: Vec::new(),
            embedding_truncated: false,
            content: content.clone(),
            outline: None,
            content_role: None,
            status: ContextItemStatus::Fresh,
            score: Some(1.0),
            matched_by: MatchedBy::Fts,
            metadata: None,
            entity_id: None,
            container: None,
            trace: None,
            query_groups: Vec::new(),
            selection_reason: None,
            coverage_group: None,
        };

        let full = compact_preview(&item, false);
        assert_eq!(
            full.line_boundary_source_bytes(),
            vec![0, p8.len(), p8.len() + p9.len()]
        );

        // Cut inside multi-byte UTF-8 character of page 8 (`p8.len() - 1` is mid-char).
        let mid_cn = full.truncate_to_source_bytes(&item, 7);
        assert_eq!(mid_cn.lines.len(), 1);
        assert_eq!(mid_cn.lines[0].1.text, "第八...");
        assert_eq!(mid_cn.visible_byte_spans, vec![0..6]);
        let agg = item
            .locate_preview_pages(&mid_cn.visible_byte_spans)
            .expect("pages");
        assert_eq!(agg.verified_pages, vec![8]);

        // Cut at exact page 8 boundary: keeps full line without `...`, drops page 9 cleanly.
        let p8_exact = full.truncate_to_source_bytes(&item, p8.len());
        assert_eq!(p8_exact.lines.len(), 1);
        assert_eq!(p8_exact.lines[0].1.text, p8);
        assert!(p8_exact.lines_truncated_after);
        assert_eq!(p8_exact.visible_byte_spans, vec![0..p8.len()]);
        let agg8 = item
            .locate_preview_pages(&p8_exact.visible_byte_spans)
            .expect("pages");
        assert_eq!(agg8.verified_pages, vec![8]);

        // Cut to 0 bytes -> empty spans -> locate_preview_pages returns None (zero stale pages).
        let zero = full.truncate_to_source_bytes(&item, 0);
        assert!(zero.lines.is_empty());
        assert!(zero.visible_byte_spans.is_empty());
        assert!(
            item.locate_preview_pages(&zero.visible_byte_spans)
                .is_none()
        );
    }
}
