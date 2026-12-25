//! High-level `WordprocessingML` (`.docx`) read-only logical IR and parser orchestrator.

pub mod body;
pub mod math;
pub mod notes;
pub mod numbering;
pub mod styles;
pub mod table;

use std::collections::HashSet;

use quick_xml::events::Event;
use serde::{Deserialize, Serialize};

use crate::docx::body::{StoryContext, parse_story_blocks};
use crate::docx::notes::parse_notes_part;
use crate::docx::numbering::{NumberingDefs, NumberingTracker};
use crate::docx::styles::StyleSheet;
use crate::docx::table::WordTable;
use crate::error::{OoxmlError, Result};
use crate::limits::OoxmlLimits;
use crate::opc::OpcPackage;
use crate::opc::rels::RelKind;
use crate::xml::{OoxmlNs, XmlBudget, decode_text_event, new_ns_reader, next_resolved_event};

/// Document core metadata extracted from `docProps/core.xml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CoreProperties {
    pub title: Option<String>,
    pub creator: Option<String>,
    pub subject: Option<String>,
    pub created: Option<String>,
    pub modified: Option<String>,
}

/// Top-level or cell-level block element in a parsed [`WordDocument`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WordBlock {
    Paragraph(WordParagraph),
    Table(WordTable),
    /// Block-level display math zone (`<m:oMathPara>` or standalone `<m:oMath>` paragraph).
    Formula(WordFormulaBlock),
    /// Text extracted from a `DrawingML` / VML text box (`<w:txbxContent>`).
    /// Never produces top-level chapter heading splits per v2.2 §3.2.
    TextBox {
        blocks: Vec<WordBlock>,
        /// True when the parent drawing is anchored/floating (`wp:anchor`).
        is_floating: bool,
    },
}

/// Logical paragraph after revision resolution, deleted-paragraph-mark merging, and visibility filtering.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WordParagraph {
    /// Deterministic zero-based ordinal among logical paragraphs in this story.
    pub ordinal: u32,
    /// One-based index among direct `<w:p>` children of `word/document.xml <w:body>`,
    /// aligned with `python-docx` (`doc.paragraphs[body_para_index - 1]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_para_index: Option<u32>,
    /// Inclusive one-based end index when adjacent `<w:body>/<w:p>` elements were merged
    /// via deleted paragraph marks (`<w:pPr>/<w:rPr>/<w:del/>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_para_end_index: Option<u32>,
    /// One-based cached page derived strictly from `<w:lastRenderedPageBreak/>` markers.
    /// Populated only when the document contains at least one `<w:lastRenderedPageBreak/>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_page: Option<u32>,
    /// Effective heading level `1..=9` if this paragraph is a real section heading (never set for TOC/tables/textboxes/notes).
    pub heading_level: Option<u8>,
    /// True if this paragraph belongs to a Table of Contents (SDT `Table of Contents`, `TOC1..9` style, or `TOC` field).
    pub is_toc: bool,
    /// Resolved list marker text (e.g. `"1."`, `"1.1"`, `"•"`) if numbered/bulleted.
    pub list_marker: Option<String>,
    /// List nesting depth (`0..=8`) if numbered/bulleted.
    pub list_level: Option<u8>,
    /// Normalized visible paragraph text (inline OMML linearized, visible hyperlink text only, no `instrText`).
    pub text: String,
    /// External HTTP/HTTPS hyperlinks separated from visible text.
    pub hyperlinks: Vec<WordHyperlink>,
    /// Inline or anchored media attachments referenced inside this paragraph.
    pub media: Vec<WordMediaAnchor>,
    /// Footnote citations in this paragraph with exact byte offset in [`WordParagraph::text`] (D13).
    pub footnote_refs: Vec<WordNoteRef>,
    /// Endnote citations in this paragraph with exact byte offset in [`WordParagraph::text`] (D13).
    pub endnote_refs: Vec<WordNoteRef>,
    /// True when the paragraph originated inside a table cell, footnote, endnote, or textbox.
    pub in_subcontainer: bool,
}

