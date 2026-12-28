use crate::{
    EngineError,
    domain::{Content, Range, TextRange},
    utils::{line_byte_offsets, utf16_len},
};

use crate::extraction::{ChunkOptions, ExtractedEntity, chunking::text_cut};

const DEFAULT_TEXT_CHUNK_CHARS: usize = 3_600;
const DEFAULT_TEXT_CHUNK_OVERLAP_CHARS: usize = 540;

/// Extracts plain-text entities under the resolved chunk options.
///
/// # Errors
/// Returns an invalid-argument error when the chunk options are invalid.
pub fn extract(
    text: &str,
    options: ChunkOptions,
) -> Result<Vec<ExtractedEntity>, EngineError> {
    let (max_chars, overlap_chars) = resolve_options(options)?;
    Ok(extract_plain_text_entities(text, max_chars, overlap_chars))
}

#[must_use]
pub fn extract_plain_text_entities(
    text: &str,
    max_chars: usize,
    overlap_chars: usize,
) -> Vec<ExtractedEntity> {
    chunk_text(text, max_chars, overlap_chars)
        .into_iter()
        .map(|chunk| ExtractedEntity {
            source_range: Range::Text(chunk.range),
            source_map: None,
            content: Content::Text(chunk.text.to_owned()),
            metadata: None,
            fragments: vec![Range::Full],
        })
        .collect()
}

fn resolve_options(options: ChunkOptions) -> Result<(usize, usize), EngineError> {
    let max_chars = options.max_chunk_chars.unwrap_or(DEFAULT_TEXT_CHUNK_CHARS);
    let overlap_chars = options
        .chunk_overlap_chars
        .unwrap_or(DEFAULT_TEXT_CHUNK_OVERLAP_CHARS);
    if max_chars == 0 {
        return Err(EngineError::invalid_argument(
            "text extractor requires a positive integer chunk size",
        ));
    }
    if overlap_chars >= max_chars {
        return Err(EngineError::invalid_argument(
            "text extractor requires overlap to be smaller than chunk size",
        ));
    }
    Ok((max_chars, overlap_chars))
}

#[derive(Debug)]
pub struct TextChunk<'text> {
    text: &'text str,
    pub range: TextRange,
}

/// Splits text into chunks bounded by `max_chars` UTF-16 units with overlap.
///
/// # Panics
/// Never panics: chunk boundaries are derived from `text` itself.
#[must_use]
pub fn chunk_text(text: &str, max_chars: usize, overlap_chars: usize) -> Vec<TextChunk<'_>> {
    if text.trim().is_empty() {
        return Vec::new();
    }

    let lines = text.split('\n').collect::<Vec<_>>();
    let line_offsets = line_byte_offsets(text);
    let mut chunks = Vec::new();
    let mut start_index = 0;
    let mut covered_lines = 0;

    while start_index < lines.len() {
        if utf16_len(lines[start_index]) + 1 > max_chars {
            split_long_line(
                lines[start_index],
                start_index,
                line_offsets[start_index],
                max_chars,
                &mut chunks,
            );
            start_index += 1;
            covered_lines = start_index;
            continue;
        }

        let mut used_chars = 0;
        let mut end_index = start_index;
        while end_index < lines.len() {
            let line_length = utf16_len(lines[end_index]) + 1;
            if used_chars + line_length > max_chars && end_index > start_index {
                break;
            }
            used_chars += line_length;
            end_index += 1;
        }

        let end_line_index = end_index - 1;
        let end = line_offsets[end_line_index] + lines[end_line_index].len();
        if start_index < covered_lines && text[line_offsets[covered_lines]..end].trim().is_empty() {
            // Drop the overlap so the whitespace can fit alongside the next nonblank line.
            start_index = covered_lines;
            continue;
        }
        covered_lines = end_index;
        let chunk = &text[line_offsets[start_index]..end];
        if !chunk.trim().is_empty() {
            chunks.push(TextChunk {
                text: chunk,
                range: TextRange::from_coordinates(
                    line_offsets[start_index],
                    end,
                    start_index + 1,
                    end_index,
                    0,
                    lines[end_line_index].len(),
                )
                .expect("chunk coordinates refer to source lines"),
            });
        }

        if end_index >= lines.len() {
            break;
        }
        start_index =
            compute_next_start_line(&lines, start_index, end_index, max_chars, overlap_chars);
    }

    chunks
}

