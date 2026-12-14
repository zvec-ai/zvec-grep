//! Single-pass `quick-xml 0.42 NsReader` effective-view `WordprocessingML` story parser.
//!
//! Enforces the frozen 8-step effective-view pipeline:
//! 1. Namespace URI normalization (Transitional & Strict) + ISO/IEC 29500-3 Markup Compatibility
//! 2. Distinction between content revision containers (`w:del`/`w:moveFrom` skipped; `w:ins`/`w:moveTo` kept;
//!    `*PrChange` skipped) vs paragraph/row property deletion markers (`pPr/rPr/del`, `trPr/del`)
//! 3. Deleted paragraph-mark merging (`pPr/rPr/del`) & deleted table row exclusion (`trPr/del`)
//! 4. Style inheritance (`basedOn`, default style, `outlineLvl=9`, toggle `vanish`)
//! 5. Effective visibility (`vanish` excluded, `vanish=0` restored, `webHidden` kept, `wp:docPr/@hidden` flagged)
//! 6. Cross-paragraph / nested complex fields (`fldChar`), simple fields, TOC SDT / TOC field isolation
//! 7. Logical table grid assembly (`tblGrid`, `tblHeader`, `gridSpan`, `vMerge`, `gridBefore`, `gridAfter`, nested tables)
//! 8. Media anchors (inline/anchor/VML, OLE excluded), standalone OMML extraction & linearization, hyperlinks, footnotes

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use quick_xml::events::Event;

use crate::docx::math::{make_standalone_omml, parse_omml_fragment};
use crate::docx::numbering::{NumberingDefs, NumberingTracker};
use crate::docx::styles::{NumPr, StyleSheet};
use crate::docx::table::{RawTableCell, RawTableRow, VMerge, finalize_table};
use crate::docx::{
    MediaPlacement, WordBlock, WordFormulaBlock, WordHyperlink, WordMediaAnchor, WordParagraph,
};
use crate::error::{OoxmlError, Result};
use crate::limits::OoxmlLimits;
use crate::opc::rels::PartRelationships;
use crate::xml::{
    McAction, OoxmlNs, XmlBudget, XmlContext, attr_val, decode_text_event, new_ns_reader,
    next_resolved_event, parse_on_off_attr, parse_on_off_str, read_attrs,
};

/// Shared mutable state passed across main body, footnotes, endnotes, and nested text boxes.
pub struct StoryContext<'a> {
    pub styles: &'a StyleSheet,
    pub numbering_defs: &'a NumberingDefs,
    pub numbering_tracker: NumberingTracker,
    pub limits: &'a OoxmlLimits,
    pub next_table_id: u32,
    pub next_media_ordinal: u32,
    pub image_occ_count: usize,
    pub formula_occ_count: usize,
    pub table_cell_count: usize,
    pub diagnostics: Vec<String>,
    pub referenced_media_set: HashSet<String>,
    pub referenced_media_order: Vec<String>,
}

impl StoryContext<'_> {
    fn register_media_part(&mut self, part_path: &str) {
        if self.referenced_media_set.insert(part_path.to_owned()) {
            self.referenced_media_order.push(part_path.to_owned());
        }
    }

    fn alloc_occurrence_id(&mut self) -> Result<String> {
        let total = self.image_occ_count + self.formula_occ_count;
        if total >= self.limits.max_media_occurrences {
            return Err(OoxmlError::BudgetExceeded {
                kind: "media_occurrences",
                limit: self.limits.max_media_occurrences as u64,
                observed: (total + 1) as u64,
            });
        }
        let id = format!("doc_occ:{}", self.next_media_ordinal);
        self.next_media_ordinal = self.next_media_ordinal.saturating_add(1);
        Ok(id)
    }

    fn alloc_image_occurrence_id(&mut self) -> Result<Option<String>> {
        if self.image_occ_count >= self.limits.max_image_occurrences
            || (self.image_occ_count + self.formula_occ_count) >= self.limits.max_media_occurrences
        {
            self.diagnostics.push(format!(
                "image occurrence budget reached (limit={}); remaining images skipped",
                self.limits.max_image_occurrences
            ));
            return Ok(None);
        }
        let id = self.alloc_occurrence_id()?;
        self.image_occ_count += 1;
        Ok(Some(id))
    }

    fn alloc_formula_occurrence_id(&mut self) -> Result<Option<String>> {
        if self.formula_occ_count >= self.limits.max_formula_occurrences
            || (self.image_occ_count + self.formula_occ_count) >= self.limits.max_media_occurrences
        {
            self.diagnostics.push(format!(
                "formula occurrence budget reached (limit={}); remaining display formulas skipped",
                self.limits.max_formula_occurrences
            ));
            return Ok(None);
        }
        let id = self.alloc_occurrence_id()?;
        self.formula_occ_count += 1;
        Ok(Some(id))
    }

    fn charge_table_cell(&mut self) -> Result<()> {
        self.table_cell_count = self.table_cell_count.saturating_add(1);
        if self.table_cell_count > self.limits.max_table_cells {
            return Err(OoxmlError::BudgetExceeded {
                kind: "table_cells",
                limit: self.limits.max_table_cells as u64,
                observed: self.table_cell_count as u64,
            });
        }
        Ok(())
    }
}

/// Complex field frame (`<w:fldChar w:fldCharType="begin|separate|end"/>`) supporting cross-paragraph & nested fields.
#[derive(Debug, Clone)]
struct FieldFrame {
    in_result: bool,
    instr: String,
    is_toc: bool,
}

/// Active `<w:sdt>` content-control frame.
#[derive(Debug, Clone)]
struct SdtFrame {
    depth: usize,
    in_pr: bool,
    is_toc: bool,
}

/// Active table builder frame (supports arbitrary nested tables).
#[derive(Debug)]
struct TableFrame {
    depth: usize,
    table_id: u32,
    declared_grid_cols: u32,
    rows: Vec<RawTableRow>,
    cur_row: Option<RawTableRow>,
    in_tr_pr: bool,
    cur_cell: Option<RawTableCell>,
    in_tc_pr: bool,
    /// Deferred paragraph merge state scoped strictly to this table cell!
    pending_merge_para: Option<ParagraphState>,
}

/// Active drawing / VML / picture frame inside a run.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
struct DrawingState {
    depth: usize,
    placement: MediaPlacement,
    hidden: bool,
    decorative: bool,
    is_ole: bool,
    alt_text: Option<String>,
    title: Option<String>,
    embed_rid: Option<String>,
    in_doc_pr: bool,
}