/// Citation of a footnote or endnote inside a paragraph with exact source offset (D13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WordNoteRef {
    pub id: i64,
    /// Byte offset inside the owning [`WordParagraph::text`] where this note is cited.
    pub para_byte_offset: usize,
}

/// External hyperlink metadata separated from canonical visible paragraph text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WordHyperlink {
    /// Byte span within the owning [`WordParagraph::text`].
    pub text_range: (usize, usize),
    /// External HTTP/HTTPS URL (never fetched).
    pub url: String,
}

/// Drawing placement kind (`wp:inline` vs `wp:anchor` vs legacy VML).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaPlacement {
    Inline,
    FloatingAnchor,
    Vml,
}

/// One concrete occurrence of an embedded image in the document (distinct from deduplicated resource bytes).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WordMediaAnchor {
    /// Deterministic document-order occurrence ID (`doc_occ:<ordinal>`).
    pub occurrence_id: String,
    /// Normalized package-relative path inside the `.docx` archive (e.g. `word/media/image1.png`).
    pub part_path: String,
    /// Placement semantics (`Inline` vs `FloatingAnchor` vs `Vml`).
    pub placement: MediaPlacement,
    /// True when `wp:docPr/@hidden="1"` (excluded from effective retrieval & inline-bracket page location per T19).
    pub hidden: bool,
    /// True when marked decorative via `adec:decorative val="1"`.
    pub decorative: bool,
    /// `wp:docPr/@descr` alt text.
    pub alt_text: Option<String>,
    /// `wp:docPr/@title`.
    pub title: Option<String>,
    /// Byte offset inside the owning paragraph's visible text where this anchor appears.
    pub para_byte_offset: usize,
    /// True if this image lives inside a textbox, repeated table header, or footnote/endnote.
    pub in_independent_container: bool,
}

/// One concrete display math block occurrence (`<m:oMathPara>` or standalone `<m:oMath>`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WordFormulaBlock {
    /// Deterministic document-order occurrence ID (`doc_occ:<ordinal>`).
    pub occurrence_id: String,
    /// Standalone-parseable OMML XML with all active ancestor `xmlns` bindings injected.
    pub omml_xml: String,
    /// Number of `<m:oMath>` equations in this display math zone.
    pub equation_count: usize,
    /// Readable native OMML linearization text (non-OCR).
    pub linear_text: String,
    /// Converted LaTeX equations for offline PNG rendering.
    pub latex_equations: Vec<String>,
    /// Optional formula label/number (e.g. `(1.2)` from right-aligned tab or `SEQ` field on same paragraph).
    pub label: Option<String>,
    /// Optional external HTTP/HTTPS hyperlink URL when a display formula is wrapped solely by `<w:hyperlink>` (D25).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hyperlink_url: Option<String>,
    /// True when OMML contains constructs not safely supported by the LaTeX renderer (quality gate per §5.5).
    pub has_unsupported_construct: bool,
    /// Diagnostic reason for `has_unsupported_construct`.
    pub unsupported_reason: Option<String>,
    /// Byte offset range in the source UTF-8 XML part (distinct from canonical text offsets!).
    pub xml_byte_range: (usize, usize),
}

/// Parsed footnote or endnote body (filtered strictly by `w:type`, allowing `id=0` and negative IDs).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WordNote {
    pub id: i64,
    pub is_endnote: bool,
    pub blocks: Vec<WordBlock>,
}

