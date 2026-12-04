use std::ops::Range;

use crate::{
    EngineResult,
    domain::{Content, EntityMetadata, PdfSourceMap, Range as SourceRange},
    extraction::{
        ChunkOptions, ExtractedEntity, chunk_options_for_metadata, chunking::text_fragments,
        markdown, text::chunk_text,
    },
    utils::line_byte_offsets,
};

use super::PdfMarkdownSource;

const MAX_PAGES: usize = 2;
const OVERLAP_CHARS: usize = markdown::DEFAULT_MARKDOWN_CHUNK_OVERLAP_CHARS;

pub(super) fn extract(
    source: &PdfMarkdownSource,
    options: ChunkOptions,
) -> EngineResult<Vec<ExtractedEntity>> {
    let (max_chars, overlap) = markdown::resolve_options(options)?;
    let text = &source.text.text;
    let sections = markdown::section_ranges(text, &line_byte_offsets(text))?;
    let mut entities = Vec::new();
    if sections.is_empty() {
        // Plain-text candidates can already overlap. Carry the covered range
        // across candidates so their overlap is counted only once.
        let mut tail = 0..0;
        for chunk in chunk_text(text, max_chars, overlap) {
            let mut range = chunk.range.start_byte_offset()..chunk.range.end_byte_offset();
            // Long single lines and chunks that fit only one line have no
            // line overlap. Bridge those seams too, within the shared budget.
            if range.start >= tail.end && !tail.is_empty() {
                let start =
                    overlap_start(text, tail.start..range.start, overlap.min(OVERLAP_CHARS));
                if start < tail.end {
                    range.start = start;
                }
            }
            append_windows(
                source,
                range,
                None,
                (max_chars, overlap),
                &mut tail,
                &mut entities,
            )?;
        }
    } else {
        for (range, metadata) in sections {
            let budget = chunk_options_for_metadata(max_chars, overlap, Some(&metadata));
            let mut tail = range.start..range.start;
            append_windows(
                source,
                range,
                Some(&metadata),
                budget,
                &mut tail,
                &mut entities,
            )?;
        }
    }
    Ok(entities)
}

/// `tail` is the reusable suffix of the preceding window. Its end is the
/// first byte of new input, even if a plain-text candidate starts earlier.
fn append_windows(
    source: &PdfMarkdownSource,
    range: Range<usize>,
    metadata: Option<&EntityMetadata>,
    (fragment_max, fragment_overlap): (usize, usize),
    tail: &mut Range<usize>,
    entities: &mut Vec<ExtractedEntity>,
) -> EngineResult<()> {
    let text = &source.text.text;
    let mut start = range.start.max(tail.start);
    let mut covered = range.start.max(tail.end);
    while covered < range.end {
        let (page_end, last_page_start) = two_page_end(&source.source_map, start..range.end);
        let end = start + markdown::section_entity_cut(&text[start..page_end]);
        if start < covered && (end <= covered || text[covered..end].trim().is_empty()) {
            // Old text uses up the budget. Try just its last page, then drop
            // the overlap altogether if that still leaves no room to advance.
            start = if last_page_start > start {
                last_page_start.min(covered)
            } else {
                covered
            };
            continue;
        }
        let content = &text[start..end];
        if content.trim().is_empty() {
            *tail = end..end;
        } else {
            let map = source.source_map.slice(start..end, content)?;
            entities.push(ExtractedEntity {
                index: entities.len(),
                source_range: SourceRange::Pdf(map.locate(0..content.len())?.into()),
                source_map: Some(map.into()),
                fragments: text_fragments(content, fragment_max, fragment_overlap),
                content: Content::Text(content.to_owned()),
                metadata: metadata.cloned(),
            });
            let floor = if end == page_end && end < range.end {
                last_page_start
            } else {
                start
            };
            *tail = overlap_start(text, floor..end, OVERLAP_CHARS)..end;
        }
        covered = end;
        start = tail.start;
    }
    Ok(())
}

/// Stop before the first source block on a third distinct physical page.
/// Unmapped inter-page separators have no page of their own.
fn two_page_end(map: &PdfSourceMap, range: Range<usize>) -> (usize, usize) {
    let mut pages = Vec::with_capacity(MAX_PAGES);
    let mut previous = None;
    let mut last_page_start = range.start;
    // At most three UTF-8 bytes fit per UTF-16 unit. Later blocks cannot
    // constrain an indexable window, even on a single very dense page.
    let probe_end = range.end.min(
        range
            .start
            .saturating_add(3 * markdown::MAX_SECTION_ENTITY_CHARS),
    );
    for part in map.parts_in(range.start..probe_end) {
        let page = part.block.page;
        if previous == Some(page) {
            continue;
        }
        if !pages.contains(&page) {
            if pages.len() == MAX_PAGES {
                return (part.range.start, last_page_start);
            }
            pages.push(page);
        }
        last_page_start = range.start.max(part.range.start);
        previous = Some(page);
    }
    (range.end, last_page_start)
}

fn overlap_start(text: &str, range: Range<usize>, max_chars: usize) -> usize {
    let mut units = 0;
    for (offset, character) in text[range.clone()].char_indices().rev() {
        units += character.len_utf16();
        if units > max_chars {
            return range.start + offset + character.len_utf8();
        }
    }
    range.start
}