fn split_long_line<'text>(
    line: &'text str,
    line_index: usize,
    line_offset: usize,
    max_chars: usize,
    chunks: &mut Vec<TextChunk<'text>>,
) {
    let mut byte_offset = 0;
    while byte_offset < line.len() {
        let rest = &line[byte_offset..];
        let slice_bytes = text_cut(rest, max_chars);
        let slice = &rest[..slice_bytes];
        if !slice.trim().is_empty() {
            chunks.push(TextChunk {
                text: slice,
                range: TextRange::from_coordinates(
                    line_offset + byte_offset,
                    line_offset + byte_offset + slice_bytes,
                    line_index + 1,
                    line_index + 1,
                    byte_offset,
                    byte_offset + slice_bytes,
                )
                .expect("chunk coordinates refer to a source line"),
            });
        }
        byte_offset += slice_bytes;
    }
}

fn compute_next_start_line(
    lines: &[&str],
    start_index: usize,
    end_index: usize,
    max_chars: usize,
    overlap_chars: usize,
) -> usize {
    if overlap_chars == 0 {
        return end_index;
    }

    let mut overlap_lines = 0;
    let mut overlap_count = 0;
    for index in (start_index..end_index).rev() {
        if overlap_count >= overlap_chars {
            break;
        }
        overlap_count += utf16_len(lines[index]) + 1;
        overlap_lines += 1;
    }

    // The next chunk must still have room for the line after the overlap,
    // otherwise it stops at `end_index` again and only repeats emitted lines.
    let next_line_length = utf16_len(lines[end_index]) + 1;
    while overlap_lines > 0 && overlap_count + next_line_length > max_chars {
        overlap_count -= utf16_len(lines[end_index - overlap_lines]) + 1;
        overlap_lines -= 1;
    }

    let next_start = end_index - overlap_lines;
    if next_start > start_index {
        next_start
    } else {
        end_index
    }
}

#[cfg(test)]
mod tests {
    use super::{chunk_text, extract};
    use crate::domain::{Content, Range, TextRange};
    use crate::extraction::{ChunkOptions, test_content};

    #[test]
    fn unicode_chunks_obey_the_budget_and_advance_at_tiny_limits() {
        for (text, max_chars, expected) in [
            ("aaa😀z", 4, vec!["aaa", "😀z"]),
            ("a😀z", 2, vec!["a", "😀", "z"]),
            ("😀a😀", 1, vec!["😀", "a", "😀"]),
        ] {
            let chunks = chunk_text(text, max_chars, 0);
            assert_eq!(
                chunks.iter().map(|chunk| chunk.text).collect::<Vec<_>>(),
                expected
            );
            let mut end = 0;
            for chunk in chunks {
                assert!(
                    crate::utils::utf16_len(chunk.text) <= max_chars
                        || (max_chars == 1 && chunk.text.chars().count() == 1)
                );
                assert_eq!(chunk.range.start_byte_offset(), end);
                end = chunk.range.end_byte_offset();
                assert_eq!(&text[chunk.range.start_byte_offset()..end], chunk.text);
            }
            assert_eq!(end, text.len());
        }
    }