/// Complete read-only Word logical IR extracted from a `.docx` archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WordDocument {
    /// Resolved main document part path (e.g. `word/document.xml` or Strict `word/main.xml`).
    pub main_part_path: String,
    /// Parsed `docProps/core.xml` metadata (if present).
    pub core_properties: CoreProperties,
    /// Top-level document body blocks in reading order.
    pub blocks: Vec<WordBlock>,
    /// Normal footnotes from `word/footnotes.xml` (separators excluded).
    pub footnotes: Vec<WordNote>,
    /// Normal endnotes from `word/endnotes.xml` (separators excluded).
    pub endnotes: Vec<WordNote>,
    /// Distinct media part paths referenced by non-hidden, non-OLE occurrences (for lazy on-demand blob loading).
    pub referenced_media_parts: Vec<String>,
    /// True when the main document XML contains at least one `<w:lastRenderedPageBreak/>` marker.
    #[serde(default)]
    pub has_cached_page_breaks: bool,
    /// Non-fatal extraction diagnostics (non-standard encodings, high compression ratio, capped media/cells, etc.).
    pub diagnostics: Vec<String>,
}

/// Output of [`parse_docx`], carrying the parsed [`WordDocument`] plus lazy media access via the package.
pub struct DocxParseOutput<'a> {
    pub document: WordDocument,
    pub package: OpcPackage<'a>,
}

