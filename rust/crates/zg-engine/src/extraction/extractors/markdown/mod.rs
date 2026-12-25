use crate::extraction::sectioning::{Heading, Section, split_sections};
use crate::{
    EngineError,
    domain::{Content, EntityMetadata, MarkdownMetadata, Range},
    utils::{byte_offset_at_utf16_ceil, take_utf16, utf16_len},
};
use unicode_segmentation::UnicodeSegmentation;

use super::plain_text::extract_plain_text_entities;
use crate::extraction::{
    ChunkOptions, ExtractedEntity, chunk_options_for_metadata,
    chunking::{overlap_start, section_cut, text_fragments},
    source_map::{SourceMap, TextSourceMap},
};

const DEFAULT_MARKDOWN_CHUNK_CHARS: usize = 3_600;
pub(super) const DEFAULT_MARKDOWN_CHUNK_OVERLAP_CHARS: usize = 540;
// Keep several retrieval windows of context, with stable entity boundaries
// even when a different embedding model changes the fragment budget.
pub(crate) const MAX_SECTION_ENTITY_CHARS: usize = 4 * DEFAULT_MARKDOWN_CHUNK_CHARS;
// Labels are repeated on each entity and in FTS. Bound them independently of
// the model's fragment budget. The complete title stays in the source text.
const MAX_HEADING_CHARS: usize = 512;
const MAX_SCOPE_CHARS: usize = 1_024;

pub(super) fn extract(
    text: &str,
    options: ChunkOptions,
) -> Result<Vec<ExtractedEntity>, EngineError> {
    let (max_chars, overlap_chars) = resolve_options(options)?;
    let source_map = TextSourceMap::new(text);
    let sections = section_ranges(text, source_map.line_starts())?;
    if sections.is_empty() {
        return Ok(extract_plain_text_entities(text, max_chars, overlap_chars));
    }
    let mut entities = Vec::new();
    for (section, metadata) in sections {
        let (content_max, content_overlap) =
            chunk_options_for_metadata(max_chars, overlap_chars, Some(&metadata));
        let mut start = section.start;
        let mut covered = start;
        while covered < section.end {
            let end = start + section_entity_cut(&text[start..section.end]);
            if start < covered && (end <= covered || text[covered..end].trim().is_empty()) {
                // A long whitespace gap can leave only repeated content.
                // Drop the overlap and retry from the first uncovered byte.
                start = covered;
                continue;
            }
            let part = start..end;
            covered = end;
            let content = &text[part.clone()];
            let fragments = text_fragments(content, content_max, content_overlap);
            if fragments.is_empty() {
                start = end;
                continue;
            }
            if end < section.end {
                start = overlap_start(text, part.clone(), DEFAULT_MARKDOWN_CHUNK_OVERLAP_CHARS);
            }
            entities.push(ExtractedEntity {
                source_range: Range::Text(source_map.map_range(part)?),
                source_map: None,
                fragments,
                content: Content::Text(content.to_owned()),
                metadata: Some(metadata.clone()),
            });
        }
    }
    Ok(entities)
}

/// Keep each original section distinct, even when sibling titles match.
pub(super) fn section_ranges(
    text: &str,
    line_starts: &[usize],
) -> Result<Vec<(std::ops::Range<usize>, EntityMetadata)>, EngineError> {
    let lines = text.split('\n').collect::<Vec<_>>();
    let headings = scan_headings(&lines, line_starts);
    Ok(split_sections(text, &headings)?
        .into_iter()
        .map(|section| {
            let metadata = markdown_metadata(&section);
            (section.range, metadata)
        })
        .collect())
}

