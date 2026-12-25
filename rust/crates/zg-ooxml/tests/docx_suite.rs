//! Comprehensive M0 verification suite for `zg-ooxml`.
//!
//! Covers adversarial OOXML, Word semantics, Markup Compatibility, multi-encoding,
//! resource/security budgets, CFB encrypted-vs-legacy detection, image normalization,
//! and offline `latex-rust` OMML->PNG formula rendering.

use std::collections::HashMap;
use std::io::{Cursor, Write as _};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use zg_ooxml::docx::math::parse_omml_fragment;
use zg_ooxml::formula::{FormulaRendererPort, LatexRustFormulaRenderer};
use zg_ooxml::media::{ImageSkipReason, normalize_embedded_image, render_preview_image};
use zg_ooxml::xml::XmlBudget;
use zg_ooxml::{MediaPlacement, OoxmlError, OoxmlLimits, WordBlock, parse_docx};

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const M_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/math";
const WP_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing";
const A_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const PIC_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/picture";
const MC_NS: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";
const WPS_NS: &str = "http://schemas.microsoft.com/office/word/2010/wordprocessingShape";
const V_NS: &str = "urn:schemas-microsoft-com:vml";
const O_NS: &str = "urn:schemas-microsoft-com:office:office";
const ADEC_NS: &str = "http://schemas.microsoft.com/office/drawing/2017/decorative";

fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zw = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, data) in entries {
            zw.start_file(*name, opts).expect("start zip entry");
            zw.write_all(data).expect("write zip entry");
        }
        zw.finish().expect("finish zip");
    }
    buf.into_inner()
}

fn minimal_content_types(main_part: &str, main_ct: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Override PartName="/{main_part}" ContentType="{main_ct}"/>
</Types>"#
    )
}

fn minimal_root_rels(main_part: &str, strict: bool) -> String {
    let rel_type = if strict {
        "http://purl.oclc.org/ooxml/officeDocument/relationships/officeDocument"
    } else {
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument"
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="{rel_type}" Target="{main_part}"/>
</Relationships>"#
    )
}

fn make_docx(
    body_xml: &str,
    styles_xml: Option<&str>,
    numbering_xml: Option<&str>,
    footnotes_xml: Option<&str>,
    extra_rels: &str,
    extra_parts: &[(&str, &[u8])],
) -> Vec<u8> {
    let ct = minimal_content_types(
        "word/document.xml",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
    );
    let root_rels = minimal_root_rels("word/document.xml", false);
    let mut doc_rels = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
    );
    if styles_xml.is_some() {
        doc_rels.push_str(
            r#"<Relationship Id="rIdStyles" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>"#,
        );
    }
    if numbering_xml.is_some() {
        doc_rels.push_str(
            r#"<Relationship Id="rIdNum" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/>"#,
        );
    }
    if footnotes_xml.is_some() {
        doc_rels.push_str(
            r#"<Relationship Id="rIdFn" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/>"#,
        );
    }
    doc_rels.push_str(extra_rels);
    doc_rels.push_str("</Relationships>");

    let doc_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="{W_NS}" xmlns:r="{R_NS}" xmlns:m="{M_NS}" xmlns:wp="{WP_NS}" xmlns:a="{A_NS}" xmlns:pic="{PIC_NS}" xmlns:mc="{MC_NS}" xmlns:wps="{WPS_NS}" xmlns:v="{V_NS}" xmlns:o="{O_NS}" xmlns:adec="{ADEC_NS}">
  <w:body>{body_xml}</w:body>
</w:document>"#
    );

    let mut entries: Vec<(&str, &[u8])> = vec![
        ("[Content_Types].xml", ct.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("word/_rels/document.xml.rels", doc_rels.as_bytes()),
        ("word/document.xml", doc_xml.as_bytes()),
    ];
    if let Some(s) = styles_xml {
        entries.push(("word/styles.xml", s.as_bytes()));
    }
    if let Some(n) = numbering_xml {
        entries.push(("word/numbering.xml", n.as_bytes()));
    }
    if let Some(f) = footnotes_xml {
        entries.push(("word/footnotes.xml", f.as_bytes()));
    }
    entries.extend_from_slice(extra_parts);
    build_zip(&entries)
}

fn tiny_png(width: u32, height: u32) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(width, height, image::Rgba([40, 120, 200, 255]));
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .expect("encode png");
    out.into_inner()
}