/// Parse a `.docx` byte buffer into a [`WordDocument`] + bounded [`OpcPackage`] for lazy media reads.
#[allow(clippy::too_many_lines)]
pub fn parse_docx<'a>(bytes: &'a [u8], limits: &OoxmlLimits) -> Result<DocxParseOutput<'a>> {
    let mut xml_budget = XmlBudget::new(limits);
    let mut package = OpcPackage::from_bytes(bytes, limits.clone(), &mut xml_budget)?;

    // 1. Discover main document part from `_rels/.rels` (supports Transitional & Strict) and validate Content Type.
    let main_part = package
        .root_relationships()
        .resolve_first_internal(&RelKind::OfficeDocument)?
        .ok_or_else(|| {
            OoxmlError::UnsupportedContentType(
                "missing officeDocument relationship in _rels/.rels".to_owned(),
            )
        })?;
    package
        .content_types()
        .validate_docx_main_part(&main_part)?;

    // 2. Parse optional `docProps/core.xml`.
    let core_properties = if let Some(core_path) = package
        .root_relationships()
        .resolve_first_internal(&RelKind::CoreProperties)?
    {
        if let Some(decoded) = package.read_xml_part(&core_path)? {
            parse_core_properties(&decoded.text, &core_path, &mut xml_budget)?
        } else {
            CoreProperties::default()
        }
    } else {
        CoreProperties::default()
    };

    // 3. Read main document's own `.rels` (strictly per-part!).
    let main_rels = package.read_part_relationships(&main_part, &mut xml_budget)?;

    // 4. Parse optional `styles.xml` and `numbering.xml` via `main_rels` (or canonical sibling fallback if rel missing).
    let styles = if let Some(styles_path) = main_rels.resolve_first_internal(&RelKind::Styles)? {
        if let Some(decoded) = package.read_xml_part(&styles_path)? {
            StyleSheet::parse(
                &decoded.text,
                &styles_path,
                &mut xml_budget,
                limits.max_style_depth,
            )?
        } else {
            StyleSheet::default()
        }
    } else {
        StyleSheet::default()
    };

    let numbering_defs =
        if let Some(num_path) = main_rels.resolve_first_internal(&RelKind::Numbering)? {
            if let Some(decoded) = package.read_xml_part(&num_path)? {
                NumberingDefs::parse(&decoded.text, &num_path, &mut xml_budget)?
            } else {
                NumberingDefs::default()
            }
        } else {
            NumberingDefs::default()
        };

    // 5. Read and validate main document XML root & body.
    let main_decoded = package
        .read_xml_part(&main_part)?
        .ok_or_else(|| OoxmlError::MissingPart(main_part.clone()))?;

    let mut story_ctx = StoryContext {
        styles: &styles,
        numbering_defs: &numbering_defs,
        numbering_tracker: NumberingTracker::default(),
        limits,
        next_table_id: 0,
        next_media_ordinal: 0,
        image_occ_count: 0,
        formula_occ_count: 0,
        table_cell_count: 0,
        diagnostics: Vec::new(),
        referenced_media_set: HashSet::new(),
        referenced_media_order: Vec::new(),
        has_cached_page_breaks: false,
    };

    let blocks = parse_story_blocks(
        &main_decoded.text,
        &main_part,
        &main_rels,
        &mut xml_budget,
        &mut story_ctx,
        true,
        false,
    )?;

    // 6. Parse footnotes and endnotes with their OWN per-part `.rels` (never sharing main `rId`!).
    let mut cited = HashSet::new();
    notes::collect_citations(&blocks, &mut cited);
    let footnotes = if let Some(fn_path) = main_rels.resolve_first_internal(&RelKind::Footnotes)? {
        if let Some(fn_decoded) = package.read_xml_part(&fn_path)? {
            let fn_rels = package.read_part_relationships(&fn_path, &mut xml_budget)?;
            parse_notes_part(
                &fn_decoded.text,
                &fn_path,
                &fn_rels,
                false,
                &cited,
                &mut xml_budget,
                &mut story_ctx,
            )?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let endnotes = if let Some(en_path) = main_rels.resolve_first_internal(&RelKind::Endnotes)? {
        if let Some(en_decoded) = package.read_xml_part(&en_path)? {
            let en_rels = package.read_part_relationships(&en_path, &mut xml_budget)?;
            parse_notes_part(
                &en_decoded.text,
                &en_path,
                &en_rels,
                true,
                &cited,
                &mut xml_budget,
                &mut story_ctx,
            )?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let mut diagnostics = package.diagnostics().to_vec();
    diagnostics.extend(story_ctx.diagnostics);

    let document = WordDocument {
        main_part_path: main_part,
        core_properties,
        blocks,
        footnotes,
        endnotes,
        referenced_media_parts: story_ctx.referenced_media_order,
        has_cached_page_breaks: story_ctx.has_cached_page_breaks,
        diagnostics,
    };

    Ok(DocxParseOutput { document, package })
}

fn parse_core_properties(xml: &str, part: &str, budget: &mut XmlBudget) -> Result<CoreProperties> {
    let mut reader = new_ns_reader(xml);
    let mut props = CoreProperties::default();
    let mut cur_field: Option<&'static str> = None;
    let mut buf = String::new();
    let mut depth = 0usize;

    loop {
        let (ns, ev) = next_resolved_event(&mut reader, part, budget)?;
        match ev {
            Event::Start(ref e) => {
                depth += 1;
                budget.check_depth(depth)?;
                let local_name = e.local_name();
                let local = local_name.as_ref();
                cur_field = match (ns, local) {
                    (OoxmlNs::DublinCore, "title") => Some("title"),
                    (OoxmlNs::DublinCore, "creator") => Some("creator"),
                    (OoxmlNs::DublinCore, "subject") => Some("subject"),
                    (OoxmlNs::DublinCoreTerms, "created") => Some("created"),
                    (OoxmlNs::DublinCoreTerms, "modified") => Some("modified"),
                    _ => None,
                };
                buf.clear();
            }
            Event::Empty(_) => {
                budget.check_depth(depth + 1)?;
            }
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) if cur_field.is_some() => {
                if let Some(s) = decode_text_event(&ev, part)? {
                    buf.push_str(&s);
                }
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if let Some(field) = cur_field.take() {
                    let trimmed = buf.trim();
                    if !trimmed.is_empty() {
                        let val = Some(trimmed.to_owned());
                        match field {
                            "title" => props.title = val,
                            "creator" => props.creator = val,
                            "subject" => props.subject = val,
                            "created" => props.created = val,
                            "modified" => props.modified = val,
                            _ => {}
                        }
                    }
                    buf.clear();
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(props)
}