    #[test]
    fn long_lines_keep_punctuation_cuts_and_exact_source_coverage() {
        let prefix = "aaaaaaa.;-";
        let short = chunk_text(prefix, 10, 0);
        assert_eq!(short.len(), 1);
        assert_eq!(short[0].text, prefix);

        let text = format!("{prefix}{}", "中😀z".repeat(16 * 1024));
        let chunks = chunk_text(&text, 10, 0);
        assert_eq!(chunks[0].text, "aaaaaaa.");
        let mut end = 0;
        for chunk in chunks {
            assert!(crate::utils::utf16_len(chunk.text) <= 10);
            assert_eq!(chunk.range.start_byte_offset(), end);
            end = chunk.range.end_byte_offset();
            assert_eq!(&text[chunk.range.start_byte_offset()..end], chunk.text);
        }
        assert_eq!(end, text.len());
    }

    #[test]
    fn validates_chunks_ranges_and_overlap_like_typescript() {
        let text = "alpha beta\ngamma delta\nepsilon zeta\n";
        let chunks = extract(
            text,
            ChunkOptions {
                max_chunk_chars: Some(18),
                chunk_overlap_chars: Some(6),
            },
        )
        .expect("text extraction");
        assert!(chunks.len() >= 2);
        assert_eq!(
            *chunks[0].source_range(),
            Range::Text(TextRange::from_coordinates(0, 10, 1, 1, 0, 10).expect("first line"))
        );
        for chunk in &chunks {
            let Content::Text(text) = &test_content(chunk) else {
                panic!("text fragment expected");
            };
            assert!(text.chars().count() <= 18);
        }
    }