/// Active paragraph builder state.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
struct ParagraphState {
    depth: usize,
    style_id: Option<String>,
    direct_outline_lvl: Option<u8>,
    direct_num_pr: Option<NumPr>,
    /// True if `<w:pPr>/<w:rPr>/<w:del/>` marks this paragraph's terminating pilcrow as deleted.
    para_mark_deleted: bool,
    is_toc_context: bool,
    in_subcontainer: bool,
    text: String,
    hyperlinks: Vec<WordHyperlink>,
    media: Vec<WordMediaAnchor>,
    footnote_refs: Vec<i64>,
    endnote_refs: Vec<i64>,
    display_formulas: Vec<WordFormulaBlock>,
    text_boxes: Vec<(Vec<WordBlock>, bool)>,
    /// Track whether any non-whitespace visible text or inline content exists outside display formulas.
    has_non_formula_content: bool,
}

impl ParagraphState {
    const fn new(depth: usize, is_toc_context: bool, in_subcontainer: bool) -> Self {
        Self {
            depth,
            style_id: None,
            direct_outline_lvl: None,
            direct_num_pr: None,
            para_mark_deleted: false,
            is_toc_context,
            in_subcontainer,
            text: String::new(),
            hyperlinks: Vec::new(),
            media: Vec::new(),
            footnote_refs: Vec::new(),
            endnote_refs: Vec::new(),
            display_formulas: Vec::new(),
            text_boxes: Vec::new(),
            has_non_formula_content: false,
        }
    }

    /// Merge `next` paragraph into `self` when `self.para_mark_deleted` is true (per OOXML / v2.2 §3.3).
    fn merge_following(&mut self, next: Self) {
        let offset = self.text.len();
        self.text.push_str(&next.text);
        for mut link in next.hyperlinks {
            link.text_range.0 += offset;
            link.text_range.1 += offset;
            self.hyperlinks.push(link);
        }
        for mut m in next.media {
            m.para_byte_offset += offset;
            self.media.push(m);
        }
        self.footnote_refs.extend(next.footnote_refs);
        self.endnote_refs.extend(next.endnote_refs);
        self.display_formulas.extend(next.display_formulas);
        self.text_boxes.extend(next.text_boxes);
        self.has_non_formula_content |= next.has_non_formula_content;
        // Propagate continuation if the merged paragraph ALSO has a deleted pilcrow!
        self.para_mark_deleted = next.para_mark_deleted;
    }
}

/// Active run builder state.
#[derive(Debug, Default)]
struct RunState {
    depth: usize,
    in_rpr: bool,
    char_style_id: Option<String>,
    direct_vanish: Option<bool>,
    in_t: bool,
    in_instr_text: bool,
}

/// Active hyperlink frame inside a paragraph.
#[derive(Debug)]
struct HyperlinkState {
    depth: usize,
    url: Option<String>,
    start_byte: usize,
}

