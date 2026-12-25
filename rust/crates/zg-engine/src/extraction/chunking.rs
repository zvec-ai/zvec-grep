use crate::domain::{ByteRange, Range};
use crate::extraction::ExtractedFragment;
use crate::utils::{byte_offset_at_utf16_ceil, byte_offset_at_utf16_floor, utf16_len};
use unicode_segmentation::UnicodeSegmentation;

/// Select exact source ranges, retaining delimiters and surrounding whitespace.
/// Whitespace-only ranges remain in the entity without creating embedding inputs.
pub(super) fn text_fragments(
    text: &str,
    max_chars: usize,
    overlap_chars: usize,
) -> Vec<ExtractedFragment> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    if utf16_len(text) <= max_chars {
        return vec![ExtractedFragment::from_range(Range::Full)];
    }
    let mut fragments = Vec::new();
    let mut start = 0;
    let mut prev_end = 0;
    while start < text.len() {
        let rest = &text[start..];
        let mut count = byte_offset_at_utf16_floor(rest, max_chars);
        if count == 0 {
            count = byte_offset_at_utf16_ceil(rest, max_chars);
        }
        if count < rest.len()
            && let Some(newline) = rest[..count].rfind('\n')
            && start + newline + 1 > prev_end
            && utf16_len(&rest[..=newline]) >= max_chars.saturating_mul(7) / 10
        {
            count = newline + 1;
        }
        let end = start + count;
        if !text[start..end].trim().is_empty() {
            fragments.push(ExtractedFragment::from_range(Range::Byte(
                ByteRange::new(start as u64, end as u64).expect("ordered byte offsets"),
            )));
        }
        if end == text.len() {
            break;
        }
        prev_end = end;
        let current = &text[start..end];
        let next_char_utf16 = text[end..].chars().next().map_or(0, char::len_utf16);
        let effective_overlap = overlap_chars.min(max_chars.saturating_sub(next_char_utf16));
        let next = byte_offset_at_utf16_ceil(
            current,
            utf16_len(current).saturating_sub(effective_overlap).max(1),
        );
        start += next;
    }
    fragments
}

/// Start with the longest suffix within the budget, then skip a partial
/// leading word. The preceding entity already contains that word.
pub(super) fn overlap_start(text: &str, range: std::ops::Range<usize>, max_chars: usize) -> usize {
    let window = &text[range.clone()];
    let mut units = 0;
    for (offset, character) in window.char_indices().rev() {
        units += character.len_utf16();
        if units > max_chars {
            let cut = offset + character.len_utf8();
            if let Some(word) = crossing_word(window, cut) {
                let rest = &window[word.end..];
                if !rest.trim_start().is_empty() {
                    return range.end - rest.trim_start().len();
                }
                if !rest.is_empty() {
                    // Keep separators so literal searches can join the windows.
                    return range.start + word.end;
                }
                // A single unbroken token spans the entire overlap. Retain
                // the bridge for fragment alignment across hard size cuts.
            }
            return range.start + cut;
        }
    }
    range.start
}

/// Find a Unicode word straddling a proposed byte offset, without treating
/// every pair of adjacent letters (e.g. Han characters) as one word.
fn crossing_word(text: &str, cut: usize) -> Option<std::ops::Range<usize>> {
    let (left, right) = text.split_at(cut);
    if left.is_empty()
        || right.is_empty()
        || left.ends_with(char::is_whitespace)
        || right.starts_with(char::is_whitespace)
    {
        return None;
    }
    let base = left.trim_end_matches(|c: char| !c.is_whitespace()).len();
    text[base..]
        .unicode_word_indices()
        .take_while(|(start, _)| base + start < cut)
        .find_map(|(start, word)| {
            let start = base + start;
            let end = start + word.len();
            (end > cut).then_some(start..end)
        })
}

pub(super) fn text_cut(text: &str, max_chars: usize) -> usize {
    find_cut(text, max_chars, false)
}

pub(super) fn section_cut(text: &str, max_chars: usize) -> usize {
    find_cut(text, max_chars, true)
}

/// Return a UTF-8 byte boundary within the UTF-16 budget. Near the limit,
/// prefer the end of a paragraph, then a line, then punctuation or a word.
fn find_cut(text: &str, max_chars: usize, cjk_punctuation: bool) -> usize {
    if text.len() <= max_chars {
        return text.len();
    }
    let min_position = max_chars.saturating_mul(7) / 10;
    let mut best_end = None;
    let mut best_score = 0;
    let mut position = 0;
    let mut blank_line = true;
    for (offset, character) in text.char_indices() {
        if position + character.len_utf16() > max_chars {
            // A single supplementary character must still advance a tiny budget.
            if offset == 0 {
                return character.len_utf8();
            }
            let cut = best_end.unwrap_or(offset);
            // Bound lookahead for long unbroken lines. A word too large for
            // any window still needs a hard cut to guarantee progress.
            let probe = text.floor_char_boundary(text.len().min(offset.saturating_mul(2)));
            if let Some(word) = crossing_word(&text[..probe], cut)
                && word.start > 0
                && !text[..word.start].trim().is_empty()
                && utf16_len(&text[word.clone()]) <= max_chars
            {
                return word.start;
            }
            return cut;
        }
        let score = match character {
            '\n' if blank_line => 6,
            '\n' => 5,
            '.' | '!' | '?' => 4,
            '。' | '！' | '？' if cjk_punctuation => 4,
            ',' | ';' | ':' => 3,
            '，' | '；' | '：' | '、' if cjk_punctuation => 3,
            ' ' | '\t' => 2,
            '-' | '/' | '\\' => 1,
            _ => 0,
        };
        if position >= min_position && score > 0 && score >= best_score {
            best_score = score;
            best_end = Some(offset + character.len_utf8());
        }
        blank_line = character == '\n' || (blank_line && character.is_whitespace());
        position += character.len_utf16();
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::text_fragments;
    use crate::domain::Range;
    use crate::extraction::ExtractedFragment;

    fn byte_spans(fragments: &[ExtractedFragment]) -> Vec<(u64, u64)> {
        fragments
            .iter()
            .map(|fragment| match &fragment.range {
                Range::Byte(span) => (span.start_offset(), span.end_offset()),
                other => panic!("expected byte fragment range, got {other:?}"),
            })
            .collect()
    }

    #[test]
    fn fragments_always_advance_end_offset_with_high_overlap_and_newlines() {
        let text = format!("{}\n{}", "a".repeat(99), "b".repeat(80));
        let spans = byte_spans(&text_fragments(&text, 100, 85));
        assert!(spans.len() >= 2);
        for pair in spans.windows(2) {
            assert!(
                pair[1].1 > pair[0].1,
                "fragment {:?} did not advance past {:?}",
                pair[1],
                pair[0]
            );
        }
        assert_eq!(spans.last().expect("non-empty spans").1, text.len() as u64);
    }

    #[test]
    fn fragments_always_advance_across_surrogate_pairs_at_max_overlap() {
        let text = format!("a{}😀ccccc", "b".repeat(9));
        let spans = byte_spans(&text_fragments(&text, 10, 9));
        assert!(spans.len() >= 2);
        for pair in spans.windows(2) {
            assert!(
                pair[1].1 > pair[0].1,
                "fragment {:?} did not advance past {:?}",
                pair[1],
                pair[0]
            );
        }
        assert_eq!(spans.last().expect("non-empty spans").1, text.len() as u64);
    }
}