    #[test]
    fn splits_long_unicode_lines_on_character_boundaries() {
        let text = format!("前言\r\nprefix {} suffix\r\n尾声", "😀".repeat(20));
        let line_starts = [0, "前言\r\n".len(), text.len() - "尾声".len()];
        for max_chars in [1, 10] {
            let chunks = extract(
                &text,
                ChunkOptions {
                    max_chunk_chars: Some(max_chars),
                    chunk_overlap_chars: Some(0),
                },
            )
            .expect("unicode extraction");
            assert!(chunks.len() >= 3);
            for chunk in chunks {
                let Content::Text(content) = test_content(&chunk) else {
                    panic!("text fragment expected");
                };
                assert!(content.chars().count() <= max_chars);
                let Range::Text(range) = *chunk.source_range() else {
                    panic!("text range expected");
                };
                assert_eq!(
                    text.get(range.start_byte_offset()..range.end_byte_offset()),
                    Some(content.as_str())
                );
                assert_eq!(
                    range.start_byte_offset(),
                    line_starts[range.start_line() - 1] + range.start_byte_column()
                );
                assert_eq!(
                    range.end_byte_offset(),
                    line_starts[range.end_line() - 1] + range.end_byte_column()
                );
            }
        }

        let whitespace = "\t中😀 \r\n\r\n";
        let chunks = extract(whitespace, ChunkOptions::default()).expect("whitespace extraction");
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            test_content(&chunks[0]),
            Content::Text(whitespace.to_owned())
        );
        let Range::Text(range) = chunks[0].source_range() else {
            panic!("text range expected");
        };
        assert_eq!(
            crate::utils::slice_text(
                whitespace,
                range.start_byte_offset(),
                range.end_byte_offset()
            )
            .expect("full source span"),
            whitespace
        );
        assert_eq!((range.end_line(), range.end_byte_column()), (3, 0));
    }

    #[test]
    fn rejects_invalid_options_and_empty_metadata() {
        assert!(
            extract(
                "value",
                ChunkOptions {
                    max_chunk_chars: Some(0),
                    chunk_overlap_chars: None,
                }
            )
            .is_err()
        );
        assert!(
            extract(
                "value",
                ChunkOptions {
                    max_chunk_chars: Some(10),
                    chunk_overlap_chars: Some(10),
                }
            )
            .is_err()
        );

        assert!(
            extract(" \n\t", ChunkOptions::default())
                .expect("blank extraction")
                .is_empty()
        );
    }

    #[test]
    fn retries_without_overlap_when_only_whitespace_is_new() {
        let text = format!("{}\nb\n", "a".repeat(3_597));
        let chunks = extract(&text, ChunkOptions::default()).expect("text extraction");
        assert_eq!(chunks.len(), 1);

        let chunks = chunk_text("aaaa\nb\n \ncccc", 7, 3);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].text, "aaaa\nb");
        assert_eq!(chunks[1].text, " \ncccc");

        let chunks = chunk_text("aaaa\nb\n \ncc", 7, 3);
        assert_eq!(chunks[1].text, "b\n \ncc");
    }

    #[test]
    fn overlap_never_emits_a_chunk_contained_in_the_previous_one() {
        let prefix = ["a".repeat(10), "b".repeat(40), "c".repeat(40)];
        let options = ChunkOptions {
            max_chunk_chars: Some(100),
            chunk_overlap_chars: Some(54),
        };

        for next in ["d".repeat(80), "d".repeat(150), "😀".repeat(40)] {
            let text = [prefix[0].as_str(), &prefix[1], &prefix[2], &next].join("\n");
            let chunks = extract(&text, options).expect("text extraction");
            assert!(chunks.len() >= 2);
            let ranges: Vec<TextRange> = chunks
                .iter()
                .map(|chunk| match *chunk.source_range() {
                    Range::Text(range) => range,
                    _ => panic!("text range expected"),
                })
                .collect();
            for pair in ranges.windows(2) {
                assert!(
                    pair[1].end_byte_offset() > pair[0].end_byte_offset(),
                    "chunk {:?} repeats {:?}",
                    pair[1],
                    pair[0],
                );
            }
            assert_eq!(
                ranges.last().expect("non-empty chunks").end_byte_offset(),
                text.len()
            );
        }

        // Drops only enough overlap lines from the front to fit the next line.
        let partial_text = [prefix[0].as_str(), &prefix[1], &prefix[2], &"d".repeat(50)].join("\n");
        let partial = extract(&partial_text, options).expect("partial overlap");
        let line_spans: Vec<(usize, usize)> = partial
            .iter()
            .map(|chunk| match *chunk.source_range() {
                Range::Text(range) => (range.start_line(), range.end_line()),
                _ => panic!("text range expected"),
            })
            .collect();
        assert_eq!(line_spans, vec![(1, 3), (3, 4)]);

        // Preserves full overlap when the following line already fits.
        let full_overlap_text = [
            "a".repeat(30),
            "b".repeat(30),
            "c".repeat(20),
            "d".repeat(20),
            "e".repeat(40),
        ]
        .join("\n");
        let full_overlap = extract(
            &full_overlap_text,
            ChunkOptions {
                max_chunk_chars: Some(100),
                chunk_overlap_chars: Some(40),
            },
        )
        .expect("full overlap");
        let full_spans: Vec<(usize, usize)> = full_overlap
            .iter()
            .map(|chunk| match *chunk.source_range() {
                Range::Text(range) => (range.start_line(), range.end_line()),
                _ => panic!("text range expected"),
            })
            .collect();
        assert_eq!(full_spans, vec![(1, 3), (2, 4), (3, 5)]);

        // Default budget (3600 / 540): twelve 290-char lines followed by a 3300-char line
        // drops one overlap line (582 + 3301 > 3600) and keeps the last (291 + 3301 <= 3600).
        // A 3310-char line cannot fit any overlap line and starts directly on line 13.
        for (tail_len, expected) in [
            (3_300, vec![(1, 12), (12, 13)]),
            (3_310, vec![(1, 12), (13, 13)]),
        ] {
            let mut default_lines: Vec<String> = (0..12).map(|_| "x".repeat(290)).collect();
            default_lines.push("y".repeat(tail_len));
            let default_text = default_lines.join("\n");
            let default_chunks = extract(&default_text, ChunkOptions::default()).expect("default");
            let default_spans: Vec<(usize, usize)> = default_chunks
                .iter()
                .map(|chunk| match *chunk.source_range() {
                    Range::Text(range) => (range.start_line(), range.end_line()),
                    _ => panic!("text range expected"),
                })
                .collect();
            assert_eq!(default_spans, expected);
        }
    }
}