/// Captured raw byte subtree for OMML (`<m:oMathPara>` / `<m:oMath>`) and `<w:txbxContent>`.
#[derive(Debug)]
struct RawCapture {
    kind: CaptureKind,
    depth: usize,
    start_byte: usize,
    active_xmlns: HashMap<String, String>,
    is_floating: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureKind {
    DisplayMathPara,
    InlineOrStandaloneMath,
    TextBoxContent,
}

/// Parse a `WordprocessingML` XML story (`word/document.xml`, wrapped note inner XML, or wrapped `txbxContent`).
///
/// When `require_document_root` is `true`, verifies the root element is `<w:document>` and reads `<w:body>`.
#[allow(clippy::too_many_lines)]
pub fn parse_story_blocks(
    xml: &str,
    part: &str,
    part_rels: &PartRelationships,
    budget: &mut XmlBudget,
    story_ctx: &mut StoryContext<'_>,
    require_document_root: bool,
    in_subcontainer: bool,
) -> Result<Vec<WordBlock>> {
    let mut reader = new_ns_reader(xml);
    let mut ctx = XmlContext::default();

    let mut seen_root = false;
    let mut in_body = !require_document_root;
    let mut body_depth: Option<usize> = None;

    let mut root_blocks: Vec<WordBlock> = Vec::new();
    let mut root_pending_merge: Option<ParagraphState> = None;
    let mut para_ordinal = 0u32;

    // Stacked containers
    let mut tables: Vec<TableFrame> = Vec::new();
    let mut sdts: Vec<SdtFrame> = Vec::new();
    let mut fields: Vec<FieldFrame> = Vec::new();
    let mut simple_field_toc_depth: Option<usize> = None;

    // Subtree skip markers (separate from MC skip!)
    // Covers: content revision deletions (`w:del`, `w:moveFrom`), property-change history (`*PrChange`),
    // `<w:object>` (OLE attachments + VML preview icons), `<w:rt>` (ruby phonetic guide), `<w:fldData>`, `<w:ffData>`.
    let mut skip_subtree_depth: Option<usize> = None;

    // Paragraph & inline states
    let mut cur_para: Option<ParagraphState> = None;
    let mut in_ppr = false;
    let mut in_ppr_rpr = false;
    let mut in_ppr_num_pr = false;
    let mut cur_ppr_num = NumPr {
        num_id: None,
        ilvl: None,
    };
    let mut cur_run: Option<RunState> = None;
    let mut cur_hyperlink: Option<HyperlinkState> = None;
    let mut cur_drawing: Option<DrawingState> = None;

    let mut capture: Option<RawCapture> = None;

    loop {
        let pos_before = usize::try_from(reader.buffer_position()).unwrap_or(0);
        let (ns, ev) = next_resolved_event(&mut reader, part, budget)?;
        let pos_after = usize::try_from(reader.buffer_position()).unwrap_or(0);

        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_empty = matches!(ev, Event::Empty(_));

                // When capturing raw XML (`oMathPara`, `oMath`, or `txbxContent`), only track depth & budget.
                if let Some(ref cap) = capture {
                    let action = ctx.on_element(&reader, e, is_empty, part, budget)?;
                    let _ = (cap, action);
                    continue;
                }

                // Snapshot ancestor xmlns BEFORE entering element in case we start a raw capture on this element.
                let parent_xmlns = if is_empty {
                    None
                } else {
                    let local_raw = e.local_name();
                    let local_s = local_raw.as_ref();
                    if local_s == "oMathPara" || local_s == "oMath" || local_s == "txbxContent" {
                        Some(ctx.active_xmlns())
                    } else {
                        None
                    }
                };

                let action = ctx.on_element(&reader, e, is_empty, part, budget)?;
                let cur_depth = if is_empty { ctx.depth() + 1 } else { ctx.depth() };

                if action != McAction::Process {
                    continue;
                }
                if skip_subtree_depth.is_some() {
                    continue;
                }

                let local_name = e.local_name();
                let local = local_name.as_ref();

                // Root validation for main document part.
                if require_document_root && !seen_root {
                    seen_root = true;
                    if ns != OoxmlNs::Word || local != "document" {
                        return Err(OoxmlError::UnsupportedContentType(format!(
                            "main XML root in '{part}' is not WordprocessingML <w:document>"
                        )));
                    }
                    continue;
                }

                if require_document_root && !in_body {
                    if ns == OoxmlNs::Word && local == "body" && !is_empty {
                        in_body = true;
                        body_depth = Some(cur_depth);
                    }
                    continue;
                }

                // --- Math capture (`<m:oMathPara>` and `<m:oMath>`) ---
                if ns == OoxmlNs::Math && (local == "oMathPara" || local == "oMath") {
                    if !is_empty && !is_in_field_instruction(&fields) {
                        capture = Some(RawCapture {
                            kind: if local == "oMathPara" {
                                CaptureKind::DisplayMathPara
                            } else {
                                CaptureKind::InlineOrStandaloneMath
                            },
                            depth: cur_depth,
                            start_byte: pos_before,
                            active_xmlns: parent_xmlns.unwrap_or_else(|| ctx.active_xmlns()),
                            is_floating: false,
                        });
                    }
                    continue;
                }

                // --- TextBox capture (`<w:txbxContent>`) ---
                if ns == OoxmlNs::Word && local == "txbxContent" {
                    if !is_empty {
                        let is_floating = cur_drawing
                            .as_ref()
                            .is_some_and(|d| d.placement == MediaPlacement::FloatingAnchor);
                        capture = Some(RawCapture {
                            kind: CaptureKind::TextBoxContent,
                            depth: cur_depth,
                            start_byte: pos_after,
                            active_xmlns: ctx.active_xmlns(),
                            is_floating,
                        });
                    }
                    continue;
                }

                // --- Step 2: Distinguish property deletion markers from content deletion containers! ---
                if ns == OoxmlNs::Word {
                    // Property-change history & OLE & ruby phonetic guide & field metadata: always skip subtree!
                    if matches!(
                        local,
                        "rPrChange"
                            | "pPrChange"
                            | "tblPrChange"
                            | "trPrChange"
                            | "tcPrChange"
                            | "sectPrChange"
                            | "tblGridChange"
                            | "object"
                            | "moveFrom"
                            | "rt"
                            | "fldData"
                            | "ffData"
                    ) {
                        if !is_empty {
                            skip_subtree_depth = Some(cur_depth);
                        }
                        continue;
                    }

                    // `<w:del>` has THREE distinct OOXML meanings depending on parent context!
                    if local == "del" {
                        if in_ppr_rpr {
                            // (a) Deleted paragraph mark (`<w:pPr>/<w:rPr>/<w:del/>`): KEEP marker for paragraph merge!
                            if let Some(p) = cur_para.as_mut() {
                                p.para_mark_deleted = true;
                            }
                            if !is_empty {
                                skip_subtree_depth = Some(cur_depth);
                            }
                            continue;
                        }
                        if tables.last().is_some_and(|t| t.in_tr_pr) {
                            // (b) Deleted table row (`<w:trPr>/<w:del/>`): mark row deleted!
                            if let Some(row) = tables.last_mut().and_then(|t| t.cur_row.as_mut()) {
                                row.is_deleted = true;
                            }
                            if !is_empty {
                                skip_subtree_depth = Some(cur_depth);
                            }
                            continue;
                        }
                        // (c) Content revision deletion container (`<w:del><w:r><w:delText>...`): skip entire subtree!
                        if !is_empty {
                            skip_subtree_depth = Some(cur_depth);
                        }
                        continue;
                    }

                    if local == "delText" {
                        if !is_empty {
                            skip_subtree_depth = Some(cur_depth);
                        }
                        continue;
                    }
                }

                // Skip embedded `<o:OLEObject>` defensively if ever outside `<w:object>`.
                if ns == OoxmlNs::Office && local == "OLEObject" {
                    if !is_empty {
                        skip_subtree_depth = Some(cur_depth);
                    }
                    continue;
                }

                let attrs = read_attrs(&reader, e, part, budget)?;

                // --- Content Controls (`<w:sdt>` / `<w:sdtPr>` / `docPartGallery`) ---
                if ns == OoxmlNs::Word && local == "sdt" && !is_empty {
                    sdts.push(SdtFrame {
                        depth: cur_depth,
                        in_pr: false,
                        is_toc: false,
                    });
                    continue;
                }
                if let Some(sdt) = sdts.last_mut() {
                    if ns == OoxmlNs::Word && local == "sdtPr" && !is_empty {
                        sdt.in_pr = true;
                        continue;
                    }
                    if sdt.in_pr {
                        if ns == OoxmlNs::Word && local == "docPartGallery"
                            && let Some(val) = attr_val(&attrs, OoxmlNs::Word, "val", true)
                                && val.trim().eq_ignore_ascii_case("Table of Contents") {
                                    sdt.is_toc = true;
                                }
                        continue;
                    }
                }

                // --- Tables (`<w:tbl>`, `<w:tblGrid>`, `<w:tr>`, `<w:trPr>`, `<w:tc>`, `<w:tcPr>`) ---
                if ns == OoxmlNs::Word && cur_para.is_none() {
                    match local {
                        "tbl" if !is_empty => {
                            // Flush any pending merged paragraph before entering a table!
                            flush_pending_merge(
                                &mut root_blocks,
                                &mut root_pending_merge,
                                &mut tables,
                                &mut para_ordinal,
                                story_ctx,
                            );
                            let tid = story_ctx.next_table_id;
                            story_ctx.next_table_id = story_ctx.next_table_id.saturating_add(1);
                            tables.push(TableFrame {
                                depth: cur_depth,
                                table_id: tid,
                                declared_grid_cols: 0,
                                rows: Vec::new(),
                                cur_row: None,
                                in_tr_pr: false,
                                cur_cell: None,
                                in_tc_pr: false,
                                pending_merge_para: None,
                            });
                            continue;
                        }
                        "gridCol" if tables.last().is_some_and(|t| t.cur_row.is_none()) => {
                            if let Some(t) = tables.last_mut() {
                                t.declared_grid_cols = t.declared_grid_cols.saturating_add(1);
                            }
                            continue;
                        }
                        "tr" if tables.last().is_some_and(|t| t.cur_row.is_none()) && !is_empty => {
                            if let Some(t) = tables.last_mut() {
                                t.cur_row = Some(RawTableRow {
                                    is_header: false,
                                    is_deleted: false,
                                    grid_before: 0,
                                    grid_after: 0,
                                    cells: Vec::new(),
                                });
                            }
                            continue;
                        }
                        "trPr" if tables.last().is_some_and(|t| t.cur_row.is_some()) && !is_empty => {
                            if let Some(t) = tables.last_mut() {
                                t.in_tr_pr = true;
                            }
                            continue;
                        }
                        "tblHeader" if tables.last().is_some_and(|t| t.in_tr_pr) => {
                            if let Some(row) = tables.last_mut().and_then(|t| t.cur_row.as_mut()) {
                                row.is_header = parse_on_off_attr(&attrs, OoxmlNs::Word, "val");
                            }
                            continue;
                        }
                        "gridBefore" if tables.last().is_some_and(|t| t.in_tr_pr) => {
                            if let (Some(row), Some(v)) = (
                                tables.last_mut().and_then(|t| t.cur_row.as_mut()),
                                attr_val(&attrs, OoxmlNs::Word, "val", true)
                                    .and_then(|s| s.trim().parse::<u32>().ok()),
                            ) {
                                row.grid_before = v;
                            }
                            continue;
                        }
                        "gridAfter" if tables.last().is_some_and(|t| t.in_tr_pr) => {
                            if let (Some(row), Some(v)) = (
                                tables.last_mut().and_then(|t| t.cur_row.as_mut()),
                                attr_val(&attrs, OoxmlNs::Word, "val", true)
                                    .and_then(|s| s.trim().parse::<u32>().ok()),
                            ) {
                                row.grid_after = v;
                            }
                            continue;
                        }
                        "tc" if tables.last().is_some_and(|t| t.cur_row.is_some() && t.cur_cell.is_none())
                            && !is_empty =>
                        {
                            story_ctx.charge_table_cell()?;
                            if let Some(t) = tables.last_mut() {
                                t.cur_cell = Some(RawTableCell {
                                    grid_span: 1,
                                    v_merge: None,
                                    blocks: Vec::new(),
                                });
                            }
                            continue;
                        }
                        "tcPr" if tables.last().is_some_and(|t| t.cur_cell.is_some()) && !is_empty => {
                            if let Some(t) = tables.last_mut() {
                                t.in_tc_pr = true;
                            }
                            continue;
                        }
                        "gridSpan" if tables.last().is_some_and(|t| t.in_tc_pr) => {
                            if let (Some(cell), Some(v)) = (
                                tables.last_mut().and_then(|t| t.cur_cell.as_mut()),
                                attr_val(&attrs, OoxmlNs::Word, "val", true)
                                    .and_then(|s| s.trim().parse::<u32>().ok()),
                            ) {
                                cell.grid_span = v.max(1);
                            }
                            continue;
                        }
                        "vMerge" if tables.last().is_some_and(|t| t.in_tc_pr) => {
                            if let Some(cell) = tables.last_mut().and_then(|t| t.cur_cell.as_mut())
                            {
                                let vm = match attr_val(&attrs, OoxmlNs::Word, "val", true) {
                                    Some("restart") => VMerge::Restart,
                                    _ => VMerge::Continue,
                                };
                                cell.v_merge = Some(vm);
                            }
                            continue;
                        }
                        "cellDel" if tables.last().is_some_and(|t| t.in_tc_pr) => {
                            if !is_empty {
                                skip_subtree_depth = Some(cur_depth);
                            }
                            continue;
                        }
                        _ => {}
                    }
                }

                // --- Paragraph start (`<w:p>`) ---
                if ns == OoxmlNs::Word && local == "p" && cur_para.is_none() {
                    let is_toc = sdts.iter().any(|s| s.is_toc)
                        || fields.iter().any(|f| f.is_toc)
                        || simple_field_toc_depth.is_some();
                    let sub = in_subcontainer || !tables.is_empty();
                    let p = ParagraphState::new(cur_depth, is_toc, sub);
                    if is_empty {
                        finish_paragraph(
                            p,
                            &mut root_blocks,
                            &mut root_pending_merge,
                            &mut tables,
                            &mut para_ordinal,
                            story_ctx,
                        );
                    } else {
                        cur_para = Some(p);
                    }
                    continue;
                }

                // --- Inside a paragraph ---
                if cur_para.is_some() {
                    // Paragraph properties (`<w:pPr>`).
                    if ns == OoxmlNs::Word && cur_run.is_none() {
                        match local {
                            "pPr" if !is_empty => {
                                in_ppr = true;
                                continue;
                            }
                            "pStyle" if in_ppr => {
                                if let (Some(p), Some(v)) = (
                                    cur_para.as_mut(),
                                    attr_val(&attrs, OoxmlNs::Word, "val", true),
                                ) {
                                    p.style_id = Some(v.to_owned());
                                }
                                continue;
                            }
                            "outlineLvl" if in_ppr => {
                                if let (Some(p), Some(v)) = (
                                    cur_para.as_mut(),
                                    attr_val(&attrs, OoxmlNs::Word, "val", true)
                                        .and_then(|s| s.trim().parse::<u8>().ok()),
                                ) {
                                    p.direct_outline_lvl = Some(v.min(9));
                                }
                                continue;
                            }
                            "numPr" if in_ppr && !is_empty => {
                                in_ppr_num_pr = true;
                                cur_ppr_num = NumPr {
                                    num_id: None,
                                    ilvl: None,
                                };
                                continue;
                            }
                            "numId" if in_ppr_num_pr => {
                                if let Some(v) = attr_val(&attrs, OoxmlNs::Word, "val", true)
                                    .and_then(|s| s.trim().parse::<i64>().ok())
                                {
                                    cur_ppr_num.num_id = Some(v);
                                }
                                continue;
                            }
                            "ilvl" if in_ppr_num_pr => {
                                if let Some(v) = attr_val(&attrs, OoxmlNs::Word, "val", true)
                                    .and_then(|s| s.trim().parse::<u8>().ok())
                                {
                                    cur_ppr_num.ilvl = Some(v);
                                }
                                continue;
                            }
                            "rPr" if in_ppr && !is_empty => {
                                in_ppr_rpr = true;
                                continue;
                            }
                            "fldSimple" if !is_empty => {
                                let instr = attr_val(&attrs, OoxmlNs::Word, "instr", true)
                                    .unwrap_or_default();
                                if is_toc_instruction(instr) && simple_field_toc_depth.is_none() {
                                    simple_field_toc_depth = Some(cur_depth);
                                    if let Some(p) = cur_para.as_mut() {
                                        p.is_toc_context = true;
                                    }
                                }
                                continue;
                            }
                            "hyperlink" if !is_empty && cur_hyperlink.is_none() => {
                                let rid = attr_val(&attrs, OoxmlNs::Relationships, "id", false);
                                let url = rid
                                    .and_then(|id| part_rels.resolve_external_http_url(id))
                                    .map(str::to_owned);
                                let start_byte = cur_para.as_ref().map_or(0, |p| p.text.len());
                                cur_hyperlink = Some(HyperlinkState {
                                    depth: cur_depth,
                                    url,
                                    start_byte,
                                });
                                continue;
                            }
                            "r" if !is_empty => {
                                cur_run = Some(RunState {
                                    depth: cur_depth,
                                    ..RunState::default()
                                });
                                continue;
                            }
                            _ => {}
                        }
                    }

                    // --- Inside a run (`<w:r>`) ---
                    if let Some(run) = cur_run.as_mut() {
                        // Drawing / VML elements inside run
                        if let Some(dr) = cur_drawing.as_mut() {
                            match (ns, local) {
                                (OoxmlNs::WpDrawing, "inline") => {
                                    dr.placement = MediaPlacement::Inline;
                                }
                                (OoxmlNs::WpDrawing, "anchor") => {
                                    dr.placement = MediaPlacement::FloatingAnchor;
                                }
                                (OoxmlNs::WpDrawing, "docPr") => {
                                    if let Some(h) = attr_val(&attrs, OoxmlNs::None, "hidden", true)
                                        .and_then(parse_on_off_str)
                                    {
                                        dr.hidden = h;
                                    }
                                    if let Some(d) = attr_val(&attrs, OoxmlNs::None, "descr", true) {
                                        let t = d.trim();
                                        if !t.is_empty() {
                                            dr.alt_text = Some(t.to_owned());
                                        }
                                    }
                                    if let Some(t) = attr_val(&attrs, OoxmlNs::None, "title", true) {
                                        let tr = t.trim();
                                        if !tr.is_empty() {
                                            dr.title = Some(tr.to_owned());
                                        }
                                    }
                                    if !is_empty {
                                        dr.in_doc_pr = true;
                                    }
                                }
                                (OoxmlNs::Decorative, "decorative") if dr.in_doc_pr => {
                                    dr.decorative = parse_on_off_attr(&attrs, OoxmlNs::None, "val");
                                }
                                (OoxmlNs::DrawingMain, "graphicData") => {
                                    if let Some(uri) = attr_val(&attrs, OoxmlNs::None, "uri", true)
                                        && uri.to_ascii_lowercase().contains("/ole") {
                                            dr.is_ole = true;
                                        }
                                }
                                (OoxmlNs::DrawingMain, "blip") => {
                                    // Embedded picture only (`r:embed`); skip external `r:link` per v2.2 §3.3!
                                    if let Some(rid) =
                                        attr_val(&attrs, OoxmlNs::Relationships, "embed", false)
                                    {
                                        dr.embed_rid = Some(rid.to_owned());
                                    }
                                }
                                (OoxmlNs::Vml, "imagedata") => {
                                    if let Some(rid) =
                                        attr_val(&attrs, OoxmlNs::Relationships, "id", false)
                                            .or_else(|| attr_val(&attrs, OoxmlNs::None, "relid", true))
                                    {
                                        dr.embed_rid = Some(rid.to_owned());
                                    }
                                }
                                (_, "oleObj") => {
                                    dr.is_ole = true;
                                }
                                _ => {}
                            }
                            continue;
                        }

                        if ns == OoxmlNs::Word {
                            match local {
                                "rPr" if !is_empty => run.in_rpr = true,
                                "rStyle" if run.in_rpr => {
                                    if let Some(v) = attr_val(&attrs, OoxmlNs::Word, "val", true) {
                                        run.char_style_id = Some(v.to_owned());
                                    }
                                }
                                "vanish" if run.in_rpr => {
                                    run.direct_vanish =
                                        Some(parse_on_off_attr(&attrs, OoxmlNs::Word, "val"));
                                }
                                // `<w:webHidden/>` is intentionally KEPT visible in print/paged view per v2.2 §3.3!
                                "fldChar" => {
                                    if let Some(ft) =
                                        attr_val(&attrs, OoxmlNs::Word, "fldCharType", true)
                                    {
                                        match ft {
                                            "begin" => fields.push(FieldFrame {
                                                in_result: false,
                                                instr: String::new(),
                                                is_toc: false,
                                            }),
                                            "separate" => {
                                                if let Some(top) = fields.last_mut() {
                                                    top.in_result = true;
                                                    if is_toc_instruction(&top.instr) {
                                                        top.is_toc = true;
                                                        if let Some(p) = cur_para.as_mut() {
                                                            p.is_toc_context = true;
                                                        }
                                                    }
                                                }
                                            }
                                            "end" => {
                                                let _ = fields.pop();
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                "instrText" if !is_empty => {
                                    run.in_instr_text = true;
                                }
                                "t" if !is_empty => {
                                    run.in_t = true;
                                }
                                "tab" => {
                                    if is_run_visible(cur_para.as_ref(), run, story_ctx.styles, &fields)
                                        && let Some(p) = cur_para.as_mut() {
                                            p.text.push('\t');
                                        }
                                }
                                "br" | "cr" => {
                                    if is_run_visible(cur_para.as_ref(), run, story_ctx.styles, &fields)
                                        && let Some(p) = cur_para.as_mut() {
                                            p.text.push('\n');
                                        }
                                }
                                "noBreakHyphen" => {
                                    if is_run_visible(cur_para.as_ref(), run, story_ctx.styles, &fields)
                                        && let Some(p) = cur_para.as_mut() {
                                            p.text.push('-');
                                            p.has_non_formula_content = true;
                                        }
                                }
                                // `<w:softHyphen/>` ignored per v2.2 §3.3.
                                "footnoteReference" => {
                                    if is_run_visible(cur_para.as_ref(), run, story_ctx.styles, &fields)
                                        && let (Some(p), Some(id)) = (
                                            cur_para.as_mut(),
                                            attr_val(&attrs, OoxmlNs::Word, "id", true)
                                                .and_then(|s| s.trim().parse::<i64>().ok()),
                                        ) {
                                            p.footnote_refs.push(id);
                                        }
                                }
                                "endnoteReference" => {
                                    if is_run_visible(cur_para.as_ref(), run, story_ctx.styles, &fields)
                                        && let (Some(p), Some(id)) = (
                                            cur_para.as_mut(),
                                            attr_val(&attrs, OoxmlNs::Word, "id", true)
                                                .and_then(|s| s.trim().parse::<i64>().ok()),
                                        ) {
                                            p.endnote_refs.push(id);
                                        }
                                }
                                "drawing" | "pict" if !is_empty => {
                                    if is_run_visible(cur_para.as_ref(), run, story_ctx.styles, &fields)
                                    {
                                        cur_drawing = Some(DrawingState {
                                            depth: cur_depth,
                                            placement: if local == "pict" {
                                                MediaPlacement::Vml
                                            } else {
                                                MediaPlacement::Inline
                                            },
                                            hidden: false,
                                            decorative: false,
                                            is_ole: false,
                                            alt_text: None,
                                            title: None,
                                            embed_rid: None,
                                            in_doc_pr: false,
                                        });
                                    } else {
                                        skip_subtree_depth = Some(cur_depth);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) => {
                if capture.is_some() || ctx.is_skipping() || skip_subtree_depth.is_some() || !in_body
                {
                    continue;
                }
                if let Some(run) = cur_run.as_ref() {
                    if run.in_instr_text {
                        if let Some(s) = decode_text_event(&ev, part)?
                            && let Some(top) = fields.last_mut() {
                                top.instr.push_str(&s);
                            }
                    } else if run.in_t
                        && is_run_visible(cur_para.as_ref(), run, story_ctx.styles, &fields)
                        && let Some(s) = decode_text_event(&ev, part)?
                            && let Some(p) = cur_para.as_mut() {
                                if !s.trim().is_empty() {
                                    p.has_non_formula_content = true;
                                }
                                p.text.push_str(&s);
                            }
                }
            }
            Event::End(ref e) => {
                let ending_depth = ctx.depth();

                // Finish active raw capture if returning to its start depth.
                if let Some(cap) = capture.as_ref() {
                    let cap_depth = cap.depth;
                    let _ = ctx.on_end();
                    if ending_depth == cap_depth
                        && let Some(done) = capture.take() {
                            handle_raw_capture(
                                done.kind,
                                done.start_byte,
                                pos_before,
                                pos_after,
                                &done.active_xmlns,
                                done.is_floating,
                                xml,
                                part,
                                part_rels,
                                budget,
                                story_ctx,
                                cur_para.as_mut(),
                            )?;
                        }
                    continue;
                }

                let active = ctx.on_end();

                if let Some(skip_d) = skip_subtree_depth {
                    if ending_depth <= skip_d {
                        skip_subtree_depth = None;
                    }
                    continue;
                }

                if !active {
                    continue;
                }

                if let Some(bd) = body_depth
                    && ending_depth == bd {
                        in_body = false;
                        body_depth = None;
                        continue;
                    }

                if let Some(sf_d) = simple_field_toc_depth
                    && ending_depth == sf_d {
                        simple_field_toc_depth = None;
                    }

                let local_name = e.local_name();
                let local = local_name.as_ref();

                if let Some(sdt) = sdts.last_mut() {
                    if ending_depth == sdt.depth {
                        sdts.pop();
                        continue;
                    }
                    if sdt.in_pr && ns == OoxmlNs::Word && local == "sdtPr" {
                        sdt.in_pr = false;
                        continue;
                    }
                    if sdt.in_pr {
                        continue;
                    }
                }

                // Close drawing
                if let Some(dr) = cur_drawing.as_mut() {
                    if ns == OoxmlNs::WpDrawing && local == "docPr" {
                        dr.in_doc_pr = false;
                    }
                    if ending_depth == dr.depth
                        && let Some(done_dr) = cur_drawing.take() {
                            finalize_drawing(
                                done_dr,
                                part_rels,
                                cur_para.as_mut(),
                                in_subcontainer || !tables.is_empty(),
                                story_ctx,
                            )?;
                        }
                    continue;
                }

                // Close run
                if let Some(run) = cur_run.as_mut() {
                    if ending_depth == run.depth {
                        cur_run = None;
                        continue;
                    }
                    if ns == OoxmlNs::Word {
                        match local {
                            "rPr" => run.in_rpr = false,
                            "t" => run.in_t = false,
                            "instrText" => run.in_instr_text = false,
                            _ => {}
                        }
                    }
                    continue;
                }

                // Close hyperlink
                if let Some(hl) = cur_hyperlink.as_ref()
                    && ending_depth == hl.depth {
                        if let Some(done_hl) = cur_hyperlink.take()
                            && let (Some(url), Some(p)) = (done_hl.url, cur_para.as_mut()) {
                                let end_byte = p.text.len();
                                if end_byte > done_hl.start_byte {
                                    p.hyperlinks.push(WordHyperlink {
                                        text_range: (done_hl.start_byte, end_byte),
                                        url,
                                    });
                                }
                            }
                        continue;
                    }

                // Close paragraph or pPr
                if let Some(p) = cur_para.as_mut() {
                    if ending_depth == p.depth {
                        in_ppr = false;
                        in_ppr_rpr = false;
                        in_ppr_num_pr = false;
                        if let Some(done_p) = cur_para.take() {
                            finish_paragraph(
                                done_p,
                                &mut root_blocks,
                                &mut root_pending_merge,
                                &mut tables,
                                &mut para_ordinal,
                                story_ctx,
                            );
                        }
                        continue;
                    }
                    if ns == OoxmlNs::Word {
                        match local {
                            "numPr" if in_ppr_num_pr => {
                                in_ppr_num_pr = false;
                                p.direct_num_pr = Some(cur_ppr_num);
                            }
                            "rPr" if in_ppr_rpr => in_ppr_rpr = false,
                            "pPr" if in_ppr => {
                                in_ppr = false;
                                in_ppr_rpr = false;
                                in_ppr_num_pr = false;
                            }
                            _ => {}
                        }
                    }
                    continue;
                }

                // Close table / row / cell
                if let Some(t) = tables.last_mut() {
                    if ending_depth == t.depth {
                        if let Some(mut done_t) = tables.pop() {
                            if let Some(pm) = done_t.pending_merge_para.take() {
                                // Flush orphan cell merge if malformed XML closed table abruptly.
                                if let Some(cell) = done_t.cur_cell.as_mut() {
                                    emit_paragraph_into(
                                        pm,
                                        &mut cell.blocks,
                                        &mut para_ordinal,
                                        story_ctx,
                                    );
                                }
                            }
                            let resolved = finalize_table(
                                done_t.table_id,
                                done_t.declared_grid_cols,
                                None,
                                done_t.rows,
                            );
                            if let Some(parent_cell) =
                                tables.last_mut().and_then(|pt| pt.cur_cell.as_mut())
                            {
                                parent_cell.blocks.push(WordBlock::Table(resolved));
                            } else {
                                root_blocks.push(WordBlock::Table(resolved));
                            }
                        }
                        continue;
                    }
                    if ns == OoxmlNs::Word {
                        match local {
                            "tcPr" => t.in_tc_pr = false,
                            "tc" => {
                                // Flush pending paragraph merge within this cell before closing cell!
                                if let Some(pm) = t.pending_merge_para.take()
                                    && let Some(cell) = t.cur_cell.as_mut() {
                                        emit_paragraph_into(
                                            pm,
                                            &mut cell.blocks,
                                            &mut para_ordinal,
                                            story_ctx,
                                        );
                                    }
                                if let (Some(cell), Some(row)) =
                                    (t.cur_cell.take(), t.cur_row.as_mut())
                                {
                                    row.cells.push(cell);
                                }
                            }
                            "trPr" => t.in_tr_pr = false,
                            "tr" => {
                                if let Some(row) = t.cur_row.take() {
                                    t.rows.push(row);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    // Flush any trailing paragraph whose pilcrow was marked deleted at EOF.
    flush_pending_merge(
        &mut root_blocks,
        &mut root_pending_merge,
        &mut tables,
        &mut para_ordinal,
        story_ctx,
    );

    Ok(root_blocks)
}

#[allow(clippy::too_many_arguments)]
fn handle_raw_capture(
    kind: impl PartialEq + Copy + std::fmt::Debug,
    start_byte: usize,
    pos_before_end_tag: usize,
    pos_after_end_tag: usize,
    active_xmlns: &HashMap<String, String>,
    is_floating: bool,
    xml: &str,
    part: &str,
    part_rels: &PartRelationships,
    budget: &mut XmlBudget,
    story_ctx: &mut StoryContext<'_>,
    cur_para: Option<&mut ParagraphState>,
) -> Result<()> {
    // Dispatch via discriminant debug string cleanly without leaking private enum outside fn.
    let kind_name = format!("{kind:?}");
    match kind_name.as_str() {
        "TextBoxContent" => {
            if pos_before_end_tag >= start_byte && pos_before_end_tag <= xml.len() {
                let inner = &xml[start_byte..pos_before_end_tag];
                let wrapped = wrap_tbx_with_xmlns(inner, active_xmlns);
                let blocks = parse_story_blocks(
                    &wrapped,
                    part,
                    part_rels,
                    budget,
                    story_ctx,
                    false,
                    true,
                )?;
                if !blocks.is_empty()
                    && let Some(p) = cur_para {
                        p.text_boxes.push((blocks, is_floating));
                    }
            }
        }
        "DisplayMathPara" | "InlineOrStandaloneMath"
            if pos_after_end_tag >= start_byte && pos_after_end_tag <= xml.len() => {
                let raw_slice = &xml[start_byte..pos_after_end_tag];
                let standalone = make_standalone_omml(raw_slice, active_xmlns);
                let parsed = parse_omml_fragment(&standalone, part, budget)?;
                if let Some(p) = cur_para {
                    if kind_name == "DisplayMathPara" {
                        if let Some(occ_id) = story_ctx.alloc_formula_occurrence_id()? {
                            p.display_formulas.push(WordFormulaBlock {
                                occurrence_id: occ_id,
                                omml_xml: parsed.standalone_xml,
                                equation_count: parsed.equation_count,
                                linear_text: parsed.linear_text,
                                latex_equations: parsed.latex_equations,
                                label: None,
                                has_unsupported_construct: parsed.has_unsupported_construct,
                                unsupported_reason: parsed.unsupported_reason,
                                xml_byte_range: (start_byte, pos_after_end_tag),
                            });
                        }
                    } else if !parsed.linear_text.is_empty() {
                        // Inline `<m:oMath>` merges cleanly into paragraph text!
                        p.text.push_str(&parsed.linear_text);
                        p.has_non_formula_content = true;
                    }
                }
            }
        _ => {}
    }
    Ok(())
}

fn wrap_tbx_with_xmlns(inner: &str, active_xmlns: &HashMap<String, String>) -> String {
    let mut keys: Vec<&String> = active_xmlns.keys().collect();
    keys.sort();
    let mut decls = String::new();
    for k in keys {
        if let Some(uri) = active_xmlns.get(k) {
            if k.is_empty() {
                let _ = write!(decls, " xmlns=\"{uri}\"");
            } else {
                let _ = write!(decls, " xmlns:{k}=\"{uri}\"");
            }
        }
    }
    format!("<zgTbxWrap{decls}>{inner}</zgTbxWrap>")
}

fn finalize_drawing(
    dr: DrawingState,
    part_rels: &PartRelationships,
    cur_para: Option<&mut ParagraphState>,
    in_independent_container: bool,
    story_ctx: &mut StoryContext<'_>,
) -> Result<()> {
    if dr.is_ole {
        return Ok(());
    }
    let Some(rid) = dr.embed_rid else {
        return Ok(());
    };
    let Some(target_path) = part_rels.resolve_internal_id(&rid)? else {
        return Ok(());
    };
    let Some(p) = cur_para else {
        return Ok(());
    };
    let Some(occ_id) = story_ctx.alloc_image_occurrence_id()? else {
        return Ok(());
    };
    if !dr.hidden {
        story_ctx.register_media_part(&target_path);
    }
    let anchor = WordMediaAnchor {
        occurrence_id: occ_id,
        part_path: target_path,
        placement: dr.placement,
        hidden: dr.hidden,
        decorative: dr.decorative,
        alt_text: dr.alt_text,
        title: dr.title,
        para_byte_offset: p.text.len(),
        in_independent_container,
    };
    p.media.push(anchor);
    Ok(())
}

fn is_in_field_instruction(fields: &[FieldFrame]) -> bool {
    fields.iter().any(|f| !f.in_result)
}

fn is_run_visible(
    cur_para: Option<&ParagraphState>,
    run: &RunState,
    styles: &StyleSheet,
    fields: &[FieldFrame],
) -> bool {
    if is_in_field_instruction(fields) {
        return false;
    }
    let para_vanish = cur_para.map_or(styles.doc_default_vanish, |p| {
        styles.resolve_paragraph_style(p.style_id.as_deref()).vanish
    });
    let char_vanish = styles.resolve_character_vanish(run.char_style_id.as_deref());
    !StyleSheet::resolve_run_vanish(para_vanish, char_vanish, run.direct_vanish)
}

fn is_toc_instruction(instr: &str) -> bool {
    let first_word = instr.split_whitespace().next().unwrap_or("");
    first_word.eq_ignore_ascii_case("TOC")
}

fn finish_paragraph(
    para: ParagraphState,
    root_blocks: &mut Vec<WordBlock>,
    root_pending_merge: &mut Option<ParagraphState>,
    tables: &mut [TableFrame],
    para_ordinal: &mut u32,
    story_ctx: &mut StoryContext<'_>,
) {
    let (target_blocks, pending_slot) = if let Some(t) = tables.last_mut() {
        if let Some(cell) = t.cur_cell.as_mut() {
            (&mut cell.blocks, &mut t.pending_merge_para)
        } else {
            return;
        }
    } else {
        (root_blocks, root_pending_merge)
    };

    let combined = match pending_slot.take() {
        Some(mut prev) => {
            prev.merge_following(para);
            prev
        }
        None => para,
    };

    if combined.para_mark_deleted {
        *pending_slot = Some(combined);
    } else {
        emit_paragraph_into(combined, target_blocks, para_ordinal, story_ctx);
    }
}

fn flush_pending_merge(
    root_blocks: &mut Vec<WordBlock>,
    root_pending_merge: &mut Option<ParagraphState>,
    tables: &mut [TableFrame],
    para_ordinal: &mut u32,
    story_ctx: &mut StoryContext<'_>,
) {
    if let Some(t) = tables.last_mut() {
        if let (Some(pm), Some(cell)) = (t.pending_merge_para.take(), t.cur_cell.as_mut()) {
            emit_paragraph_into(pm, &mut cell.blocks, para_ordinal, story_ctx);
        }
    } else if let Some(pm) = root_pending_merge.take() {
        emit_paragraph_into(pm, root_blocks, para_ordinal, story_ctx);
    }
}

fn emit_paragraph_into(
    mut para: ParagraphState,
    out: &mut Vec<WordBlock>,
    para_ordinal: &mut u32,
    story_ctx: &mut StoryContext<'_>,
) {
    let eff_style = story_ctx
        .styles
        .resolve_paragraph_style(para.style_id.as_deref());
    let is_toc = para.is_toc_context || eff_style.is_toc;

    // Resolve numbering (direct numPr overrides style-inherited numPr; numId=0 explicitly cancels!).
    let effective_num_pr = match (eff_style.num_pr, para.direct_num_pr) {
        (None, None) => None,
        (Some(s), None) => Some(s),
        (None, Some(d)) => Some(d),
        (Some(s), Some(d)) => Some(NumPr {
            num_id: d.num_id.or(s.num_id),
            ilvl: d.ilvl.or(s.ilvl),
        }),
    };

    let (list_marker, list_level) = if let Some(np) = effective_num_pr {
        match np.num_id {
            Some(id) if id > 0 => {
                let ilvl = np.ilvl.unwrap_or(0);
                let marker = story_ctx.numbering_tracker.next_marker(
                    story_ctx.numbering_defs,
                    id,
                    ilvl,
                );
                (marker.filter(|m| !m.is_empty()), Some(ilvl))
            }
            _ => (None, None),
        }
    } else {
        (None, None)
    };

    // Detect equation label on display-formula paragraphs (e.g. `\t(1.2)` next to `<m:oMathPara>`).
    let trimmed_text = para.text.trim().to_owned();
    let formula_label = if !para.display_formulas.is_empty()
        && !trimmed_text.is_empty()
        && looks_like_formula_label(&trimmed_text)
    {
        Some(trimmed_text.clone())
    } else {
        None
    };

    // Emit paragraph if it has text (not consumed purely as a formula label), media, or note citations.
    let should_emit_para = (formula_label.is_none() && !trimmed_text.is_empty())
        || !para.media.is_empty()
        || !para.footnote_refs.is_empty()
        || !para.endnote_refs.is_empty();

    if should_emit_para {
        let heading_level = if para.in_subcontainer || is_toc || trimmed_text.is_empty() {
            None
        } else {
            StyleSheet::resolve_heading_level(&eff_style, para.direct_outline_lvl)
        };
        let ord = *para_ordinal;
        *para_ordinal = para_ordinal.saturating_add(1);
        out.push(WordBlock::Paragraph(WordParagraph {
            ordinal: ord,
            heading_level,
            is_toc,
            list_marker,
            list_level,
            text: para.text,
            hyperlinks: para.hyperlinks,
            media: para.media,
            footnote_refs: para.footnote_refs,
            endnote_refs: para.endnote_refs,
            in_subcontainer: para.in_subcontainer,
        }));
    }

    // Emit display formula blocks (attaching detected label if present).
    for mut f in para.display_formulas.drain(..) {
        if f.label.is_none() {
            f.label.clone_from(&formula_label);
        }
        out.push(WordBlock::Formula(f));
    }

    // Emit text boxes extracted from drawings/VML in this paragraph.
    for (tbx_blocks, is_floating) in para.text_boxes.drain(..) {
        out.push(WordBlock::TextBox {
            blocks: tbx_blocks,
            is_floating,
        });
    }
}

fn looks_like_formula_label(s: &str) -> bool {
    let t = s.trim();
    if t.len() > 24 {
        return false;
    }
    (t.starts_with('(') && t.ends_with(')')) || (t.starts_with('（') && t.ends_with('）'))
}
