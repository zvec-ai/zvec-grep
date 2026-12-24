//! Unit tests for Word (`.docx`) extraction, pagination alignment, media projections,
//! untitled fallback, table logical header prefixes, and per-document error isolation.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use zg_ooxml::{LatexRustFormulaRenderer, WordDocument};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use super::service::WordPrepareOutcome;
use super::*;
use crate::domain::{
    FileDerivedStatus, SourcePath, WordPageCompleteness, WordPageLocatorMethod,
    WordPageUnavailableReason,
};
use crate::extraction::{ChunkOptions, ExtractionRequest, ExtractionService, extract_word};

/// Minimal valid 16x16 red PNG bytes generated on the fly for deterministic image tests.
fn sample_png_bytes() -> Vec<u8> {
    let mut img = image::RgbaImage::new(16, 16);
    for p in img.pixels_mut() {
        *p = image::Rgba([220, 40, 40, 255]);
    }
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("encode png");
    out.into_inner()
}

pub(crate) fn build_docx(
    document_xml: &str,
    styles_xml: Option<&str>,
    rels_xml: Option<&str>,
    media: &[(&str, &[u8])],
) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default();

        let mut ct = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>"#,
        );
        if styles_xml.is_some() {
            ct.push_str(
                r#"<Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>"#,
            );
        }
        ct.push_str("</Types>");
        zip.start_file("[Content_Types].xml", opts).expect("ct");
        zip.write_all(ct.as_bytes()).expect("ct write");

        zip.start_file("_rels/.rels", opts).expect("root rels");
        zip.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#,
        )
        .expect("root rels write");

        zip.start_file("word/document.xml", opts).expect("doc");
        zip.write_all(document_xml.as_bytes()).expect("doc write");

        if let Some(styles) = styles_xml {
            zip.start_file("word/styles.xml", opts).expect("styles");
            zip.write_all(styles.as_bytes()).expect("styles write");
        }
        if let Some(rels) = rels_xml {
            zip.start_file("word/_rels/document.xml.rels", opts)
                .expect("doc rels");
            zip.write_all(rels.as_bytes()).expect("doc rels write");
        }
        for (path, bytes) in media {
            zip.start_file(*path, opts).expect("media");
            zip.write_all(bytes).expect("media write");
        }
        zip.finish().expect("finish zip");
    }
    buf.into_inner()
}

struct MockPageTextPaginator {
    pages: Vec<String>,
    enable_inline_bracket: bool,
    fail_on_call: Option<usize>,
    calls: AtomicUsize,
}

#[async_trait]
impl WordPaginatorPort for MockPageTextPaginator {
    fn fingerprint_tag(&self) -> String {
        format!("mock-paginator:v1:bracket={}", self.enable_inline_bracket)
    }

    async fn paginate(
        &self,
        _path: &SourcePath,
        _docx_bytes: &[u8],
        doc: &WordDocument,
        _signal: CancellationToken,
    ) -> WordPaginationResult {
        let call_idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_on_call == Some(call_idx) {
            let mut res = WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutTimeout,
                Some("simulated single-document pagination timeout".to_owned()),
                true,
            );
            res.warnings
                .push("simulated single-document pagination timeout".to_owned());
            return res;
        }
        align_document_with_page_texts(doc, &self.pages, "mock-pdf:v1", self.enable_inline_bracket)
    }
}

#[tokio::test]
async fn headings_preamble_and_untitled_body_fallback_work_end_to_end() {
    let styles = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:pPr><w:outlineLvl w:val="0"/></w:pPr></w:style>
  <w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/><w:pPr><w:outlineLvl w:val="1"/></w:pPr></w:style>
</w:styles>"#;
    let doc_with_headings = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Executive preamble before any heading.</w:t></w:r></w:p>
    <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Deployment</w:t></w:r></w:p>
    <w:p><w:r><w:t>Overview of rollout stages.</w:t></w:r></w:p>
    <w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>Rollback</w:t></w:r></w:p>
    <w:p><w:r><w:t>Run rollback script immediately on canary failure.</w:t></w:r></w:p>
  </w:body>
</w:document>"#;

    let bytes = build_docx(doc_with_headings, Some(styles), None, &[]);
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("deploy.docx").expect("path"),
            bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared");
    };
    let out = extract_word(&prepared, ChunkOptions::default(), false).expect("extract");
    assert_eq!(out.fragments.len(), 3, "preamble + 2 heading sections");
    match out.fragments[2].metadata.as_ref() {
        Some(EntityMetadata::Word(w)) => {
            assert_eq!(w.heading.as_deref(), Some("Rollback"));
            assert_eq!(w.level, Some(2));
            assert_eq!(w.scope.as_deref(), Some("Deployment"));
            assert_eq!(w.unit_kind, WordUnitKind::Section);
        }
        other => panic!("unexpected metadata: {other:?}"),
    }

    // Untitled document fallback (R3-B1 / T10): MUST yield non-empty WordUnitKind::Body entities.
    let untitled_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>First plain paragraph with no headings anywhere.</w:t></w:r></w:p>
    <w:p><w:r><w:t>Second plain paragraph describing rollback thresholds.</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let untitled_bytes = build_docx(untitled_xml, None, None, &[]);
    let WordPrepareOutcome::Prepared(prepared_u) = svc
        .prepare(
            &SourcePath::new("notes.docx").expect("path"),
            untitled_bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare untitled")
    else {
        panic!("expected prepared untitled");
    };
    let out_u =
        extract_word(&prepared_u, ChunkOptions::default(), false).expect("extract untitled");
    assert!(
        !out_u.fragments.is_empty(),
        "untitled doc must never yield 0 entities"
    );
    match out_u.fragments[0].metadata.as_ref() {
        Some(EntityMetadata::Word(w)) => {
            assert_eq!(w.unit_kind, WordUnitKind::Body);
            assert!(w.heading.is_none());
        }
        other => panic!("unexpected metadata: {other:?}"),
    }
}

#[tokio::test]
async fn table_logical_header_uses_vector_prefix_without_duplicating_canonical_text() {
    let mut rows_xml = String::from(
        r"<w:tr><w:trPr><w:tblHeader/></w:trPr>
           <w:tc><w:p><w:r><w:t>ServiceName</w:t></w:r></w:p></w:tc>
           <w:tc><w:p><w:r><w:t>LatencyBudget</w:t></w:r></w:p></w:tc></w:tr>",
    );
    for idx in 0..30 {
        use std::fmt::Write as _;
        let _ = write!(
            rows_xml,
            r"<w:tr><w:tc><w:p><w:r><w:t>worker-service-{idx:02}</w:t></w:r></w:p></w:tc>
               <w:tc><w:p><w:r><w:t>{}ms steady state budget for region cluster</w:t></w:r></w:p></w:tc></w:tr>",
            idx * 10 + 5
        );
    }
    let doc_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>SLA Matrix</w:t></w:r></w:p>
    <w:tbl>{rows_xml}</w:tbl>
  </w:body>
</w:document>"#
    );
    let bytes = build_docx(&doc_xml, None, None, &[]);
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("sla.docx").expect("path"),
            bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared sla");
    };
    // Force multi-fragment chunking inside the table.
    let out = extract_word(
        &prepared,
        ChunkOptions {
            max_chunk_chars: Some(400),
            chunk_overlap_chars: Some(40),
        },
        false,
    )
    .expect("extract");

    let text_entity = out
        .fragments
        .iter()
        .find(|e| matches!(e.content, Content::Text(_)))
        .expect("text entity");
    let Content::Text(ref canonical) = text_entity.content else {
        unreachable!();
    };
    // Canonical text contains the logical header ONCE (never duplicated into continuation rows).
    assert_eq!(canonical.matches("ServiceName").count(), 1);
    assert!(
        text_entity.fragments.len() > 1,
        "table should split into multiple fragments"
    );
    let continuation_with_prefix = text_entity
        .fragments
        .iter()
        .skip(1)
        .filter(|f| {
            f.vector_prefix
                .as_deref()
                .is_some_and(|p| p.contains("ServiceName") && p.contains("LatencyBudget"))
        })
        .count();
    assert!(
        continuation_with_prefix >= 1,
        "continuation fragments must carry logical header in vector_prefix"
    );
}

#[tokio::test]
async fn image_only_doc_yields_zero_entities_in_text_workspace_and_mediaref_in_multimodal() {
    let png = sample_png_bytes();
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture">
  <w:body>
    <w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="Pic1"/>
      <a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg"/></pic:blipFill></pic:pic></a:graphicData></a:graphic>
    </wp:inline></w:drawing></w:r></w:p>
  </w:body>
</w:document>"#;
    let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdImg" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/img1.png"/>
</Relationships>"#;
    let bytes = build_docx(doc_xml, None, Some(rels), &[("word/media/img1.png", &png)]);
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("scan.docx").expect("path"),
            bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared scan");
    };

    // T22: pure-text workspace -> 0 retrieval entities, file-level occurrence & blob preserved!
    let text_out = extract_word(&prepared, ChunkOptions::default(), false).expect("text-only");
    assert!(
        text_out.fragments.is_empty(),
        "T22: no empty entities in text-only workspace"
    );
    assert_eq!(text_out.media_occurrences.len(), 1);
    assert_eq!(text_out.media_blobs.len(), 1);

    // Multimodal workspace -> 1 Content::MediaRef entity (zero inline image bytes in entity!).
    let mm_out = extract_word(&prepared, ChunkOptions::default(), true).expect("multimodal");
    assert_eq!(mm_out.fragments.len(), 1);
    assert!(matches!(mm_out.fragments[0].content, Content::MediaRef(_)));
}

