use crate::domain::{ByteRange, Range};
use crate::utils::{byte_offset_at_utf16_ceil, byte_offset_at_utf16_floor, utf16_len};

/// Select exact source ranges, retaining delimiters and surrounding whitespace.
/// Whitespace-only ranges remain in the entity without creating embedding inputs.
pub(super) fn text_fragments(text: &str, max_chars: usize, overlap_chars: usize) -> Vec<Range> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    if utf16_len(text) <= max_chars {
        return vec![Range::Full];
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
            fragments.push(Range::Byte(
                ByteRange::new(start as u64, end as u64).expect("ordered byte offsets"),
            ));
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

#[cfg(test)]
mod tests {
    use super::text_fragments;
    use crate::domain::Range;

    fn byte_spans(ranges: &[Range]) -> Vec<(u64, u64)> {
        ranges
            .iter()
            .map(|range| match range {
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