#[test]
fn f01_f17_style_inheritance_outline_lvl_9_toggle_vanish_and_cycle() {
    let styles = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:styles xmlns:w="{W_NS}">
  <w:style w:type="paragraph" w:default="1" w:styleId="Normal">
    <w:name w:val="Normal"/>
    <w:pPr><w:outlineLvl w:val="2"/></w:pPr>
  </w:style>
  <w:style w:type="paragraph" w:styleId="RootNoBasedOn">
    <w:name w:val="RootNoBasedOn"/>
  </w:style>
  <w:style w:type="paragraph" w:styleId="Heading1">
    <w:name w:val="heading 1"/>
    <w:pPr><w:outlineLvl w:val="0"/></w:pPr>
  </w:style>
  <w:style w:type="paragraph" w:styleId="SubNotHeading">
    <w:basedOn w:val="Heading1"/>
    <w:pPr><w:outlineLvl w:val="9"/></w:pPr>
  </w:style>
  <w:style w:type="paragraph" w:styleId="HiddenPara">
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
  <w:style w:type="paragraph" w:styleId="HiddenToggleOff">
    <w:basedOn w:val="HiddenPara"/>
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
  <w:style w:type="paragraph" w:styleId="CycleA">
    <w:basedOn w:val="CycleB"/>
  </w:style>
  <w:style w:type="paragraph" w:styleId="CycleB">
    <w:basedOn w:val="CycleA"/>
  </w:style>
  <w:style w:type="character" w:styleId="CharVanish">
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
</w:styles>"#
    );

    let body = r#"
      <w:p><w:r><w:t>NoStyleInheritsDefault</w:t></w:r></w:p>
      <w:p><w:pPr><w:pStyle w:val="RootNoBasedOn"/></w:pPr><w:r><w:t>RootIsBodyNotHeading</w:t></w:r></w:p>
      <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Chapter One</w:t></w:r></w:p>
      <w:p><w:pPr><w:pStyle w:val="SubNotHeading"/></w:pPr><w:r><w:t>ExplicitBodyVia9</w:t></w:r></w:p>
      <w:p><w:pPr><w:pStyle w:val="Heading1"/><w:outlineLvl w:val="9"/></w:pPr><w:r><w:t>DirectOverride9</w:t></w:r></w:p>
      <w:p><w:pPr><w:pStyle w:val="HiddenPara"/></w:pPr>
        <w:r><w:t>SHOULD_BE_HIDDEN</w:t></w:r>
        <w:r><w:rPr><w:vanish w:val="0"/></w:rPr><w:t>RESTORED_VISIBLE</w:t></w:r>
        <w:r><w:rPr><w:rStyle w:val="CharVanish"/></w:rPr><w:t>TOGGLED_VISIBLE_BY_CHAR</w:t></w:r>
      </w:p>
      <w:p><w:pPr><w:pStyle w:val="HiddenToggleOff"/></w:pPr><w:r><w:t>TOGGLED_BY_STYLE</w:t></w:r></w:p>
      <w:p><w:r><w:rPr><w:webHidden/></w:rPr><w:t>WEB_HIDDEN_KEPT</w:t></w:r></w:p>
      <w:p><w:pPr><w:pStyle w:val="CycleA"/></w:pPr><w:r><w:t>CYCLE_SAFE</w:t></w:r></w:p>
    "#;

    let bytes = make_docx(body, Some(&styles), None, None, "", &[]);
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");

    let paras: Vec<_> = out
        .document
        .blocks
        .iter()
        .filter_map(|b| match b {
            WordBlock::Paragraph(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(paras.len(), 9);
    // Paragraph missing pStyle inherits default paragraph style (outlineLvl=2 -> heading level 3).
    assert_eq!(paras[0].heading_level, Some(3));
    // Paragraph with style lacking basedOn is a root -> never inherits Normal's outlineLvl!
    assert_eq!(paras[1].heading_level, None);
    // Heading1 -> level 1.
    assert_eq!(paras[2].heading_level, Some(1));
    // SubNotHeading sets outlineLvl=9 -> terminates heading inheritance & name fallback.
    assert_eq!(paras[3].heading_level, None);
    // Direct outlineLvl=9 on Heading1 -> forces body text.
    assert_eq!(paras[4].heading_level, None);
    // Toggle vanish resolution.
    assert!(!paras[5].text.contains("SHOULD_BE_HIDDEN"));
    assert!(paras[5].text.contains("RESTORED_VISIBLE"));
    assert!(paras[5].text.contains("TOGGLED_VISIBLE_BY_CHAR"));
    assert_eq!(paras[6].text, "TOGGLED_BY_STYLE");
    // webHidden is preserved in paged print view.
    assert_eq!(paras[7].text, "WEB_HIDDEN_KEPT");
    // Style cycle does not hang or crash.
    assert_eq!(paras[8].text, "CYCLE_SAFE");
}

#[test]
fn f02_f16_revisions_deleted_pilcrow_merge_and_cross_paragraph_toc_fields() {
    let body = r#"
      <w:p>
        <w:pPr><w:rPr><w:del w:id="1" w:author="a"/></w:rPr></w:pPr>
        <w:r><w:t>FirstHalf </w:t></w:r>
        <w:del w:id="2"><w:r><w:delText>DELETED_CONTENT</w:delText></w:r></w:del>
        <w:ins w:id="3"><w:r><w:t>INSERTED </w:t></w:r></w:ins>
      </w:p>
      <w:p>
        <w:r><w:t>SecondHalf</w:t></w:r>
      </w:p>
      <w:p>
        <w:r><w:t>Before TOC </w:t></w:r>
        <w:r><w:fldChar w:fldCharType="begin"/></w:r>
        <w:r><w:instrText> TOC \o "1-3" </w:instrText></w:r>
        <w:r><w:fldChar w:fldCharType="separate"/></w:r>
        <w:pPr><w:outlineLvl w:val="0"/></w:pPr>
        <w:r><w:t>TOC Entry One</w:t></w:r>
      </w:p>
      <w:p>
        <w:pPr><w:outlineLvl w:val="0"/></w:pPr>
        <w:r><w:t>TOC Entry Two</w:t></w:r>
        <w:r><w:fldChar w:fldCharType="end"/></w:r>
        <w:r><w:t>After TOC</w:t></w:r>
      </w:p>
      <w:sdt>
        <w:sdtPr><w:docPartObj><w:docPartGallery w:val="Table of Contents"/></w:docPartObj></w:sdtPr>
        <w:sdtContent>
          <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>SDT TOC Entry</w:t></w:r></w:p>
        </w:sdtContent>
      </w:sdt>
    "#;

    let bytes = make_docx(body, None, None, None, "", &[]);
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");
    let paras: Vec<_> = out
        .document
        .blocks
        .iter()
        .filter_map(|b| match b {
            WordBlock::Paragraph(p) => Some(p),
            _ => None,
        })
        .collect();

    // Deleted pilcrow merges paragraph 1 + 2; dynamic TOC entries (fldChar + SDT) are suppressed
    // while non-TOC prose BEFORE and AFTER the dynamic TOC field is preserved (D11)!
    assert_eq!(paras.len(), 3);
    assert_eq!(paras[0].text, "FirstHalf INSERTED SecondHalf");
    assert!(!paras[0].text.contains("DELETED_CONTENT"));
    assert_eq!(paras[1].text, "Before TOC ");
    assert!(!paras[1].text.contains("TOC Entry One"));
    assert_eq!(paras[2].text, "After TOC");
    assert!(!paras[2].text.contains("TOC Entry Two"));
    assert!(
        paras.iter().all(|p| !p.text.contains("SDT TOC Entry")),
        "SDT TOC result must not leak into canonical text"
    );
}

#[test]
fn f03_f18_tables_grid_before_after_vmerge_deleted_row_and_numbering_lvl_restart() {
    let numbering = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:numbering xmlns:w="{W_NS}">
  <w:abstractNum w:abstractNumId="1">
    <w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl>
    <w:lvl w:ilvl="1"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1.%2"/><w:lvlRestart w:val="0"/></w:lvl>
  </w:abstractNum>
  <w:num w:numId="10"><w:abstractNumId w:val="1"/></w:num>
  <w:num w:numId="20">
    <w:abstractNumId w:val="1"/>
    <w:lvlOverride w:ilvl="0"><w:startOverride w:val="5"/></w:lvlOverride>
  </w:num>
</w:numbering>"#
    );

    let body = r#"
      <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="10"/></w:numPr></w:pPr><w:r><w:t>Item A</w:t></w:r></w:p>
      <w:p><w:pPr><w:numPr><w:ilvl w:val="1"/><w:numId w:val="10"/></w:numPr></w:pPr><w:r><w:t>Sub 1</w:t></w:r></w:p>
      <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="10"/></w:numPr></w:pPr><w:r><w:t>Item B</w:t></w:r></w:p>
      <w:p><w:pPr><w:numPr><w:ilvl w:val="1"/><w:numId w:val="10"/></w:numPr></w:pPr><w:r><w:t>Sub 2 NoRestart</w:t></w:r></w:p>
      <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="20"/></w:numPr></w:pPr><w:r><w:t>Override Five</w:t></w:r></w:p>
      <w:tbl>
        <w:tblGrid><w:gridCol w:w="1000"/><w:gridCol w:w="1000"/><w:gridCol w:w="1000"/></w:tblGrid>
        <w:tr>
          <w:trPr><w:tblHeader/></w:trPr>
          <w:tc><w:p><w:r><w:t>Col1</w:t></w:r></w:p></w:tc>
          <w:tc><w:tcPr><w:gridSpan w:val="2"/></w:tcPr><w:p><w:r><w:t>Col23</w:t></w:r></w:p></w:tc>
        </w:tr>
        <w:tr>
          <w:trPr><w:del w:id="99"/></w:trPr>
          <w:tc><w:p><w:r><w:t>DELETED_ROW</w:t></w:r></w:p></w:tc>
        </w:tr>
        <w:tr>
          <w:tc><w:tcPr><w:vMerge w:val="restart"/></w:tcPr><w:p><w:r><w:t>MergedVert</w:t></w:r></w:p></w:tc>
          <w:tc><w:p><w:r><w:t>R1C1</w:t></w:r></w:p></w:tc>
          <w:tc><w:p><w:r><w:t>R1C2</w:t></w:r></w:p></w:tc>
        </w:tr>
        <w:tr>
          <w:trPr><w:gridBefore w:val="0"/><w:gridAfter w:val="1"/></w:trPr>
          <w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p/></w:tc>
          <w:tc><w:p><w:r><w:t>R2C1</w:t></w:r></w:p></w:tc>
        </w:tr>
      </w:tbl>
    "#;

    let bytes = make_docx(body, None, Some(&numbering), None, "", &[]);
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");

    // Check numbering: lvlRestart=0 keeps sub-level incrementing (1.1 -> 2.2), startOverride starts at 5.
    let markers: Vec<_> = out
        .document
        .blocks
        .iter()
        .filter_map(|b| match b {
            WordBlock::Paragraph(p) => p.list_marker.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(markers, vec!["1.", "1.1", "2.", "2.2", "5."]);

    // Check table grid resolution.
    let table = out
        .document
        .blocks
        .iter()
        .find_map(|b| match b {
            WordBlock::Table(t) => Some(t),
            _ => None,
        })
        .expect("table present");
    assert_eq!(table.col_count, 3);
    assert_eq!(table.logical_header_rows, 1);
    assert_eq!(table.rows.len(), 3); // Deleted row excluded!
    assert_eq!(table.rows[0].cells[1].col_span, 2);
    assert_eq!(table.rows[1].cells[0].row_span, 2);
    assert_eq!(table.rows[2].cells.len(), 2);
    assert_eq!(table.rows[2].cells[0].merged_master, Some((1, 0)));
    assert_eq!(table.rows[2].cells[1].col_index, 1);
    match &table.rows[2].cells[1].blocks[0] {
        WordBlock::Paragraph(p) => assert_eq!(p.text, "R2C1"),
        other => panic!("expected cell paragraph, got {other:?}"),
    }
}

#[test]
fn f04_f21_drawings_hidden_ole_exclusion_and_textbox() {
    let png = tiny_png(32, 32);
    let extra_rels = r#"
      <Relationship Id="rImgVis" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/vis.png"/>
      <Relationship Id="rImgHid" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/hid.png"/>
      <Relationship Id="rImgOle" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/ole_preview.png"/>
    "#;
    let body = r#"
      <w:p>
        <w:r><w:t>Before </w:t></w:r>
        <w:r>
          <w:drawing>
            <wp:inline>
              <wp:docPr id="1" name="Pic1" descr="System Architecture" title="Arch"/>
              <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture">
                <pic:pic><pic:blipFill><a:blip r:embed="rImgVis"/></pic:blipFill></pic:pic>
              </a:graphicData></a:graphic>
            </wp:inline>
          </w:drawing>
        </w:r>
        <w:r>
          <w:drawing>
            <wp:anchor>
              <wp:docPr id="2" name="HidPic" hidden="1" descr="ShouldBeHidden"/>
              <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture">
                <pic:pic><pic:blipFill><a:blip r:embed="rImgHid"/></pic:blipFill></pic:pic>
              </a:graphicData></a:graphic>
            </wp:anchor>
          </w:drawing>
        </w:r>
        <w:r>
          <w:object>
            <v:shape><v:imagedata r:id="rImgOle"/></v:shape>
            <o:OLEObject Type="Embed" ProgID="Excel.Sheet.12"/>
          </w:object>
        </w:r>
        <w:r>
          <w:drawing>
            <wp:anchor>
              <wp:docPr id="3" name="Box"/>
              <a:graphic><a:graphicData uri="http://schemas.microsoft.com/office/word/2010/wordprocessingShape">
                <wps:wsp><wps:txbx><w:txbxContent>
                  <w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>TextBoxNote</w:t></w:r></w:p>
                </w:txbxContent></wps:txbx></wps:wsp>
              </a:graphicData></a:graphic>
            </wp:anchor>
          </w:drawing>
        </w:r>
        <w:r><w:t> After</w:t></w:r>
      </w:p>
    "#;

    let bytes = make_docx(
        body,
        None,
        None,
        None,
        extra_rels,
        &[
            ("word/media/vis.png", &png),
            ("word/media/hid.png", &png),
            ("word/media/ole_preview.png", &png),
        ],
    );
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");
    // Only non-hidden, non-OLE image enters referenced_media_parts!
    assert_eq!(
        out.document.referenced_media_parts,
        vec!["word/media/vis.png"]
    );

    let para = match &out.document.blocks[0] {
        WordBlock::Paragraph(p) => p,
        other => panic!("expected paragraph, got {other:?}"),
    };
    assert_eq!(para.media.len(), 2); // vis + hid (OLE excluded completely!)
    assert_eq!(para.media[0].placement, MediaPlacement::Inline);
    assert!(!para.media[0].hidden);
    assert_eq!(
        para.media[0].alt_text.as_deref(),
        Some("System Architecture")
    );
    assert_eq!(para.media[0].title.as_deref(), Some("Arch"));
    assert_eq!(para.media[1].placement, MediaPlacement::FloatingAnchor);
    assert!(para.media[1].hidden);

    // Textbox emitted separately, floating=true, heading inside textbox NOT promoted!
    match &out.document.blocks[1] {
        WordBlock::TextBox {
            blocks,
            is_floating,
        } => {
            assert!(*is_floating);
            match &blocks[0] {
                WordBlock::Paragraph(tp) => {
                    assert_eq!(tp.text, "TextBoxNote");
                    assert_eq!(tp.heading_level, None);
                }
                other => panic!("expected textbox paragraph, got {other:?}"),
            }
        }
        other => panic!("expected textbox, got {other:?}"),
    }
}

#[test]
fn effective_view_excludes_hidden_boxes_deleted_cells_and_uncited_note_media() {
    let image =
        r#"<w:r><w:drawing><wp:inline><a:blip r:embed="rImg"/></wp:inline></w:drawing></w:r>"#;
    let body = format!(
        r#"<w:p>
          <w:r><w:drawing><wp:anchor><wp:docPr hidden="1"/>
            <w:txbxContent><w:p><w:r><w:t>HiddenBox</w:t></w:r>{image}</w:p></w:txbxContent>
          </wp:anchor></w:drawing></w:r>
          <w:del><w:r><w:footnoteReference w:id="1"/></w:r></w:del>
          <w:r><w:rPr><w:vanish/></w:rPr><w:endnoteReference w:id="2"/></w:r>
        </w:p>
        <w:tbl><w:tr>
          <w:tc><w:tcPr><w:cellDel/></w:tcPr><w:p><w:r><w:t>DeletedCell</w:t>
            <w:footnoteReference w:id="1"/></w:r>{image}</w:p></w:tc>
          <w:tc><w:tcPr><w:tcPrChange><w:tcPr><w:cellDel/></w:tcPr></w:tcPrChange></w:tcPr>
            <w:p><w:r><w:t>Visible</w:t><w:footnoteReference w:id="2"/>
            <w:endnoteReference w:id="1"/></w:r></w:p></w:tc>
        </w:tr></w:tbl>"#
    );
    let footnotes = format!(
        r#"<w:footnotes xmlns:w="{W_NS}" xmlns:r="{R_NS}" xmlns:a="{A_NS}" xmlns:wp="{WP_NS}">
          <w:footnote w:id="1"><w:p><w:r><w:t>DeletedNote</w:t></w:r>{image}</w:p></w:footnote>
          <w:footnote w:id="2"><w:p><w:r><w:t>VisibleFootnote</w:t></w:r></w:p></w:footnote>
        </w:footnotes>"#
    );
    let endnotes = format!(
        r#"<w:endnotes xmlns:w="{W_NS}">
          <w:endnote w:id="1"><w:p><w:r><w:t>VisibleEndnote</w:t></w:r></w:p></w:endnote>
          <w:endnote w:id="2"><w:p><w:r><w:t>HiddenNote</w:t></w:r></w:p></w:endnote>
        </w:endnotes>"#
    );
    let img_rel =
        format!(r#"<Relationship Id="rImg" Type="{R_NS}/image" Target="media/img.png"/>"#);
    let main_rels = format!(
        r#"{img_rel}<Relationship Id="rEnd" Type="{R_NS}/endnotes" Target="endnotes.xml"/>"#
    );
    let note_rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{img_rel}</Relationships>"#
    );
    let bytes = make_docx(
        &body,
        None,
        None,
        Some(&footnotes),
        &main_rels,
        &[
            ("word/endnotes.xml", endnotes.as_bytes()),
            ("word/_rels/footnotes.xml.rels", note_rels.as_bytes()),
            ("word/media/img.png", &tiny_png(4, 4)),
        ],
    );
    let doc = parse_docx(&bytes, &OoxmlLimits::default())
        .expect("docx")
        .document;
    assert!(doc.referenced_media_parts.is_empty());
    assert!(
        !doc.blocks
            .iter()
            .any(|b| matches!(b, WordBlock::TextBox { .. }))
    );
    let Some(WordBlock::Table(table)) = doc.blocks.last() else {
        panic!("table missing")
    };
    assert_eq!(table.rows[0].cells.len(), 1);
    assert!(
        matches!(&table.rows[0].cells[0].blocks[..], [WordBlock::Paragraph(p)] if p.text == "Visible")
    );
    assert_eq!(doc.footnotes.iter().map(|n| n.id).collect::<Vec<_>>(), [2]);
    assert_eq!(doc.endnotes.iter().map(|n| n.id).collect::<Vec<_>>(), [1]);
}

#[test]
fn f05_f19_f25_footnotes_rid_collision_negative_id_and_multi_equation_omml_png() {
    let footnotes = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:footnotes xmlns:w="{W_NS}" xmlns:r="{R_NS}">
  <w:footnote w:type="separator" w:id="-1"><w:p><w:r><w:t>SEP_SKIP</w:t></w:r></w:p></w:footnote>
  <w:footnote w:id="0"><w:p><w:hyperlink r:id="rId1"><w:r><w:t>ZeroNoteLink</w:t></w:r></w:hyperlink></w:p></w:footnote>
  <w:footnote w:type="normal" w:id="-5"><w:p><w:r><w:t>NegativeNormalNote</w:t></w:r></w:p></w:footnote>
</w:footnotes>"#
    );
    let fn_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://footnote.example.com/" TargetMode="External"/>
</Relationships>"#;
    let doc_extra_rels = r#"
      <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://main.example.com/" TargetMode="External"/>
    "#;
    let body = r#"
      <w:p>
        <w:hyperlink r:id="rId1"><w:r><w:t>MainLink</w:t></w:r></w:hyperlink>
        <w:r><w:footnoteReference w:id="0"/></w:r>
        <w:r><w:footnoteReference w:id="-5"/></w:r>
      </w:p>
      <w:p>
        <m:oMathPara>
          <m:oMath><m:f><m:num><m:r><m:t>a</m:t></m:r></m:num><m:den><m:r><m:t>b</m:t></m:r></m:den></m:f></m:oMath>
          <m:oMath><m:sSup><m:e><m:r><m:t>x</m:t></m:r></m:e><m:sup><m:r><m:t>2</m:t></m:r></m:sup></m:sSup></m:oMath>
        </m:oMathPara>
        <w:r><w:t>(1.1)</w:t></w:r>
      </w:p>
    "#;

    let bytes = make_docx(
        body,
        None,
        None,
        Some(&footnotes),
        doc_extra_rels,
        &[("word/_rels/footnotes.xml.rels", fn_rels.as_bytes())],
    );
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");

    // Verify per-part rId1 isolation (main != footnote).
    let main_p = match &out.document.blocks[0] {
        WordBlock::Paragraph(p) => p,
        other => panic!("expected paragraph, got {other:?}"),
    };
    assert_eq!(main_p.hyperlinks[0].url, "https://main.example.com/");
    let fn_ids: Vec<i64> = main_p.footnote_refs.iter().map(|r| r.id).collect();
    assert_eq!(fn_ids, vec![0, -5]);
    assert_eq!(main_p.footnote_refs[0].para_byte_offset, "MainLink".len());

    assert_eq!(out.document.footnotes.len(), 2);
    assert_eq!(out.document.footnotes[0].id, 0);
    assert_eq!(out.document.footnotes[1].id, -5);
    let fn_p = match &out.document.footnotes[0].blocks[0] {
        WordBlock::Paragraph(p) => p,
        other => panic!("expected fn paragraph, got {other:?}"),
    };
    assert_eq!(fn_p.hyperlinks[0].url, "https://footnote.example.com/");

    // Verify multi-equation oMathPara is standalone-parseable (inherited xmlns) and renders offline PNG!
    let formula = match &out.document.blocks[1] {
        WordBlock::Formula(f) => f,
        other => panic!("expected formula block, got {other:?}"),
    };
    assert_eq!(formula.equation_count, 2);
    assert_eq!(formula.label.as_deref(), Some("(1.1)"));
    assert!(!formula.has_unsupported_construct);
    assert_eq!(formula.latex_equations, vec!["\\frac{a}{b}", "{x}^{2}"]);

    // Standalone OMML must re-parse cleanly without the parent document XML!
    let mut re_budget = XmlBudget::new(&OoxmlLimits::default());
    let reparsed =
        parse_omml_fragment(&formula.omml_xml, "standalone_omml", &mut re_budget).expect("reparse");
    assert_eq!(reparsed.equation_count, 2);

    // Offline `latex-rust` PNG rendering check!
    let formula_renderer = LatexRustFormulaRenderer::new();
    let png_out = formula_renderer
        .render_formula(formula, 2 * 1024 * 1024)
        .expect("render formula PNG");
    assert!(png_out.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(png_out.width > 10 && png_out.height > 10);
    assert_eq!(png_out.mime, "image/png");
}

#[test]
fn f06_f14_strict_ooxml_custom_path_and_prefix_rebinding() {
    let ct = minimal_content_types(
        "word/main.xml",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
    );
    let root_rels = minimal_root_rels("word/main.xml", true);
    let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<foo:document xmlns:foo="http://purl.oclc.org/ooxml/wordprocessingml/main"
              xmlns:bar="http://purl.oclc.org/ooxml/officeDocument/math">
  <foo:body>
    <foo:p>
      <foo:pPr><foo:outlineLvl foo:val="0"/></foo:pPr>
      <foo:r><foo:t>Strict Heading</foo:t></foo:r>
    </foo:p>
    <foo:p>
      <foo:r><foo:t>Inline math: </foo:t></foo:r>
      <bar:oMath><bar:r><bar:t>E=mc^2</bar:t></bar:r></bar:oMath>
    </foo:p>
  </foo:body>
</foo:document>"#;

    let bytes = build_zip(&[
        ("[Content_Types].xml", ct.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("word/main.xml", doc_xml.as_bytes()),
    ]);
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse strict docx");
    assert_eq!(out.document.main_part_path, "word/main.xml");
    match &out.document.blocks[0] {
        WordBlock::Paragraph(p) => {
            assert_eq!(p.text, "Strict Heading");
            assert_eq!(p.heading_level, Some(1));
        }
        other => panic!("expected heading, got {other:?}"),
    }
    match &out.document.blocks[1] {
        WordBlock::Paragraph(p) => assert_eq!(p.text, "Inline math: E=mc^2"),
        other => panic!("expected math para, got {other:?}"),
    }
}

#[test]
fn f13_f15_multi_encoding_and_markup_compatibility() {
    // 1. UTF-16LE with BOM XML document.
    let utf8_doc = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?><w:document xmlns:w="{W_NS}"><w:body><w:p><w:r><w:t>UTF16 中文 OK</w:t></w:r></w:p></w:body></w:document>"#
    );
    let mut utf16le = vec![0xFFu8, 0xFEu8];
    for u in utf8_doc.encode_utf16() {
        utf16le.extend_from_slice(&u.to_le_bytes());
    }
    let ct = minimal_content_types(
        "word/document.xml",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
    );
    let root_rels = minimal_root_rels("word/document.xml", false);
    let bytes = build_zip(&[
        ("[Content_Types].xml", ct.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("word/document.xml", &utf16le),
    ]);
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse utf16le docx");
    match &out.document.blocks[0] {
        WordBlock::Paragraph(p) => assert_eq!(p.text, "UTF16 中文 OK"),
        other => panic!("expected paragraph, got {other:?}"),
    }

    // 2. ISO/IEC 29500-3 Markup Compatibility: unknown Choice -> Fallback; mc:Ignorable + mc:ProcessContent.
    let mc_body = r#"
      <w:p xmlns:unk="http://example.com/unknown-ext" mc:Ignorable="unk" mc:ProcessContent="unk:unwrapMe">
        <mc:AlternateContent>
          <mc:Choice Requires="unk"><w:r><w:t>WRONG_CHOICE</w:t></w:r></mc:Choice>
          <mc:Fallback><w:r><w:t>RIGHT_FALLBACK </w:t></w:r></mc:Fallback>
        </mc:AlternateContent>
        <unk:dropMe><w:r><w:t>SHOULD_DROP</w:t></w:r></unk:dropMe>
        <unk:unwrapMe><w:r><w:t>UNWRAPPED_OK</w:t></w:r></unk:unwrapMe>
      </w:p>
    "#;
    let mc_bytes = make_docx(mc_body, None, None, None, "", &[]);
    let mc_out = parse_docx(&mc_bytes, &OoxmlLimits::default()).expect("parse mc docx");
    match &mc_out.document.blocks[0] {
        WordBlock::Paragraph(p) => assert_eq!(p.text, "RIGHT_FALLBACK UNWRAPPED_OK"),
        other => panic!("expected paragraph, got {other:?}"),
    }

    // 3. mc:MustUnderstand with unsupported prefix must fail fast!
    let must_understand_body = r#"<w:p xmlns:unk="http://example.com/unknown-ext" mc:MustUnderstand="unk"><w:r><w:t>Fail</w:t></w:r></w:p>"#;
    let must_understand_bytes = make_docx(must_understand_body, None, None, None, "", &[]);
    assert!(matches!(
        parse_docx(&must_understand_bytes, &OoxmlLimits::default()),
        Err(OoxmlError::XmlError { .. })
    ));
}

#[test]
fn f07_f10_f11_f12_f22_f23_security_budgets_and_cfb_discrimination() {
    // 1. Macro-enabled `.docm` Content Type rejected.
    let docm_ct = minimal_content_types(
        "word/document.xml",
        "application/vnd.ms-word.document.macroEnabled.main+xml",
    );
    let root_rels = minimal_root_rels("word/document.xml", false);
    let docm_bytes = build_zip(&[
        ("[Content_Types].xml", docm_ct.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("word/document.xml", b"<w:document/>"),
    ]);
    assert!(matches!(
        parse_docx(&docm_bytes, &OoxmlLimits::default()),
        Err(OoxmlError::UnsupportedContentType(_))
    ));

    // 2. XML depth budget enforced cleanly (iterative, no stack overflow).
    let mut deep_xml = format!(r#"<?xml version="1.0"?><w:document xmlns:w="{W_NS}"><w:body>"#);
    for _ in 0..300 {
        deep_xml.push_str("<w:sdt><w:sdtContent>");
    }
    deep_xml.push_str("<w:p><w:r><w:t>deep</w:t></w:r></w:p>");
    for _ in 0..300 {
        deep_xml.push_str("</w:sdtContent></w:sdt>");
    }
    deep_xml.push_str("</w:body></w:document>");
    let ct = minimal_content_types(
        "word/document.xml",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
    );
    let deep_bytes = build_zip(&[
        ("[Content_Types].xml", ct.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("word/document.xml", deep_xml.as_bytes()),
    ]);
    assert!(matches!(
        parse_docx(&deep_bytes, &OoxmlLimits::default()),
        Err(OoxmlError::BudgetExceeded {
            kind: "xml_depth",
            ..
        })
    ));

    // 3. DOCTYPE rejected.
    let xxe_doc = format!(
        r#"<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe "pwn">]><w:document xmlns:w="{W_NS}"><w:body/></w:document>"#
    );
    let xxe_bytes = build_zip(&[
        ("[Content_Types].xml", ct.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("word/document.xml", xxe_doc.as_bytes()),
    ]);
    assert!(matches!(
        parse_docx(&xxe_bytes, &OoxmlLimits::default()),
        Err(OoxmlError::XmlError { .. })
    ));

    // 4. ZIP entry path traversal rejected.
    let evil_zip = build_zip(&[
        ("[Content_Types].xml", ct.as_bytes()),
        ("_rels/.rels", root_rels.as_bytes()),
        ("../evil.xml", b"<x/>"),
    ]);
    assert!(matches!(
        parse_docx(&evil_zip, &OoxmlLimits::default()),
        Err(OoxmlError::UnsafePath { .. })
    ));

    // 5. OPC relationship out-of-root dot-segment climb rejected while valid `../media/ok.png` succeeds.
    let bad_rel = r#"<Relationship Id="rBad" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../../outside.png"/>"#;
    let body_bad_rel = r#"<w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="x"/><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic><pic:blipFill><a:blip r:embed="rBad"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>"#;
    let bad_rel_bytes = make_docx(body_bad_rel, None, None, None, bad_rel, &[]);
    assert!(matches!(
        parse_docx(&bad_rel_bytes, &OoxmlLimits::default()),
        Err(OoxmlError::UnsafePath { .. })
    ));

    // 6. CFB magic bytes without EncryptionInfo/EncryptedPackage -> LegacyCfb;
    //    real minimal CFB containing EncryptionInfo + EncryptedPackage -> EncryptedOoxml.
    let mut plain_cfb = vec![0u8; 1024];
    plain_cfb[..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
    assert!(matches!(
        parse_docx(&plain_cfb, &OoxmlLimits::default()),
        Err(OoxmlError::LegacyCfb)
    ));

    let enc_cfb = build_minimal_encrypted_ooxml_cfb();
    assert!(matches!(
        parse_docx(&enc_cfb, &OoxmlLimits::default()),
        Err(OoxmlError::EncryptedOoxml)
    ));

    // 7. Image normalization skips ≤4px spacer and normalizes real PNG + preview rendition.
    let spacer = tiny_png(2, 2);
    assert!(matches!(
        normalize_embedded_image(&spacer, "word/media/spacer.png", 1024 * 1024),
        Err(ImageSkipReason::DecorativeSpacer { .. })
    ));
    let real_img = tiny_png(64, 48);
    let norm =
        normalize_embedded_image(&real_img, "word/media/real.png", 1024 * 1024).expect("normalize");
    assert_eq!(norm.width, 64);
    assert_eq!(norm.height, 48);
    let (_preview_bytes, pw, ph, downscaled) =
        render_preview_image(&norm.bytes, 1024 * 1024, 32).expect("preview");
    assert!(pw <= 32 && ph <= 32 && downscaled);

    // 8. Check HashMap unused import warning avoidance: verify make_standalone_omml with HashMap.
    let mut ns_map = HashMap::new();
    ns_map.insert("m".to_owned(), M_NS.to_owned());
    let standalone = zg_ooxml::docx::math::make_standalone_omml("<m:oMath/>", &ns_map);
    assert!(standalone.contains(M_NS));
}

#[test]
fn d05_character_style_even_toggle_chain_keeps_hidden_paragraph_hidden() {
    let styles = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:styles xmlns:w="{W_NS}">
  <w:style w:type="paragraph" w:styleId="HiddenPara">
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
  <w:style w:type="character" w:styleId="CharToggleA">
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
  <w:style w:type="character" w:styleId="CharToggleB">
    <w:basedOn w:val="CharToggleA"/>
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
  <w:style w:type="character" w:styleId="CharForceOff">
    <w:rPr><w:vanish w:val="0"/></w:rPr>
  </w:style>
  <w:style w:type="character" w:styleId="CharOffThenToggle">
    <w:basedOn w:val="CharForceOff"/>
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
  <w:style w:type="character" w:styleId="CycleA">
    <w:basedOn w:val="CycleB"/>
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
  <w:style w:type="character" w:styleId="CycleB">
    <w:basedOn w:val="CycleA"/>
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
</w:styles>"#
    );
    let body = r#"
      <w:p>
        <w:pPr><w:pStyle w:val="HiddenPara"/></w:pPr>
        <w:r><w:t>BASE_HIDDEN</w:t></w:r>
        <w:r><w:rPr><w:rStyle w:val="CharToggleA"/></w:rPr><w:t>ONCE_VISIBLE</w:t></w:r>
        <w:r><w:rPr><w:rStyle w:val="CharToggleB"/></w:rPr><w:t>TWICE_STAYS_HIDDEN</w:t></w:r>
        <w:r><w:rPr><w:rStyle w:val="CharForceOff"/></w:rPr><w:t> FORCED_VISIBLE</w:t></w:r>
        <w:r><w:rPr><w:rStyle w:val="CharOffThenToggle"/></w:rPr><w:t>OFF_THEN_ON_HIDDEN</w:t></w:r>
        <w:r><w:rPr><w:rStyle w:val="CycleA"/></w:rPr><w:t>CYCLE_EVEN_HIDDEN</w:t></w:r>
        <w:r><w:rPr><w:rStyle w:val="CharToggleB"/><w:vanish w:val="0"/></w:rPr><w:t> DIRECT_OFF</w:t></w:r>
      </w:p>
    "#;
    let bytes = make_docx(body, Some(&styles), None, None, "", &[]);
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");
    let WordBlock::Paragraph(p) = &out.document.blocks[0] else {
        panic!("expected paragraph");
    };
    assert_eq!(p.text, "ONCE_VISIBLE FORCED_VISIBLE DIRECT_OFF");
    assert!(!p.text.contains("BASE_HIDDEN"));
    assert!(!p.text.contains("TWICE_STAYS_HIDDEN"));
    assert!(!p.text.contains("OFF_THEN_ON_HIDDEN"));
    assert!(!p.text.contains("CYCLE_EVEN_HIDDEN"));
}

#[test]
fn d06_d10_d25_omml_prescript_strict_whitelists_mc_revisions_and_standalone_omath() {
    let renderer = LatexRustFormulaRenderer::new();
    let body = format!(
        r#"
      <w:p><m:oMathPara><m:oMath>
        <m:sPre><m:sub><m:r><m:t>92</m:t></m:r></m:sub><m:sup><m:r><m:t>235</m:t></m:r></m:sup><m:e><m:r><m:t>U</m:t></m:r></m:e></m:sPre>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:nary><m:naryPr><m:chr m:val="⋁"/></m:naryPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:nary>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:nary><m:naryPr><m:chr m:val="⨌"/></m:naryPr><m:e><m:r><m:t>x</m:t></m:r></m:e></m:nary>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:sSup><m:e><m:r><m:t>x</m:t></m:r></m:e><m:sup/></m:sSup>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:r><m:t>x+中文</m:t></m:r>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath xmlns:mc="{MC_NS}" xmlns:x="urn:unsupported">
        <mc:AlternateContent>
          <mc:Choice Requires="x"><m:r><m:t>WRONG_CHOICE</m:t></m:r></mc:Choice>
          <mc:Fallback><m:r><m:t>a+b</m:t></m:r></mc:Fallback>
        </mc:AlternateContent>
        <w:del w:id="1"><m:r><m:t>+DELETED</m:t></m:r></w:del>
        <m:r><w:rPr><w:vanish/></w:rPr><m:t>+VANISHED</m:t></m:r>
      </m:oMath></m:oMathPara></w:p>
      <w:p>
        <m:oMath><m:r><m:t>a=b+c</m:t></m:r></m:oMath>
        <w:r><w:tab/></w:r>
        <w:fldSimple w:instr=" SEQ Equation \* ARABIC "><w:r><w:t>12</w:t></w:r></w:fldSimple>
      </w:p>
    "#
    );
    let bytes = make_docx(&body, None, None, None, "", &[]);
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");
    let formulas: Vec<_> = out
        .document
        .blocks
        .iter()
        .filter_map(|b| match b {
            WordBlock::Formula(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(
        formulas.len(),
        7,
        "6 oMathPara + 1 promoted standalone oMath"
    );

    // 1. PreSubSup kept distinct from post-script (D06) and renders PNG cleanly!
    assert_eq!(formulas[0].linear_text, "_(92)^(235)U");
    assert_eq!(formulas[0].latex_equations[0], "{}_{92}^{235}{U}");
    assert!(!formulas[0].has_unsupported_construct);
    assert!(renderer.render_formula(formulas[0], 1024 * 1024).is_ok());

    // 2. `⋁` maps to `\bigvee`, NEVER silently `\int` (D06)!
    assert!(formulas[1].latex_equations[0].contains("\\bigvee"));
    assert!(!formulas[1].latex_equations[0].contains("\\int"));

    // 3. Unknown n-ary operator sets `has_unsupported_construct` and refuses PNG rendering (D06)!
    assert!(formulas[2].has_unsupported_construct);
    assert!(matches!(
        renderer.render_formula(formulas[2], 1024 * 1024),
        Err(zg_ooxml::FormulaRenderFailure::UnsupportedOmmlConstruct(_))
    ));

    // 4. Empty superscript operand sets `has_unsupported_construct` and refuses rendering (D06)!
    assert!(formulas[3].has_unsupported_construct);
    assert!(matches!(
        renderer.render_formula(formulas[3], 1024 * 1024),
        Err(zg_ooxml::FormulaRenderFailure::UnsupportedOmmlConstruct(_))
    ));

    // 5. Missing glyph (CJK inside STIX Two Math) is rejected cleanly (D06)!
    assert!(matches!(
        renderer.render_formula(formulas[4], 1024 * 1024),
        Err(zg_ooxml::FormulaRenderFailure::MissingGlyph('中'))
    ));

    // 6. MC Choice, w:del, and vanished run inside OMML are excluded from effective view (D10)!
    assert_eq!(formulas[5].linear_text, "a+b");
    assert!(!formulas[5].linear_text.contains("WRONG_CHOICE"));
    assert!(!formulas[5].linear_text.contains("DELETED"));
    assert!(!formulas[5].linear_text.contains("VANISHED"));

    // 7. Standalone `<m:oMath>` with SEQ label `12` promoted to display `WordBlock::Formula` (D25)!
    assert_eq!(formulas[6].linear_text, "a=b+c");
    assert_eq!(formulas[6].label.as_deref(), Some("12"));
    assert!(renderer.render_formula(formulas[6], 1024 * 1024).is_ok());
}

#[test]
fn d07_d12_logical_table_cell_budget_deleted_row_isolation_and_per_numid_counters() {
    // D07: 1 physical `<w:tc>` spanning 3 logical columns MUST exceed `max_table_cells = 2`!
    let span_body = r#"
      <w:tbl>
        <w:tr>
          <w:tc><w:tcPr><w:gridSpan w:val="3"/></w:tcPr><w:p><w:r><w:t>Wide</w:t></w:r></w:p></w:tc>
        </w:tr>
      </w:tbl>
    "#;
    let span_bytes = make_docx(span_body, None, None, None, "", &[]);
    let tight = OoxmlLimits {
        max_table_cells: 2,
        ..OoxmlLimits::default()
    };
    assert!(matches!(
        parse_docx(&span_bytes, &tight),
        Err(OoxmlError::BudgetExceeded {
            kind: "table_cells",
            limit: 2,
            observed: 3,
        })
    ));

    // D12: Deleted table row must NOT advance list numbering or consume media occurrence/registration;
    // AND two independent numIds sharing one abstractNumId without override keep separate counters!
    let numbering = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:numbering xmlns:w="{W_NS}">
  <w:abstractNum w:abstractNumId="1">
    <w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl>
  </w:abstractNum>
  <w:num w:numId="10"><w:abstractNumId w:val="1"/></w:num>
  <w:num w:numId="11"><w:abstractNumId w:val="1"/></w:num>
</w:numbering>"#
    );
    let png = tiny_png(16, 16);
    let rels = r#"<Relationship Id="rIdDelImg" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/del.png"/>"#;
    let body = format!(
        r#"
      <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="10"/></w:numPr></w:pPr><w:r><w:t>List10 First</w:t></w:r></w:p>
      <w:tbl>
        <w:tr>
          <w:trPr><w:del w:id="99"/></w:trPr>
          <w:tc>
            <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="10"/></w:numPr></w:pPr>
              <w:r><w:t>Deleted Row Item</w:t></w:r>
              <w:r><w:drawing xmlns:wp="{WP_NS}" xmlns:a="{A_NS}"><wp:inline><wp:docPr id="1" name="Del"/><a:graphic><a:graphicData><a:blip r:embed="rIdDelImg"/></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>
            </w:p>
          </w:tc>
        </w:tr>
        <w:tr>
          <w:tc>
            <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="10"/></w:numPr></w:pPr><w:r><w:t>List10 Second</w:t></w:r></w:p>
          </w:tc>
        </w:tr>
      </w:tbl>
      <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="11"/></w:numPr></w:pPr><w:r><w:t>List11 Independent First</w:t></w:r></w:p>
    "#
    );
    let bytes = make_docx(
        &body,
        None,
        Some(&numbering),
        None,
        rels,
        &[("word/media/del.png", &png)],
    );
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");
    assert!(
        out.document.referenced_media_parts.is_empty(),
        "deleted table row must not register media parts"
    );
    let WordBlock::Paragraph(p1) = &out.document.blocks[0] else {
        panic!("p1");
    };
    assert_eq!(p1.list_marker.as_deref(), Some("1."));
    let WordBlock::Table(tbl) = &out.document.blocks[1] else {
        panic!("tbl");
    };
    assert_eq!(tbl.rows.len(), 1);
    let WordBlock::Paragraph(p2) = &tbl.rows[0].cells[0].blocks[0] else {
        panic!("p2");
    };
    assert_eq!(
        p2.list_marker.as_deref(),
        Some("2."),
        "deleted row must NOT advance numbering to 3."
    );
    let WordBlock::Paragraph(p3) = &out.document.blocks[2] else {
        panic!("p3");
    };
    assert_eq!(
        p3.list_marker.as_deref(),
        Some("1."),
        "independent numId 11 must start at 1. even with shared abstractNumId"
    );
}

#[test]
fn d13_d23_d24_footnote_local_xmlns_empty_doc_long_prolog_duplicate_rid_and_lfh_mismatch() {
    // D13: Footnote declaring `xmlns:r` locally on `<w:footnote>` preserves it!
    let fn_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:footnotes xmlns:w="{W_NS}">
  <w:footnote w:id="7" w:type="normal" xmlns:r="{R_NS}">
    <w:p><w:hyperlink r:id="rId1"><w:r><w:t>LocalNsLink</w:t></w:r></w:hyperlink></w:p>
  </w:footnote>
</w:footnotes>"#
    );
    let fn_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://first.example.com/" TargetMode="External"/>
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://duplicate.example.com/" TargetMode="External"/>
</Relationships>"#;
    let body = r#"<w:p><w:r><w:t>Cite</w:t><w:footnoteReference w:id="7"/></w:r></w:p>"#;
    let rels = r#"<Relationship Id="rIdFn" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/>"#;
    let bytes = make_docx(
        body,
        None,
        None,
        Some(&fn_xml),
        rels,
        &[("word/_rels/footnotes.xml.rels", fn_rels.as_bytes())],
    );
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse");
    let WordBlock::Paragraph(fn_p) = &out.document.footnotes[0].blocks[0] else {
        panic!("fn para");
    };
    assert_eq!(fn_p.hyperlinks[0].url, "https://first.example.com/");
    assert!(
        out.document
            .diagnostics
            .iter()
            .any(|d| d.contains("duplicate relationship Id 'rId1'")),
        "D23: duplicate rId must emit diagnostic and keep first entry"
    );

    // D24: Empty main document XML must be rejected (seen_root enforced at EOF).
    let empty_doc = build_zip(&[
        (
            "[Content_Types].xml",
            br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#.as_slice(),
        ),
        (
            "_rels/.rels",
            br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#.as_slice(),
        ),
        ("word/document.xml", b"".as_slice()),
    ]);
    assert!(matches!(
        parse_docx(&empty_doc, &OoxmlLimits::default()),
        Err(OoxmlError::XmlError { .. })
    ));

    // D24: XML declaration preceded by >512 bytes of whitespace is still detected!
    let mut padded = vec![b' '; 600];
    padded.extend_from_slice(br#"<?xml version="1.0" encoding="gbk"?><root/>"#);
    let dec = zg_ooxml::encoding::decode_xml_bytes(&padded, "test.xml", 1024 * 1024)
        .expect("decode padded gbk prolog");
    assert!(dec.diagnostic.is_some());

    // D24: `make_standalone_omml` handles spaces around `=` without duplicate xmlns:m attribute!
    let mut ns_map = HashMap::new();
    ns_map.insert("m".to_owned(), M_NS.to_owned());
    let standalone = zg_ooxml::docx::math::make_standalone_omml(
        &format!(r#"<m:oMath xmlns:m = "{M_NS}"><m:r><m:t>x</m:t></m:r></m:oMath>"#),
        &ns_map,
    );
    assert_eq!(standalone.matches("xmlns:m").count(), 1);

    // D23: Local file header filename mismatch against central directory must be rejected!
    let mut tampered = make_docx(
        "<w:p><w:r><w:t>ok</w:t></w:r></w:p>",
        None,
        None,
        None,
        "",
        &[],
    );
    // Patch the first occurrence of `word/document.xml` (inside the local file header) to `word/documenX.xml`.
    let needle = b"word/document.xml";
    let first_pos = tampered
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("lfh filename");
    tampered[first_pos + needle.len() - 5] = b'X';
    assert!(matches!(
        parse_docx(&tampered, &OoxmlLimits::default()),
        Err(OoxmlError::InvalidZip(_))
    ));
}

#[test]
fn d06_omml_fraction_types_reject_nobar_and_skw_never_emit_division() {
    let renderer = LatexRustFormulaRenderer::new();
    let body = r#"
      <w:p><m:oMathPara><m:oMath>
        <m:f>
          <m:fPr><m:type m:val="noBar"/></m:fPr>
          <m:num><m:r><m:t>n</m:t></m:r></m:num>
          <m:den><m:r><m:t>k</m:t></m:r></m:den>
        </m:f>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:f>
          <m:fPr><m:type m:val="skw"/></m:fPr>
          <m:num><m:r><m:t>1</m:t></m:r></m:num>
          <m:den><m:r><m:t>2</m:t></m:r></m:den>
        </m:f>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:f>
          <m:fPr><m:type m:val="lin"/></m:fPr>
          <m:num><m:r><m:t>a</m:t></m:r></m:num>
          <m:den><m:r><m:t>b</m:t></m:r></m:den>
        </m:f>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:f>
          <m:fPr><m:type m:val="bar"/></m:fPr>
          <m:num><m:r><m:t>a</m:t></m:r></m:num>
          <m:den><m:r><m:t>b</m:t></m:r></m:den>
        </m:f>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:r><m:t>x+</m:t></m:r>
        <m:phant><m:e><m:r><m:t>PHANTOM_HIDDEN</m:t></m:r></m:e></m:phant>
        <m:r><m:t>y</m:t></m:r>
      </m:oMath></m:oMathPara></w:p>
    "#;
    let bytes = make_docx(body, None, None, None, "", &[]);
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");
    let formulas: Vec<_> = out
        .document
        .blocks
        .iter()
        .filter_map(|b| match b {
            WordBlock::Formula(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(formulas.len(), 5);

    // 1. noBar (e.g. binomial coefficient): MUST reject PNG rendering and NEVER emit `(n)/(k)` or `\frac`.
    assert!(formulas[0].has_unsupported_construct);
    assert!(
        !formulas[0].linear_text.contains('/'),
        "noBar must not be linearized as division: {}",
        formulas[0].linear_text
    );
    assert!(
        !formulas[0].latex_equations[0].contains("\\frac"),
        "noBar must not become \\frac: {}",
        formulas[0].latex_equations[0]
    );
    assert!(matches!(
        renderer.render_formula(formulas[0], 1024 * 1024),
        Err(zg_ooxml::FormulaRenderFailure::UnsupportedOmmlConstruct(_))
    ));

    // 2. skw: unsupported for PNG rendering.
    assert!(formulas[1].has_unsupported_construct);
    assert!(matches!(
        renderer.render_formula(formulas[1], 1024 * 1024),
        Err(zg_ooxml::FormulaRenderFailure::UnsupportedOmmlConstruct(_))
    ));

    // 3. lin: supported linear fraction.
    assert!(!formulas[2].has_unsupported_construct);
    assert_eq!(formulas[2].linear_text, "(a)/(b)");
    assert_eq!(formulas[2].latex_equations[0], "{a}/{b}");
    assert!(renderer.render_formula(formulas[2], 1024 * 1024).is_ok());

    // 4. bar: standard stacked fraction.
    assert!(!formulas[3].has_unsupported_construct);
    assert_eq!(formulas[3].linear_text, "(a)/(b)");
    assert_eq!(formulas[3].latex_equations[0], "\\frac{a}{b}");
    assert!(renderer.render_formula(formulas[3], 1024 * 1024).is_ok());

    // 5. Hidden `<m:phant>` does not leak hidden phantom text and blocks PNG rendering.
    assert!(formulas[4].has_unsupported_construct);
    assert!(!formulas[4].linear_text.contains("PHANTOM_HIDDEN"));
}

#[test]
fn d10_omml_inherits_paragraph_character_style_double_toggle_and_direct_unhide() {
    let styles = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:styles xmlns:w="{W_NS}">
  <w:style w:type="paragraph" w:styleId="HiddenPara">
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
  <w:style w:type="character" w:styleId="HiddenChar">
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
  <w:style w:type="character" w:styleId="DoubleToggleChar">
    <w:basedOn w:val="HiddenChar"/>
    <w:rPr><w:vanish/></w:rPr>
  </w:style>
</w:styles>"#
    );
    let body = r#"
      <w:p>
        <m:oMathPara><m:oMath>
          <m:r><m:t>VIS1</m:t></m:r>
          <m:r><w:rPr><w:rStyle w:val="HiddenChar"/></w:rPr><m:t>+CHAR_HIDDEN</m:t></m:r>
          <m:r><w:rPr><w:rStyle w:val="DoubleToggleChar"/></w:rPr><m:t>+DBL_TOGGLE</m:t></m:r>
          <m:r><w:rPr><w:rStyle w:val="HiddenChar"/><w:vanish w:val="0"/></w:rPr><m:t>+DIRECT_UNHIDE</m:t></m:r>
          <m:r><w:rPr><w:rPrChange w:id="9"><w:rPr><w:vanish/></w:rPr></w:rPrChange></w:rPr><m:t>+HIST_OK</m:t></m:r>
        </m:oMath></m:oMathPara>
      </w:p>
      <w:p>
        <w:pPr><w:pStyle w:val="HiddenPara"/></w:pPr>
        <m:oMathPara><m:oMath>
          <m:r><m:t>PARA_DEFAULT_HIDDEN</m:t></m:r>
          <m:r><w:rPr><w:rStyle w:val="HiddenChar"/></w:rPr><m:t>PARA_CHAR_TOGGLE</m:t></m:r>
          <m:r><w:rPr><w:rStyle w:val="DoubleToggleChar"/></w:rPr><m:t>+PARA_DBL_HIDDEN</m:t></m:r>
          <m:r><w:rPr><w:vanish w:val="0"/></w:rPr><m:t>+PARA_DIRECT_OK</m:t></m:r>
        </m:oMath></m:oMathPara>
      </w:p>
      <w:p>
        <w:pPr><w:pStyle w:val="HiddenPara"/></w:pPr>
        <m:oMathPara><m:oMath>
          <m:r><m:t>ENTIRELY_VANISHED</m:t></m:r>
        </m:oMath></m:oMathPara>
      </w:p>
    "#;
    let bytes = make_docx(body, Some(&styles), None, None, "", &[]);
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");
    let formulas: Vec<_> = out
        .document
        .blocks
        .iter()
        .filter_map(|b| match b {
            WordBlock::Formula(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(
        formulas.len(),
        2,
        "fully vanished oMathPara must not emit a phantom formula block"
    );
    assert_eq!(
        formulas[0].linear_text,
        "VIS1+DBL_TOGGLE+DIRECT_UNHIDE+HIST_OK"
    );
    assert!(!formulas[0].linear_text.contains("CHAR_HIDDEN"));
    assert_eq!(formulas[1].linear_text, "PARA_CHAR_TOGGLE+PARA_DIRECT_OK");
    assert!(!formulas[1].linear_text.contains("PARA_DEFAULT_HIDDEN"));
    assert!(!formulas[1].linear_text.contains("PARA_DBL_HIDDEN"));
}

#[test]
fn d13_inline_math_splice_preserves_exact_hyperlink_footnote_and_media_adjacency() {
    let img1 = tiny_png(16, 16);
    let img2 = tiny_png(16, 16);
    let extra_rels = r#"
  <Relationship Id="rLink1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/before" TargetMode="External"/>
  <Relationship Id="rLink2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/after" TargetMode="External"/>
  <Relationship Id="rLinkWrap" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/wrap" TargetMode="External"/>
  <Relationship Id="rLinkMathOnly" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/math-only" TargetMode="External"/>
  <Relationship Id="rImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/before.png"/>
  <Relationship Id="rImg2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/after.png"/>
"#;
    let body = format!(
        r#"
      <w:p>
        <w:hyperlink r:id="rLink1"><w:r><w:t>A</w:t></w:r></w:hyperlink>
        <w:r><w:footnoteReference w:id="1"/></w:r>
        <w:r><w:drawing><wp:inline xmlns:wp="{WP_NS}" xmlns:a="{A_NS}"><wp:docPr id="1" name="before"/><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:blipFill><a:blip r:embed="rImg1"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>
        <m:oMath><m:r><m:t>x</m:t></m:r></m:oMath>
        <w:r><w:drawing><wp:inline xmlns:wp="{WP_NS}" xmlns:a="{A_NS}"><wp:docPr id="2" name="after"/><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:blipFill><a:blip r:embed="rImg2"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>
        <w:r><w:footnoteReference w:id="2"/></w:r>
        <w:hyperlink r:id="rLink2"><w:r><w:t>B</w:t></w:r></w:hyperlink>
      </w:p>
      <w:p>
        <w:hyperlink r:id="rLinkWrap">
          <w:r><w:t>P</w:t></w:r>
          <m:oMath><m:r><m:t>y</m:t></m:r></m:oMath>
          <w:r><w:t>Q</w:t></w:r>
        </w:hyperlink>
        <w:r><w:t> </w:t></w:r>
        <w:hyperlink r:id="rLinkMathOnly">
          <m:oMath><m:r><m:t>z</m:t></m:r></m:oMath>
        </w:hyperlink>
      </w:p>
    "#
    );
    let bytes = make_docx(
        &body,
        None,
        None,
        None,
        extra_rels,
        &[
            ("word/media/before.png", &img1),
            ("word/media/after.png", &img2),
        ],
    );
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");
    let WordBlock::Paragraph(p0) = &out.document.blocks[0] else {
        panic!("expected paragraph 0");
    };
    assert_eq!(p0.text, "AxB");
    assert_eq!(p0.hyperlinks.len(), 2);
    assert_eq!(p0.hyperlinks[0].text_range, (0, 1));
    assert_eq!(
        &p0.text[p0.hyperlinks[0].text_range.0..p0.hyperlinks[0].text_range.1],
        "A"
    );
    assert_eq!(p0.hyperlinks[1].text_range, (2, 3));
    assert_eq!(
        &p0.text[p0.hyperlinks[1].text_range.0..p0.hyperlinks[1].text_range.1],
        "B"
    );
    assert_eq!(p0.footnote_refs.len(), 2);
    assert_eq!(
        p0.footnote_refs[0].para_byte_offset, 1,
        "fn 1 must stay BEFORE inline math x"
    );
    assert_eq!(
        p0.footnote_refs[1].para_byte_offset, 2,
        "fn 2 must shift AFTER inline math x"
    );
    assert_eq!(p0.media.len(), 2);
    assert_eq!(
        p0.media[0].para_byte_offset, 1,
        "img1 must stay BEFORE inline math x"
    );
    assert_eq!(
        p0.media[1].para_byte_offset, 2,
        "img2 must shift AFTER inline math x"
    );

    let WordBlock::Paragraph(p1) = &out.document.blocks[1] else {
        panic!("expected paragraph 1");
    };
    assert_eq!(p1.text, "PyQ z");
    assert_eq!(p1.hyperlinks.len(), 2);
    assert_eq!(p1.hyperlinks[0].text_range, (0, 3));
    assert_eq!(
        &p1.text[p1.hyperlinks[0].text_range.0..p1.hyperlinks[0].text_range.1],
        "PyQ"
    );
    assert_eq!(p1.hyperlinks[1].text_range, (4, 5));
    assert_eq!(
        &p1.text[p1.hyperlinks[1].text_range.0..p1.hyperlinks[1].text_range.1],
        "z"
    );
}

#[test]
fn d25_parenthesized_prose_stays_inline_and_narrow_colorful_legend_preserved() {
    let body = r"
      <w:p>
        <w:r><w:t>(see </w:t></w:r>
        <m:oMath><m:r><m:t>x</m:t></m:r></m:oMath>
        <w:r><w:t>)</w:t></w:r>
      </w:p>
      <w:p>
        <w:r><w:t>(note)</w:t></w:r>
        <m:oMath><m:r><m:t>y</m:t></m:r></m:oMath>
      </w:p>
      <w:p>
        <m:oMath><m:r><m:t>a=b</m:t></m:r></m:oMath>
        <w:r><w:tab/><w:t>(2.1)</w:t></w:r>
      </w:p>
      <w:p>
        <w:r><w:t>Eq. 3</w:t><w:tab/></w:r>
        <m:oMath><m:r><m:t>c=d</m:t></m:r></m:oMath>
      </w:p>
    ";
    let bytes = make_docx(body, None, None, None, "", &[]);
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");

    // First two paragraphs MUST remain normal paragraphs with spliced inline math!
    let WordBlock::Paragraph(p0) = &out.document.blocks[0] else {
        panic!(
            "expected `(see x)` to stay inline paragraph, got {:?}",
            out.document.blocks[0]
        );
    };
    assert_eq!(p0.text, "(see x)");

    let WordBlock::Paragraph(p1) = &out.document.blocks[1] else {
        panic!(
            "expected `(note)y` to stay inline paragraph, got {:?}",
            out.document.blocks[1]
        );
    };
    assert_eq!(p1.text, "(note)y");

    // Next two paragraphs have genuine equation labels strictly on one side -> promoted to Formula!
    let WordBlock::Formula(f2) = &out.document.blocks[2] else {
        panic!("expected `a=b (2.1)` to promote to Formula");
    };
    assert_eq!(f2.linear_text, "a=b");
    assert_eq!(f2.label.as_deref(), Some("(2.1)"));

    let WordBlock::Formula(f3) = &out.document.blocks[3] else {
        panic!("expected `Eq. 3 c=d` to promote to Formula");
    };
    assert_eq!(f3.linear_text, "c=d");
    assert_eq!(f3.label.as_deref(), Some("Eq. 3"));

    // Narrow 4x100 solid horizontal rule -> still DecorativeSpacer.
    let solid_rule = tiny_png(100, 4);
    assert!(matches!(
        normalize_embedded_image(&solid_rule, "word/media/rule.png", 1024 * 1024),
        Err(ImageSkipReason::DecorativeSpacer {
            width: 100,
            height: 4
        })
    ));

    // Narrow 100x4 multi-color legend gradient bar (without alt/caption) -> preserved!
    let mut legend = image::RgbaImage::new(100, 4);
    for x in 0..100u32 {
        let r = u8::try_from((x * 255) / 99).expect("u8");
        let g = u8::try_from(((99 - x) * 200) / 99).expect("u8");
        let b = u8::try_from((x % 50) * 5).expect("u8");
        for y in 0..4u32 {
            legend.put_pixel(x, y, image::Rgba([r, g, b, 255]));
        }
    }
    let mut legend_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(legend)
        .write_to(&mut Cursor::new(&mut legend_bytes), image::ImageFormat::Png)
        .expect("encode legend png");
    let kept = normalize_embedded_image(&legend_bytes, "word/media/legend.png", 1024 * 1024)
        .expect("visually meaningful narrow color legend must be preserved");
    assert_eq!(kept.width, 100);
    assert_eq!(kept.height, 4);
}

#[test]
#[allow(clippy::too_many_lines)]
fn d06_d10_d25_r3_nary_hidden_limits_literal_braces_vanished_rad_hyperlinked_formula_and_bicolor_bar()
 {
    let renderer = LatexRustFormulaRenderer::new();

    // 1. D06: <m:nary> with supHide="1", empty <m:subHide/> (implicit true), limLoc="undOvr" / "subSup",
    //    unknown limLoc rejection, and literal set braces S={a,b} properly escaped in LaTeX!
    let d06_body = r#"
      <w:p><m:oMathPara><m:oMath>
        <m:nary>
          <m:naryPr>
            <m:chr m:val="∑"/>
            <m:supHide m:val="1"/>
            <m:limLoc m:val="undOvr"/>
          </m:naryPr>
          <m:sub><m:r><m:t>i=1</m:t></m:r></m:sub>
          <m:sup><m:r><m:t>n</m:t></m:r></m:sup>
          <m:e><m:r><m:t>x</m:t></m:r></m:e>
        </m:nary>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:nary>
          <m:naryPr>
            <m:chr m:val="∫"/>
            <m:subHide/>
            <m:limLoc m:val="subSup"/>
          </m:naryPr>
          <m:sub><m:r><m:t>0</m:t></m:r></m:sub>
          <m:sup><m:r><m:t>1</m:t></m:r></m:sup>
          <m:e><m:r><m:t>f(t)dt</m:t></m:r></m:e>
        </m:nary>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:r><m:t>S={a,b}</m:t></m:r>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:nary>
          <m:naryPr>
            <m:chr m:val="∑"/>
            <m:limLoc m:val="bogusMode"/>
          </m:naryPr>
          <m:sub><m:r><m:t>i=1</m:t></m:r></m:sub>
          <m:e><m:r><m:t>x</m:t></m:r></m:e>
        </m:nary>
      </m:oMath></m:oMathPara></w:p>
    "#;
    let d06_bytes = make_docx(d06_body, None, None, None, "", &[]);
    let d06_out = parse_docx(&d06_bytes, &OoxmlLimits::default()).expect("parse d06");
    let d06_formulas: Vec<_> = d06_out
        .document
        .blocks
        .iter()
        .filter_map(|b| match b {
            WordBlock::Formula(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(d06_formulas.len(), 4);

    // 1a. supHide="1": upper limit `n` MUST be omitted from BOTH linear_text and LaTeX, and render OK!
    assert_eq!(d06_formulas[0].linear_text, "∑_(i=1) x");
    assert_eq!(
        d06_formulas[0].latex_equations,
        vec![r"\sum\limits_{i=1} x"]
    );
    assert!(!d06_formulas[0].has_unsupported_construct);
    assert!(
        renderer
            .render_formula(d06_formulas[0], 2 * 1024 * 1024)
            .is_ok(),
        "D06: valid nary with supHide=1 + limLoc=undOvr must render cleanly"
    );

    // 1b. empty <m:subHide/> (ST_OnOff default true): lower limit `0` omitted, limLoc=subSup -> \nolimits!
    assert_eq!(d06_formulas[1].linear_text, "∫^(1) f(t)dt");
    assert_eq!(
        d06_formulas[1].latex_equations,
        vec![r"\int\nolimits^{1} f(t)dt"]
    );
    assert!(!d06_formulas[1].has_unsupported_construct);
    assert!(
        renderer
            .render_formula(d06_formulas[1], 2 * 1024 * 1024)
            .is_ok(),
        "D06: valid nary with empty <m:subHide/> + limLoc=subSup must render cleanly"
    );

    // 1c. Literal set braces `S={a,b}`: raw in linear_text, escaped `\{` / `\}` in LaTeX, renders OK!
    assert_eq!(d06_formulas[2].linear_text, "S={a,b}");
    assert_eq!(d06_formulas[2].latex_equations, vec![r"S=\{a,b\}"]);
    assert!(!d06_formulas[2].has_unsupported_construct);
    assert!(
        renderer
            .render_formula(d06_formulas[2], 2 * 1024 * 1024)
            .is_ok(),
        "D06: escaped literal set braces S=\\{{a,b\\}} must render cleanly"
    );

    // 1d. Unrecognized limLoc -> marked unsupported and refused by renderer!
    assert!(d06_formulas[3].has_unsupported_construct);
    assert!(matches!(
        renderer.render_formula(d06_formulas[3], 2 * 1024 * 1024),
        Err(zg_ooxml::FormulaRenderFailure::UnsupportedOmmlConstruct(_))
    ));

    // 2. D10: Structured `<m:rad>` whose entire operand is vanished (or `<w:del>` deleted) MUST be
    //    dropped completely (0 formula blocks, 0 `sqrt()` proxy!), while genuinely broken empty
    //    `<m:rad><m:e/></m:rad>` (no hidden runs) still surfaces as unsupported!
    let d10_body = r#"
      <w:p><m:oMathPara><m:oMath>
        <m:rad><m:e><m:r><w:rPr><w:vanish/></w:rPr><m:t>hidden</m:t></m:r></m:e></m:rad>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:rad><m:e><w:del w:id="1" w:author="a"><m:r><m:t>deleted</m:t></m:r></w:del></m:e></m:rad>
      </m:oMath></m:oMathPara></w:p>
      <w:p><m:oMathPara><m:oMath>
        <m:rad><m:e/></m:rad>
      </m:oMath></m:oMathPara></w:p>
    "#;
    let d10_bytes = make_docx(d10_body, None, None, None, "", &[]);
    let d10_out = parse_docx(&d10_bytes, &OoxmlLimits::default()).expect("parse d10");
    let d10_formulas: Vec<_> = d10_out
        .document
        .blocks
        .iter()
        .filter_map(|b| match b {
            WordBlock::Formula(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(
        d10_formulas.len(),
        1,
        "D10: vanished and deleted <m:rad> MUST emit 0 formula blocks, leaving only genuinely empty malformed <m:rad>: {d10_formulas:?}"
    );
    assert!(d10_formulas[0].has_unsupported_construct);
    assert!(matches!(
        renderer.render_formula(d10_formulas[0], 2 * 1024 * 1024),
        Err(zg_ooxml::FormulaRenderFailure::UnsupportedOmmlConstruct(_))
    ));

    // 3. D25: `<w:p><w:hyperlink r:id="rEqLink"><m:oMath>...</m:oMath></w:hyperlink></w:p>` MUST be
    //    promoted to display `WordBlock::Formula` with `hyperlink_url` preserved, while a hyperlink
    //    wrapping prose + `<m:oMath>` stays an inline paragraph!
    let extra_rels = r#"
  <Relationship Id="rEqLink" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/eq-1" TargetMode="External"/>
  <Relationship Id="rProseLink" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/prose-eq" TargetMode="External"/>
"#;
    let d25_body = r#"
      <w:p>
        <w:hyperlink r:id="rEqLink">
          <m:oMath><m:r><m:t>E=mc^2</m:t></m:r></m:oMath>
        </w:hyperlink>
      </w:p>
      <w:p>
        <w:hyperlink r:id="rEqLink">
          <m:oMath><m:r><m:t>a+b=c</m:t></m:r></m:oMath>
        </w:hyperlink>
        <w:r><w:tab/><w:t>(4.1)</w:t></w:r>
      </w:p>
      <w:p>
        <w:hyperlink r:id="rProseLink">
          <w:r><w:t>see </w:t></w:r>
          <m:oMath><m:r><m:t>x</m:t></m:r></m:oMath>
        </w:hyperlink>
      </w:p>
    "#;
    let d25_bytes = make_docx(d25_body, None, None, None, extra_rels, &[]);
    let d25_out = parse_docx(&d25_bytes, &OoxmlLimits::default()).expect("parse d25");
    assert_eq!(d25_out.document.blocks.len(), 3);
    let WordBlock::Formula(hf0) = &d25_out.document.blocks[0] else {
        panic!(
            "D25: hyperlink-wrapped standalone <m:oMath> MUST promote to WordBlock::Formula, got {:?}",
            d25_out.document.blocks[0]
        );
    };
    assert_eq!(hf0.linear_text, "E=mc^2");
    assert_eq!(
        hf0.hyperlink_url.as_deref(),
        Some("https://example.com/eq-1")
    );
    assert_eq!(hf0.label, None);

    let WordBlock::Formula(hf1) = &d25_out.document.blocks[1] else {
        panic!(
            "D25: hyperlink-wrapped standalone <m:oMath> + label MUST promote to WordBlock::Formula"
        );
    };
    assert_eq!(hf1.linear_text, "a+b=c");
    assert_eq!(hf1.label.as_deref(), Some("(4.1)"));
    assert_eq!(
        hf1.hyperlink_url.as_deref(),
        Some("https://example.com/eq-1")
    );

    let WordBlock::Paragraph(hp2) = &d25_out.document.blocks[2] else {
        panic!("D25: hyperlink wrapping prose + math must remain inline paragraph");
    };
    assert_eq!(hp2.text, "see x");
    assert_eq!(hp2.hyperlinks.len(), 1);
    assert_eq!(hp2.hyperlinks[0].text_range, (0, 5));

    // 4. D25 narrow two-color legend / status bar:
    //    3x120 alternating red/green status bar (2 colors with major-axis transitions) -> preserved!
    //    3x120 horizontally-constant 2-tone beveled divider (0 major-axis transitions) -> DecorativeSpacer!
    let mut bicolor = image::RgbaImage::new(120, 3);
    for x in 0..120u32 {
        let color = if (x / 20).is_multiple_of(2) {
            image::Rgba([220, 40, 40, 255])
        } else {
            image::Rgba([40, 180, 60, 255])
        };
        for y in 0..3u32 {
            bicolor.put_pixel(x, y, color);
        }
    }
    let mut bicolor_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(bicolor)
        .write_to(
            &mut Cursor::new(&mut bicolor_bytes),
            image::ImageFormat::Png,
        )
        .expect("encode bicolor");
    let kept_bicolor =
        normalize_embedded_image(&bicolor_bytes, "word/media/status_bar.png", 1024 * 1024)
            .expect("D25: 3x120 red/green status bar with spatial transitions must be preserved");
    assert_eq!((kept_bicolor.width, kept_bicolor.height), (120, 3));

    let mut beveled_rule = image::RgbaImage::new(120, 3);
    for x in 0..120u32 {
        beveled_rule.put_pixel(x, 0, image::Rgba([210, 210, 210, 255]));
        beveled_rule.put_pixel(x, 1, image::Rgba([110, 110, 110, 255]));
        beveled_rule.put_pixel(x, 2, image::Rgba([110, 110, 110, 255]));
    }
    let mut beveled_bytes = Vec::new();
    image::DynamicImage::ImageRgba8(beveled_rule)
        .write_to(
            &mut Cursor::new(&mut beveled_bytes),
            image::ImageFormat::Png,
        )
        .expect("encode beveled");
    assert!(
        matches!(
            normalize_embedded_image(&beveled_bytes, "word/media/divider.png", 1024 * 1024),
            Err(ImageSkipReason::DecorativeSpacer {
                width: 120,
                height: 3
            })
        ),
        "D25: horizontally-constant 2-tone divider rule must still be skipped as DecorativeSpacer"
    );
}

#[test]
fn d26_deleted_row_delta_rollback_preserves_nested_and_surviving_counters() {
    let numbering = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:numbering xmlns:w="{W_NS}">
  <w:abstractNum w:abstractNumId="1">
    <w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl>
  </w:abstractNum>
  <w:num w:numId="10"><w:abstractNumId w:val="1"/></w:num>
</w:numbering>"#
    );
    let body = r#"
      <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="10"/></w:numPr></w:pPr><w:r><w:t>First</w:t></w:r></w:p>
      <w:tbl>
        <w:tr>
          <w:tc>
            <w:tbl>
              <w:tr>
                <w:tc><w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="10"/></w:numPr></w:pPr><w:r><w:t>InnerKeep</w:t></w:r></w:p></w:tc>
              </w:tr>
            </w:tbl>
          </w:tc>
          <w:trPr><w:del w:id="1"/></w:trPr>
        </w:tr>
        <w:tr>
          <w:tc><w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="10"/></w:numPr></w:pPr><w:r><w:t>OuterSurvive</w:t></w:r></w:p></w:tc>
        </w:tr>
      </w:tbl>
      <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="10"/></w:numPr></w:pPr><w:r><w:t>AfterTable</w:t></w:r></w:p>
    "#;
    let bytes = make_docx(body, None, Some(&numbering), None, "", &[]);
    let out = parse_docx(&bytes, &OoxmlLimits::default()).expect("parse docx");
    let WordBlock::Paragraph(p0) = &out.document.blocks[0] else {
        panic!("p0");
    };
    let WordBlock::Table(tbl) = &out.document.blocks[1] else {
        panic!("tbl");
    };
    let WordBlock::Paragraph(p_after) = &out.document.blocks[2] else {
        panic!("p_after");
    };
    assert_eq!(p0.list_marker.as_deref(), Some("1."));
    assert_eq!(tbl.rows.len(), 1);
    let WordBlock::Paragraph(cell_p) = &tbl.rows[0].cells[0].blocks[0] else {
        panic!("cell_p");
    };
    assert_eq!(cell_p.list_marker.as_deref(), Some("2."));
    assert_eq!(p_after.list_marker.as_deref(), Some("3."));
}

/// Build a valid minimal v3 (512-byte sector) OLE2/CFB container with directory entries
/// `Root Entry`, `EncryptionInfo`, and `EncryptedPackage`.
fn build_minimal_encrypted_ooxml_cfb() -> Vec<u8> {
    // Header (512B) + Sector 0 (FAT, 512B) + Sector 1 (Directory, 512B) = 1536 bytes.
    let mut buf = vec![0u8; 1536];
    // CFB signature
    buf[0..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
    // Minor/Major version 3.62, byte order little-endian, sector shift 9 (512B)
    buf[24..26].copy_from_slice(&0x003Eu16.to_le_bytes());
    buf[26..28].copy_from_slice(&0x0003u16.to_le_bytes());
    buf[28..30].copy_from_slice(&0xFFFEu16.to_le_bytes());
    buf[30..32].copy_from_slice(&9u16.to_le_bytes());
    // First directory sector = 1
    buf[48..52].copy_from_slice(&1u32.to_le_bytes());
    // DIFAT[0] = sector 0 (FAT), remaining DIFAT = FREESECT (0xFFFFFFFF)
    buf[76..80].copy_from_slice(&0u32.to_le_bytes());
    for i in 1..109 {
        let off = 76 + i * 4;
        buf[off..off + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    }
    // Sector 0 (FAT): entry 0 = FATSECT (0xFFFFFFFD), entry 1 = ENDOFCHAIN (0xFFFFFFFE)
    let fat = &mut buf[512..1024];
    fat[0..4].copy_from_slice(&0xFFFF_FFFDu32.to_le_bytes());
    fat[4..8].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
    for i in 2..128 {
        fat[i * 4..i * 4 + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    }
    // Sector 1 (Directory): 3 entries of 128 bytes each.
    let write_dir_entry = |slot: &mut [u8], name: &str, obj_type: u8| {
        let mut utf16: Vec<u16> = name.encode_utf16().collect();
        utf16.push(0);
        for (idx, u) in utf16.iter().enumerate() {
            slot[idx * 2..idx * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        let byte_len = u16::try_from(utf16.len() * 2).expect("name len");
        slot[64..66].copy_from_slice(&byte_len.to_le_bytes());
        slot[66] = obj_type;
    };
    write_dir_entry(&mut buf[1024..1152], "Root Entry", 5);
    write_dir_entry(&mut buf[1152..1280], "EncryptionInfo", 2);
    write_dir_entry(&mut buf[1280..1408], "EncryptedPackage", 2);
    buf
}

#[test]
fn d23_zip_local_vs_central_header_consistency_rejects_method_flags_crc_and_size_mismatches() {
    let valid = make_docx(
        "<w:p><w:r><w:t>Consistency payload check</w:t></w:r></w:p>",
        None,
        None,
        None,
        "",
        &[],
    );
    // Sanity check: unmodified archive parses cleanly.
    parse_docx(&valid, &OoxmlLimits::default()).expect("baseline valid docx");

    // Locate the Local File Header (`PK\x03\x04`) of `word/document.xml`.
    let needle = b"word/document.xml";
    let name_pos = valid
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("lfh filename");
    let lfh = name_pos - 30;
    assert_eq!(&valid[lfh..lfh + 4], &[0x50, 0x4B, 0x03, 0x04]);

    // 1. Local compression method mismatch (LFH +8..+10) vs Central Directory -> InvalidZip!
    let mut bad_method = valid.clone();
    bad_method[lfh + 8] ^= 0x08;
    let err = parse_docx(&bad_method, &OoxmlLimits::default())
        .err()
        .expect("D23: compression method mismatch must be rejected");
    assert!(
        matches!(err, OoxmlError::InvalidZip(ref msg) if msg.contains("compression method")),
        "expected compression method mismatch error, got: {err:?}"
    );

    // 2. Local data-descriptor bit-3 flag mismatch (LFH +6..+8) vs Central Directory -> InvalidZip!
    let mut bad_flags = valid.clone();
    bad_flags[lfh + 6] ^= 0x08;
    let err = parse_docx(&bad_flags, &OoxmlLimits::default())
        .err()
        .expect("D23: data-descriptor flag mismatch must be rejected");
    assert!(
        matches!(err, OoxmlError::InvalidZip(ref msg) if msg.contains("flags")),
        "expected flag mismatch error, got: {err:?}"
    );

    // 3. Local CRC-32 mismatch (LFH +14..+18) vs Central Directory -> InvalidZip!
    let mut bad_crc = valid.clone();
    bad_crc[lfh + 14] ^= 0xFF;
    let err = parse_docx(&bad_crc, &OoxmlLimits::default())
        .err()
        .expect("D23: local header CRC-32 mismatch must be rejected");
    assert!(
        matches!(err, OoxmlError::InvalidZip(ref msg) if msg.contains("CRC-32")),
        "expected CRC-32 mismatch error, got: {err:?}"
    );

    // 4. Local compressed size mismatch (LFH +18..+22) vs Central Directory -> InvalidZip!
    let mut bad_comp = valid.clone();
    bad_comp[lfh + 18] = bad_comp[lfh + 18].wrapping_add(1);
    let err = parse_docx(&bad_comp, &OoxmlLimits::default())
        .err()
        .expect("D23: compressed size mismatch must be rejected");
    assert!(
        matches!(err, OoxmlError::InvalidZip(ref msg) if msg.contains("compressed size")),
        "expected compressed size mismatch error, got: {err:?}"
    );

    // 5. Local uncompressed size mismatch (LFH +22..+26) vs Central Directory -> InvalidZip!
    let mut bad_uncomp = valid.clone();
    bad_uncomp[lfh + 22] = bad_uncomp[lfh + 22].wrapping_add(1);
    let err = parse_docx(&bad_uncomp, &OoxmlLimits::default())
        .err()
        .expect("D23: uncompressed size mismatch must be rejected");
    assert!(
        matches!(err, OoxmlError::InvalidZip(ref msg) if msg.contains("uncompressed size")),
        "expected uncompressed size mismatch error, got: {err:?}"
    );

    // 6. Encrypted local flag bit 0 -> EncryptedOoxml!
    let mut enc_flag = valid;
    enc_flag[lfh + 6] |= 0x01;
    let err = parse_docx(&enc_flag, &OoxmlLimits::default())
        .err()
        .expect("D23: encrypted ZIP flag bit 0 must be rejected");
    assert!(
        matches!(err, OoxmlError::EncryptedOoxml),
        "expected EncryptedOoxml, got: {err:?}"
    );
}

#[test]
fn d24_oversized_or_unterminated_xml_declaration_rejects_instead_of_utf8_fallback() {
    // 1. Standard XML declaration with >64 KiB whitespace between version and encoding="gbk"
    //    MUST return explicit BudgetExceeded, NEVER silently fall back to UTF-8!
    let mut huge_decl = Vec::from(br#"<?xml version="1.0""#.as_slice());
    huge_decl.resize(huge_decl.len() + 70 * 1024, b' ');
    huge_decl.extend_from_slice(br#"encoding="gbk"?><root>ok</root>"#);
    let err = zg_ooxml::encoding::decode_xml_bytes(&huge_decl, "word/document.xml", 1024 * 1024)
        .expect_err("D24: >64 KiB XML declaration must be rejected explicitly");
    assert!(
        matches!(
            err,
            OoxmlError::BudgetExceeded {
                kind: "xml_declaration_bytes",
                ..
            }
        ),
        "expected xml_declaration_bytes BudgetExceeded, got: {err:?}"
    );

    // 2. UTF-8 BOM followed by >64 KiB declaration attempting to hide an encoding conflict
    //    MUST ALSO be rejected explicitly!
    let mut bom_huge_decl = vec![0xEF, 0xBB, 0xBF];
    bom_huge_decl.extend_from_slice(&huge_decl);
    let err =
        zg_ooxml::encoding::decode_xml_bytes(&bom_huge_decl, "word/document.xml", 1024 * 1024)
            .expect_err("D24: BOM + >64 KiB declaration must not bypass conflict checking");
    assert!(
        matches!(
            err,
            OoxmlError::BudgetExceeded {
                kind: "xml_declaration_bytes",
                ..
            }
        ),
        "expected xml_declaration_bytes BudgetExceeded with BOM, got: {err:?}"
    );

    // 3. Unterminated XML declaration (missing `?>`) MUST return explicit EncodingError!
    let unterminated = br#"<?xml version="1.0" encoding="utf-8"<root/>"#;
    let err = zg_ooxml::encoding::decode_xml_bytes(unterminated, "word/document.xml", 1024 * 1024)
        .expect_err("D24: unterminated XML declaration must return explicit EncodingError");
    assert!(
        matches!(err, OoxmlError::EncodingError { .. }),
        "expected EncodingError for unterminated decl, got: {err:?}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn s02_r3_docx_media_preflight_exact_opc_encoding_and_budget_semantics() {
    use zg_ooxml::{DocxMediaPreflight, preflight_docx_media_bytes, preflight_ooxml_limits};

    let limits = preflight_ooxml_limits();

    // 1. Plain prose containing substring "GeoMath" MUST return Absent (no false-positive raw byte match!).
    let geomath_docx = make_docx(
        "<w:p><w:r><w:t>GeoMath library computes spatial geodesics without OMML.</w:t></w:r></w:p>",
        None,
        None,
        None,
        "",
        &[],
    );
    assert_eq!(
        preflight_docx_media_bytes(&geomath_docx, limits.clone()),
        DocxMediaPreflight::Absent,
        "S02-R3: plain text containing 'GeoMath' must NOT trigger DocumentMedia preflight"
    );

    // 2. Unreferenced `word/media/unused.png` (no active relationship / <a:blip>) MUST return Absent!
    let unreferenced_img_docx = make_docx(
        "<w:p><w:r><w:t>Pure text with orphaned unused binary asset in ZIP.</w:t></w:r></w:p>",
        None,
        None,
        None,
        "",
        &[("word/media/unused.png", b"\x89PNG\r\n\x1a\n")],
    );
    assert_eq!(
        preflight_docx_media_bytes(&unreferenced_img_docx, limits.clone()),
        DocxMediaPreflight::Absent,
        "S02-R3: unreferenced word/media/unused.png must return Absent"
    );

    // 3. Hidden drawing (`wp:docPr hidden="1"`) even with valid relationship MUST return Absent!
    let img_rel = r#"<Relationship Id="rIdImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/fig1.png"/>"#;
    let hidden_drawing_body = r#"
        <w:p><w:r><w:drawing>
          <wp:inline>
            <wp:docPr id="1" name="HiddenPic" hidden="1"/>
            <a:graphic><a:graphicData><pic:pic><pic:blipFill>
              <a:blip r:embed="rIdImg1"/>
            </pic:blipFill></pic:pic></a:graphicData></a:graphic>
          </wp:inline>
        </w:drawing></w:r></w:p>
    "#;
    let hidden_img_docx = make_docx(
        hidden_drawing_body,
        None,
        None,
        None,
        img_rel,
        &[("word/media/fig1.png", b"\x89PNG\r\n\x1a\n")],
    );
    assert_eq!(
        preflight_docx_media_bytes(&hidden_img_docx, limits.clone()),
        DocxMediaPreflight::Absent,
        "S02-R3: hidden drawing must return Absent"
    );

    // 4. Visible referenced drawing MUST return Present!
    let visible_drawing_body = r#"
        <w:p><w:r><w:drawing>
          <wp:inline>
            <wp:docPr id="2" name="VisiblePic"/>
            <a:graphic><a:graphicData><pic:pic><pic:blipFill>
              <a:blip r:embed="rIdImg1"/>
            </pic:blipFill></pic:pic></a:graphicData></a:graphic>
          </wp:inline>
        </w:drawing></w:r></w:p>
    "#;
    let visible_img_docx = make_docx(
        visible_drawing_body,
        None,
        None,
        None,
        img_rel,
        &[("word/media/fig1.png", b"\x89PNG\r\n\x1a\n")],
    );
    assert_eq!(
        preflight_docx_media_bytes(&visible_img_docx, limits.clone()),
        DocxMediaPreflight::Present,
        "S02-R3: referenced visible drawing must return Present"
    );

    // 5. UTF-16LE encoded main XML containing `<m:oMath>` MUST return Present!
    let utf16_xml = r#"<?xml version="1.0" encoding="UTF-16"?>
        <w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
                    xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math">
          <w:body>
            <w:p><m:oMath><m:r><m:t>E=mc^2</m:t></m:r></m:oMath></w:p>
          </w:body>
        </w:document>"#;
    let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
    for unit in utf16_xml.encode_utf16() {
        utf16_bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let utf16_docx = build_zip(&[
        (
            "[Content_Types].xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
        ),
        (
            "_rels/.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
        ),
        ("word/document.xml", utf16_bytes.as_slice()),
    ]);
    assert_eq!(
        preflight_docx_media_bytes(&utf16_docx, limits.clone()),
        DocxMediaPreflight::Present,
        "S02-R3: UTF-16LE encoded OMML formula must return Present"
    );

    // 6. Non-default main part path (`word/custom.xml` via `_rels/.rels`) with referenced image -> Present!
    let custom_main_docx = build_zip(&[
        (
            "[Content_Types].xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/custom.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
        ),
        (
            "_rels/.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/custom.xml"/></Relationships>"#,
        ),
        (
            "word/_rels/custom.xml.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../assets/diagram.png"/></Relationships>"#,
        ),
        (
            "word/custom.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body><w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="Custom"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg1"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#,
        ),
        ("assets/diagram.png", b"\x89PNG\r\n\x1a\n"),
    ]);
    assert_eq!(
        preflight_docx_media_bytes(&custom_main_docx, limits.clone()),
        DocxMediaPreflight::Present,
        "S02-R3: non-default main part path with referenced image must return Present"
    );

    // 6b. VML `<w:pict>` with `<v:imagedata r:id="..."/>` MUST return Present; OLE graphicData returns Absent.
    let vml_body = r#"
        <w:p><w:r><w:pict>
          <v:shape xmlns:v="urn:schemas-microsoft-com:vml">
            <v:imagedata r:id="rIdImg1"/>
          </v:shape>
        </w:pict></w:r></w:p>
    "#;
    let vml_docx = make_docx(
        vml_body,
        None,
        None,
        None,
        img_rel,
        &[("word/media/fig1.png", b"\x89PNG\r\n\x1a\n")],
    );
    assert_eq!(
        preflight_docx_media_bytes(&vml_docx, limits.clone()),
        DocxMediaPreflight::Present,
        "S02-R3: VML <w:pict> referenced image must return Present"
    );
    let ole_body = r#"
        <w:p><w:r><w:drawing>
          <wp:inline>
            <wp:docPr id="3" name="OleObj"/>
            <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/presentationml/2006/ole"><pic:pic><pic:blipFill>
              <a:blip r:embed="rIdImg1"/>
            </pic:blipFill></pic:pic></a:graphicData></a:graphic>
          </wp:inline>
        </w:drawing></w:r></w:p>
    "#;
    let ole_docx = make_docx(
        ole_body,
        None,
        None,
        None,
        img_rel,
        &[("word/media/fig1.png", b"\x89PNG\r\n\x1a\n")],
    );
    assert_eq!(
        preflight_docx_media_bytes(&ole_docx, limits),
        DocxMediaPreflight::Absent,
        "S02-R3: OLE graphicData preview image must return Absent"
    );

    // 7. Formula placed beyond preflight per-part / package-wide cumulative XML cap MUST return
    //    `Uncertain` (never falsely `Absent`), deferring final consent to runtime hard gate!
    let padded_formula_body = format!(
        "<w:p><w:r><w:t>{}</w:t></w:r></w:p><w:p><m:oMath><m:r><m:t>x+1</m:t></m:r></m:oMath></w:p>",
        "A".repeat(8192)
    );
    let padded_docx = make_docx(&padded_formula_body, None, None, None, "", &[]);
    let tight_single = OoxmlLimits {
        max_single_xml_bytes: 4096,
        ..preflight_ooxml_limits()
    };
    assert_eq!(
        preflight_docx_media_bytes(&padded_docx, tight_single),
        DocxMediaPreflight::Uncertain,
        "S02-R3: XML exceeding per-part preflight budget must return Uncertain"
    );
    let tight_cumulative = OoxmlLimits {
        max_single_xml_bytes: 32 * 1024,
        max_total_decompressed_bytes: 6000,
        ..preflight_ooxml_limits()
    };
    assert_eq!(
        preflight_docx_media_bytes(&padded_docx, tight_cumulative),
        DocxMediaPreflight::Uncertain,
        "S02-R3: package exceeding cumulative preflight decompression budget must return Uncertain"
    );
}

#[test]
fn body_ordinals_align_with_python_docx_and_track_cached_page_breaks() {
    // Layout in `<w:body>`:
    //   doc.paragraphs[0] -> p#1: Heading "3. 违约责任" (page 1)
    //   doc.paragraphs[1] -> p#2: empty spacer `<w:p/>` (skipped from logical blocks, MUST still advance index!)
    //   doc.tables[0]     -> table#1 (contains nested table & cell paragraphs that MUST NOT advance body indices)
    //   doc.paragraphs[2] -> p#3: "Paragraph A " with deleted pilcrow merged with
    //   doc.paragraphs[3] -> p#4: "and B"  => merged paragraph covers p#3-4
    //   doc.paragraphs[4] -> p#5: starts with `<w:lastRenderedPageBreak/>` => cached_page = 2
    //   doc.tables[1]     -> table#2 (cached_page = 2)
    let body_with_breaks = r"
        <w:p><w:r><w:t>3. 违约责任</w:t></w:r></w:p>
        <w:p/>
        <w:tbl>
          <w:tr><w:tc>
            <w:p><w:r><w:t>Outer cell</w:t></w:r></w:p>
            <w:tbl><w:tr><w:tc><w:p><w:r><w:t>Nested cell</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
          </w:tc></w:tr>
        </w:tbl>
        <w:p><w:pPr><w:rPr><w:del/></w:rPr></w:pPr><w:r><w:t>Paragraph A </w:t></w:r></w:p>
        <w:p><w:r><w:t>and B</w:t></w:r></w:p>
        <w:p><w:r><w:lastRenderedPageBreak/><w:t>Page two body</w:t></w:r></w:p>
        <w:tbl>
          <w:tr><w:tc><w:p><w:r><w:t>Table two row 1</w:t></w:r></w:p></w:tc></w:tr>
        </w:tbl>
    ";
    let docx_bytes = make_docx(body_with_breaks, None, None, None, "", &[]);
    let parsed = parse_docx(&docx_bytes, &OoxmlLimits::default()).expect("parse docx with breaks");
    assert!(parsed.document.has_cached_page_breaks);

    let mut body_paras = Vec::new();
    let mut body_tables = Vec::new();
    for block in &parsed.document.blocks {
        match block {
            WordBlock::Paragraph(p) => body_paras.push((
                p.text.as_str(),
                p.body_para_index,
                p.body_para_end_index,
                p.cached_page,
            )),
            WordBlock::Table(t) => body_tables.push((t.body_table_index, t.cached_page)),
            _ => {}
        }
    }
    assert_eq!(
        body_paras,
        vec![
            ("3. 违约责任", Some(1), Some(1), Some(1)),
            ("Paragraph A and B", Some(3), Some(4), Some(1)),
            ("Page two body", Some(5), Some(5), Some(2)),
        ]
    );
    assert_eq!(body_tables, vec![(Some(1), Some(1)), (Some(2), Some(2))]);

    // Without `<w:lastRenderedPageBreak/>`, cached_page MUST be None everywhere!
    let body_no_breaks = body_with_breaks.replace("<w:lastRenderedPageBreak/>", "");
    let docx_no_breaks = make_docx(&body_no_breaks, None, None, None, "", &[]);
    let parsed_no_breaks =
        parse_docx(&docx_no_breaks, &OoxmlLimits::default()).expect("parse docx without breaks");
    assert!(!parsed_no_breaks.document.has_cached_page_breaks);
    for block in &parsed_no_breaks.document.blocks {
        match block {
            WordBlock::Paragraph(p) => assert_eq!(p.cached_page, None),
            WordBlock::Table(t) => assert_eq!(t.cached_page, None),
            _ => {}
        }
    }
}