#[tokio::test]
async fn display_formula_renders_offline_png_and_supports_text_and_multimodal_modes() {
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math">
  <w:body>
    <w:p><w:r><w:t>Energy equivalence derivation:</w:t></w:r></w:p>
    <w:p><m:oMathPara><m:oMath>
      <m:r><m:t>E=m</m:t></m:r>
      <m:sSup><m:e><m:r><m:t>c</m:t></m:r></m:e><m:sup><m:r><m:t>2</m:t></m:r></m:sup></m:sSup>
    </m:oMath></m:oMathPara></w:p>
  </w:body>
</w:document>"#;
    let bytes = build_docx(doc_xml, None, None, &[]);
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("physics.docx").expect("path"),
            bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared physics");
    };

    let text_out = extract_word(&prepared, ChunkOptions::default(), false).expect("extract");
    assert_eq!(text_out.media_occurrences.len(), 1);
    let occ = &text_out.media_occurrences[0];
    assert_eq!(occ.kind, WordMediaKind::Formula);
    assert_eq!(occ.render_status, MediaRenderStatus::Ready);
    assert!(occ.blob_sha256.is_some());
    assert!(!text_out.media_blobs.is_empty());
    // Text-only workspace also emits a retrieval_only proxy entity for formula linear text.
    let proxy = text_out
        .fragments
        .iter()
        .find(|e| matches!(e.metadata, Some(EntityMetadata::Word(ref w)) if w.retrieval_only))
        .expect("formula proxy entity");
    assert!(
        proxy
            .fragments
            .iter()
            .all(|f| f.field_origin == Some(WordFieldOrigin::FormulaLinear))
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn pagination_two_layer_guard_and_per_doc_timeout_isolation() {
    // T03 & T21: Heading on page 3, body aligned on page 8, unaligned paragraph stays Unavailable!
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>Chapter Three Title</w:t></w:r></w:p>
    <w:p><w:r><w:t>Unique canary rollback instruction on eighth page.</w:t></w:r></w:p>
    <w:p><w:r><w:t>Paragraph completely missing from rendered pdf output.</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let bytes = build_docx(doc_xml, None, None, &[]);
    let paginator = Arc::new(MockPageTextPaginator {
        pages: vec![
            "Cover".to_owned(),
            "TOC".to_owned(),
            "Chapter Three Title".to_owned(),
            "Page 4".to_owned(),
            "Page 5".to_owned(),
            "Page 6".to_owned(),
            "Page 7".to_owned(),
            "Unique canary rollback instruction on eighth page.".to_owned(),
        ],
        enable_inline_bracket: false,
        fail_on_call: Some(0), // First call simulates timeout (T28); second call succeeds!
        calls: AtomicUsize::new(0),
    });

    let extraction = ExtractionService::with_word(WordExtractionService::with_ports(
        paginator,
        Arc::new(LatexRustFormulaRenderer::new()),
    ));
    let mut op = extraction.start_operation();

    // First doc times out -> TransientDegraded + Unavailable, does NOT poison next doc (T28)!
    let p1 = SourcePath::new("timeout.docx").expect("path");
    let fmts = [crate::domain::FileFormat::Word];
    let crate::extraction::Preparation::Ready(prepared1) = op
        .prepare(ExtractionRequest {
            path: &p1,
            formats: &fmts,
            bytes: bytes.clone(),
            multimodal_enabled: false,
            max_raw_file_bytes: None,
            max_media_bytes: None,
            signal: CancellationToken::new(),
            on_progress: None,
        })
        .await
        .expect("timeout doc still prepares")
    else {
        panic!("expected prepared Word document")
    };
    let first = prepared1
        .extract(&p1, &fmts, ChunkOptions::default(), false, false)
        .expect("extract 1");
    assert!(matches!(
        first.derived_status,
        Some(FileDerivedStatus::TransientDegraded)
    ));

    // Second doc in the SAME operation paginates cleanly!
    let p2 = SourcePath::new("healthy.docx").expect("path");
    let crate::extraction::Preparation::Ready(prepared2) = op
        .prepare(ExtractionRequest {
            path: &p2,
            formats: &fmts,
            bytes,
            multimodal_enabled: false,
            max_raw_file_bytes: None,
            max_media_bytes: None,
            signal: CancellationToken::new(),
            on_progress: None,
        })
        .await
        .expect("healthy doc prepares")
    else {
        panic!("expected prepared Word document")
    };
    let second = prepared2
        .extract(&p2, &fmts, ChunkOptions::default(), false, false)
        .expect("extract 2");
    assert_eq!(second.derived_status, Some(FileDerivedStatus::Complete));
    let entity = &second.fragments[0];
    let Some(EntitySourceMap::Word(ref map)) = entity.source_map else {
        panic!("expected WordSourceMap");
    };
    let Content::Text(ref text) = entity.content else {
        panic!("expected text");
    };

    // Heading -> page 3
    let title_off = text.find("Chapter Three Title").expect("title");
    let title_loc = map
        .locate(title_off..title_off + "Chapter Three Title".len())
        .expect("locate title")
        .into_aggregate();
    assert_eq!(title_loc.verified_pages, vec![3]);
    assert_eq!(title_loc.completeness, WordPageCompleteness::Complete);

    // Aligned paragraph -> page 8
    let p8_off = text.find("Unique canary rollback").expect("p8");
    let p8_loc = map
        .locate(p8_off..p8_off + "Unique canary rollback".len())
        .expect("locate p8")
        .into_aggregate();
    assert_eq!(p8_loc.verified_pages, vec![8]);

    // T03: Unaligned paragraph -> Unavailable (NEVER inherits page 8 from doc coverage!)
    let unaligned_off = text.find("completely missing").expect("unaligned");
    let unaligned_loc = map
        .locate(unaligned_off..unaligned_off + "completely missing".len())
        .expect("locate unaligned")
        .into_aggregate();
    assert!(unaligned_loc.verified_pages.is_empty());
    assert_eq!(
        unaligned_loc.completeness,
        WordPageCompleteness::Unavailable
    );
    assert!(
        unaligned_loc
            .unavailable_reasons
            .contains(&WordPageUnavailableReason::LocalAlignmentFailed)
    );

    // Multi-span locate_many (T04): verified [8] + unaligned -> Incomplete with verified=[8]!
    let mixed = map
        .locate_many([
            p8_off..p8_off + "Unique canary".len(),
            unaligned_off..unaligned_off + "completely missing".len(),
        ])
        .expect("locate many")
        .into_aggregate();
    assert_eq!(mixed.verified_pages, vec![8]);
    assert_eq!(mixed.completeness, WordPageCompleteness::Incomplete);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn inline_bracket_disabled_by_default_and_rejects_hidden_or_textbox_media() {
    let png = sample_png_bytes();
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture">
  <w:body>
    <w:p>
      <w:r><w:t>Before visible image</w:t></w:r>
      <w:r><w:drawing><wp:inline><wp:docPr id="1" name="Visible"/>
        <a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg"/></pic:blipFill></pic:pic></a:graphicData></a:graphic>
      </wp:inline></w:drawing></w:r>
      <w:r><w:t>After visible image</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>Before hidden image</w:t></w:r>
      <w:r><w:drawing><wp:inline><wp:docPr id="2" name="Hidden" hidden="1"/>
        <a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg"/></pic:blipFill></pic:pic></a:graphicData></a:graphic>
      </wp:inline></w:drawing></w:r>
      <w:r><w:t>After hidden image</w:t></w:r>
    </w:p>
  </w:body>
</w:document>"#;
    let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdImg" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/img1.png"/>
</Relationships>"#;
    let bytes = build_docx(doc_xml, None, Some(rels), &[("word/media/img1.png", &png)]);
    let parsed = zg_ooxml::parse_docx(&bytes, &zg_ooxml::OoxmlLimits::default()).expect("parse");

    let pages = vec![
        "Before visible image After visible image\nBefore hidden image After hidden image"
            .to_owned(),
    ];

    // Disabled by default (v2.2 §4.2): both media stay Unavailable.
    let res_off = align_document_with_page_texts(&parsed.document, &pages, "mock-pdf:v1", false);
    assert!(
        res_off
            .media_locations
            .values()
            .all(|loc| matches!(loc, LocalPageLocation::Unavailable { .. }))
    );

    // D09: Text-only PDF page strings provide NO rendered object-survival proof, so EVEN WHEN
    // `enable_inline_bracket = true`, both images MUST stay Unavailable!
    let res_on_no_proof =
        align_document_with_page_texts(&parsed.document, &pages, "mock-pdf:v1", true);
    assert!(
        res_on_no_proof
            .media_locations
            .values()
            .all(|loc| matches!(loc, LocalPageLocation::Unavailable { .. })),
        "D09: text-only PDF alignment must never grant InlineBracket without object survival proof"
    );

    // When an explicit backend proof confirms `doc_occ:0` (and even `doc_occ:1`) survived on p.1,
    // `doc_occ:0` passes all 8 conditions while hidden `doc_occ:1` is STILL rejected (T19)!
    let mut proof = RenderedMediaProof::default();
    proof
        .surviving_inline_pages
        .insert("doc_occ:0".to_owned(), 1);
    proof
        .surviving_inline_pages
        .insert("doc_occ:1".to_owned(), 1);
    let res_proved = align_document_with_page_texts_and_media_proof(
        &parsed.document,
        &pages,
        "mock-uno:v1",
        true,
        Some(&proof),
    );
    let visible = res_proved
        .media_locations
        .get("doc_occ:0")
        .expect("visible");
    assert!(matches!(
        visible,
        LocalPageLocation::VerifiedSpan {
            pages,
            method: WordPageLocatorMethod::InlineBracket
        } if pages.as_slice() == [1]
    ));
    if let Some(hidden_loc) = res_proved.media_locations.get("doc_occ:1") {
        assert!(matches!(hidden_loc, LocalPageLocation::Unavailable { .. }));
    }

    // D09 Condition 7: Explicit `<w:br w:type="page"/>` (`\u{000C}`) between left text and image
    // MUST block InlineBracket even WITH object survival proof!
    let br_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture">
  <w:body>
    <w:p>
      <w:r><w:t>Before explicit break</w:t><w:br w:type="page"/></w:r>
      <w:r><w:drawing><wp:inline><wp:docPr id="1" name="AfterBreak"/>
        <a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg"/></pic:blipFill></pic:pic></a:graphicData></a:graphic>
      </wp:inline></w:drawing></w:r>
      <w:r><w:t>After explicit break</w:t></w:r>
    </w:p>
  </w:body>
</w:document>"#;
    let br_bytes = build_docx(br_xml, None, Some(rels), &[("word/media/img1.png", &png)]);
    let br_parsed =
        zg_ooxml::parse_docx(&br_bytes, &zg_ooxml::OoxmlLimits::default()).expect("parse br");
    let br_pages = vec!["Before explicit break After explicit break".to_owned()];
    let mut br_proof = RenderedMediaProof::default();
    br_proof
        .surviving_inline_pages
        .insert("doc_occ:0".to_owned(), 1);
    let br_res = align_document_with_page_texts_and_media_proof(
        &br_parsed.document,
        &br_pages,
        "mock-uno:v1",
        true,
        Some(&br_proof),
    );
    assert!(matches!(
        br_res.media_locations.get("doc_occ:0"),
        Some(LocalPageLocation::Unavailable { .. })
    ));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn d01_d02_d04_d08_no_false_exact_pages_cross_page_split_table_formula_exclusion_and_default_off()
 {
    // D08: Default LibreOfficePdfPaginator is conservatively disabled until M0 sandbox verification!
    let default_pag = LibreOfficePdfPaginator::new(LibreOfficePaginatorConfig {
        enabled: false,
        ..LibreOfficePaginatorConfig::default()
    });
    let doc_stub = build_docx(
        r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Stub</w:t></w:r></w:p></w:body></w:document>"#,
        None,
        None,
        &[],
    );
    let stub_parsed =
        zg_ooxml::parse_docx(&doc_stub, &zg_ooxml::OoxmlLimits::default()).expect("stub");
    let pag_off = default_pag
        .paginate(
            &SourcePath::new("stub.docx").expect("p"),
            &doc_stub,
            &stub_parsed.document,
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        pag_off.document_status,
        crate::domain::WordDocumentPaginationStatus::Unavailable {
            reason: WordPageUnavailableReason::PaginationDisabled,
            ..
        }
    ));

    // D01 anti-example + D02 cross-page split + D04 table cell formula & synthetic pipe exclusion!
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math">
  <w:body>
    <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>Deployment Runbook</w:t></w:r></w:p>
    <w:p><w:r><w:t>ABCDEFGHIJKLMNOP MissingMiddleKeyword QRSTUVWXYZabcdef</w:t></w:r></w:p>
    <w:p><w:r><w:t>First paragraph half remains on page eight. Second paragraph half continues onto page nine.</w:t></w:r></w:p>
    <w:tbl>
      <w:tr>
        <w:tc>
          <w:p><w:r><w:t>Table prose stays on page nine</w:t></w:r></w:p>
          <w:p><m:oMathPara><m:oMath><m:r><m:t>TableFormulaSecret=42</m:t></m:r></m:oMath></m:oMathPara></w:p>
        </w:tc>
        <w:tc><w:p><w:r><w:t>Second cell on page ten</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#;
    let bytes = build_docx(doc_xml, None, None, &[]);
    let mut pages = vec![String::new(); 10];
    pages[2] = "Deployment Runbook\nABCDEFGHIJKLMNOP QRSTUVWXYZabcdef".to_owned();
    pages[7] = "First paragraph half remains on page eight.".to_owned();
    pages[8] = "Second paragraph half continues onto page nine.\nTable prose stays on page nine"
        .to_owned();
    pages[9] = "Second cell on page ten".to_owned();

    let svc = WordExtractionService::with_ports(
        Arc::new(MockPageTextPaginator {
            pages,
            enable_inline_bracket: false,
            fail_on_call: None,
            calls: AtomicUsize::new(0),
        }),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("runbook.docx").expect("path"),
            bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared");
    };
    let out = extract_word(&prepared, ChunkOptions::default(), false).expect("extract");
    let section = &out.fragments[0];
    let Content::Text(ref text) = section.content else {
        panic!("expected section text");
    };
    let Some(EntitySourceMap::Word(ref map)) = section.source_map else {
        panic!("expected source map");
    };

    // D01: MissingMiddleKeyword MUST NOT inherit page 3 from head/tail probes!
    let miss_off = text.find("MissingMiddleKeyword").expect("missing keyword");
    let miss_loc = map
        .locate_for_match_in_text(text, miss_off..miss_off + "MissingMiddleKeyword".len())
        .expect("locate missing")
        .into_aggregate();
    assert!(
        miss_loc.verified_pages.is_empty(),
        "D01: text absent from PDF must NEVER get verified page 3, got {miss_loc:?}"
    );
    assert_eq!(miss_loc.completeness, WordPageCompleteness::Unavailable);

    // D01: Verified head probe still gets exact page [3]!
    let head_off = text.find("ABCDEFGHIJKLMNOP").expect("head");
    let head_loc = map
        .locate_for_match_in_text(text, head_off..head_off + "ABCDEFGHIJKLMNOP".len())
        .expect("locate head")
        .into_aggregate();
    assert_eq!(head_loc.verified_pages, vec![3]);

    // D02 T04 end-to-end: Cross-page paragraph splits cleanly -> hitting ONLY page 9 yields exact [9]!
    let p9_off = text.find("continues onto page nine").expect("p9");
    let p9_loc = map
        .locate_for_match_in_text(text, p9_off..p9_off + "continues onto page nine".len())
        .expect("locate p9")
        .into_aggregate();
    assert_eq!(p9_loc.verified_pages, vec![9]);
    assert!(p9_loc.coarse_evidence_pages.is_empty());

    // D04: Block formula inside table cell NEVER leaks into canonical section text (only into proxy entity)!
    assert!(
        !text.contains("TableFormulaSecret"),
        "D04: block formula inside table cell must NOT enter canonical TableCell text"
    );
    assert!(
        out.fragments
            .iter()
            .any(|e| matches!(&e.metadata, Some(EntityMetadata::Word(w)) if w.retrieval_only)),
        "D04: formula must live in independent retrieval-only proxy/media entity"
    );
    // D04: Per-cell alignment gives cell 1 exact [9] and cell 2 exact [10], while synthetic `|` yields NoTextEvidence!
    let c1_off = text.find("Table prose stays on page nine").expect("c1");
    let c1_loc = map
        .locate_for_match_in_text(
            text,
            c1_off..c1_off + "Table prose stays on page nine".len(),
        )
        .expect("c1 loc")
        .into_aggregate();
    assert_eq!(c1_loc.verified_pages, vec![9]);

    let c2_off = text.find("Second cell on page ten").expect("c2");
    let c2_loc = map
        .locate_for_match_in_text(text, c2_off..c2_off + "Second cell on page ten".len())
        .expect("c2 loc")
        .into_aggregate();
    assert_eq!(c2_loc.verified_pages, vec![10]);

    let pipe_off = text.find("| Table prose").expect("pipe");
    assert_eq!(
        map.locate_for_match_in_text(text, pipe_off..pipe_off + 1)
            .expect("pipe loc"),
        crate::domain::WordLocateOutcome::NoTextEvidence
    );
}

#[tokio::test]
async fn d13_footnote_associates_with_citing_chapter_and_preserves_hyperlinks() {
    let mut chapters = String::from(
        r#"<w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>Chapter 1</w:t></w:r></w:p>
           <w:p><w:hyperlink r:id="rIdLink"><w:r><w:t>Spec Link</w:t></w:r></w:hyperlink><w:r><w:t> cites note</w:t><w:footnoteReference w:id="1"/></w:r></w:p>"#,
    );
    for idx in 2..=10 {
        use std::fmt::Write as _;
        let _ = write!(
            chapters,
            r#"<w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>Chapter {idx}</w:t></w:r></w:p>
               <w:p><w:r><w:t>Body text of chapter {idx}.</w:t></w:r></w:p>"#
        );
    }
    let doc_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <w:body>{chapters}</w:body>
</w:document>"#
    );
    let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdLink" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://spec.example.com/" TargetMode="External"/>
  <Relationship Id="rIdFn" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/>
</Relationships>"#;
    let fn_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:footnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:footnote w:id="1" w:type="normal">
    <w:p><w:r><w:t>Footnote cited from chapter one.</w:t></w:r></w:p>
  </w:footnote>
</w:footnotes>"#;
    let bytes = build_docx(
        &doc_xml,
        None,
        Some(rels),
        &[("word/footnotes.xml", fn_xml.as_bytes())],
    );
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("ten_chapters.docx").expect("path"),
            bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared");
    };
    let out = extract_word(&prepared, ChunkOptions::default(), false).expect("extract");

    // Chapter 1 must preserve hyperlink AND note citation offset; Chapter 10 must NOT swallow footnote!
    let ch1 = out
        .fragments
        .iter()
        .find(|e| matches!(&e.metadata, Some(EntityMetadata::Word(w)) if w.heading.as_deref() == Some("Chapter 1") && w.unit_kind == WordUnitKind::Section))
        .expect("chapter 1");
    let Some(EntityMetadata::Word(ch1_meta)) = ch1.metadata.as_ref() else {
        unreachable!();
    };
    assert_eq!(ch1_meta.hyperlinks.len(), 1);
    assert_eq!(ch1_meta.hyperlinks[0].url, "https://spec.example.com/");
    assert_eq!(ch1_meta.note_citations.len(), 1);
    assert_eq!(ch1_meta.note_citations[0].note_id, 1);

    let ch10 = out
        .fragments
        .iter()
        .find(|e| matches!(&e.metadata, Some(EntityMetadata::Word(w)) if w.heading.as_deref() == Some("Chapter 10")))
        .expect("chapter 10");
    if let Content::Text(ref t) = ch10.content {
        assert!(!t.contains("Footnote cited from chapter one"));
    }

    let fn_entity = out
        .fragments
        .iter()
        .find(|e| matches!(&e.metadata, Some(EntityMetadata::Word(w)) if w.unit_kind == WordUnitKind::Footnote))
        .expect("footnote entity");
    let Some(EntityMetadata::Word(fn_meta)) = fn_entity.metadata.as_ref() else {
        unreachable!();
    };
    assert_eq!(fn_meta.heading.as_deref(), Some("Chapter 1"));
    assert_eq!(fn_meta.note_id, Some(1));
}