pub(super) fn section_entity_cut(text: &str) -> usize {
    let cut = section_cut(text, MAX_SECTION_ENTITY_CHARS);
    if cut == text.len() {
        return cut;
    }
    let window = |text| take_utf16(text, MAX_SECTION_ENTITY_CHARS);
    let (part, rest) = text.split_at(cut);
    if !part.trim().is_empty() && !window(rest).trim().is_empty() {
        return cut;
    }

    // An entity needs searchable text. Move the boundary through a long
    // separator so both neighbours can retain their share of the whitespace.
    let full = window(text);
    // Reserve a whitespace-delimited term as a unit. Punctuation inside a
    // filename or hyphenated word isn't a boundary for every FTS analyzer.
    let body = full.trim_end();
    if let Some(term) = body.split_whitespace().next_back() {
        let start = body.len() - term.len();
        let remaining = &text[full.len()..];
        if !window(remaining).trim().is_empty() {
            return full.len();
        }
        // A retry can drop the overlap. Reserve a complete token to carry
        // padding, whether it ends the section or separates two paragraphs.
        // Never rescan the common trailing padding for every interior gap.
        let interior = !remaining.trim_start().is_empty();
        let fits = |start: usize| window(&text[start..]).len() == text.len() - start;
        let short = utf16_len(term) <= DEFAULT_MARKDOWN_CHUNK_OVERLAP_CHARS;
        let (last_word, _) = body
            .split_word_bound_indices()
            .next_back()
            .expect("nonempty term");
        if !full[..start].trim().is_empty()
            && (fits(start) || (interior && (short || last_word > start)))
        {
            return start;
        }
        if short {
            return full.len();
        }
        // A whitespace-free paragraph can itself fill the budget. When
        // the full term and trailing whitespace cannot coexist, keep the
        // last Unicode word with the trailing whitespace if possible.
        if last_word > start {
            return if !interior && fits(last_word) {
                last_word
            } else {
                full.len()
            };
        }
        // Only use a hard cut for a run longer than the overlap. Keep
        // the bridge across an interior gap or a final, bounded suffix.
        let last = body.char_indices().next_back().expect("nonempty word").0;
        let overlap = overlap_start(text, 0..last, DEFAULT_MARKDOWN_CHUNK_OVERLAP_CHARS);
        if interior || fits(overlap) {
            return last;
        }
        return full.len();
    }
    // Even the hard window is blank. Skip only the padding that cannot fit
    // in an entity with the next nonblank character.
    let rest = text.trim_start();
    let Some(next) = rest.chars().next() else {
        return text.len();
    };
    let padding = &text[..text.len() - rest.len()];
    byte_offset_at_utf16_ceil(
        padding,
        utf16_len(padding) - (MAX_SECTION_ENTITY_CHARS - next.len_utf16()),
    )
}

pub(super) fn resolve_options(options: ChunkOptions) -> Result<(usize, usize), EngineError> {
    let max_chars = options
        .max_chunk_chars
        .unwrap_or(DEFAULT_MARKDOWN_CHUNK_CHARS);
    let overlap_chars = options
        .chunk_overlap_chars
        .unwrap_or(DEFAULT_MARKDOWN_CHUNK_OVERLAP_CHARS);
    if max_chars == 0 {
        return Err(EngineError::invalid_argument(
            "markdown extractor requires a positive integer chunk size",
        ));
    }
    if overlap_chars >= max_chars {
        return Err(EngineError::invalid_argument(
            "markdown extractor requires overlap to be smaller than chunk size",
        ));
    }
    Ok((max_chars, overlap_chars))
}

fn scan_headings(lines: &[&str], line_offsets: &[usize]) -> Vec<Heading> {
    let mut headings = Vec::new();
    let mut fence = None;
    let mut index = 0;

    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim_start();
        if let Some(marker) = fence {
            if trimmed.starts_with(marker) {
                fence = None;
            }
            index += 1;
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            index += 1;
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            index += 1;
            continue;
        }

        if let Some((level, text)) = parse_atx_heading(line) {
            headings.push(Heading {
                level,
                title: heading_label(text),
                start: line_offsets[index],
                previous_end: preceding_section_end(line_offsets[index]),
            });
            index += 1;
            continue;
        }

        if !line.trim().is_empty() && index + 1 < lines.len() {
            let next = lines[index + 1].trim();
            if !next.is_empty() && next.chars().all(|character| character == '=') {
                headings.push(Heading {
                    level: 1,
                    title: heading_label(line.trim()),
                    start: line_offsets[index],
                    previous_end: preceding_section_end(line_offsets[index]),
                });
                index += 2;
                continue;
            }
            if !next.is_empty() && next.chars().all(|character| character == '-') {
                headings.push(Heading {
                    level: 2,
                    title: heading_label(line.trim()),
                    start: line_offsets[index],
                    previous_end: preceding_section_end(line_offsets[index]),
                });
                index += 2;
                continue;
            }
        }
        index += 1;
    }
    headings
}

