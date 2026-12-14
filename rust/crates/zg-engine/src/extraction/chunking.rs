use crate::domain::{ByteRange, Range};
use crate::extraction::ExtractedFragment;
use crate::utils::{byte_offset_at_utf16_ceil, byte_offset_at_utf16_floor, utf16_len};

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
    while start < text.len() {
        let rest = &text[start..];
        let mut count = byte_offset_at_utf16_floor(rest, max_chars);
        if count == 0 {
            count = byte_offset_at_utf16_ceil(rest, max_chars);
        }
        if count < rest.len()
            && let Some(newline) = rest[..count].rfind('\n')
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
        let current = &text[start..end];
        let next = byte_offset_at_utf16_ceil(
            current,
            utf16_len(current).saturating_sub(overlap_chars).max(1),
        );
        start += next;
    }
    fragments
}