#[tokio::test]
async fn d21_d25_encrypted_docx_skips_cleanly_max_filesize_propagates_and_captioned_tiny_img_kept()
{
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    // D21: Legacy CFB/encrypted container returns `WordPrepareOutcome::Skipped`, NOT `Err`!
    let mut cfb = vec![0u8; 1024];
    cfb[..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
    let outcome = svc
        .prepare(
            &SourcePath::new("legacy.docx").expect("path"),
            cfb,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("skipped cleanly");
    assert!(matches!(outcome, WordPrepareOutcome::Skipped { .. }));

    // D21: Explicit `max_raw_file_bytes` override propagates into `OoxmlLimits`.
    let tiny_doc = build_docx(
        r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Hello</w:t></w:r></w:p></w:body></w:document>"#,
        None,
        None,
        &[],
    );
    let err = svc
        .prepare(
            &SourcePath::new("over.docx").expect("path"),
            tiny_doc.clone(),
            false,
            Some(10),
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("explicit max_raw_file_bytes=10 must enforce cap");
    assert!(err.message().contains("raw_file_bytes"));

    // D25: 3x3 narrow color bar WITH adjacent Figure caption is preserved, not dropped as spacer!
    let mut bar = image::RgbaImage::new(3, 3);
    for p in bar.pixels_mut() {
        *p = image::Rgba([10, 120, 200, 255]);
    }
    let mut bar_png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(bar)
        .write_to(&mut bar_png, image::ImageFormat::Png)
        .expect("png");
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture">
  <w:body>
    <w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="ColorBar"/>
      <a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdBar"/></pic:blipFill></pic:pic></a:graphicData></a:graphic>
    </wp:inline></w:drawing></w:r></w:p>
    <w:p><w:r><w:t>Figure 1: Status color legend bar</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdBar" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/bar.png"/>
</Relationships>"#;
    let bar_doc = build_docx(
        doc_xml,
        None,
        Some(rels),
        &[("word/media/bar.png", &bar_png.into_inner())],
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("legend.docx").expect("path"),
            bar_doc,
            true,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare bar")
    else {
        panic!("expected prepared");
    };
    let out = extract_word(&prepared, ChunkOptions::default(), true).expect("extract bar");
    assert_eq!(out.media_occurrences.len(), 1);
    assert_eq!(
        out.media_occurrences[0].render_status,
        MediaRenderStatus::Ready
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn d14_d15_d16_structured_tables_whole_row_chunking_and_focused_media_refs() {
    // Build a single section containing:
    // - Table 0: logical header row + vertical merge (`vMerge restart/continue`) + nested child table (D14)
    // - Table 1: second table in the SAME section with 12 rows to verify whole-row chunking + bounded header prefix (D15)
    // - Paragraph with inline image AFTER leading text to verify exact `para_byte_offset` + focused `context_span_refs` (D16)
    // - Two display formulas after shared prose verifying prose is NOT duplicated into formula proxy text (D16)
    let png = sample_png_bytes();
    let mut table2_rows = String::from(
        r"<w:tr><w:trPr><w:tblHeader/></w:trPr>
          <w:tc><w:p><w:r><w:t>MetricKey</w:t></w:r></w:p></w:tc>
          <w:tc><w:p><w:r><w:t>ThresholdDescription</w:t></w:r></w:p></w:tc></w:tr>",
    );
    for i in 0..12 {
        use std::fmt::Write as _;
        let _ = write!(
            table2_rows,
            r"<w:tr><w:tc><w:p><w:r><w:t>metric-{i:02}</w:t></w:r></w:p></w:tc>
              <w:tc><w:p><w:r><w:t>Steady alert threshold value {i:02} for cluster</w:t></w:r></w:p></w:tc></w:tr>"
        );
    }
    let doc_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"
            xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math">
  <w:body>
    <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>Observability Spec</w:t></w:r></w:p>
    <w:p><w:r><w:t>Intro paragraph far from the bottom equations.</w:t></w:r></w:p>
    <w:tbl>
      <w:tr><w:trPr><w:tblHeader/></w:trPr>
        <w:tc><w:p><w:r><w:t>Region</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Detail</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:tcPr><w:vMerge w:val="restart"/></w:tcPr><w:p><w:r><w:t>East</w:t></w:r></w:p></w:tc>
        <w:tc>
          <w:p><w:r><w:t>Primary cell</w:t></w:r></w:p>
          <w:tbl>
            <w:tr>
              <w:tc><w:p><w:r><w:t>NestedK</w:t></w:r></w:p></w:tc>
              <w:tc><w:p><w:r><w:t>NestedV</w:t></w:r></w:p></w:tc>
            </w:tr>
          </w:tbl>
        </w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p/></w:tc>
        <w:tc><w:p><w:r><w:t>Secondary merged row</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
    <w:tbl>{table2_rows}</w:tbl>
    <w:p>
      <w:r><w:t>Lead text before image: </w:t></w:r>
      <w:r><w:drawing><wp:inline><wp:docPr id="1" name="Topology" descr="Cluster mesh"/>
        <a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg"/></pic:blipFill></pic:pic></a:graphicData></a:graphic>
      </wp:inline></w:drawing></w:r>
      <w:r><w:t>trailing explanation.</w:t></w:r>
    </w:p>
    <w:p><w:r><w:t>SharedDerivationProseUniqueToken explains the two equations below.</w:t></w:r></w:p>
    <w:p><m:oMathPara><m:oMath><m:r><m:t>alpha=1</m:t></m:r></m:oMath></m:oMathPara></w:p>
    <w:p><m:oMathPara><m:oMath><m:r><m:t>beta=2</m:t></m:r></m:oMath></m:oMathPara></w:p>
  </w:body>
</w:document>"#
    );
    let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdImg" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/img.png"/>
</Relationships>"#;
    let bytes = build_docx(&doc_xml, None, Some(rels), &[("word/media/img.png", &png)]);
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("obs.docx").expect("path"),
            bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared");
    };

    // D15: Force small chunk budget (320 chars) so Table 1 splits across multiple fragments.
    let out = extract_word(
        &prepared,
        ChunkOptions {
            max_chunk_chars: Some(320),
            chunk_overlap_chars: Some(40),
        },
        false,
    )
    .expect("extract");

    let section = &out.fragments[0];
    let Content::Text(ref text) = section.content else {
        panic!("expected section text");
    };
    let Some(EntityMetadata::Word(ref meta)) = section.metadata else {
        panic!("expected word metadata");
    };

    // D14: ALL THREE tables (outer Table 0, nested Table 1 inside (0,1,1), outer Table 2) are persisted!
    assert_eq!(
        meta.tables.len(),
        3,
        "D14: multi-table section + nested table must all persist in WordMetadata.tables: {:?}",
        meta.tables
    );
    let t0 = &meta.tables[0];
    assert_eq!(t0.logical_header_rows, 1);
    assert!(
        t0.cells
            .iter()
            .any(|c| c.row_index == 1 && c.col_index == 0 && c.row_span == 2),
        "D14: vertical merge master must keep row_span=2"
    );
    assert!(
        t0.cells
            .iter()
            .any(|c| c.row_index == 2 && c.col_index == 0 && c.merged_master == Some((1, 0))),
        "D14: vertical merge continuation cell must record merged_master=(1, 0)"
    );
    let nested = meta
        .tables
        .iter()
        .find(|t| t.parent_cell.is_some())
        .expect("D14: nested child table must preserve parent_cell");
    assert_eq!(nested.parent_cell, Some((t0.table_id, 1, 1)));

    // D15: Whole-row chunking on second table: NO fragment splits a `| metric-XX | ... |` line mid-row,
    // AND logical header `MetricKey` appears in FTS text ONLY ONCE (never duplicated into continuation FTS fragments),
    // while continuation fragments carry bounded `vector_prefix` containing `MetricKey`!
    let mut fts_header_occurrences = 0usize;
    let mut continuation_prefix_count = 0usize;
    for frag in &section.fragments {
        let slice = match &frag.range {
            Range::Full => text.as_str(),
            Range::Byte(br) => {
                let s = usize::try_from(br.start_offset()).unwrap_or(0);
                let e = usize::try_from(br.end_offset()).unwrap_or(text.len());
                &text[s..e]
            }
            _ => continue,
        };
        if slice.contains("MetricKey") {
            fts_header_occurrences += 1;
        }
        if slice.contains("metric-") {
            for line in slice.lines() {
                if line.contains("metric-") {
                    assert!(
                        line.starts_with("| ") && line.ends_with(" |"),
                        "D15: table row must never be split mid-row: {line:?}"
                    );
                }
            }
            if !slice.contains("MetricKey")
                && frag
                    .vector_prefix
                    .as_deref()
                    .is_some_and(|p| p.contains("MetricKey"))
            {
                continuation_prefix_count += 1;
            }
        }
    }
    assert_eq!(
        fts_header_occurrences, 1,
        "D15: logical header row must appear in ONLY ONE FTS fragment (zero overlap duplication)"
    );
    assert!(
        continuation_prefix_count >= 1,
        "D15: continuation table body fragments must carry bounded logical header vector_prefix"
    );

    // D15: Huge model chunk budget (e.g. 20,000 chars) is capped at DEFAULT_WORD_CHUNK_CHARS (3,600)!
    let (capped_max, _) = resolve_options(ChunkOptions {
        max_chunk_chars: Some(20_000),
        chunk_overlap_chars: Some(2_000),
    })
    .expect("capped");
    assert_eq!(capped_max, DEFAULT_WORD_CHUNK_CHARS);

    // D16: Exact `para_byte_offset` for inline image lands AFTER "Lead text before image: ", NOT at paragraph start!
    let img_attached = meta
        .attached_media
        .iter()
        .find(|m| m.kind == WordMediaKind::Image)
        .expect("image attached");
    let para_start = text.find("Lead text before image: ").expect("para");
    let expected_off = para_start + "Lead text before image: ".len();
    assert_eq!(
        img_attached.anchor_byte_offset,
        Some(expected_off),
        "D16: inline image must use exact adjusted para_byte_offset"
    );

    // D16: Formula occurrences have focused `context_span_refs` (< whole section length) AND
    // shared prose token is NOT duplicated into formula proxy entity FTS texts!
    let formula_occs: Vec<&MediaOccurrence> = out
        .media_occurrences
        .iter()
        .filter(|o| o.kind == WordMediaKind::Formula)
        .collect();
    assert_eq!(formula_occs.len(), 2);
    for occ in &formula_occs {
        assert!(!occ.context_span_refs.is_empty());
        let span = &occ.context_span_refs[0];
        assert!(
            span.end - span.start < text.len(),
            "D16: context_span_refs must be focused nearby span, not entire section"
        );
        assert!(
            text[span.clone()].contains("SharedDerivationProseUniqueToken"),
            "D16: focused context span must cover adjacent derivation prose"
        );
    }
    for proxy in out
        .fragments
        .iter()
        .filter(|e| matches!(&e.metadata, Some(EntityMetadata::Word(w)) if w.retrieval_only))
    {
        if let Content::Text(ref pt) = proxy.content {
            assert!(
                !pt.contains("SharedDerivationProseUniqueToken"),
                "D16: shared adjacent prose must NOT be copied into formula proxy FTS text: {pt:?}"
            );
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn d01_strict_monotonic_anchors_two_anchor_inversion_same_page_dup_and_list_marker() {
    // 1. TOC counterexample: p1 = "first verified paragraph" on p.8, p2 = "Budget" missing on p.9
    //    but present uniquely in TOC on p.2 -> p2 MUST NOT receive VerifiedSpan([2])!
    let toc_doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>first verified paragraph</w:t></w:r></w:p>
    <w:p><w:r><w:t>Budget</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let toc_docx = build_docx(toc_doc_xml, None, None, &[]);
    let toc_parsed =
        zg_ooxml::parse_docx(&toc_docx, &zg_ooxml::OoxmlLimits::default()).expect("toc");
    let mut toc_pages = vec!["cover".to_owned(); 9];
    toc_pages[1] = "Table of Contents: Budget .... 9".to_owned(); // page 2
    toc_pages[7] = "first verified paragraph".to_owned(); // page 8
    toc_pages[8] = "unextracted body text".to_owned(); // page 9 (Budget missing)
    let toc_res =
        align_document_with_page_texts(&toc_parsed.document, &toc_pages, "mock-pdf:v1", false);
    assert!(
        matches!(
            toc_res.document_status,
            crate::domain::WordDocumentPaginationStatus::Unavailable {
                reason: WordPageUnavailableReason::DocumentGuardRejected,
                ..
            }
        ),
        "D01: 2-anchor TOC backward inversion must trigger DocumentGuardRejected: {:?}",
        toc_res.document_status
    );
    assert!(
        matches!(
            toc_res.location_for_block(2),
            LocalPageLocation::Unavailable { .. }
        ),
        "D01: 'Budget' must never receive false page 2: {:?}",
        toc_res.location_for_block(2)
    );

    // 2. Multi-anchor document where 6 valid paragraphs progress p.3..p.8, and paragraph 7 ("Budget")
    //    appears ONLY earlier in TOC p.2 -> document remains valid for p.3..p.8 while "Budget" is
    //    strictly rejected locally as Unavailable (NEVER page 2!).
    let multi_doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Verified paragraph alpha three</w:t></w:r></w:p>
    <w:p><w:r><w:t>Verified paragraph beta four</w:t></w:r></w:p>
    <w:p><w:r><w:t>Verified paragraph gamma five</w:t></w:r></w:p>
    <w:p><w:r><w:t>Verified paragraph delta six</w:t></w:r></w:p>
    <w:p><w:r><w:t>Verified paragraph epsilon seven</w:t></w:r></w:p>
    <w:p><w:r><w:t>Verified paragraph zeta eight</w:t></w:r></w:p>
    <w:p><w:r><w:t>Budget</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let multi_docx = build_docx(multi_doc_xml, None, None, &[]);
    let multi_parsed =
        zg_ooxml::parse_docx(&multi_docx, &zg_ooxml::OoxmlLimits::default()).expect("multi");
    let multi_pages = vec![
        "Cover page".to_owned(),
        "TOC entry: Budget .... 9".to_owned(),
        "Verified paragraph alpha three".to_owned(),
        "Verified paragraph beta four".to_owned(),
        "Verified paragraph gamma five".to_owned(),
        "Verified paragraph delta six".to_owned(),
        "Verified paragraph epsilon seven".to_owned(),
        "Verified paragraph zeta eight".to_owned(),
        "Blank body where Budget was omitted".to_owned(),
    ];
    let multi_res =
        align_document_with_page_texts(&multi_parsed.document, &multi_pages, "mock-pdf:v1", false);
    assert!(matches!(
        multi_res.document_status,
        crate::domain::WordDocumentPaginationStatus::Verified { page_count: 9, .. }
    ));
    assert!(
        matches!(
            multi_res.location_for_block(6),
            LocalPageLocation::VerifiedSpan { ref pages, .. } if pages == &[8]
        ),
        "p6 must stay verified on page 8"
    );
    assert!(
        matches!(
            multi_res.location_for_block(7),
            LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed
            }
        ),
        "D01: backward-only 'Budget' must be locally rejected as Unavailable, NEVER page 2: {:?}",
        multi_res.location_for_block(7)
    );

    // 3. Same-page duplicate phrase MUST be rejected as Unavailable (ambiguous intra-page anchor)!
    let dup_doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Repeated phrase alpha</w:t></w:r></w:p>
    <w:p><w:r><w:t>Unique paragraph beta</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let dup_docx = build_docx(dup_doc_xml, None, None, &[]);
    let dup_parsed =
        zg_ooxml::parse_docx(&dup_docx, &zg_ooxml::OoxmlLimits::default()).expect("dup");
    let dup_pages =
        vec!["Repeated phrase alpha. Unique paragraph beta. Repeated phrase alpha.".to_owned()];
    let dup_res =
        align_document_with_page_texts(&dup_parsed.document, &dup_pages, "mock-pdf:v1", false);
    assert!(
        matches!(
            dup_res.location_for_block(1),
            LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed
            }
        ),
        "D01: same-page duplicate phrase must return Unavailable: {:?}",
        dup_res.location_for_block(1)
    );
    assert!(matches!(
        dup_res.location_for_block(2),
        LocalPageLocation::VerifiedSpan { ref pages, .. } if pages == &[1]
    ));

    // 4. Independent list-marker verification: verified when marker precedes body text in PDF,
    //    strictly Unavailable when PDF omits the generated numbering prefix!
    let numbering_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:abstractNum w:abstractNumId="1">
    <w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl>
  </w:abstractNum>
  <w:num w:numId="5"><w:abstractNumId w:abstractNumId="1"/><w:abstractNumId w:val="1"/></w:num>
</w:numbering>"#;
    // Use clean valid numbering XML without duplicate attribute:
    let numbering_xml = numbering_xml.replace(r#"<w:abstractNumId w:abstractNumId="1"/>"#, "");
    let list_doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="5"/></w:numPr></w:pPr><w:r><w:t>First numbered item present</w:t></w:r></w:p>
    <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="5"/></w:numPr></w:pPr><w:r><w:t>Second item without rendered marker</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rNum" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/>
</Relationships>"#;
    let list_docx = build_docx(
        list_doc_xml,
        None,
        Some(rels),
        &[("word/numbering.xml", numbering_xml.as_bytes())],
    );
    let list_parsed =
        zg_ooxml::parse_docx(&list_docx, &zg_ooxml::OoxmlLimits::default()).expect("list");
    let list_pages =
        vec!["1. First numbered item present\nSecond item without rendered marker".to_owned()];
    let list_res =
        align_document_with_page_texts(&list_parsed.document, &list_pages, "mock-pdf:v1", false);
    assert!(
        matches!(
            list_res.location_for_list_marker(1),
            LocalPageLocation::VerifiedSpan { ref pages, .. } if pages == &[1]
        ),
        "D01: list marker '1.' verified in PDF must yield VerifiedSpan([1]): {:?}",
        list_res.location_for_list_marker(1)
    );
    assert!(
        matches!(
            list_res.location_for_list_marker(2),
            LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed
            }
        ),
        "D01: unrendered list marker '2.' must NOT inherit body page 1: {:?}",
        list_res.location_for_list_marker(2)
    );

    // Also verify end-to-end extraction places Unavailable on the '2. ' prefix while keeping body text on page 1!
    let prepared = WordPreparedSource {
        document: list_parsed.document,
        pagination: list_res,
        normalized_images: HashMap::new(),
        rendered_formulas: HashMap::new(),
        derivation_fingerprint: "list-test".to_owned(),
        derived_status: FileDerivedStatus::Complete,
        warnings: Vec::new(),
    };
    let extracted = extract_word(&prepared, ChunkOptions::default(), false).expect("extract list");
    let ent = &extracted.fragments[0];
    let Content::Text(ref text) = ent.content else {
        panic!("text");
    };
    let Some(EntitySourceMap::Word(ref map)) = ent.source_map else {
        panic!("word source map");
    };
    let marker2_off = text.find("2. ").expect("2. marker");
    let marker2_agg = map
        .locate_for_match_in_text(text, marker2_off..marker2_off + 2)
        .expect("marker2 loc")
        .into_aggregate();
    assert!(
        marker2_agg.verified_pages.is_empty(),
        "D01: unverified list marker '2.' must never yield exact verified page: {marker2_agg:?}"
    );
    let body2_off = text
        .find("Second item without rendered marker")
        .expect("body2");
    let body2_agg = map
        .locate_for_match_in_text(
            text,
            body2_off..body2_off + "Second item without rendered marker".len(),
        )
        .expect("body2 loc")
        .into_aggregate();
    assert_eq!(body2_agg.verified_pages, vec![1]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn d01_r3_partial_alignment_advances_cursor_and_rejects_short_cjk_substrings() {
    // 1. Exact R3 counterexample (2-paragraph):
    //    Para 1 = "missingprefix VerifiedTail" (prefix lost in PDF, VerifiedTail uniquely on p.8)
    //    Para 2 = "Budget" (missing on p.9, uniquely in TOC on p.2)
    //    Para 1's verified tail MUST advance global cursor to p.8 so Para 2's p.2 TOC hit is
    //    rejected as backward inversion -> DocumentGuardRejected + Para 2 Unavailable!
    let doc2_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>missingprefix VerifiedTail</w:t></w:r></w:p>
    <w:p><w:r><w:t>Budget</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let doc2 = build_docx(doc2_xml, None, None, &[]);
    let parsed2 = zg_ooxml::parse_docx(&doc2, &zg_ooxml::OoxmlLimits::default()).expect("doc2");
    let mut pages2 = vec!["cover".to_owned(); 9];
    pages2[1] = "Table of Contents: Budget .... 9".to_owned(); // p.2
    pages2[7] = "VerifiedTail".to_owned(); // p.8 (missingprefix dropped)
    pages2[8] = "blank page nine".to_owned(); // p.9 (Budget missing)
    let res2 = align_document_with_page_texts(&parsed2.document, &pages2, "mock-pdf:v1", false);
    assert!(
        matches!(
            res2.document_status,
            crate::domain::WordDocumentPaginationStatus::Unavailable {
                reason: WordPageUnavailableReason::DocumentGuardRejected,
                ..
            }
        ),
        "D01-R3: partial alignment on p.8 followed by p.2 TOC must reject document: {:?}",
        res2.document_status
    );
    assert!(
        matches!(
            res2.location_for_block(2),
            LocalPageLocation::Unavailable { .. }
        ),
        "D01-R3: Budget must never receive page 2"
    );

    // 2. Exact R3 counterexample in a multi-paragraph document (document remains Verified for
    //    p.3..p.8, Para 7 has partial alignment [Unavailable, VerifiedSpan([8])] AND advances cursor
    //    to p.8 so Para 8 "Budget" is locally rejected as Unavailable, NEVER page 2!).
    let doc8_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Anchor paragraph alpha three</w:t></w:r></w:p>
    <w:p><w:r><w:t>Anchor paragraph beta four</w:t></w:r></w:p>
    <w:p><w:r><w:t>Anchor paragraph gamma five</w:t></w:r></w:p>
    <w:p><w:r><w:t>Anchor paragraph delta six</w:t></w:r></w:p>
    <w:p><w:r><w:t>Anchor paragraph epsilon seven</w:t></w:r></w:p>
    <w:p><w:r><w:t>Anchor paragraph zeta seven tail</w:t></w:r></w:p>
    <w:p><w:r><w:t>missingprefix VerifiedTail</w:t></w:r></w:p>
    <w:p><w:r><w:t>Budget</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let doc8 = build_docx(doc8_xml, None, None, &[]);
    let parsed8 = zg_ooxml::parse_docx(&doc8, &zg_ooxml::OoxmlLimits::default()).expect("doc8");
    let pages8 = vec![
        "Cover".to_owned(),
        "TOC: Budget .... 9".to_owned(),
        "Anchor paragraph alpha three".to_owned(),
        "Anchor paragraph beta four".to_owned(),
        "Anchor paragraph gamma five".to_owned(),
        "Anchor paragraph delta six".to_owned(),
        "Anchor paragraph epsilon seven\nAnchor paragraph zeta seven tail".to_owned(),
        "VerifiedTail".to_owned(),
        "Unextracted body where Budget vanished".to_owned(),
    ];
    let res8 = align_document_with_page_texts(&parsed8.document, &pages8, "mock-pdf:v1", false);
    assert!(
        matches!(
            res8.document_status,
            crate::domain::WordDocumentPaginationStatus::Verified { page_count: 9, .. }
        ),
        "D01-R3: document with 7/8 monotonic anchors stays Verified: {:?}",
        res8.document_status
    );
    assert!(
        matches!(
            res8.location_for_block(8),
            LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed
            }
        ),
        "D01-R3: Budget after partially-aligned p.8 tail MUST stay Unavailable (never p.2): {:?}",
        res8.location_for_block(8)
    );
    let prepared8 = WordPreparedSource {
        document: parsed8.document,
        pagination: res8,
        normalized_images: HashMap::new(),
        rendered_formulas: HashMap::new(),
        derivation_fingerprint: "d01-r3-partial".to_owned(),
        derived_status: FileDerivedStatus::Complete,
        warnings: Vec::new(),
    };
    let extracted8 = extract_word(&prepared8, ChunkOptions::default(), false).expect("extract8");
    let Content::Text(ref text8) = extracted8.fragments[0].content else {
        panic!("text8");
    };
    let Some(EntitySourceMap::Word(ref map8)) = extracted8.fragments[0].source_map else {
        panic!("map8");
    };
    let tail_off = text8.find("VerifiedTail").expect("tail");
    let tail_agg = map8
        .locate_for_match_in_text(text8, tail_off..tail_off + "VerifiedTail".len())
        .expect("tail loc")
        .into_aggregate();
    assert_eq!(tail_agg.verified_pages, vec![8]);
    let miss_off = text8.find("missingprefix").expect("miss");
    let miss_agg = map8
        .locate_for_match_in_text(text8, miss_off..miss_off + "missingprefix".len())
        .expect("miss loc")
        .into_aggregate();
    assert!(miss_agg.verified_pages.is_empty());
    let budget_off = text8.find("Budget").expect("budget");
    let budget_agg = map8
        .locate_for_match_in_text(text8, budget_off..budget_off + "Budget".len())
        .expect("budget loc")
        .into_aggregate();
    assert!(
        budget_agg.verified_pages.is_empty(),
        "D01-R3: Budget in final WordSourceMap must NOT inherit page 2: {budget_agg:?}"
    );

    // 3. Exact R3 short CJK substring counterexample:
    //    Paragraph "税" (1 CJK char = 3 UTF-8 bytes) MUST NOT match inside "税率" on page 3,
    //    nor standalone without adjacent same-page anchors, and ONLY aligns when uniquely bounded
    //    inside the exact same-page window between adjacent verified prose blocks.
    let cjk_sub_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>前一段中文验证锚点内容</w:t></w:r></w:p>
    <w:p><w:r><w:t>税</w:t></w:r></w:p>
    <w:p><w:r><w:t>后一段中文验证锚点内容</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let cjk_docx = build_docx(cjk_sub_xml, None, None, &[]);
    let cjk_parsed =
        zg_ooxml::parse_docx(&cjk_docx, &zg_ooxml::OoxmlLimits::default()).expect("cjk");

    // 3a. "税" inside compound word "税率变化" between same-page neighbors -> STILL Unavailable!
    let cjk_compound_pages = vec![
        "封面内容".to_owned(),
        "目录内容".to_owned(),
        "前一段中文验证锚点内容 税率变化 后一段中文验证锚点内容".to_owned(),
    ];
    let cjk_compound_res = align_document_with_page_texts(
        &cjk_parsed.document,
        &cjk_compound_pages,
        "mock-pdf:v1",
        false,
    );
    assert!(
        matches!(
            cjk_compound_res.location_for_block(2),
            LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed
            }
        ),
        "D01-R3: single CJK char '税' MUST NOT match inside '税率变化': {:?}",
        cjk_compound_res.location_for_block(2)
    );

    // 3b. Standalone unbracketed "税" (neighbors on different pages) -> Unavailable even if "税" is spaced on p.3!
    let cjk_unbracketed_pages = vec![
        "前一段中文验证锚点内容".to_owned(),
        "关于 税 的说明".to_owned(),
        "后一段中文验证锚点内容".to_owned(),
    ];
    let cjk_unbracketed_res = align_document_with_page_texts(
        &cjk_parsed.document,
        &cjk_unbracketed_pages,
        "mock-pdf:v1",
        false,
    );
    assert!(
        matches!(
            cjk_unbracketed_res.location_for_block(2),
            LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed
            }
        ),
        "D01-R3: unbracketed 1-char CJK '税' must stay Unavailable: {:?}",
        cjk_unbracketed_res.location_for_block(2)
    );

    // 3c. Positive control: uniquely bounded "税" strictly between same-page verified neighbors -> VerifiedSpan([3])!
    let cjk_bracketed_pages = vec![
        "封面内容".to_owned(),
        "目录内容".to_owned(),
        "前一段中文验证锚点内容 税 后一段中文验证锚点内容".to_owned(),
    ];
    let cjk_bracketed_res = align_document_with_page_texts(
        &cjk_parsed.document,
        &cjk_bracketed_pages,
        "mock-pdf:v1",
        false,
    );
    assert!(
        matches!(
            cjk_bracketed_res.location_for_block(2),
            LocalPageLocation::VerifiedSpan { ref pages, .. } if pages == &[3]
        ),
        "D01-R3: uniquely bounded '税' strictly between same-page neighbors should verify on p.3: {:?}",
        cjk_bracketed_res.location_for_block(2)
    );

    // 4. Partially aligned numbered paragraph: prefix lost so `para_start_anchor` is None;
    //    even if "1." appears before "VerifiedTail" on p.8, list marker MUST stay Unavailable
    //    (only `para_start_anchor` may verify a list marker, never a mid-paragraph partial tail!).
    let num_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:abstractNum w:abstractNumId="1">
    <w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl>
  </w:abstractNum>
  <w:num w:numId="9"><w:abstractNumId w:val="1"/></w:num>
</w:numbering>"#;
    let num_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rNum" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/>
</Relationships>"#;
    let partial_num_doc = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="9"/></w:numPr></w:pPr><w:r><w:t>missingprefix VerifiedTail</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let partial_num_bytes = build_docx(
        partial_num_doc,
        None,
        Some(num_rels),
        &[("word/numbering.xml", num_xml.as_bytes())],
    );
    let partial_num_parsed =
        zg_ooxml::parse_docx(&partial_num_bytes, &zg_ooxml::OoxmlLimits::default()).expect("pnum");
    let partial_num_pages = vec!["1. VerifiedTail".to_owned()];
    let partial_num_res = align_document_with_page_texts(
        &partial_num_parsed.document,
        &partial_num_pages,
        "mock-pdf:v1",
        false,
    );
    assert!(
        matches!(
            partial_num_res.location_for_list_marker(1),
            LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed
            }
        ),
        "D01-R3: list marker on partially aligned paragraph must NOT match mid-paragraph tail: {:?}",
        partial_num_res.location_for_list_marker(1)
    );
}

#[tokio::test]
async fn d14_single_column_vmerge_continue_row_preserves_cell_metadata() {
    // D14 counterexample: 1-column table where Row 1 is a pure empty `vMerge continue` row.
    // Its structured `WordTableCellMeta` MUST still be preserved with `merged_master == Some((0, 0))`!
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:tbl>
      <w:tr>
        <w:tc><w:tcPr><w:vMerge w:val="restart"/></w:tcPr><w:p><w:r><w:t>VerticalMaster</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p/></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>RowTwoValue</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#;
    let bytes = build_docx(doc_xml, None, None, &[]);
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("vmerge_single_col.docx").expect("path"),
            bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared");
    };
    let out = extract_word(&prepared, ChunkOptions::default(), false).expect("extract");
    let Some(EntityMetadata::Word(meta)) = out.fragments[0].metadata.as_ref() else {
        panic!("expected word metadata");
    };
    assert_eq!(meta.tables.len(), 1);
    let tbl = &meta.tables[0];
    let master = tbl
        .cells
        .iter()
        .find(|c| c.row_index == 0 && c.col_index == 0)
        .expect("master cell");
    assert_eq!(master.row_span, 2);
    assert_eq!(master.merged_master, None);

    let cont = tbl
        .cells
        .iter()
        .find(|c| c.row_index == 1 && c.col_index == 0)
        .expect("D14: pure vMerge continue row cell metadata MUST be preserved");
    assert_eq!(cont.merged_master, Some((0, 0)));
    assert_eq!(cont.start, cont.end);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn d15_untitled_long_table_row_partition_cross_entity_header_and_cell_para_split() {
    // D15 counterexample:
    // 1. Untitled document with a long table that exceeds one `Body` partition budget ->
    //    must split strictly on whole row boundaries and propagate `logical_header_text` +
    //    `vector_prefix` into continuation `Body` entities!
    // 2. Oversized table cell with 3 distinct paragraphs -> must degrade along cell-internal
    //    paragraph (`block_id`) boundaries before arbitrary UTF-8 byte chopping!
    let mut rows = String::from(
        r"<w:tr><w:trPr><w:tblHeader/></w:trPr>
            <w:tc><w:p><w:r><w:t>ServiceKey</w:t></w:r></w:p></w:tc>
            <w:tc><w:p><w:r><w:t>OwnerTeam</w:t></w:r></w:p></w:tc>
          </w:tr>",
    );
    for i in 0..14 {
        use std::fmt::Write as _;
        let _ = write!(
            rows,
            r"<w:tr>
                <w:tc><w:p><w:r><w:t>svc-{i:02}</w:t></w:r></w:p></w:tc>
                <w:tc><w:p><w:r><w:t>platform-reliability-team-{i:02}</w:t></w:r></w:p></w:tc>
              </w:tr>"
        );
    }
    // Add one row with an oversized 3-paragraph cell (> 96 chars total, each paragraph < 60 chars).
    rows.push_str(
        r"<w:tr>
            <w:tc><w:p><w:r><w:t>svc-big</w:t></w:r></w:p></w:tc>
            <w:tc>
              <w:p><w:r><w:t>AlphaCellPara first distinct note here.</w:t></w:r></w:p>
              <w:p><w:r><w:t>BetaCellPara second distinct note here.</w:t></w:r></w:p>
              <w:p><w:r><w:t>GammaCellPara third distinct note here.</w:t></w:r></w:p>
            </w:tc>
          </w:tr>",
    );
    let doc_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Untitled table preface paragraph.</w:t></w:r></w:p>
    <w:tbl>{rows}</w:tbl>
  </w:body>
</w:document>"#
    );
    let bytes = build_docx(&doc_xml, None, None, &[]);
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("untitled_long_table.docx").expect("path"),
            bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared");
    };
    let out = extract_word(
        &prepared,
        ChunkOptions {
            max_chunk_chars: Some(96),
            chunk_overlap_chars: Some(0),
        },
        false,
    )
    .expect("extract");

    let body_entities: Vec<_> = out
        .fragments
        .iter()
        .filter(|e| {
            matches!(
                &e.metadata,
                Some(EntityMetadata::Word(w)) if w.unit_kind == WordUnitKind::Body
            )
        })
        .collect();
    assert!(
        body_entities.len() >= 2,
        "D15: untitled long table must partition into >=2 Body entities, got {}",
        body_entities.len()
    );

    let mut saw_continuation_header_prefix = false;
    let mut saw_para_aligned_big_cell = false;
    for ent in &body_entities {
        let Content::Text(ref text) = ent.content else {
            panic!("text");
        };
        let Some(EntityMetadata::Word(ref meta)) = ent.metadata else {
            panic!("word meta");
        };
        for tbl in &meta.tables {
            // Every row in every partition must remain a complete row (`| ... |`), NEVER split mid-row!
            for &(_, _, rs, re) in &tbl.row_ranges {
                let row_slice = &text[rs..re];
                assert!(
                    row_slice.starts_with("| ") && row_slice.ends_with(" |"),
                    "D15: table row split mid-row across Body partitions: {row_slice:?}"
                );
            }
            if tbl.header_range.is_none() && !tbl.row_ranges.is_empty() {
                let hdr = tbl
                    .logical_header_text
                    .as_deref()
                    .expect("D15: continuation Body entity MUST retain logical_header_text");
                assert!(hdr.contains("ServiceKey") && hdr.contains("OwnerTeam"));
                if ent.fragments.iter().any(|f| {
                    f.vector_prefix
                        .as_deref()
                        .is_some_and(|p| p.contains("ServiceKey") && p.contains("OwnerTeam"))
                }) {
                    saw_continuation_header_prefix = true;
                }
            }
        }
        if text.contains("AlphaCellPara") {
            // Check fragments covering the oversized 3-paragraph cell: each paragraph must stay
            // intact inside a fragment (not chopped mid-token by raw UTF-8 splitting!).
            let frag_slices: Vec<&str> = ent
                .fragments
                .iter()
                .filter_map(|f| match f.range {
                    Range::Byte(ref r) => {
                        let s = usize::try_from(r.start_offset()).ok()?;
                        let e = usize::try_from(r.end_offset()).ok()?;
                        text.get(s..e)
                    }
                    _ => Some(text.as_str()),
                })
                .collect();
            assert!(
                frag_slices
                    .iter()
                    .any(|s| s.contains("AlphaCellPara first distinct note here."))
                    && frag_slices
                        .iter()
                        .any(|s| s.contains("BetaCellPara second distinct note here."))
                    && frag_slices
                        .iter()
                        .any(|s| s.contains("GammaCellPara third distinct note here.")),
                "D15: oversized multi-paragraph cell must degrade along paragraph boundaries: {frag_slices:?}"
            );
            saw_para_aligned_big_cell = true;
        }
    }
    assert!(
        saw_continuation_header_prefix,
        "D15: continuation Body entity fragments must carry logical header vector_prefix"
    );
    assert!(
        saw_para_aligned_big_cell,
        "D15: expected to verify oversized multi-paragraph table cell"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn d16_table_cell_caption_and_document_start_media_ownership() {
    let png = sample_png_bytes();
    // Case A + B combined:
    // - Document starts at byte 0 with a standalone image paragraph BEFORE any text, followed by
    //   "Figure 1: System Overview" -> must attach to section/body entity 0 with caption & context span!
    // - Table cell contains an image paragraph followed by "图 2 内部部署结构" inside the SAME cell ->
    //   must bind caption onto the table-cell image occurrence!
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture">
  <w:body>
    <w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="LeadImg"/>
      <a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg1"/></pic:blipFill></pic:pic></a:graphicData></a:graphic>
    </wp:inline></w:drawing></w:r></w:p>
    <w:p><w:r><w:t>Figure 1: System Overview</w:t></w:r></w:p>
    <w:tbl>
      <w:tr>
        <w:tc>
          <w:p><w:r><w:drawing><wp:inline><wp:docPr id="2" name="CellImg"/>
            <a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg2"/></pic:blipFill></pic:pic></a:graphicData></a:graphic>
          </wp:inline></w:drawing></w:r></w:p>
          <w:p><w:r><w:t>图 2 内部部署结构</w:t></w:r></w:p>
        </w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#;
    let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rIdImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/lead.png"/>
  <Relationship Id="rIdImg2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/cell.png"/>
</Relationships>"#;
    let bytes = build_docx(
        doc_xml,
        None,
        Some(rels),
        &[("word/media/lead.png", &png), ("word/media/cell.png", &png)],
    );
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("leading_and_cell_media.docx").expect("path"),
            bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared");
    };
    let out = extract_word(&prepared, ChunkOptions::default(), false).expect("extract");
    assert_eq!(out.media_occurrences.len(), 2);

    // Leading image at document start (offset 0) MUST bind to body entity 0 and capture forward caption!
    let lead_occ = &out.media_occurrences[0];
    assert_eq!(
        lead_occ.caption.as_deref(),
        Some("Figure 1: System Overview")
    );
    assert!(
        !lead_occ.context_span_refs.is_empty(),
        "D16: leading image at offset 0 must bind context_span_refs to body entity 0"
    );

    // Table-cell image MUST bind adjacent Chinese caption inside the same cell!
    let cell_occ = &out.media_occurrences[1];
    assert_eq!(
        cell_occ.caption.as_deref(),
        Some("图 2 内部部署结构"),
        "D16: table cell image must capture adjacent cell caption"
    );

    // Body entity 0 must attach BOTH media occurrences!
    let body_ent = out
        .fragments
        .iter()
        .find(|e| matches!(&e.metadata, Some(EntityMetadata::Word(w)) if w.unit_kind == WordUnitKind::Body))
        .expect("body entity");
    let Some(EntityMetadata::Word(body_meta)) = body_ent.metadata.as_ref() else {
        panic!("word meta");
    };
    assert_eq!(
        body_meta.attached_media.len(),
        2,
        "D16: both leading image and table-cell image must attach to enclosing body entity"
    );

    // Text-only mode must emit retrieval-only proxies for both captioned images!
    let proxy_texts: Vec<&str> = out
        .fragments
        .iter()
        .filter_map(|e| match (&e.metadata, &e.content) {
            (Some(EntityMetadata::Word(w)), Content::Text(t)) if w.retrieval_only => {
                Some(t.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(
        proxy_texts
            .iter()
            .any(|t| t.contains("Figure 1: System Overview"))
    );
    assert!(proxy_texts.iter().any(|t| t.contains("图 2 内部部署结构")));

    // Case C: Pure image-only document (no text anywhere) still emits 0 text entities & stays FileRoot!
    let img_only_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture">
  <w:body>
    <w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="OnlyImg"/>
      <a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg1"/></pic:blipFill></pic:pic></a:graphicData></a:graphic>
    </wp:inline></w:drawing></w:r></w:p>
  </w:body>
</w:document>"#;
    let img_only_bytes = build_docx(
        img_only_xml,
        None,
        Some(rels),
        &[("word/media/lead.png", &png)],
    );
    let WordPrepareOutcome::Prepared(prep_only) = svc
        .prepare(
            &SourcePath::new("img_only.docx").expect("path"),
            img_only_bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare only")
    else {
        panic!("expected prepared");
    };
    let out_only = extract_word(&prep_only, ChunkOptions::default(), false).expect("extract only");
    assert!(out_only.fragments.is_empty());
    assert_eq!(out_only.media_occurrences.len(), 1);
    assert_eq!(out_only.media_occurrences[0].section_entity_id, None);
    assert!(out_only.media_occurrences[0].context_span_refs.is_empty());
}

#[test]
fn d27_media_location_format_neutral_round_trip() {
    use crate::domain::{MediaLocation, WordPageLocatorMethod};

    let word_loc = MediaLocation::Word(LocalPageLocation::VerifiedSpan {
        pages: vec![3],
        method: WordPageLocatorMethod::DirectLayout,
    });
    let json = serde_json::to_string(&word_loc).expect("serialize");
    let decoded: MediaLocation = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(decoded, word_loc);
    assert!(decoded.as_word().is_some());
    assert_eq!(
        decoded.to_word_aggregate().expect("agg").verified_pages,
        vec![3]
    );

    let unavail = MediaLocation::Unavailable {
        reason: "non_word_format".to_owned(),
    };
    let decoded_u: MediaLocation =
        serde_json::from_str(&serde_json::to_string(&unavail).expect("ser")).expect("de");
    assert_eq!(decoded_u, unavail);
    assert!(decoded_u.as_word().is_none());
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn d08_version_probe_timeout_permit_retention_and_output_budget_watchdog() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, Instant};

    use super::paginator::{
        LibreOfficePaginatorConfig, LibreOfficePdfPaginator, WordPaginatorPort,
        probe_soffice_version, run_blocking_with_held_permit,
    };

    let tmp = tempfile::tempdir().expect("tempdir");

    // 1. Hanging `--version` probe must time out and kill child promptly instead of blocking forever (D08).
    let hang_script = tmp.path().join("fake_soffice_hang.sh");
    std::fs::write(&hang_script, "#!/bin/sh\nsleep 15\n").expect("write hang script");
    std::fs::set_permissions(&hang_script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let started = Instant::now();
    let probed = probe_soffice_version(&hang_script, Duration::from_millis(120));
    assert!(
        probed.is_none(),
        "D08: hanging --version probe must return None"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "D08: hanging --version probe must abort near timeout, took {:?}",
        started.elapsed()
    );

    // 2. Blocking PDF parse timeout MUST keep semaphore permit held until blocking worker finishes (D08).
    let sem = Arc::new(tokio::sync::Semaphore::new(1));
    let permit = sem.clone().acquire_owned().await.expect("permit");
    let worker_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wf_clone = Arc::clone(&worker_finished);
    let signal = CancellationToken::new();
    let res = run_blocking_with_held_permit(
        permit,
        tokio::time::Instant::now() + Duration::from_millis(60),
        &signal,
        move || {
            std::thread::sleep(Duration::from_millis(320));
            wf_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok::<_, String>(vec!["late".to_owned()])
        },
    )
    .await;
    assert_eq!(res, Err("timeout"));
    assert_eq!(
        sem.available_permits(),
        0,
        "D08: concurrency permit MUST remain held while timed-out blocking worker is still running"
    );
    tokio::time::sleep(Duration::from_millis(420)).await;
    assert!(worker_finished.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        sem.available_permits(),
        1,
        "D08: permit must release once blocking worker actually completes"
    );

    // 3. In-flight output budget watchdog must kill runaway LibreOffice conversion BEFORE timeout (D08).
    let bloat_script = tmp.path().join("fake_soffice_bloat.sh");
    std::fs::write(
        &bloat_script,
        r#"#!/bin/sh
outdir=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--outdir" ]; then
    shift
    outdir="$1"
  fi
  shift
done
if [ -n "$outdir" ]; then
  dd if=/dev/zero of="$outdir/input.pdf" bs=1024 count=32 2>/dev/null
fi
sleep 10
"#,
    )
    .expect("write bloat script");
    std::fs::set_permissions(&bloat_script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod bloat");
    let paginator = LibreOfficePdfPaginator::new(LibreOfficePaginatorConfig {
        enabled: true,
        soffice_path: Some(bloat_script),
        timeout: Duration::from_secs(10),
        max_concurrency: 1,
        enable_inline_bracket: false,
        max_pdf_bytes: 4096,
        version_probe_timeout: Duration::from_millis(200),
        font_dirs_override: Some(Vec::new()),
    });
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Hello</w:t></w:r></w:p></w:body></w:document>"#;
    let docx = build_docx(doc_xml, None, None, &[]);
    let parsed = zg_ooxml::parse_docx(&docx, &zg_ooxml::OoxmlLimits::default()).expect("parse");
    let watch_started = Instant::now();
    let pag_res = paginator
        .paginate(
            &SourcePath::new("bloat.docx").expect("path"),
            &docx,
            &parsed.document,
            CancellationToken::new(),
        )
        .await;
    assert!(
        watch_started.elapsed() < Duration::from_secs(3),
        "D08: output budget watchdog must kill runaway converter promptly, took {:?}",
        watch_started.elapsed()
    );
    assert!(
        matches!(
            pag_res.document_status,
            crate::domain::WordDocumentPaginationStatus::Unavailable {
                reason: WordPageUnavailableReason::LayoutFailed,
                detail: Some(ref d),
            } if d.contains("exceeded safety limit")
        ),
        "D08: expected LayoutFailed from in-flight output budget watchdog, got {:?}",
        pag_res.document_status
    );
    assert_eq!(paginator.available_permits(), 1);
}

#[tokio::test]
async fn d20_installed_font_change_and_effective_media_budget_invalidate_fingerprint() {
    use super::paginator::{
        LibreOfficePaginatorConfig, LibreOfficePdfPaginator, WordPaginatorPort,
        layout_environment_tag,
    };

    let font_dir = tempfile::tempdir().expect("font dir");
    std::fs::write(font_dir.path().join("NotoSansCJK.ttf"), b"font-v1").expect("font1");
    let tag_v1 = layout_environment_tag(Some(&[font_dir.path().to_path_buf()]));

    // Install a new font file while all env vars, LibreOffice version, and DOCX bytes stay identical!
    std::fs::write(font_dir.path().join("SourceHanSerif.otf"), b"font-v2-added").expect("font2");
    let tag_v2 = layout_environment_tag(Some(&[font_dir.path().to_path_buf()]));
    assert_ne!(
        tag_v1, tag_v2,
        "D20: installing a new font file MUST invalidate layout environment fingerprint"
    );

    let paginator = LibreOfficePdfPaginator::new(LibreOfficePaginatorConfig {
        enabled: true,
        soffice_path: None,
        timeout: std::time::Duration::from_secs(30),
        max_concurrency: 1,
        enable_inline_bracket: false,
        max_pdf_bytes: 128 * 1024 * 1024,
        version_probe_timeout: std::time::Duration::from_millis(100),
        font_dirs_override: Some(vec![font_dir.path().to_path_buf()]),
    });
    let fp_before = paginator.fingerprint_tag();
    std::fs::write(font_dir.path().join("ExtraMath.ttf"), b"math-font-v3").expect("font3");
    let fp_after = paginator.fingerprint_tag();
    assert_ne!(
        fp_before, fp_after,
        "D20: paginator fingerprint_tag must reflect live installed font changes"
    );

    // Effective max_media_bytes (`min(requested, default)`) must enter BOTH fingerprint AND prepare()!
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(LatexRustFormulaRenderer::new()),
    );
    let fp_small = svc.capability_fingerprint(true, Some(256 * 1024));
    let fp_large = svc.capability_fingerprint(true, Some(2 * 1024 * 1024));
    assert_ne!(
        fp_small, fp_large,
        "D20: different effective model max_media_bytes must produce distinct derivation fingerprints"
    );
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Budget check</w:t></w:r></w:p></w:body></w:document>"#;
    let docx = build_docx(doc_xml, None, None, &[]);
    let WordPrepareOutcome::Prepared(prep_small) = svc
        .prepare(
            &SourcePath::new("budget.docx").expect("path"),
            docx,
            true,
            None,
            Some(256 * 1024),
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared");
    };
    assert_eq!(
        prep_small.derivation_fingerprint, fp_small,
        "D20: prepared file derivation_fingerprint MUST equal effective capability_fingerprint"
    );
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn d08_r3_version_probe_inherited_stdout_and_saturated_permit_wait_bounded_and_cancellable() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::{Duration, Instant};

    use super::paginator::{
        LibreOfficePaginatorConfig, LibreOfficePdfPaginator, WordPaginatorPort,
        probe_soffice_version, run_blocking_with_held_permit,
    };

    let tmp = tempfile::tempdir().expect("tempdir");

    // 1. Wrapper exits immediately after spawning a descendant that inherits stdout FD:
    //    `probe_soffice_version` MUST return within `timeout` instead of blocking on stdout EOF (D08-R3).
    let descendant_script = tmp.path().join("fake_soffice_descendant.sh");
    std::fs::write(
        &descendant_script,
        "#!/bin/sh\n(sleep 3) &\necho \"LibreOffice 24.8.0\"\nexit 0\n",
    )
    .expect("write descendant script");
    std::fs::set_permissions(&descendant_script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod descendant");
    let probe_started = Instant::now();
    let probed = probe_soffice_version(&descendant_script, Duration::from_millis(150));
    assert!(
        probed.is_none(),
        "D08-R3: version probe must abort cleanly when descendant keeps stdout open past deadline"
    );
    assert!(
        probe_started.elapsed() < Duration::from_secs(1),
        "D08-R3: version probe must NOT block on inherited stdout pipe, took {:?}",
        probe_started.elapsed()
    );

    // 1b. Normal clean `--version` probe still returns the trimmed version string promptly.
    let ok_script = tmp.path().join("fake_soffice_ok.sh");
    std::fs::write(&ok_script, "#!/bin/sh\necho \"LibreOffice 24.8.1.2\"\n")
        .expect("write ok script");
    std::fs::set_permissions(&ok_script, std::fs::Permissions::from_mode(0o755)).expect("chmod ok");
    assert_eq!(
        probe_soffice_version(&ok_script, Duration::from_secs(2)).as_deref(),
        Some("LibreOffice 24.8.1.2")
    );

    // 2. Two blocking PDF workers exceed their deadlines while still running (correctly holding
    //    both permits). A 3rd document calling `paginate()` MUST hit LayoutTimeout within its own
    //    deadline, and a 4th document cancelled via CancellationToken MUST return immediately (D08-R3).
    let paginator = LibreOfficePdfPaginator::new(LibreOfficePaginatorConfig {
        enabled: true,
        soffice_path: Some(ok_script),
        timeout: Duration::from_millis(160),
        max_concurrency: 2,
        enable_inline_bracket: false,
        max_pdf_bytes: 1024 * 1024,
        version_probe_timeout: Duration::from_millis(200),
        font_dirs_override: Some(Vec::new()),
    });
    let sem = paginator.semaphore();
    let release_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let workers_done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let worker_active = Arc::new(AtomicBool::new(false));

    // Occupy BOTH permits with timed-out blocking workers that remain in-flight until released.
    for _ in 0..2 {
        let permit = sem.clone().acquire_owned().await.expect("permit");
        let gate = Arc::clone(&release_gate);
        let done = Arc::clone(&workers_done);
        let active = Arc::clone(&worker_active);
        let sig = CancellationToken::new();
        let res = run_blocking_with_held_permit(
            permit,
            tokio::time::Instant::now() + Duration::from_millis(30),
            &sig,
            move || {
                active.store(true, Ordering::SeqCst);
                let (lock, cvar) = &*gate;
                let mut released = lock.lock().expect("lock");
                while !*released {
                    let (guard, timeout_res) = cvar
                        .wait_timeout(released, Duration::from_secs(5))
                        .expect("wait");
                    released = guard;
                    if timeout_res.timed_out() {
                        break;
                    }
                }
                done.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(res, Err("timeout"));
    }
    assert_eq!(
        paginator.available_permits(),
        0,
        "D08-R3: both permits must stay held while timed-out workers are still running"
    );

    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Third doc</w:t></w:r></w:p></w:body></w:document>"#;
    let docx = build_docx(doc_xml, None, None, &[]);
    let parsed = zg_ooxml::parse_docx(&docx, &zg_ooxml::OoxmlLimits::default()).expect("parse");

    // 2a. 3rd document waits for permit -> bounded by single-document deadline (`LayoutTimeout`).
    let third_started = Instant::now();
    let third = paginator
        .paginate(
            &SourcePath::new("third.docx").expect("path"),
            &docx,
            &parsed.document,
            CancellationToken::new(),
        )
        .await;
    assert!(
        third_started.elapsed() < Duration::from_secs(1),
        "D08-R3: saturated permit wait must time out near config.timeout, took {:?}",
        third_started.elapsed()
    );
    assert!(
        matches!(
            third.document_status,
            crate::domain::WordDocumentPaginationStatus::Unavailable {
                reason: WordPageUnavailableReason::LayoutTimeout,
                ..
            }
        ),
        "D08-R3: expected LayoutTimeout when permit wait exceeds deadline, got {:?}",
        third.document_status
    );
    assert_eq!(
        paginator.available_permits(),
        0,
        "D08-R3: original workers' permits must still be held"
    );

    // 2b. 4th document cancelled while waiting for permit -> aborts immediately on cancellation.
    let cancel_paginator = LibreOfficePdfPaginator::new(LibreOfficePaginatorConfig {
        enabled: true,
        soffice_path: Some(tmp.path().join("fake_soffice_ok.sh")),
        timeout: Duration::from_secs(10),
        max_concurrency: 1,
        enable_inline_bracket: false,
        max_pdf_bytes: 1024 * 1024,
        version_probe_timeout: Duration::from_millis(200),
        font_dirs_override: Some(Vec::new()),
    });
    let _held = cancel_paginator
        .semaphore()
        .acquire_owned()
        .await
        .expect("hold permit");
    let cancel_token = CancellationToken::new();
    let cancel_trigger = cancel_token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel_trigger.cancel();
    });
    let fourth_started = Instant::now();
    let fourth = cancel_paginator
        .paginate(
            &SourcePath::new("fourth.docx").expect("path"),
            &docx,
            &parsed.document,
            cancel_token,
        )
        .await;
    assert!(
        fourth_started.elapsed() < Duration::from_secs(1),
        "D08-R3: permit wait must respect CancellationToken promptly, took {:?}",
        fourth_started.elapsed()
    );
    assert!(
        matches!(
            fourth.document_status,
            crate::domain::WordDocumentPaginationStatus::Unavailable {
                reason: WordPageUnavailableReason::LayoutFailed,
                detail: Some(ref d),
            } if d.contains("cancelled")
        ),
        "D08-R3: expected cancelled LayoutFailed, got {:?}",
        fourth.document_status
    );

    // Release both original blocking workers and verify both permits return cleanly.
    {
        let (lock, cvar) = &*release_gate;
        *lock.lock().expect("lock") = true;
        cvar.notify_all();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while paginator.available_permits() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both permits released after workers exit");
    assert_eq!(workers_done.load(Ordering::SeqCst), 2);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn word_extraction_populates_python_docx_coordinates_and_optional_approx_page() {
    use crate::domain::{EntityMetadata, WordLocationPart};

    // Document layout in `<w:body>`:
    //   p#1: Heading1 "3. 违约责任"
    //   p#2: Heading2 "3.1 一般条款"
    //   p#3: body prose "一般违约说明。"
    //   p#4: Heading2 "3.2 赔偿上限" (preceded by `<w:lastRenderedPageBreak/>` -> cached page 2)
    //   table#1: 2-row table under "3.2 赔偿上限" (only non-heading content -> part=table, table#1 r1-2)
    //   p#5: Heading2 "3.3 免责条款"
    //   p#6: empty spacer `<w:p/>`
    //   p#7: body prose "不可抗力免责。"
    let body_xml = r#"
        <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>3. 违约责任</w:t></w:r></w:p>
        <w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>3.1 一般条款</w:t></w:r></w:p>
        <w:p><w:r><w:t>一般违约说明。</w:t></w:r></w:p>
        <w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:lastRenderedPageBreak/><w:t>3.2 赔偿上限</w:t></w:r></w:p>
        <w:tbl>
          <w:tr><w:trPr><w:tblHeader/></w:trPr><w:tc><w:p><w:r><w:t>情形</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>上限</w:t></w:r></w:p></w:tc></w:tr>
          <w:tr><w:tc><w:p><w:r><w:t>违约</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>20%</w:t></w:r></w:p></w:tc></w:tr>
        </w:tbl>
        <w:p><w:pPr><w:pStyle w:val="Heading2"/></w:pPr><w:r><w:t>3.3 免责条款</w:t></w:r></w:p>
        <w:p/>
        <w:p><w:r><w:t>不可抗力免责。</w:t></w:r></w:p>
    "#;
    let wrap_doc = |body: &str| {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>{body}</w:body>
</w:document>"#
        )
    };
    let styles_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:style w:type="paragraph" w:styleId="Heading1"><w:pPr><w:outlineLvl w:val="0"/></w:pPr></w:style>
  <w:style w:type="paragraph" w:styleId="Heading2"><w:pPr><w:outlineLvl w:val="1"/></w:pPr></w:style>
</w:styles>"#;
    let rels_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;

    let bytes = build_docx(&wrap_doc(body_xml), Some(styles_xml), Some(rels_xml), &[]);
    let svc = WordExtractionService::with_ports(
        Arc::new(DisabledWordPaginator),
        Arc::new(zg_ooxml::formula::LatexRustFormulaRenderer::new()),
    );
    let WordPrepareOutcome::Prepared(prepared) = svc
        .prepare(
            &SourcePath::new("docs/msa.docx").expect("source path"),
            bytes,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare")
    else {
        panic!("expected prepared docx");
    };
    let out = extract(&prepared, ChunkOptions::default(), false).expect("extract");

    let find_meta = |heading: &str| {
        out.fragments
            .iter()
            .find_map(|e| match &e.metadata {
                Some(EntityMetadata::Word(w)) if w.heading.as_deref() == Some(heading) => Some(w),
                _ => None,
            })
            .expect("section meta")
    };

    let s31 = find_meta("3.1 一般条款");
    assert_eq!(s31.location_part, Some(WordLocationPart::Body));
    assert_eq!(s31.body_para_range, Some((2, 3)));
    assert_eq!(s31.approx_page, Some(1));
    assert_eq!(
        s31.location_label(),
        "3. 违约责任 > 3.1 一般条款 | body p#2-3"
    );

    let s32 = find_meta("3.2 赔偿上限");
    assert_eq!(s32.location_part, Some(WordLocationPart::Table));
    assert_eq!(s32.body_table_index, Some(1));
    assert_eq!(s32.table_row_range, Some((1, 2)));
    assert_eq!(s32.approx_page, Some(2));
    assert_eq!(
        s32.location_label(),
        "3. 违约责任 > 3.2 赔偿上限 | table#1 r1-2"
    );

    // Empty `<w:p/>` at p#6 MUST keep p#7 aligned with `python-docx` `doc.paragraphs[6]`!
    let s33 = find_meta("3.3 免责条款");
    assert_eq!(s33.location_part, Some(WordLocationPart::Body));
    assert_eq!(s33.body_para_range, Some((5, 7)));
    assert_eq!(s33.approx_page, Some(2));
    assert_eq!(
        s33.location_label(),
        "3. 违约责任 > 3.3 免责条款 | body p#5-7"
    );

    // Without `<w:lastRenderedPageBreak/>`, approx_page MUST be None across every entity!
    let bytes_no_breaks = build_docx(
        &wrap_doc(&body_xml.replace("<w:lastRenderedPageBreak/>", "")),
        Some(styles_xml),
        Some(rels_xml),
        &[],
    );
    let WordPrepareOutcome::Prepared(prepared_nb) = svc
        .prepare(
            &SourcePath::new("docs/msa_no_breaks.docx").expect("source path"),
            bytes_no_breaks,
            false,
            None,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("prepare no breaks")
    else {
        panic!("expected prepared docx");
    };
    let out_nb = extract(&prepared_nb, ChunkOptions::default(), false).expect("extract no breaks");
    for entity in &out_nb.fragments {
        if let Some(EntityMetadata::Word(w)) = &entity.metadata {
            assert_eq!(
                w.approx_page, None,
                "approx_page must stay None without <w:lastRenderedPageBreak/>"
            );
        }
    }
}