fn parse_atx_heading(line: &str) -> Option<(usize, &str)> {
    if !line.starts_with('#') {
        return None;
    }
    let level = line.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &line[level..];
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let text = rest.trim().trim_end_matches('#').trim_end();
    (!text.is_empty()).then_some((level, text))
}

fn heading_label(title: &str) -> String {
    // Include one more Unicode scalar beyond the budget to distinguish a
    // complete word from a cut inside a potentially huge unbroken token.
    let sample = take_utf16(title, MAX_HEADING_CHARS + 2);
    if sample.len() == title.len() && utf16_len(sample) <= MAX_HEADING_CHARS {
        return title.to_owned();
    }
    let limit = take_utf16(sample, MAX_HEADING_CHARS - 1).len();
    let end = sample
        .split_word_bound_indices()
        .rfind(|(start, _)| *start <= limit)
        .map_or(0, |(start, _)| start);
    format!("{}…", sample[..end].trim_end())
}

/// Keep the nearest complete ancestor labels. Reserve room for an elision
/// marker whenever there are more outer levels to consider.
fn heading_scope(ancestors: &[&str]) -> Option<String> {
    if ancestors.is_empty() {
        return None;
    }
    let mut used = 0;
    for (index, title) in ancestors.iter().enumerate().rev() {
        let separator = if used == 0 { 0 } else { 2 };
        let marker = if index == 0 { 0 } else { 3 }; // "…::"
        used += separator + utf16_len(title);
        if used + marker > MAX_SCOPE_CHARS {
            return Some(format!("…::{}", ancestors[index + 1..].join("::")));
        }
    }
    Some(ancestors.join("::"))
}

fn preceding_section_end(heading_start: usize) -> usize {
    // Preserve the existing Markdown contract: omit only the LF before a
    // heading, retaining any CR and all other whitespace in the prior section.
    heading_start.saturating_sub(1)
}

