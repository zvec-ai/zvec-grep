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
            fragments.push(Range::Byte(
                ByteRange::new(start as u64, end as u64).expect("ordered byte offsets"),
            ));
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

/// A UTF-8 boundary for the longest suffix that fits the overlap budget.
pub(super) fn overlap_start(text: &str, range: std::ops::Range<usize>, max_chars: usize) -> usize {
    let mut units = 0;
    for (offset, character) in text[range.clone()].char_indices().rev() {
        units += character.len_utf16();
        if units > max_chars {
            return range.start + offset + character.len_utf8();
        }
    }
    range.start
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
            return best_end.unwrap_or(offset);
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
