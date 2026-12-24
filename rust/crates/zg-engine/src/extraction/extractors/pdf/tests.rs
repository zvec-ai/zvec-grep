use super::*;
use crate::domain::{Content, EntityMetadata, PdfBlock, PdfSourcePart, Range, SourcePath};
use crate::extraction::extractors::markdown;

#[tokio::test]
async fn pdf_conversion_honors_cancellation_before_native_work() {
    let models = crate::models::ModelRuntimeManager::new();
    let service =
        PdfExtractionService::new(models.clone(), crate::models::LayoutModelConfig::default());
    let signal = tokio_util::sync::CancellationToken::new();
    signal.cancel();
    let result = service
        .convert(
            &SourcePath::new("cancelled.pdf").expect("valid test fixture"),
            b"invalid PDF".to_vec(),
            signal,
            None,
        )
        .await;
    assert!(matches!(
        result,
        Err(PdfExtractionError::Document(error)) if error.code() == EngineError::CANCELLED
    ));
    assert_eq!(models.snapshot().cached_runtimes, 0);
}

#[tokio::test]
async fn pdf_corruption_does_not_download_or_load_models() {
    let models = crate::models::ModelRuntimeManager::new();
    let service =
        PdfExtractionService::new(models.clone(), crate::models::LayoutModelConfig::default());
    let result = service
        .convert(
            &SourcePath::new("invalid.pdf").expect("valid test fixture"),
            b"invalid PDF".to_vec(),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await;
    assert!(matches!(
        result,
        Err(PdfExtractionError::Document(error)) if error.code() == EngineError::INVALID_ARGUMENT
    ));
    assert_eq!(models.snapshot().cached_runtimes, 0);
}

#[tokio::test]
#[ignore = "Requires packaged PDFium/ORT, PP-S download, and ZG_PDF_SAMPLE pointing to a native-text PDF; optional ZG_PDF_OUTPUT writes conversion artifacts"]
async fn pdf_native_layout_smoke() {
    let input = std::path::PathBuf::from(std::env::var_os("ZG_PDF_SAMPLE").expect("ZG_PDF_SAMPLE"));
    let models = crate::models::ModelRuntimeManager::new();
    let service = PdfExtractionService::new(
        models.clone(),
        crate::models::LayoutModelConfig {
            cache_dir: std::env::var_os("ZG_PDF_MODEL_CACHE").map(std::path::PathBuf::from),
        },
    );
    let started = std::time::Instant::now();
    let result = service
        .convert(
            &SourcePath::new("sample.pdf").expect("valid test fixture"),
            std::fs::read(input).expect("valid test fixture"),
            tokio_util::sync::CancellationToken::new(),
            None,
        )
        .await
        .expect("valid test fixture");
    let elapsed = started.elapsed();
    assert!(
        result.warnings.is_empty(),
        "real layout smoke must not silently fall back: {:?}",
        result.warnings
    );
    assert!(!result.text.is_empty());
    result
        .source_map
        .validate(&result.text)
        .expect("valid test fixture");
    let entities = extract(&result, ChunkOptions::default()).expect("valid test fixture");
    assert!(!entities.is_empty());
    assert_pdf_windows(&result, &entities);
    if let Some(output) = std::env::var_os("ZG_PDF_OUTPUT") {
        let output = std::path::PathBuf::from(output);
        std::fs::create_dir_all(&output).expect("valid test fixture");
        std::fs::write(output.join("conversion.md"), &result.text).expect("valid test fixture");
        std::fs::write(
            output.join("provenance.json"),
            serde_json::to_vec_pretty(&result.source_map).expect("valid test fixture"),
        )
        .expect("valid test fixture");
        std::fs::write(output.join("timing.json"), serde_json::to_vec_pretty(&serde_json::json!({"elapsed_ms": elapsed.as_secs_f64()*1000.0,"pages":result.source_map.locate(0..result.source_map.text_len).expect("location").page_numbers(),"entities":entities.len()})).expect("valid test fixture")).expect("valid test fixture");
    }
    eprintln!(
        "PDF conversion: {} entities, {:?}, {:.1} ms",
        entities.len(),
        result
            .source_map
            .locate(0..result.source_map.text_len)
            .expect("location")
            .page_numbers(),
        elapsed.as_secs_f64() * 1000.0
    );
    drop(service);
    models.close();
}

fn source(pieces: &[(u32, &str)]) -> PdfMarkdownSource {
    let mut text = String::new();
    let mut parts = Vec::new();
    for (index, (page, piece)) in pieces.iter().enumerate() {
        let start = text.len();
        text.push_str(piece);
        parts.push(PdfSourcePart {
            range: start..text.len(),
            block: PdfBlock {
                page: *page,
                id: u32::try_from(index + 1).expect("block ID"),
                page_width: 612.0,
                page_height: 792.0,
                bbox: Some(crate::domain::PdfRect {
                    x: 10.125,
                    y: 20.0625,
                    width: 40.5,
                    height: 8.75,
                }),
            },
        });
    }
    PdfMarkdownSource {
        warnings: Vec::new(),
        source_map: PdfSourceMap {
            markdown_start: 0,
            text_len: text.len(),
            parts,
        },
        text,
    }
}

fn entity_map(entity: &ExtractedEntity) -> &PdfSourceMap {
    match entity.source_map.as_ref().expect("entity provenance") {
        crate::domain::EntitySourceMap::Pdf(map) => map,
        crate::domain::EntitySourceMap::Word(_) => panic!("expected PDF provenance"),
    }
}

fn assert_pdf_windows(source: &PdfMarkdownSource, entities: &[ExtractedEntity]) {
    let mut covered_end = 0;
    for entity in entities {
        let Content::Text(text) = &entity.content else {
            panic!("expected PDF text");
        };
        let map = entity_map(entity);
        let start = map.markdown_start - source.source_map.markdown_start;
        let end = start + text.len();
        assert_eq!(&source.text[start..end], text);
        assert!(text.encode_utf16().count() <= 14_400);
        if start < covered_end {
            assert!(source.text[start..covered_end].encode_utf16().count() <= 540);
        } else {
            assert!(source.text[covered_end..start].trim().is_empty());
        }
        assert!(end > covered_end, "an entity must make forward progress");
        let added = &source.text[start.max(covered_end)..end];
        assert!(!added.trim().is_empty(), "entity must add text");
        covered_end = end;
        map.validate(text).expect("valid window map");
        let mut parts = map.parts.iter();
        for original in &source.source_map.parts {
            if original.range.end > start && original.range.start < end {
                let part = parts.next().expect("intersecting block");
                assert_eq!(part.block, original.block);
                assert_eq!(start + part.range.start, original.range.start.max(start));
                assert_eq!(start + part.range.end, original.range.end.min(end));
            }
        }
        assert!(parts.next().is_none());
        let location = source
            .source_map
            .locate(start..end)
            .expect("source location");
        assert!(location.pages.len() <= 2);
        assert_eq!(entity.source_range, Range::Pdf(location.into()));
        assert!(!entity.fragments.is_empty());
        for fragment in &entity.fragments {
            let local = match &fragment.range {
                Range::Full => 0..text.len(),
                Range::Byte(range) => {
                    usize::try_from(range.start_offset()).expect("start")
                        ..usize::try_from(range.end_offset()).expect("end")
                }
                _ => panic!("expected entity-local PDF fragment"),
            };
            let absolute = start + local.start..start + local.end;
            assert_eq!(&text[local.clone()], &source.text[absolute.clone()]);
            assert_eq!(
                map.locate(local).expect("fragment location"),
                source.source_map.locate(absolute).expect("source location")
            );
        }
    }
    assert!(source.text[covered_end..].trim().is_empty());
}

#[test]
fn pdf_markdown_reuses_sections_and_preserves_nonconsecutive_physical_pages() {
    let source = source(&[
        (2, "# Recovery\n\n等待 starts here and "),
        (4, "continues on another page.\n\n"),
        (5, "## Retry\n\n- Wait five minutes.\n- Try again.\n"),
    ]);
    let entities = extract(&source, ChunkOptions::default()).expect("extract");
    assert_eq!(entities.len(), 2);
    let Some(crate::domain::EntitySourceMap::Pdf(first)) = entities[0].source_map.as_ref() else {
        panic!("PDF provenance");
    };
    assert_eq!(
        entities[0].source_range,
        Range::Pdf(first.locate(0..first.text_len).expect("location").into())
    );
    assert_eq!(
        first
            .locate(0..first.text_len)
            .expect("location")
            .page_numbers(),
        [2, 4]
    );
    assert_eq!(first.parts.len(), 2);
    assert_eq!(first.parts[0].block.id, 1);
    assert_eq!(first.parts[1].block.id, 2);
    let Some(crate::domain::EntitySourceMap::Pdf(second)) = entities[1].source_map.as_ref() else {
        panic!("PDF provenance");
    };
    assert_eq!(
        second
            .locate(0..second.text_len)
            .expect("location")
            .page_numbers(),
        [5]
    );
    assert_eq!(second.parts[0].range.start, 0);
    assert!(
        matches!(&entities[1].metadata, Some(EntityMetadata::Markdown(m))
        if m.heading.as_deref() == Some("Retry") && m.scope.as_deref() == Some("Recovery"))
    );
    assert!(matches!(&entities[0].content, Content::Text(text) if text.contains("and continues")));
}

#[test]
fn pdf_sections_in_one_block_keep_their_document_offsets_and_block_geometry() {
    let section = "# 同名\n\n😀";
    let text = format!("{section}\n{section}");
    let mut source = source(&[(3, &text)]);
    source.source_map.markdown_start = 100;
    let entities = extract(&source, ChunkOptions::default()).expect("extract");
    assert_eq!(entities.len(), 2);
    for (entity, offset) in entities.iter().zip([0, section.len() + 1]) {
        let Some(crate::domain::EntitySourceMap::Pdf(map)) = entity.source_map.as_ref() else {
            panic!("PDF provenance");
        };
        assert_eq!(map.markdown_start, 100 + offset);
        assert_eq!(map.text_len, section.len());
        assert_eq!(map.parts.len(), 1);
        assert_eq!(map.parts[0].range, 0..section.len());
        assert_eq!(map.parts[0].block, source.source_map.parts[0].block);
    }
}

#[test]
fn pdf_markdown_fragments_retain_exact_utf8_source_mapping() {
    let source = source(&[
        (1, "# Intro\n\n中文😀 alpha beta gamma\n"),
        (2, "delta epsilon zeta eta\n"),
    ]);
    let entities = extract(
        &source,
        ChunkOptions {
            max_chunk_chars: Some(20),
            chunk_overlap_chars: Some(4),
        },
    )
    .expect("extract");
    assert_eq!(entities.len(), 1);
    assert!(entities[0].fragments.len() > 1);
    let Content::Text(text) = &entities[0].content else {
        panic!("text");
    };
    let Some(crate::domain::EntitySourceMap::Pdf(map)) = entities[0].source_map.as_ref() else {
        panic!("source map");
    };
    let second_start = text.find("delta").expect("second page");
    assert_eq!(
        map.locate(second_start..text.len())
            .expect("location")
            .page_numbers(),
        [2]
    );
    for fragment in &entities[0].fragments {
        let Range::Byte(range) = &fragment.range else {
            continue;
        };
        let start = usize::try_from(range.start_offset()).expect("start");
        let end = usize::try_from(range.end_offset()).expect("end");
        assert!(text.get(start..end).is_some());
        let mut expected_pages = Vec::new();
        if start < second_start {
            expected_pages.push(1);
        }
        if end > second_start {
            expected_pages.push(2);
        }
        assert_eq!(
            map.locate(start..end)
                .expect("fragment location")
                .page_numbers(),
            expected_pages
        );
    }
}

#[test]
fn long_pdf_titles_stay_in_the_source_without_multiplying_in_metadata() {
    let title = format!("# Report {}\n\n", "x".repeat(70_000));
    let source = source(&[
        (115, &title),
        (116, "Regional data.\n\n"),
        (117, "Conclusion."),
    ]);
    let entities = extract(&source, ChunkOptions::default()).expect("extract");
    assert_pdf_windows(&source, &entities);
    assert!(entities.len() > 2);
    for entity in entities {
        let Some(EntityMetadata::Markdown(metadata)) = entity.metadata else {
            panic!("expected Markdown title")
        };
        assert_eq!(metadata.heading.as_deref(), Some("Report…"));
        assert_eq!(metadata.level, Some(1));
    }
}

#[test]
fn long_pdf_section_slices_entity_and_fragment_locations_across_pages() {
    let body = format!(
        "\n\n{}",
        "Employment grew in this region. 工资增长。😀 ".repeat(2_048)
    );
    let mut source = source(&[
        (110, "# Employment\n\nThe survey covers three regions."),
        (116, &body),
        (117, "\n\nThis concludes the survey."),
    ]);
    // Assembly inserts two unmapped newlines between rendered pages.
    for part in &mut source.source_map.parts[1..] {
        part.range.start += "\n\n".len();
    }
    let entities = extract(&source, ChunkOptions::default()).expect("extract");
    assert_pdf_windows(&source, &entities);
    // Both sides of a character-budget split can lie inside one dense page.
    assert!(
        entities.windows(2).any(|pair| {
            pair.iter().all(|entity| {
                matches!(&entity.source_range, Range::Pdf(range) if range.page_numbers() == [116])
            }) && entity_map(&pair[1]).markdown_start
                < entity_map(&pair[0]).markdown_start + entity_map(&pair[0]).text_len
        }),
        "expected overlapping continuations within page 116"
    );
}

#[test]
fn introducing_a_third_page_reuses_only_the_tail_blocks_of_the_second() {
    let detail = format!("\n\n{}", "Employment grew. 工资增长。😀 ".repeat(80));
    for last_page in [117, 118] {
        let mut source = source(&[
            (115, "# Survey\n\nThe first region."),
            (116, "\n\nThe second region."),
            (116, &detail),
            (last_page, "\n\nThe third region."),
        ]);
        for part in &mut source.source_map.parts[1..] {
            part.range.start += "\n\n".len();
        }
        source.source_map.parts[2]
            .block
            .bbox
            .as_mut()
            .expect("detail box")
            .y = 310.5;

        let entities = extract(&source, ChunkOptions::default()).expect("extract");
        assert_pdf_windows(&source, &entities);
        assert_eq!(entities.len(), 2);
        let (Range::Pdf(first), Range::Pdf(second)) =
            (&entities[0].source_range, &entities[1].source_range)
        else {
            panic!("expected physical PDF ranges");
        };
        assert_eq!(first.page_numbers(), [115, 116]);
        assert_eq!(second.page_numbers(), [116, last_page]);
        let expected_box = source.source_map.parts[2].block.bbox.expect("detail box");
        assert_eq!(second.pages[0].rects, [expected_box]);
        let continuation = entity_map(&entities[1]);
        let detail_range = &source.source_map.parts[2].range;
        assert!(detail_range.contains(&continuation.markdown_start));
        let overlap_end = entity_map(&entities[0]).text_len - continuation.markdown_start;
        let overlap = continuation.locate(0..overlap_end).expect("overlap");
        assert_eq!(overlap.page_numbers(), [116]);
        assert_eq!(overlap.pages[0].rects, [expected_box]);
    }
}

#[test]
fn pdf_overlap_drops_a_cut_suffix_and_rebases_the_source_map() {
    // The last 540 UTF-16 units before page 3 start at the 'e' in
    // "unemployment". Both headed and unheaded pages use this boundary.
    let middle = format!("\n\nunemployment {}\nemployment", "a".repeat(516));
    for opening in ["# Survey", "Survey"] {
        let mut source = source(&[(1, opening), (2, &middle), (3, "\n\nEnd")]);
        for part in &mut source.source_map.parts[1..] {
            part.range.start += 2;
        }
        let entities = extract(&source, ChunkOptions::default()).expect("extract");
        assert_pdf_windows(&source, &entities);
        let [first, second] = entities.as_slice() else {
            panic!("two PDF windows")
        };
        let map = entity_map(second);
        let start = source.source_map.parts[1].range.start + "unemployment ".len();
        assert_eq!(map.markdown_start, start);
        assert_eq!(map.locate(0..1).expect("first letter").page_numbers(), [2]);
        assert_eq!(
            map.locate(0..map.text_len)
                .expect("full window")
                .page_numbers(),
            [2, 3]
        );
        assert!(entity_map(first).text_len > start);
    }
}

#[test]
fn one_dense_pdf_page_uses_the_entire_utf16_budget() {
    let heading = "# Wage\n\n";
    let exact = format!("{heading}{}", "😀".repeat((14_400 - heading.len()) / 2));
    assert_eq!(exact.encode_utf16().count(), 14_400);
    for (suffix, count) in [("", 1), ("😀", 2)] {
        let page = format!("{exact}{suffix}");
        let source = source(&[(17, &page)]);
        let entities = extract(&source, ChunkOptions::default()).expect("extract");
        assert_eq!(entities.len(), count);
        assert_pdf_windows(&source, &entities);
    }
}

#[test]
fn overlapping_pdf_entities_respect_repeated_headings_in_the_same_scope() {
    let source = source(&[
        (1, "# Report\n\n## Results\n\nFirst survey."),
        (2, "\n\nFirst results."),
        (3, "\n\nFirst conclusion.\n\n## Results\n\nSecond survey."),
        (4, "\n\nSecond results."),
        (5, "\n\nSecond conclusion."),
    ]);
    let entities = extract(&source, ChunkOptions::default()).expect("extract");
    assert_pdf_windows(&source, &entities);
    let text = &source.text;
    let first = text.find("## Results").expect("first heading");
    let second = text.rfind("## Results").expect("second heading");
    assert!(
        entities
            .iter()
            .any(|entity| entity_map(entity).markdown_start == second)
    );
    for entity in entities {
        let map = entity_map(&entity);
        let start = map.markdown_start;
        let end = start + map.text_len;
        for heading in [first, second] {
            assert!(end <= heading || start >= heading, "window crosses heading");
        }
        if start >= first {
            assert!(matches!(&entity.metadata, Some(EntityMetadata::Markdown(m))
                    if m.heading.as_deref() == Some("Results") && m.level == Some(2)
                        && m.scope.as_deref() == Some("Report")));
        }
    }
}

#[test]
fn unheaded_pdf_keeps_plain_text_chunk_overlap_when_within_both_limits() {
    let source = source(&[
        (1, "first line\nsecond line\nthird line\n"),
        (2, "fourth line\nfifth line\nsixth line"),
    ]);
    let options = ChunkOptions {
        max_chunk_chars: Some(36),
        chunk_overlap_chars: Some(8),
    };
    let plain = markdown::extract(&source.text, options).expect("unheaded Markdown");
    let entities = extract(&source, options).expect("PDF extract");
    assert_pdf_windows(&source, &entities);
    assert_eq!(entities.len(), plain.len());
    assert!(entities.windows(2).any(|pair| {
        let first = entity_map(&pair[0]);
        entity_map(&pair[1]).markdown_start < first.markdown_start + first.text_len
    }));
    for (pdf, plain) in entities.iter().zip(plain) {
        let Range::Text(expected) = plain.source_range else {
            panic!("expected plain text range");
        };
        assert_eq!(entity_map(pdf).markdown_start, expected.start_byte_offset());
        assert_eq!(pdf.content, plain.content);
        assert!(pdf.metadata.is_none());
    }
}

#[test]
fn unheaded_pdf_fragment_retains_a_phrase_across_disjoint_line_candidates() {
    let first_line = "The regional labour report expects 工资😀";
    let mut source = source(&[
        (116, first_line),
        (117, "\n\ngrowth to continue throughout next year."),
    ]);
    let second_line = first_line.len() + "\n\n".len();
    source.source_map.parts[1].range.start = second_line;
    let overlap = 10;
    let entities = extract(
        &source,
        ChunkOptions {
            // The first line fills its candidate, leaving no whole line to repeat.
            max_chunk_chars: Some(first_line.encode_utf16().count() + 1),
            chunk_overlap_chars: Some(overlap),
        },
    )
    .expect("extract");
    assert_pdf_windows(&source, &entities);
    assert_eq!(entities.len(), 2);
    let second = &entities[1];
    let map = entity_map(second);
    assert!(map.markdown_start < first_line.len());
    let prefix = &source.text[map.markdown_start..second_line];
    assert!(prefix.encode_utf16().count() <= overlap);

    let Content::Text(text) = &second.content else {
        panic!("expected PDF text");
    };
    let Range::Byte(fragment) = &second.fragments[0].range else {
        panic!("expected a bounded retrieval fragment");
    };
    let local = usize::try_from(fragment.start_offset()).expect("start")
        ..usize::try_from(fragment.end_offset()).expect("end");
    assert!(text[local.clone()].contains("工资😀\n\ngrowth"));
    assert_eq!(
        map.locate(local).expect("fragment pages").page_numbers(),
        [116, 117]
    );
}

#[test]
fn unheaded_pdf_makes_progress_beyond_overlapping_multipage_candidates() {
    let source = source(&[
        (1, "first entry\n"),
        (2, "second entry\n"),
        (3, "third entry\n"),
        (4, "fourth entry\n"),
        (6, "fifth entry\n"),
        (8, "sixth entry\n"),
        (9, "last entry"),
    ]);
    // Each text window fits several pages and repeats several lines from its predecessor.
    let entities = extract(
        &source,
        ChunkOptions {
            max_chunk_chars: Some(55),
            chunk_overlap_chars: Some(26),
        },
    )
    .expect("extract");
    assert_pdf_windows(&source, &entities);
    assert!(entities.iter().all(|entity| entity.metadata.is_none()));
}

#[test]
fn unheaded_pdf_caps_overlap_inherited_from_long_plain_text_lines() {
    let line = format!("{}\n", "工资 rose. 😀 ".repeat(30));
    let page = line.repeat(12);
    let source = source(&[(1, &page)]);
    let entities = extract(
        &source,
        ChunkOptions {
            max_chunk_chars: Some(1_600),
            chunk_overlap_chars: Some(700),
        },
    )
    .expect("extract");
    assert!(entities.len() > 1);
    assert_pdf_windows(&source, &entities);
    let first = entity_map(&entities[0]);
    assert!(entity_map(&entities[1]).markdown_start < first.markdown_start + first.text_len);
}

#[test]
fn pdf_markdown_rejects_missing_or_invalid_provenance() {
    let original = source(&[(1, "# Intro\n中文")]);
    for invalid in 0..9 {
        let mut source = original.clone();
        match invalid {
            0 => source.source_map.parts[0].block.page = 0,
            1 => source.source_map.parts[0].range.end -= 1,
            2 => source.source_map.parts[0].range.start = 2,
            3 => {
                source.source_map.parts[0]
                    .block
                    .bbox
                    .as_mut()
                    .expect("fixture box")
                    .width = -1.0;
            }
            4 => {
                source.source_map.parts[0]
                    .block
                    .bbox
                    .as_mut()
                    .expect("fixture box")
                    .x = f32::NAN;
            }
            5 => {
                source.source_map.parts[0]
                    .block
                    .bbox
                    .as_mut()
                    .expect("fixture box")
                    .height = f32::INFINITY;
            }
            6 => source.source_map.parts[0].block.page_width = 0.0,
            7 => source.source_map.parts[0].block.page_height = f32::INFINITY,
            _ => source.source_map.parts[0].block.page_width = f32::NAN,
        }
        assert!(extract(&source, ChunkOptions::default()).is_err());
    }
}