fn markdown_metadata(section: &Section<'_>) -> EntityMetadata {
    EntityMetadata::Markdown(MarkdownMetadata {
        heading: section
            .heading
            .as_ref()
            .map(|heading| heading.title.clone()),
        level: section.heading.as_ref().map(|heading| heading.level),
        scope: heading_scope(&section.ancestors),
    })
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_MARKDOWN_CHUNK_OVERLAP_CHARS, MAX_SECTION_ENTITY_CHARS, extract};
    use crate::domain::{Content, EntityMetadata, FileFormat, MarkdownMetadata, Range, TextRange};
    use crate::extraction::{ChunkOptions, test_content, test_metadata, test_source};

    fn extraction_snapshot(
        entities: &[crate::extraction::ExtractedEntity],
        maximum: usize,
    ) -> Vec<serde_json::Value> {
        entities
            .iter()
            .enumerate()
            .map(|(index, entity)| {
                let id = crate::domain::EntityId::new(
                    crate::domain::FileId::new(42),
                    &entity.content,
                    &entity.source_range,
                )
                .expect("entity ID");
                let Content::Text(text) = &entity.content else {
                    panic!("text entity expected");
                };
                let fragments = entity
                    .fragments
                    .iter()
                    .map(|fragment| {
                        let content = match &fragment.range {
                            Range::Full => text.clone(),
                            Range::Byte(range) => crate::utils::slice_text(
                                text,
                                usize::try_from(range.start_offset()).expect("start"),
                                usize::try_from(range.end_offset()).expect("end"),
                            )
                            .expect("fragment text")
                            .to_owned(),
                            Range::Text(_) | Range::Pdf(_) | Range::Word(_) => {
                                panic!("entity-relative range expected")
                            }
                        };
                        serde_json::json!({
                            "range": &fragment.range,
                            "embedding": crate::extraction::vector_content_for_fragment(
                                &Content::Text(content), entity.metadata.as_ref(), Some(maximum)
                            ),
                        })
                    })
                    .collect::<Vec<_>>();
                serde_json::json!({
                    "index": index,
                    "id": id.as_str(),
                    "range": entity.source_range,
                    "content": entity.content,
                    "metadata": entity.metadata,
                    "fragments": fragments,
                })
            })
            .collect()
    }

    #[test]
    fn preserves_markdown_extraction_snapshots() {
        // These snapshots cover the externally observable extraction contract,
        // including exact whitespace, coordinates, IDs, and embedding inputs.
        let fixtures = [
            "前言 😀\n\n# Parent #\nintro\n## Child\nchild 😀\n#### Deep\nnested\n## Child\nrepeat\nSibling\n=======\nbody\n",
            "# Parent\n## Child\nChild two\n---------\nbody",
            "  \n\n# Title\n\n```md\n# Hidden\n```\n~~~\n## Hidden\n~~~\n## Visible\nlast\n",
            "plain text 😀 without headings\n\nA long line that must be split into multiple retrieval chunks without losing its original source coordinates.\n",
        ];
        let mut snapshots = Vec::new();
        for fixture in fixtures {
            for newline in ["\n", "\r\n"] {
                let text = fixture.replace('\n', newline);
                let source = test_source(&[FileFormat::Markdown], "README.md", &text);
                let mut outputs = Vec::new();
                for (maximum, overlap) in [(64, 8), (3_600, 540)] {
                    let options = ChunkOptions {
                        max_chunk_chars: Some(maximum),
                        chunk_overlap_chars: Some(overlap),
                    };
                    let entities = extract(&text, options).expect("markdown extraction");
                    assert_eq!(
                        entities,
                        crate::extraction::extract(source, options).expect("search extraction")
                    );
                    for output in [
                        crate::extraction::extract_for_indexing(source, options),
                        crate::extraction::extract_without_graph(source, options),
                    ] {
                        let output = output.expect("indexing extraction");
                        assert_eq!(entities, output.fragments);
                        assert!(output.graph.is_none());
                    }
                    outputs.push(extraction_snapshot(&entities, maximum));
                }
                // Workspace builds enable serde_json's preserve_order through
                // the CLI. Canonicalize objects so feature unification cannot
                // change snapshots captured by an engine-only test build.
                let mut snapshot = serde_json::to_value(outputs).expect("extraction snapshot");
                snapshot.sort_all_objects();
                snapshots.push(crate::utils::sha256_hex(
                    &serde_json::to_vec(&snapshot).expect("serialize extraction snapshot"),
                ));
            }
        }
        // Captured from the original Markdown extractor before sharing sectioning.
        // Each fixture contributes LF and CRLF snapshots, in that order.
        assert_eq!(
            snapshots,
            [
                "ec2046eeaa03c9cc02586968731535d3885467ae405608dcda1517ca3c82b2b8",
                "79561b1ef4aa9988ee9a9a87c8a12a9269995989b1112d7b057dd73a11601a5d",
                "ea77d848d828a4343f62e2fa4e82ddbbc4ecd0f01c554977ce40ae10dbb07e55",
                "c1bafcf851120886910a928101260ff72e709bc76622d5c692d5f1809d370b7c",
                "f05e7f56903b0fa704e62b2208e911a993aa51708b004a510f128e096c657a03",
                "f843e792d43671f923aaf76908525c53f837b9c804e0e43cb3882233b6eafd30",
                "e56c797be8d9d028c8111c8b82b864c5563034325c1663d839a1210d601c2bfb",
                "6e9b2e22aedf49f936c2411281a5a88aedfc5a28b9da2d114feb8a4cc2a30d07",
            ]
        );
    }

    #[test]
    fn handles_heading_styles_fences_hierarchy_and_windows() {
        let text = [
            "前言 😀",
            "",
            "# Parent #",
            "intro paragraph",
            "```md",
            "# Not a heading",
            "```",
            "## Child",
            "- item one",
            "- 项目 😀 with enough text to force another window",
            "Setext child",
            "------------",
            "body",
            "",
        ]
        .join("\r\n");
        let fragments = extract(
            &text,
            ChunkOptions {
                max_chunk_chars: Some(48),
                chunk_overlap_chars: Some(8),
            },
        )
        .expect("markdown extraction");
        assert!(fragments.len() >= 4);
        assert!(fragments.iter().any(|item| matches!(
            &test_metadata(item),
            Some(EntityMetadata::Markdown(MarkdownMetadata { heading: Some(heading), .. })) if heading == "Parent"
        )));
        assert!(fragments.iter().any(|item| matches!(
            &test_metadata(item),
            Some(EntityMetadata::Markdown(MarkdownMetadata {
                heading: Some(heading),
                scope: Some(scope),
                ..
            })) if heading == "Child" && scope == "Parent"
        )));
        assert!(!fragments.iter().any(|item| matches!(
            &test_metadata(item),
            Some(EntityMetadata::Markdown(MarkdownMetadata { heading: Some(heading), .. })) if heading == "Not a heading"
        )));
        assert!(fragments.iter().any(|entity| entity.fragments.len() > 1));
        assert_eq!(
            *fragments[0].source_range(),
            Range::Text(
                TextRange::from_coordinates(0, "前言 😀\r\n\r".len(), 1, 2, 0, 1)
                    .expect("preamble coordinates")
            )
        );

        assert_source_backed(&text, &fragments);
    }

    fn assert_source_backed(text: &str, fragments: &[super::ExtractedEntity]) {
        for entity in fragments {
            let Content::Text(content) = &entity.content else {
                panic!("text entity expected");
            };
            let Range::Text(range) = entity.source_range else {
                panic!("text range expected");
            };
            assert_eq!(
                crate::utils::slice_text(text, range.start_byte_offset(), range.end_byte_offset())
                    .expect("source range"),
                content
            );
            let mut covered = vec![false; content.len()];
            for fragment in &entity.fragments {
                let (start, end) = match &fragment.range {
                    Range::Full => (0, content.len()),
                    Range::Byte(local) => (
                        usize::try_from(local.start_offset()).expect("fragment start"),
                        usize::try_from(local.end_offset()).expect("fragment end"),
                    ),
                    Range::Text(_) | Range::Pdf(_) | Range::Word(_) => {
                        panic!("fragments must store byte offsets")
                    }
                };
                assert!(start < end && end <= content.len());
                assert!(content.is_char_boundary(start) && content.is_char_boundary(end));
                covered[start..end].fill(true);
            }
            assert!(
                content.char_indices().all(|(offset, character)| {
                    character.is_whitespace()
                        || covered[offset..offset + character.len_utf8()]
                            .iter()
                            .all(|value| *value)
                }),
                "every non-whitespace source byte belongs to a fragment"
            );
        }
    }

    fn covered_content(entities: &[super::ExtractedEntity]) -> String {
        let mut covered = 0usize;
        let mut output = String::new();
        for entity in entities {
            let (Content::Text(text), Range::Text(range)) = (&entity.content, &entity.source_range)
            else {
                panic!("expected text with source coordinates")
            };
            assert!(!text.trim().is_empty());
            assert!(text.encode_utf16().count() <= MAX_SECTION_ENTITY_CHARS);
            assert!(range.end_byte_offset() > covered);
            let overlap = covered.saturating_sub(range.start_byte_offset());
            assert!(text[..overlap].encode_utf16().count() <= DEFAULT_MARKDOWN_CHUNK_OVERLAP_CHARS);
            assert!(output.ends_with(&text[..overlap]));
            output.push_str(&text[overlap..]);
            covered = range.end_byte_offset();
        }
        output
    }

    #[test]
    fn oversized_heading_metadata_is_bounded_without_trimming_the_source() {
        let token = "x".repeat(70_000);
        for (text, level) in [
            (format!("# {token}\nBody"), 1),
            (format!("Report 😀 {token}\n---\nBody"), 2),
        ] {
            let entities = extract(&text, ChunkOptions::default()).expect("extract");
            assert!(entities.len() > 1);
            assert_eq!(covered_content(&entities), text);
            assert_source_backed(&text, &entities);
            for entity in entities {
                let Some(EntityMetadata::Markdown(metadata)) = entity.metadata else {
                    panic!("Markdown heading")
                };
                let heading = metadata.heading.expect("title");
                assert_eq!(metadata.level, Some(level));
                assert!(heading.encode_utf16().count() <= 512);
                assert!(heading.ends_with('…'));
                assert!(!heading.contains('x'), "no partial token in the FTS prefix");
                if level == 2 {
                    assert!(heading.starts_with("Report 😀"));
                }
            }
        }
    }

    #[test]
    fn oversized_heading_scope_preserves_nearest_ancestors_and_unicode() {
        let title = "😀".repeat(256);
        let text = format!("# {title}\n## {title}\n### Parent\n#### Leaf\nBody");
        let entities = extract(&text, ChunkOptions::default()).expect("extract");
        assert_eq!(entities.len(), 4);
        assert_source_backed(&text, &entities);
        let Some(EntityMetadata::Markdown(first)) = &entities[0].metadata else {
            panic!("root heading")
        };
        assert_eq!(first.heading.as_deref(), Some(title.as_str()));
        let Some(EntityMetadata::Markdown(leaf)) = &entities[3].metadata else {
            panic!("leaf heading")
        };
        assert_eq!(leaf.level, Some(4));
        assert_eq!(leaf.heading.as_deref(), Some("Leaf"));
        let scope = leaf.scope.as_deref().expect("ancestor scope");
        assert!(scope.encode_utf16().count() <= 1_024);
        assert_eq!(scope, format!("…::{title}::Parent"));
    }

    #[test]
    fn section_cuts_preserve_searchable_words_with_and_without_cjk_punctuation() {
        // The hard limit falls between "cross" and "boundary". Prefer a
        // sentence break if present, otherwise stop before the whole word.
        for (prefix, expected_end) in [("数据。".repeat(4_797), "。"), ("中".repeat(14_391), "中")]
        {
            let text = format!("# H\n{prefix}crossboundary，后文");
            let entities = extract(&text, ChunkOptions::default()).expect("extract");
            let [first, second] = entities.as_slice() else {
                panic!("expected two entities")
            };
            let (Content::Text(left), Content::Text(right)) = (&first.content, &second.content)
            else {
                panic!("text entities")
            };
            assert!(right.contains("crossboundary"));
            assert_eq!(second.fragments.len(), 1);
            assert_eq!(second.fragments[0].range, Range::Full);
            assert!(left.ends_with(expected_end));
            assert_eq!(covered_content(&entities), text);
            assert_source_backed(&text, &entities);
        }
    }

    #[test]
    fn markdown_overlap_starts_at_a_complete_word_and_keeps_source_offsets() {
        let text = format!(
            "# H\n{}abc unemployment {}xyz\ntail",
            "word ".repeat(2_770),
            "word ".repeat(105),
        );
        let entities = extract(&text, ChunkOptions::default()).expect("extract");
        let [first, second] = entities.as_slice() else {
            panic!("two windows")
        };
        let (Range::Text(left), Range::Text(right)) = (&first.source_range, &second.source_range)
        else {
            panic!("text ranges")
        };
        let expected_start = text.find("unemployment ").expect("word") + "unemployment ".len();
        assert_eq!(right.start_byte_offset(), expected_start);
        assert!(right.start_byte_offset() < left.end_byte_offset());
        assert_eq!((right.start_line(), right.end_line()), (2, 3));
        assert_eq!(covered_content(&entities), text);
        assert_source_backed(&text, &entities);
    }

    #[test]
    fn long_prose_sections_keep_their_hierarchy_and_overlap_within_the_section() {
        let paragraph = "Regional employment grew. 各地就业增加。😀 ".repeat(32);
        let body = format!(
            "## Labour market\r\n{}",
            format!("{paragraph}\r\n\r\n").repeat(40)
        );
        let prefix = "# Report\r\nIntroduction\r\n";
        let text = format!("{prefix}{body}\n## Notes\nEnd");
        let mut partitions = Vec::new();
        for options in [
            ChunkOptions::default(),
            ChunkOptions {
                max_chunk_chars: Some(256),
                chunk_overlap_chars: Some(32),
            },
        ] {
            let entities = extract(&text, options).expect("extract");
            let parts = &entities[1..entities.len() - 1];
            assert!(
                parts.len() > 1,
                "ordinary prose must split within the heading"
            );
            let mut covered = prefix.len();
            let mut ends = Vec::new();
            for entity in parts {
                assert!(matches!(&entity.metadata, Some(EntityMetadata::Markdown(m))
                    if m.heading.as_deref() == Some("Labour market") && m.level == Some(2)
                    && m.scope.as_deref() == Some("Report")));
                let Content::Text(content) = &entity.content else {
                    panic!("text entity")
                };
                let Range::Text(range) = entity.source_range else {
                    panic!("text range")
                };
                if ends.is_empty() {
                    assert_eq!(range.start_byte_offset(), prefix.len());
                } else {
                    assert!(range.start_byte_offset() < covered);
                }
                covered = range.end_byte_offset();
                ends.push(covered);
                assert!(content.ends_with("\r\n\r\n"));
            }
            assert_eq!(covered, prefix.len() + body.len());
            assert_eq!(covered_content(parts), body);
            assert_source_backed(&text, &entities);
            partitions.push(ends);
        }
        assert_eq!(partitions[0], partitions[1]);
    }

    #[test]
    fn hard_cuts_keep_unicode_and_trailing_newlines_in_long_preambles() {
        let prefix = "中".repeat(MAX_SECTION_ENTITY_CHARS - 1);
        for (suffix, expected_parts) in [("文", 1), ("😀", 2), ("文\r\n", 2)] {
            let preamble = format!("{prefix}{suffix}");
            let text = format!("{preamble}\n# Notes");
            let entities = extract(&text, ChunkOptions::default()).expect("extract");
            assert_eq!(entities.len(), expected_parts + 1);
            for entity in &entities[..expected_parts] {
                let Range::Text(range) = entity.source_range else {
                    panic!("text range")
                };
                assert!(matches!(&entity.metadata, Some(EntityMetadata::Markdown(m))
                    if m.heading.is_none() && m.level.is_none() && m.scope.is_none()));
                assert_eq!(range.start_byte_column(), range.start_byte_offset());
            }
            assert_eq!(covered_content(&entities[..expected_parts]), preamble);
            assert_source_backed(&text, &entities);
        }
    }

    #[test]
    fn long_headingless_prose_uses_the_plain_text_entity_boundaries() {
        let text = "Employment increased across the region. 就业增长。😀 ".repeat(1_024);
        let options = ChunkOptions::default();
        let entities = extract(&text, options).expect("extract");
        assert!(entities.len() > 1);
        assert_eq!(
            entities,
            super::super::plain_text::extract(&text, options).expect("plain text")
        );
        assert!(entities.iter().all(|entity| entity.metadata.is_none()));
        assert_source_backed(&text, &entities);
    }

    #[test]
    fn retains_padding_that_fits_alongside_searchable_content() {
        let limit = MAX_SECTION_ENTITY_CHARS;
        let prefix = format!("# Report\n{}\n", "a".repeat(limit * 3 / 4));
        for (spaces, tail) in [
            (limit * 3 / 4, "b".repeat(limit / 2)),
            (limit, "End".to_owned()),
            (limit * 3 / 2, "End".to_owned()),
            (limit * 3, "😀".to_owned()),
        ] {
            let text = format!("{prefix}{}{tail}", " ".repeat(spaces));
            let entities = extract(&text, ChunkOptions::default()).expect("extract");
            let covered = covered_content(&entities);
            if spaces == 3 * limit {
                // Only the two entities containing the adjacent 'a' and emoji
                // can carry the gap (including the LF at the end of prefix).
                assert_eq!(
                    covered,
                    format!("{prefix}{}{tail}", " ".repeat(2 * limit - 4))
                );
            } else {
                assert_eq!(covered, text);
            }
            assert_source_backed(&text, &entities);
        }
    }

    #[test]
    fn falls_back_without_headings_and_validates_options() {
        let text = "plain markdown";
        let fragments = extract(text, ChunkOptions::default()).expect("fallback");
        assert_eq!(fragments.len(), 1);
        assert_eq!(
            test_content(&fragments[0]),
            Content::Text("plain markdown".to_owned())
        );
        assert!(test_metadata(&fragments[0]).is_none());

        assert!(
            extract(
                text,
                ChunkOptions {
                    max_chunk_chars: Some(0),
                    chunk_overlap_chars: None,
                }
            )
            .is_err()
        );
        assert!(
            extract(
                text,
                ChunkOptions {
                    max_chunk_chars: Some(10),
                    chunk_overlap_chars: Some(10),
                }
            )
            .is_err()
        );
    }

    #[test]
    fn plain_text_with_a_heading_uses_plain_text_extraction() {
        let source = test_source(&[FileFormat::Text], "README.txt", "# Heading");
        let entities = crate::extraction::extract(source, ChunkOptions::default()).expect("text");
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].content, Content::Text("# Heading".to_owned()));
        assert!(entities[0].metadata.is_none());
    }
}
