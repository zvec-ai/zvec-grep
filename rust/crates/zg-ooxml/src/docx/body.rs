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

use crate::docx::math::{ParsedOmml, make_standalone_omml, parse_omml_fragment_with_context};
use crate::docx::numbering::{NumberingDefs, NumberingTracker};
use crate::docx::styles::{NumPr, StyleSheet};
use crate::docx::table::{RawTableCell, RawTableRow, VMerge, finalize_table};
use crate::docx::{
    MediaPlacement, WordBlock, WordFormulaBlock, WordHyperlink, WordMediaAnchor, WordNoteRef,
    WordParagraph,
};
use crate::error::{OoxmlError, Result};
use crate::limits::OoxmlLimits;
use crate::opc::rels::PartRelationships;
use crate::xml::{
    McAction, McSnapshot, OoxmlNs, XmlAttr, XmlBudget, XmlContext, attr_val, decode_text_event,
    new_ns_reader, next_resolved_event, parse_on_off_attr, parse_on_off_str, read_attrs,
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
    /// True when `<w:lastRenderedPageBreak/>` was observed in the main document body.
    pub has_cached_page_breaks: bool,
}

/// O(1) rollback checkpoint for deleted table rows (`<w:trPr>/<w:del/>`) so dropped rows never
/// leak numbering increments, media budgets, or table IDs into surviving content (D12 / D26).
#[derive(Debug, Clone, Copy)]
struct RowCheckpoint {
    numbering_mark: usize,
    next_table_id: u32,
    next_media_ordinal: u32,
    image_occ_count: usize,
    formula_occ_count: usize,
    table_cell_count: usize,
    diagnostics_len: usize,
    referenced_media_len: usize,
}

impl StoryContext<'_> {
    fn snapshot_row(&mut self) -> RowCheckpoint {
        let numbering_mark = self.numbering_tracker.begin_checkpoint();
        RowCheckpoint {
            numbering_mark,
            next_table_id: self.next_table_id,
            next_media_ordinal: self.next_media_ordinal,
            image_occ_count: self.image_occ_count,
            formula_occ_count: self.formula_occ_count,
            table_cell_count: self.table_cell_count,
            diagnostics_len: self.diagnostics.len(),
            referenced_media_len: self.referenced_media_order.len(),
        }
    }

    fn commit_row(&mut self, cp: RowCheckpoint) {
        self.numbering_tracker.commit_checkpoint(cp.numbering_mark);
    }

    fn restore_row(&mut self, cp: RowCheckpoint) {
        self.numbering_tracker
            .rollback_checkpoint(cp.numbering_mark);
        self.next_table_id = cp.next_table_id;
        self.next_media_ordinal = cp.next_media_ordinal;
        self.image_occ_count = cp.image_occ_count;
        self.formula_occ_count = cp.formula_occ_count;
        self.table_cell_count = cp.table_cell_count;
        self.diagnostics.truncate(cp.diagnostics_len);
        while self.referenced_media_order.len() > cp.referenced_media_len {
            if let Some(removed) = self.referenced_media_order.pop() {
                self.referenced_media_set.remove(&removed);
            }
        }
    }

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

    fn charge_table_cells(&mut self, count: usize) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        self.table_cell_count = self.table_cell_count.saturating_add(count);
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
    is_seq: bool,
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
    body_table_index: Option<u32>,
    cached_page: Option<u32>,
    declared_grid_cols: u32,
    rows: Vec<RawTableRow>,
    cur_row: Option<RawTableRow>,
    cur_row_checkpoint: Option<RowCheckpoint>,
    in_tr_pr: bool,
    cur_cell: Option<RawTableCell>,
    cell_depth: usize,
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

/// Pending `<m:oMath>` encountered in a paragraph; resolved at paragraph end either as a
/// standalone display formula block (D25) or spliced inline into paragraph text while preserving
/// exact event-order adjacency with hyperlinks, media, and note references (D13).
#[derive(Debug, Clone)]
struct PendingInlineMath {
    parsed: ParsedOmml,
    xml_byte_range: (usize, usize),
    insert_byte: usize,
    event_seq: u64,
}

/// Hyperlink span paired with monotonic paragraph event sequences for lossless inline-math splicing (D13).
#[derive(Debug, Clone)]
struct SequencedHyperlink {
    link: WordHyperlink,
    start_seq: u64,
    end_seq: u64,
}

/// Active paragraph builder state.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
struct ParagraphState {
    depth: usize,
    body_para_index: Option<u32>,
    body_para_end_index: Option<u32>,
    cached_page: Option<u32>,
    style_id: Option<String>,
    direct_outline_lvl: Option<u8>,
    direct_num_pr: Option<NumPr>,
    /// True if `<w:pPr>/<w:rPr>/<w:del/>` marks this paragraph's terminating pilcrow as deleted.
    para_mark_deleted: bool,
    in_subcontainer: bool,
    has_seq_field: bool,
    text: String,
    next_event_seq: u64,
    hyperlinks: Vec<SequencedHyperlink>,
    media: Vec<(WordMediaAnchor, u64)>,
    footnote_refs: Vec<(WordNoteRef, u64)>,
    endnote_refs: Vec<(WordNoteRef, u64)>,
    display_formulas: Vec<WordFormulaBlock>,
    inline_maths: Vec<PendingInlineMath>,
    text_boxes: Vec<(Vec<WordBlock>, bool)>,
    /// Track whether any non-whitespace visible text or inline content exists outside display formulas.
    has_non_formula_content: bool,
}

impl ParagraphState {
    const fn new(
        depth: usize,
        in_subcontainer: bool,
        body_para_index: Option<u32>,
        cached_page: Option<u32>,
    ) -> Self {
        Self {
            depth,
            body_para_index,
            body_para_end_index: body_para_index,
            cached_page,
            style_id: None,
            direct_outline_lvl: None,
            direct_num_pr: None,
            para_mark_deleted: false,
            in_subcontainer,
            has_seq_field: false,
            text: String::new(),
            next_event_seq: 0,
            hyperlinks: Vec::new(),
            media: Vec::new(),
            footnote_refs: Vec::new(),
            endnote_refs: Vec::new(),
            display_formulas: Vec::new(),
            inline_maths: Vec::new(),
            text_boxes: Vec::new(),
            has_non_formula_content: false,
        }
    }

    const fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.saturating_add(1);
        seq
    }

    /// Merge `next` paragraph into `self` when `self.para_mark_deleted` is true (per OOXML / v2.2 §3.3).
    fn merge_following(&mut self, next: Self) {
        let offset = self.text.len();
        let seq_offset = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.saturating_add(next.next_event_seq);
        self.text.push_str(&next.text);
        for mut sl in next.hyperlinks {
            sl.link.text_range.0 += offset;
            sl.link.text_range.1 += offset;
            sl.start_seq = sl.start_seq.saturating_add(seq_offset);
            sl.end_seq = sl.end_seq.saturating_add(seq_offset);
            self.hyperlinks.push(sl);
        }
        for (mut m, seq) in next.media {
            m.para_byte_offset += offset;
            self.media.push((m, seq.saturating_add(seq_offset)));
        }
        for (mut r, seq) in next.footnote_refs {
            r.para_byte_offset += offset;
            self.footnote_refs.push((r, seq.saturating_add(seq_offset)));
        }
        for (mut r, seq) in next.endnote_refs {
            r.para_byte_offset += offset;
            self.endnote_refs.push((r, seq.saturating_add(seq_offset)));
        }
        for mut m in next.inline_maths {
            m.insert_byte += offset;
            m.event_seq = m.event_seq.saturating_add(seq_offset);
            self.inline_maths.push(m);
        }
        self.display_formulas.extend(next.display_formulas);
        self.text_boxes.extend(next.text_boxes);
        self.has_non_formula_content |= next.has_non_formula_content;
        self.has_seq_field |= next.has_seq_field;
        if let Some(next_end) = next.body_para_end_index.or(next.body_para_index) {
            if self.body_para_index.is_none() {
                self.body_para_index = next.body_para_index;
            }
            self.body_para_end_index = Some(next_end);
        }
        if self.cached_page.is_none() {
            self.cached_page = next.cached_page;
        }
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
    start_seq: u64,
}

/// Captured raw byte subtree for OMML (`<m:oMathPara>` / `<m:oMath>`) and `<w:txbxContent>`.
#[derive(Debug)]
struct RawCapture {
    kind: CaptureKind,
    depth: usize,
    start_byte: usize,
    active_xmlns: HashMap<String, String>,
    mc_snapshot: McSnapshot,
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
pub fn parse_story_blocks(
    xml: &str,
    part: &str,
    part_rels: &PartRelationships,
    budget: &mut XmlBudget,
    story_ctx: &mut StoryContext<'_>,
    require_document_root: bool,
    in_subcontainer: bool,
) -> Result<Vec<WordBlock>> {
    parse_story_blocks_with_mc(
        xml,
        part,
        part_rels,
        budget,
        story_ctx,
        require_document_root,
        in_subcontainer,
        McSnapshot::default(),
    )
}

/// Stateful single-pass `WordprocessingML` story parser decomposing container, paragraph,
/// run, field, drawing, and table transitions into focused helpers (D26).
#[allow(clippy::struct_excessive_bools)]
struct StoryParser<'a, 'b> {
    xml: &'a str,
    part: &'a str,
    part_rels: &'a PartRelationships,
    budget: &'a mut XmlBudget,
    story_ctx: &'a mut StoryContext<'b>,
    require_document_root: bool,
    in_subcontainer: bool,
    seen_root: bool,
    in_body: bool,
    body_depth: Option<usize>,
    root_blocks: Vec<WordBlock>,
    root_pending_merge: Option<ParagraphState>,
    para_ordinal: u32,
    next_body_para_index: u32,
    next_body_table_index: u32,
    cached_page: u32,
    has_last_rendered_page_break: bool,
    tables: Vec<TableFrame>,
    sdts: Vec<SdtFrame>,
    fields: Vec<FieldFrame>,
    simple_field_toc_depth: Option<usize>,
    simple_field_seq_depth: Option<usize>,
    skip_subtree_depth: Option<usize>,
    cur_para: Option<ParagraphState>,
    in_ppr: bool,
    in_ppr_rpr: bool,
    in_ppr_num_pr: bool,
    cur_ppr_num: NumPr,
    cur_run: Option<RunState>,
    cur_hyperlink: Option<HyperlinkState>,
    cur_drawing: Option<DrawingState>,
    capture: Option<RawCapture>,
}

impl<'a, 'b> StoryParser<'a, 'b> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        xml: &'a str,
        part: &'a str,
        part_rels: &'a PartRelationships,
        budget: &'a mut XmlBudget,
        story_ctx: &'a mut StoryContext<'b>,
        require_document_root: bool,
        in_subcontainer: bool,
    ) -> Self {
        Self {
            xml,
            part,
            part_rels,
            budget,
            story_ctx,
            require_document_root,
            in_subcontainer,
            seen_root: false,
            in_body: !require_document_root,
            body_depth: None,
            root_blocks: Vec::new(),
            root_pending_merge: None,
            para_ordinal: 0,
            next_body_para_index: 1,
            next_body_table_index: 1,
            cached_page: 1,
            has_last_rendered_page_break: false,
            tables: Vec::new(),
            sdts: Vec::new(),
            fields: Vec::new(),
            simple_field_toc_depth: None,
            simple_field_seq_depth: None,
            skip_subtree_depth: None,
            cur_para: None,
            in_ppr: false,
            in_ppr_rpr: false,
            in_ppr_num_pr: false,
            cur_ppr_num: NumPr {
                num_id: None,
                ilvl: None,
            },
            cur_run: None,
            cur_hyperlink: None,
            cur_drawing: None,
            capture: None,
        }
    }

    fn run(mut self, initial_mc: McSnapshot) -> Result<Vec<WordBlock>> {
        let mut reader = new_ns_reader(self.xml);
        let mut ctx = XmlContext::with_mc_snapshot(initial_mc);

        loop {
            let pos_before = usize::try_from(reader.buffer_position()).unwrap_or(0);
            let (ns, ev) = next_resolved_event(&mut reader, self.part, self.budget)?;
            let pos_after = usize::try_from(reader.buffer_position()).unwrap_or(0);

            match ev {
                Event::Start(ref e) | Event::Empty(ref e) => {
                    let is_empty = matches!(ev, Event::Empty(_));
                    self.on_start_or_empty(
                        &reader, &mut ctx, ns, e, is_empty, pos_before, pos_after,
                    )?;
                }
                Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) => {
                    self.on_text_event(&ctx, &ev)?;
                }
                Event::End(ref e) => {
                    self.on_end_event(&mut ctx, ns, e, pos_before, pos_after)?;
                }
                Event::Eof => break,
                _ => {}
            }
        }

        // Main document XML MUST contain a `<w:document>` root (closes D24 empty main XML gap).
        if self.require_document_root && !self.seen_root {
            return Err(OoxmlError::XmlError {
                part: self.part.to_owned(),
                detail: "empty main document XML part (missing <w:document> root)".to_owned(),
            });
        }

        // Release any unclosed row checkpoints cleanly on malformed XML before flushing.
        for t in self.tables.iter_mut().rev() {
            if let Some(cp) = t.cur_row_checkpoint.take() {
                if t.cur_row.as_ref().is_some_and(|r| r.is_deleted) {
                    self.story_ctx.restore_row(cp);
                } else {
                    self.story_ctx.commit_row(cp);
                }
            }
        }

        // Flush any trailing paragraph whose pilcrow was marked deleted at EOF.
        flush_pending_merge(
            &mut self.root_blocks,
            &mut self.root_pending_merge,
            &mut self.tables,
            &mut self.para_ordinal,
            self.story_ctx,
        )?;

        if self.require_document_root {
            if self.has_last_rendered_page_break {
                self.story_ctx.has_cached_page_breaks = true;
            } else {
                clear_cached_pages(&mut self.root_blocks);
            }
        }

        Ok(self.root_blocks)
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn on_start_or_empty(
        &mut self,
        reader: &quick_xml::NsReader<&[u8]>,
        ctx: &mut XmlContext,
        ns: OoxmlNs,
        e: &quick_xml::events::BytesStart<'_>,
        is_empty: bool,
        pos_before: usize,
        pos_after: usize,
    ) -> Result<()> {
        // When capturing raw XML (`oMathPara`, `oMath`, or `txbxContent`), only track depth & budget.
        if self.capture.is_some() {
            let _ = ctx.on_element(reader, e, is_empty, self.part, self.budget)?;
            return Ok(());
        }

        // Snapshot ancestor xmlns + MC BEFORE entering element in case we start a raw capture.
        let parent_capture_env = if is_empty {
            None
        } else {
            let local_raw = e.local_name();
            let local_s = local_raw.as_ref();
            if local_s == "oMathPara" || local_s == "oMath" || local_s == "txbxContent" {
                Some((ctx.active_xmlns(), ctx.mc_snapshot()))
            } else {
                None
            }
        };

        let action = ctx.on_element(reader, e, is_empty, self.part, self.budget)?;
        let cur_depth = if is_empty {
            ctx.depth() + 1
        } else {
            ctx.depth()
        };
        if action != McAction::Process || self.skip_subtree_depth.is_some() {
            return Ok(());
        }

        let local_name = e.local_name();
        let local = local_name.as_ref();

        if self.require_document_root && !self.seen_root {
            self.seen_root = true;
            if ns != OoxmlNs::Word || local != "document" {
                return Err(OoxmlError::UnsupportedContentType(format!(
                    "main XML root in '{}' is not WordprocessingML <w:document>",
                    self.part
                )));
            }
            return Ok(());
        }

        if self.require_document_root && !self.in_body {
            if ns == OoxmlNs::Word && local == "body" && !is_empty {
                self.in_body = true;
                self.body_depth = Some(cur_depth);
            }
            return Ok(());
        }

        if self.try_start_capture(
            ctx,
            ns,
            local,
            is_empty,
            cur_depth,
            pos_before,
            pos_after,
            parent_capture_env,
        ) {
            return Ok(());
        }

        if self.try_handle_effective_skip(ns, local, is_empty, cur_depth) {
            return Ok(());
        }

        let attrs = read_attrs(reader, e, self.part, self.budget)?;

        if self.try_handle_sdt_start(ns, local, is_empty, cur_depth, &attrs) {
            return Ok(());
        }

        if ns == OoxmlNs::Word
            && self.cur_para.is_none()
            && self.handle_table_start(local, is_empty, cur_depth, &attrs)?
        {
            return Ok(());
        }

        if ns == OoxmlNs::Word && local == "p" && self.cur_para.is_none() {
            let sub = self.in_subcontainer || !self.tables.is_empty();
            let is_direct_body_para = self.require_document_root
                && self.body_depth.is_some_and(|d| cur_depth == d + 1)
                && self.tables.is_empty()
                && self.sdts.is_empty();
            let body_para_index = if is_direct_body_para {
                let idx = self.next_body_para_index;
                self.next_body_para_index = self.next_body_para_index.saturating_add(1);
                Some(idx)
            } else {
                None
            };
            let cached_page = self.require_document_root.then_some(self.cached_page);
            let p = ParagraphState::new(cur_depth, sub, body_para_index, cached_page);
            if is_empty {
                finish_paragraph(
                    p,
                    &mut self.root_blocks,
                    &mut self.root_pending_merge,
                    &mut self.tables,
                    &mut self.para_ordinal,
                    self.story_ctx,
                )?;
            } else {
                self.cur_para = Some(p);
            }
            return Ok(());
        }

        if self.cur_para.is_some() {
            if ns == OoxmlNs::Word
                && self.cur_run.is_none()
                && self.handle_paragraph_child_start(local, is_empty, cur_depth, &attrs)
            {
                return Ok(());
            }
            if self.cur_run.is_some() {
                self.handle_run_child_start(ns, local, is_empty, cur_depth, &attrs);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn try_start_capture(
        &mut self,
        ctx: &XmlContext,
        ns: OoxmlNs,
        local: &str,
        is_empty: bool,
        cur_depth: usize,
        pos_before: usize,
        pos_after: usize,
        parent_capture_env: Option<(HashMap<String, String>, McSnapshot)>,
    ) -> bool {
        if ns == OoxmlNs::Math && (local == "oMathPara" || local == "oMath") {
            if !is_empty
                && !is_in_field_instruction(&self.fields)
                && !is_in_dynamic_toc(&self.fields, &self.sdts, self.simple_field_toc_depth)
            {
                let (active_xmlns, mc_snapshot) =
                    parent_capture_env.unwrap_or_else(|| (ctx.active_xmlns(), ctx.mc_snapshot()));
                self.capture = Some(RawCapture {
                    kind: if local == "oMathPara" {
                        CaptureKind::DisplayMathPara
                    } else {
                        CaptureKind::InlineOrStandaloneMath
                    },
                    depth: cur_depth,
                    start_byte: pos_before,
                    active_xmlns,
                    mc_snapshot,
                    is_floating: false,
                });
            } else if !is_empty {
                self.skip_subtree_depth = Some(cur_depth);
            }
            return true;
        }

        if ns == OoxmlNs::Word && local == "txbxContent" {
            if !is_empty
                && !self
                    .cur_drawing
                    .as_ref()
                    .is_some_and(|d| d.hidden || d.is_ole)
                && !is_in_field_instruction(&self.fields)
                && !is_in_dynamic_toc(&self.fields, &self.sdts, self.simple_field_toc_depth)
            {
                let is_floating = self
                    .cur_drawing
                    .as_ref()
                    .is_some_and(|d| d.placement == MediaPlacement::FloatingAnchor);
                self.capture = Some(RawCapture {
                    kind: CaptureKind::TextBoxContent,
                    depth: cur_depth,
                    start_byte: pos_after,
                    active_xmlns: ctx.active_xmlns(),
                    mc_snapshot: ctx.mc_snapshot(),
                    is_floating,
                });
            } else if !is_empty {
                self.skip_subtree_depth = Some(cur_depth);
            }
            return true;
        }
        false
    }

    /// Step 2 of the effective-view pipeline: distinguish property deletion markers
    /// (`pPr/rPr/del`, `trPr/del`) from content revision deletions (`w:del`, `w:moveFrom`),
    /// property history (`*PrChange`), OLE (`w:object`, `o:OLEObject`), ruby phonetic guide (`w:rt`),
    /// and field metadata (`w:fldData`, `w:ffData`).
    fn try_handle_effective_skip(
        &mut self,
        ns: OoxmlNs,
        local: &str,
        is_empty: bool,
        cur_depth: usize,
    ) -> bool {
        if ns == OoxmlNs::Word {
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
                    | "delText"
            ) {
                if !is_empty {
                    self.skip_subtree_depth = Some(cur_depth);
                }
                return true;
            }

            if local == "del" {
                if self.in_ppr_rpr {
                    if let Some(p) = self.cur_para.as_mut() {
                        p.para_mark_deleted = true;
                    }
                } else if self.tables.last().is_some_and(|t| t.in_tr_pr)
                    && let Some(row) = self.tables.last_mut().and_then(|t| t.cur_row.as_mut())
                {
                    row.is_deleted = true;
                }
                if !is_empty {
                    self.skip_subtree_depth = Some(cur_depth);
                }
                return true;
            }
        }

        if ns == OoxmlNs::Office && local == "OLEObject" {
            if !is_empty {
                self.skip_subtree_depth = Some(cur_depth);
            }
            return true;
        }
        false
    }

    fn try_handle_sdt_start(
        &mut self,
        ns: OoxmlNs,
        local: &str,
        is_empty: bool,
        cur_depth: usize,
        attrs: &[XmlAttr],
    ) -> bool {
        if ns == OoxmlNs::Word && local == "sdt" && !is_empty {
            self.sdts.push(SdtFrame {
                depth: cur_depth,
                in_pr: false,
                is_toc: false,
            });
            return true;
        }
        if let Some(sdt) = self.sdts.last_mut() {
            if ns == OoxmlNs::Word && local == "sdtPr" && !is_empty {
                sdt.in_pr = true;
                return true;
            }
            if sdt.in_pr {
                if ns == OoxmlNs::Word
                    && local == "docPartGallery"
                    && let Some(val) = attr_val(attrs, OoxmlNs::Word, "val", true)
                    && val.trim().eq_ignore_ascii_case("Table of Contents")
                {
                    sdt.is_toc = true;
                }
                return true;
            }
        }
        false
    }

    #[allow(clippy::too_many_lines)]
    fn handle_table_start(
        &mut self,
        local: &str,
        is_empty: bool,
        cur_depth: usize,
        attrs: &[XmlAttr],
    ) -> Result<bool> {
        match local {
            "tbl" if !is_empty => {
                flush_pending_merge(
                    &mut self.root_blocks,
                    &mut self.root_pending_merge,
                    &mut self.tables,
                    &mut self.para_ordinal,
                    self.story_ctx,
                )?;
                let tid = self.story_ctx.next_table_id;
                self.story_ctx.next_table_id = self.story_ctx.next_table_id.saturating_add(1);
                let is_direct_body_table = self.require_document_root
                    && self.body_depth.is_some_and(|d| cur_depth == d + 1)
                    && self.tables.is_empty()
                    && self.sdts.is_empty();
                let body_table_index = if is_direct_body_table {
                    let idx = self.next_body_table_index;
                    self.next_body_table_index = self.next_body_table_index.saturating_add(1);
                    Some(idx)
                } else {
                    None
                };
                let cached_page = self.require_document_root.then_some(self.cached_page);
                self.tables.push(TableFrame {
                    depth: cur_depth,
                    table_id: tid,
                    body_table_index,
                    cached_page,
                    declared_grid_cols: 0,
                    rows: Vec::new(),
                    cur_row: None,
                    cur_row_checkpoint: None,
                    in_tr_pr: false,
                    cur_cell: None,
                    cell_depth: 0,
                    in_tc_pr: false,
                    pending_merge_para: None,
                });
                Ok(true)
            }
            "gridCol" if self.tables.last().is_some_and(|t| t.cur_row.is_none()) => {
                if let Some(t) = self.tables.last_mut() {
                    t.declared_grid_cols = t.declared_grid_cols.saturating_add(1);
                }
                Ok(true)
            }
            "tr" if self.tables.last().is_some_and(|t| t.cur_row.is_none()) && !is_empty => {
                let cp = self.story_ctx.snapshot_row();
                if let Some(t) = self.tables.last_mut() {
                    t.cur_row_checkpoint = Some(cp);
                    t.cur_row = Some(RawTableRow {
                        is_header: false,
                        is_deleted: false,
                        grid_before: 0,
                        grid_after: 0,
                        cells: Vec::new(),
                    });
                }
                Ok(true)
            }
            "trPr" if self.tables.last().is_some_and(|t| t.cur_row.is_some()) && !is_empty => {
                if let Some(t) = self.tables.last_mut() {
                    t.in_tr_pr = true;
                }
                Ok(true)
            }
            "tblHeader" if self.tables.last().is_some_and(|t| t.in_tr_pr) => {
                if let Some(row) = self.tables.last_mut().and_then(|t| t.cur_row.as_mut()) {
                    row.is_header = parse_on_off_attr(attrs, OoxmlNs::Word, "val");
                }
                Ok(true)
            }
            "gridBefore" if self.tables.last().is_some_and(|t| t.in_tr_pr) => {
                if let (Some(row), Some(v)) = (
                    self.tables.last_mut().and_then(|t| t.cur_row.as_mut()),
                    attr_val(attrs, OoxmlNs::Word, "val", true)
                        .and_then(|s| s.trim().parse::<u32>().ok()),
                ) {
                    let delta = v.saturating_sub(row.grid_before);
                    if !row.is_deleted {
                        self.story_ctx
                            .charge_table_cells(usize::try_from(delta).unwrap_or(usize::MAX))?;
                    }
                    row.grid_before = v;
                }
                Ok(true)
            }
            "gridAfter" if self.tables.last().is_some_and(|t| t.in_tr_pr) => {
                if let (Some(row), Some(v)) = (
                    self.tables.last_mut().and_then(|t| t.cur_row.as_mut()),
                    attr_val(attrs, OoxmlNs::Word, "val", true)
                        .and_then(|s| s.trim().parse::<u32>().ok()),
                ) {
                    let delta = v.saturating_sub(row.grid_after);
                    if !row.is_deleted {
                        self.story_ctx
                            .charge_table_cells(usize::try_from(delta).unwrap_or(usize::MAX))?;
                    }
                    row.grid_after = v;
                }
                Ok(true)
            }
            "tc" if self
                .tables
                .last()
                .is_some_and(|t| t.cur_row.is_some() && t.cur_cell.is_none())
                && !is_empty =>
            {
                if self
                    .tables
                    .last()
                    .and_then(|t| t.cur_row.as_ref())
                    .is_some_and(|r| r.is_deleted)
                {
                    self.skip_subtree_depth = Some(cur_depth);
                    return Ok(true);
                }
                self.story_ctx.charge_table_cells(1)?;
                if let Some(t) = self.tables.last_mut() {
                    t.cell_depth = cur_depth;
                    t.cur_cell = Some(RawTableCell {
                        grid_span: 1,
                        v_merge: None,
                        blocks: Vec::new(),
                    });
                }
                Ok(true)
            }
            "tcPr" if self.tables.last().is_some_and(|t| t.cur_cell.is_some()) && !is_empty => {
                if let Some(t) = self.tables.last_mut() {
                    t.in_tc_pr = true;
                }
                Ok(true)
            }
            "gridSpan" if self.tables.last().is_some_and(|t| t.in_tc_pr) => {
                if let (Some(cell), Some(v)) = (
                    self.tables.last_mut().and_then(|t| t.cur_cell.as_mut()),
                    attr_val(attrs, OoxmlNs::Word, "val", true)
                        .and_then(|s| s.trim().parse::<u32>().ok()),
                ) {
                    let effective = v.max(1);
                    let delta = effective.saturating_sub(cell.grid_span);
                    self.story_ctx
                        .charge_table_cells(usize::try_from(delta).unwrap_or(usize::MAX))?;
                    cell.grid_span = effective;
                }
                Ok(true)
            }
            "vMerge" if self.tables.last().is_some_and(|t| t.in_tc_pr) => {
                if let Some(cell) = self.tables.last_mut().and_then(|t| t.cur_cell.as_mut()) {
                    let vm = match attr_val(attrs, OoxmlNs::Word, "val", true) {
                        Some("restart") => VMerge::Restart,
                        _ => VMerge::Continue,
                    };
                    cell.v_merge = Some(vm);
                }
                Ok(true)
            }
            "cellDel" if self.tables.last().is_some_and(|t| t.in_tc_pr) => {
                // The revision marker is in tcPr. Skip the rest of the owning tc
                // before any of its paragraphs, nested tables or media are parsed.
                if let Some(t) = self.tables.last_mut() {
                    self.skip_subtree_depth = Some(t.cell_depth);
                    t.in_tc_pr = false;
                    t.cur_cell = None;
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn handle_paragraph_child_start(
        &mut self,
        local: &str,
        is_empty: bool,
        cur_depth: usize,
        attrs: &[XmlAttr],
    ) -> bool {
        match local {
            "pPr" if !is_empty => {
                self.in_ppr = true;
                true
            }
            "pStyle" if self.in_ppr => {
                if let (Some(p), Some(v)) = (
                    self.cur_para.as_mut(),
                    attr_val(attrs, OoxmlNs::Word, "val", true),
                ) {
                    p.style_id = Some(v.to_owned());
                }
                true
            }
            "outlineLvl" if self.in_ppr => {
                if let (Some(p), Some(v)) = (
                    self.cur_para.as_mut(),
                    attr_val(attrs, OoxmlNs::Word, "val", true)
                        .and_then(|s| s.trim().parse::<u8>().ok()),
                ) {
                    p.direct_outline_lvl = Some(v.min(9));
                }
                true
            }
            "numPr" if self.in_ppr && !is_empty => {
                self.in_ppr_num_pr = true;
                self.cur_ppr_num = NumPr {
                    num_id: None,
                    ilvl: None,
                };
                true
            }
            "numId" if self.in_ppr_num_pr => {
                if let Some(v) = attr_val(attrs, OoxmlNs::Word, "val", true)
                    .and_then(|s| s.trim().parse::<i64>().ok())
                {
                    self.cur_ppr_num.num_id = Some(v);
                }
                true
            }
            "ilvl" if self.in_ppr_num_pr => {
                if let Some(v) = attr_val(attrs, OoxmlNs::Word, "val", true)
                    .and_then(|s| s.trim().parse::<u8>().ok())
                {
                    self.cur_ppr_num.ilvl = Some(v);
                }
                true
            }
            "rPr" if self.in_ppr && !is_empty => {
                self.in_ppr_rpr = true;
                true
            }
            "fldSimple" if !is_empty => {
                let instr = attr_val(attrs, OoxmlNs::Word, "instr", true).unwrap_or_default();
                if is_toc_instruction(instr) && self.simple_field_toc_depth.is_none() {
                    self.simple_field_toc_depth = Some(cur_depth);
                }
                if is_seq_instruction(instr) && self.simple_field_seq_depth.is_none() {
                    self.simple_field_seq_depth = Some(cur_depth);
                }
                true
            }
            "hyperlink" if !is_empty && self.cur_hyperlink.is_none() => {
                let rid = attr_val(attrs, OoxmlNs::Relationships, "id", false);
                let url = rid
                    .and_then(|id| self.part_rels.resolve_external_http_url(id))
                    .map(str::to_owned);
                let (start_byte, start_seq) = self
                    .cur_para
                    .as_mut()
                    .map_or((0, 0), |p| (p.text.len(), p.alloc_seq()));
                self.cur_hyperlink = Some(HyperlinkState {
                    depth: cur_depth,
                    url,
                    start_byte,
                    start_seq,
                });
                true
            }
            "r" if !is_empty => {
                self.cur_run = Some(RunState {
                    depth: cur_depth,
                    ..RunState::default()
                });
                true
            }
            _ => false,
        }
    }

    fn handle_drawing_child_start(
        dr: &mut DrawingState,
        ns: OoxmlNs,
        local: &str,
        is_empty: bool,
        attrs: &[XmlAttr],
    ) {
        match (ns, local) {
            (OoxmlNs::WpDrawing, "inline") => {
                dr.placement = MediaPlacement::Inline;
            }
            (OoxmlNs::WpDrawing, "anchor") => {
                dr.placement = MediaPlacement::FloatingAnchor;
            }
            (OoxmlNs::WpDrawing, "docPr") => {
                if let Some(h) =
                    attr_val(attrs, OoxmlNs::None, "hidden", true).and_then(parse_on_off_str)
                {
                    dr.hidden = h;
                }
                if let Some(d) = attr_val(attrs, OoxmlNs::None, "descr", true) {
                    let t = d.trim();
                    if !t.is_empty() {
                        dr.alt_text = Some(t.to_owned());
                    }
                }
                if let Some(t) = attr_val(attrs, OoxmlNs::None, "title", true) {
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
                dr.decorative = parse_on_off_attr(attrs, OoxmlNs::None, "val");
            }
            (OoxmlNs::DrawingMain, "graphicData") => {
                if let Some(uri) = attr_val(attrs, OoxmlNs::None, "uri", true)
                    && uri.to_ascii_lowercase().contains("/ole")
                {
                    dr.is_ole = true;
                }
            }
            (OoxmlNs::DrawingMain, "blip") => {
                if let Some(rid) = attr_val(attrs, OoxmlNs::Relationships, "embed", false) {
                    dr.embed_rid = Some(rid.to_owned());
                }
            }
            (OoxmlNs::Vml, "imagedata") => {
                if let Some(rid) = attr_val(attrs, OoxmlNs::Relationships, "id", false)
                    .or_else(|| attr_val(attrs, OoxmlNs::None, "relid", true))
                {
                    dr.embed_rid = Some(rid.to_owned());
                }
            }
            (_, "oleObj") => {
                dr.is_ole = true;
            }
            _ => {}
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_run_child_start(
        &mut self,
        ns: OoxmlNs,
        local: &str,
        is_empty: bool,
        cur_depth: usize,
        attrs: &[XmlAttr],
    ) {
        if let Some(dr) = self.cur_drawing.as_mut() {
            Self::handle_drawing_child_start(dr, ns, local, is_empty, attrs);
            return;
        }
        if ns != OoxmlNs::Word {
            return;
        }
        let Some(run) = self.cur_run.as_mut() else {
            return;
        };

        let run_visible = |cur_para: Option<&ParagraphState>,
                           run: &RunState,
                           styles: &StyleSheet,
                           fields: &[FieldFrame],
                           sdts: &[SdtFrame],
                           simple_field_toc_depth: Option<usize>| {
            is_run_visible(cur_para, run, styles, fields, sdts, simple_field_toc_depth)
        };

        match local {
            "rPr" if !is_empty => run.in_rpr = true,
            "rStyle" if run.in_rpr => {
                if let Some(v) = attr_val(attrs, OoxmlNs::Word, "val", true) {
                    run.char_style_id = Some(v.to_owned());
                }
            }
            "vanish" if run.in_rpr => {
                run.direct_vanish = Some(parse_on_off_attr(attrs, OoxmlNs::Word, "val"));
            }
            // `<w:webHidden/>` is intentionally KEPT visible in print/paged view per v2.2 §3.3!
            "fldChar" => {
                if let Some(ft) = attr_val(attrs, OoxmlNs::Word, "fldCharType", true) {
                    match ft {
                        "begin" => self.fields.push(FieldFrame {
                            in_result: false,
                            instr: String::new(),
                            is_toc: false,
                            is_seq: false,
                        }),
                        "separate" => {
                            if let Some(top) = self.fields.last_mut() {
                                top.in_result = true;
                                if is_toc_instruction(&top.instr) {
                                    top.is_toc = true;
                                }
                                if is_seq_instruction(&top.instr) {
                                    top.is_seq = true;
                                }
                            }
                        }
                        "end" => {
                            let _ = self.fields.pop();
                        }
                        _ => {}
                    }
                }
            }
            "instrText" if !is_empty => run.in_instr_text = true,
            "t" if !is_empty => run.in_t = true,
            "tab" => {
                if run_visible(
                    self.cur_para.as_ref(),
                    run,
                    self.story_ctx.styles,
                    &self.fields,
                    &self.sdts,
                    self.simple_field_toc_depth,
                ) && let Some(p) = self.cur_para.as_mut()
                {
                    p.text.push('\t');
                }
            }
            "lastRenderedPageBreak" => {
                if self.require_document_root {
                    self.has_last_rendered_page_break = true;
                    self.cached_page = self.cached_page.saturating_add(1);
                    if let Some(p) = self.cur_para.as_mut()
                        && p.text.trim().is_empty()
                        && !p.has_non_formula_content
                    {
                        p.cached_page = Some(self.cached_page);
                    }
                }
            }
            "br" => {
                if run_visible(
                    self.cur_para.as_ref(),
                    run,
                    self.story_ctx.styles,
                    &self.fields,
                    &self.sdts,
                    self.simple_field_toc_depth,
                ) && let Some(p) = self.cur_para.as_mut()
                {
                    let br_type = attr_val(attrs, OoxmlNs::Word, "type", true);
                    if matches!(br_type, Some("page" | "column")) {
                        p.text.push('\u{000C}');
                    } else {
                        p.text.push('\n');
                    }
                }
            }
            "cr" => {
                if run_visible(
                    self.cur_para.as_ref(),
                    run,
                    self.story_ctx.styles,
                    &self.fields,
                    &self.sdts,
                    self.simple_field_toc_depth,
                ) && let Some(p) = self.cur_para.as_mut()
                {
                    p.text.push('\n');
                }
            }
            "noBreakHyphen" => {
                if run_visible(
                    self.cur_para.as_ref(),
                    run,
                    self.story_ctx.styles,
                    &self.fields,
                    &self.sdts,
                    self.simple_field_toc_depth,
                ) && let Some(p) = self.cur_para.as_mut()
                {
                    p.text.push('-');
                    p.has_non_formula_content = true;
                }
            }
            // `<w:softHyphen/>` ignored per v2.2 §3.3.
            "footnoteReference" => {
                if run_visible(
                    self.cur_para.as_ref(),
                    run,
                    self.story_ctx.styles,
                    &self.fields,
                    &self.sdts,
                    self.simple_field_toc_depth,
                ) && let (Some(p), Some(id)) = (
                    self.cur_para.as_mut(),
                    attr_val(attrs, OoxmlNs::Word, "id", true)
                        .and_then(|s| s.trim().parse::<i64>().ok()),
                ) {
                    let para_byte_offset = p.text.len();
                    let seq = p.alloc_seq();
                    p.footnote_refs.push((
                        WordNoteRef {
                            id,
                            para_byte_offset,
                        },
                        seq,
                    ));
                }
            }
            "endnoteReference" => {
                if run_visible(
                    self.cur_para.as_ref(),
                    run,
                    self.story_ctx.styles,
                    &self.fields,
                    &self.sdts,
                    self.simple_field_toc_depth,
                ) && let (Some(p), Some(id)) = (
                    self.cur_para.as_mut(),
                    attr_val(attrs, OoxmlNs::Word, "id", true)
                        .and_then(|s| s.trim().parse::<i64>().ok()),
                ) {
                    let para_byte_offset = p.text.len();
                    let seq = p.alloc_seq();
                    p.endnote_refs.push((
                        WordNoteRef {
                            id,
                            para_byte_offset,
                        },
                        seq,
                    ));
                }
            }
            "drawing" | "pict" if !is_empty => {
                if run_visible(
                    self.cur_para.as_ref(),
                    run,
                    self.story_ctx.styles,
                    &self.fields,
                    &self.sdts,
                    self.simple_field_toc_depth,
                ) {
                    self.cur_drawing = Some(DrawingState {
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
                    self.skip_subtree_depth = Some(cur_depth);
                }
            }
            _ => {}
        }
    }

    fn on_text_event(&mut self, ctx: &XmlContext, ev: &Event<'_>) -> Result<()> {
        if self.capture.is_some()
            || ctx.is_skipping()
            || self.skip_subtree_depth.is_some()
            || !self.in_body
        {
            return Ok(());
        }
        if let Some(run) = self.cur_run.as_ref() {
            if run.in_instr_text {
                if let Some(s) = decode_text_event(ev, self.part)?
                    && let Some(top) = self.fields.last_mut()
                {
                    top.instr.push_str(&s);
                }
            } else if run.in_t
                && is_run_visible(
                    self.cur_para.as_ref(),
                    run,
                    self.story_ctx.styles,
                    &self.fields,
                    &self.sdts,
                    self.simple_field_toc_depth,
                )
                && let Some(s) = decode_text_event(ev, self.part)?
                && let Some(p) = self.cur_para.as_mut()
            {
                if !s.trim().is_empty() {
                    p.has_non_formula_content = true;
                    if self.fields.iter().any(|f| f.is_seq && f.in_result)
                        || self.simple_field_seq_depth.is_some()
                    {
                        p.has_seq_field = true;
                    }
                }
                p.text.push_str(&s);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn on_end_event(
        &mut self,
        ctx: &mut XmlContext,
        ns: OoxmlNs,
        e: &quick_xml::events::BytesEnd<'_>,
        pos_before: usize,
        pos_after: usize,
    ) -> Result<()> {
        let ending_depth = ctx.depth();

        // Finish active raw capture if returning to its start depth.
        if let Some(cap) = self.capture.as_ref() {
            let cap_depth = cap.depth;
            let _ = ctx.on_end();
            if ending_depth == cap_depth
                && let Some(done) = self.capture.take()
            {
                handle_raw_capture(
                    done,
                    pos_before,
                    pos_after,
                    self.xml,
                    self.part,
                    self.part_rels,
                    self.budget,
                    self.story_ctx,
                    self.cur_para.as_mut(),
                    self.cur_hyperlink.as_ref().and_then(|hl| hl.url.as_deref()),
                )?;
            }
            return Ok(());
        }

        let active = ctx.on_end();
        if let Some(skip_d) = self.skip_subtree_depth {
            if ending_depth <= skip_d {
                self.skip_subtree_depth = None;
            }
            return Ok(());
        }
        if !active {
            return Ok(());
        }

        if let Some(bd) = self.body_depth
            && ending_depth == bd
        {
            self.in_body = false;
            self.body_depth = None;
            return Ok(());
        }

        if let Some(sf_d) = self.simple_field_toc_depth
            && ending_depth == sf_d
        {
            self.simple_field_toc_depth = None;
        }
        if let Some(sf_d) = self.simple_field_seq_depth
            && ending_depth == sf_d
        {
            self.simple_field_seq_depth = None;
        }

        let local_name = e.local_name();
        let local = local_name.as_ref();

        if let Some(sdt) = self.sdts.last_mut() {
            if ending_depth == sdt.depth {
                self.sdts.pop();
                return Ok(());
            }
            if sdt.in_pr && ns == OoxmlNs::Word && local == "sdtPr" {
                sdt.in_pr = false;
                return Ok(());
            }
            if sdt.in_pr {
                return Ok(());
            }
        }

        if let Some(dr) = self.cur_drawing.as_mut() {
            if ns == OoxmlNs::WpDrawing && local == "docPr" {
                dr.in_doc_pr = false;
            }
            if ending_depth == dr.depth
                && let Some(done_dr) = self.cur_drawing.take()
            {
                finalize_drawing(
                    done_dr,
                    self.part_rels,
                    self.cur_para.as_mut(),
                    self.in_subcontainer || !self.tables.is_empty(),
                    self.story_ctx,
                )?;
            }
            return Ok(());
        }

        if let Some(run) = self.cur_run.as_mut() {
            if ending_depth == run.depth {
                self.cur_run = None;
                return Ok(());
            }
            if ns == OoxmlNs::Word {
                match local {
                    "rPr" => run.in_rpr = false,
                    "t" => run.in_t = false,
                    "instrText" => run.in_instr_text = false,
                    _ => {}
                }
            }
            return Ok(());
        }

        if let Some(hl) = self.cur_hyperlink.as_ref()
            && ending_depth == hl.depth
        {
            if let Some(done_hl) = self.cur_hyperlink.take()
                && let (Some(url), Some(p)) = (done_hl.url, self.cur_para.as_mut())
            {
                let end_byte = p.text.len();
                let end_seq = p.alloc_seq();
                if end_byte > done_hl.start_byte || end_seq > done_hl.start_seq {
                    p.hyperlinks.push(SequencedHyperlink {
                        link: WordHyperlink {
                            text_range: (done_hl.start_byte, end_byte),
                            url,
                        },
                        start_seq: done_hl.start_seq,
                        end_seq,
                    });
                }
            }
            return Ok(());
        }

        if let Some(p) = self.cur_para.as_mut() {
            if ending_depth == p.depth {
                self.in_ppr = false;
                self.in_ppr_rpr = false;
                self.in_ppr_num_pr = false;
                if let Some(done_p) = self.cur_para.take() {
                    finish_paragraph(
                        done_p,
                        &mut self.root_blocks,
                        &mut self.root_pending_merge,
                        &mut self.tables,
                        &mut self.para_ordinal,
                        self.story_ctx,
                    )?;
                }
                return Ok(());
            }
            if ns == OoxmlNs::Word {
                match local {
                    "numPr" if self.in_ppr_num_pr => {
                        self.in_ppr_num_pr = false;
                        p.direct_num_pr = Some(self.cur_ppr_num);
                    }
                    "rPr" if self.in_ppr_rpr => self.in_ppr_rpr = false,
                    "pPr" if self.in_ppr => {
                        self.in_ppr = false;
                        self.in_ppr_rpr = false;
                        self.in_ppr_num_pr = false;
                    }
                    _ => {}
                }
            }
            return Ok(());
        }

        self.handle_table_end(ns, local, ending_depth)
    }

    fn handle_table_end(&mut self, ns: OoxmlNs, local: &str, ending_depth: usize) -> Result<()> {
        let Some(t) = self.tables.last_mut() else {
            return Ok(());
        };
        if ending_depth == t.depth {
            if let Some(mut done_t) = self.tables.pop() {
                if let Some(cp) = done_t.cur_row_checkpoint.take() {
                    if done_t.cur_row.as_ref().is_some_and(|r| r.is_deleted) {
                        self.story_ctx.restore_row(cp);
                    } else {
                        self.story_ctx.commit_row(cp);
                    }
                }
                if let Some(pm) = done_t.pending_merge_para.take()
                    && let Some(cell) = done_t.cur_cell.as_mut()
                {
                    emit_paragraph_into(
                        pm,
                        &mut cell.blocks,
                        &mut self.para_ordinal,
                        self.story_ctx,
                    )?;
                }
                let mut resolved = finalize_table(
                    done_t.table_id,
                    done_t.declared_grid_cols,
                    None,
                    done_t.rows,
                    self.story_ctx.limits.max_table_cells,
                )?;
                resolved.body_table_index = done_t.body_table_index;
                resolved.cached_page = done_t.cached_page;
                if let Some(parent_cell) =
                    self.tables.last_mut().and_then(|pt| pt.cur_cell.as_mut())
                {
                    parent_cell.blocks.push(WordBlock::Table(resolved));
                } else {
                    self.root_blocks.push(WordBlock::Table(resolved));
                }
            }
            return Ok(());
        }
        if ns == OoxmlNs::Word {
            match local {
                "tcPr" => t.in_tc_pr = false,
                "tc" => {
                    if let Some(pm) = t.pending_merge_para.take()
                        && let Some(cell) = t.cur_cell.as_mut()
                    {
                        emit_paragraph_into(
                            pm,
                            &mut cell.blocks,
                            &mut self.para_ordinal,
                            self.story_ctx,
                        )?;
                    }
                    if let (Some(cell), Some(row)) = (t.cur_cell.take(), t.cur_row.as_mut()) {
                        row.cells.push(cell);
                    }
                }
                "trPr" => t.in_tr_pr = false,
                "tr" => {
                    let cp = t.cur_row_checkpoint.take();
                    if let Some(row) = t.cur_row.take() {
                        if row.is_deleted {
                            if let Some(cp) = cp {
                                self.story_ctx.restore_row(cp);
                            }
                        } else {
                            if let Some(cp) = cp {
                                self.story_ctx.commit_row(cp);
                            }
                            t.rows.push(row);
                        }
                    } else if let Some(cp) = cp {
                        self.story_ctx.commit_row(cp);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Parse a `WordprocessingML` XML story seeded with inherited Markup Compatibility declarations.
#[allow(clippy::too_many_arguments)]
pub fn parse_story_blocks_with_mc(
    xml: &str,
    part: &str,
    part_rels: &PartRelationships,
    budget: &mut XmlBudget,
    story_ctx: &mut StoryContext<'_>,
    require_document_root: bool,
    in_subcontainer: bool,
    initial_mc: McSnapshot,
) -> Result<Vec<WordBlock>> {
    StoryParser::new(
        xml,
        part,
        part_rels,
        budget,
        story_ctx,
        require_document_root,
        in_subcontainer,
    )
    .run(initial_mc)
}

#[allow(clippy::too_many_arguments)]
fn handle_raw_capture(
    done: RawCapture,
    pos_before_end_tag: usize,
    pos_after_end_tag: usize,
    xml: &str,
    part: &str,
    part_rels: &PartRelationships,
    budget: &mut XmlBudget,
    story_ctx: &mut StoryContext<'_>,
    cur_para: Option<&mut ParagraphState>,
    enclosing_hyperlink_url: Option<&str>,
) -> Result<()> {
    let paragraph_vanish = |para: Option<&ParagraphState>| {
        para.map_or(story_ctx.styles.doc_default_vanish, |p| {
            story_ctx
                .styles
                .resolve_paragraph_style(p.style_id.as_deref())
                .vanish
        })
    };
    match done.kind {
        CaptureKind::TextBoxContent => {
            if pos_before_end_tag >= done.start_byte && pos_before_end_tag <= xml.len() {
                let inner = &xml[done.start_byte..pos_before_end_tag];
                let wrapped = wrap_tbx_with_xmlns(inner, &done.active_xmlns);
                let blocks = parse_story_blocks_with_mc(
                    &wrapped,
                    part,
                    part_rels,
                    budget,
                    story_ctx,
                    false,
                    true,
                    done.mc_snapshot,
                )?;
                if !blocks.is_empty()
                    && let Some(p) = cur_para
                {
                    p.text_boxes.push((blocks, done.is_floating));
                }
            }
        }
        CaptureKind::DisplayMathPara => {
            if pos_after_end_tag >= done.start_byte && pos_after_end_tag <= xml.len() {
                let raw_slice = &xml[done.start_byte..pos_after_end_tag];
                let standalone = make_standalone_omml(raw_slice, &done.active_xmlns);
                let para_vanish = paragraph_vanish(cur_para.as_deref());
                let parsed = parse_omml_fragment_with_context(
                    &standalone,
                    part,
                    budget,
                    done.mc_snapshot,
                    story_ctx.styles,
                    para_vanish,
                )?;
                // Drop completely vanished / empty equations from effective view (D10).
                if parsed.linear_text.is_empty()
                    && parsed.latex_equations.is_empty()
                    && !parsed.has_unsupported_construct
                {
                    return Ok(());
                }
                if let Some(p) = cur_para
                    && let Some(occ_id) = story_ctx.alloc_formula_occurrence_id()?
                {
                    p.display_formulas.push(WordFormulaBlock {
                        occurrence_id: occ_id,
                        omml_xml: parsed.standalone_xml,
                        equation_count: parsed.equation_count,
                        linear_text: parsed.linear_text,
                        latex_equations: parsed.latex_equations,
                        label: None,
                        hyperlink_url: enclosing_hyperlink_url.map(str::to_owned),
                        has_unsupported_construct: parsed.has_unsupported_construct,
                        unsupported_reason: parsed.unsupported_reason,
                        xml_byte_range: (done.start_byte, pos_after_end_tag),
                    });
                }
            }
        }
        CaptureKind::InlineOrStandaloneMath => {
            if pos_after_end_tag >= done.start_byte && pos_after_end_tag <= xml.len() {
                let raw_slice = &xml[done.start_byte..pos_after_end_tag];
                let standalone = make_standalone_omml(raw_slice, &done.active_xmlns);
                let para_vanish = paragraph_vanish(cur_para.as_deref());
                let parsed = parse_omml_fragment_with_context(
                    &standalone,
                    part,
                    budget,
                    done.mc_snapshot,
                    story_ctx.styles,
                    para_vanish,
                )?;
                if parsed.linear_text.is_empty()
                    && parsed.latex_equations.is_empty()
                    && !parsed.has_unsupported_construct
                {
                    return Ok(());
                }
                if let Some(p) = cur_para {
                    // Defer inline vs standalone display promotion until paragraph end (D25),
                    // stamping a monotonic paragraph event sequence for lossless adjacency (D13).
                    let insert_byte = p.text.len();
                    let event_seq = p.alloc_seq();
                    p.inline_maths.push(PendingInlineMath {
                        parsed,
                        xml_byte_range: (done.start_byte, pos_after_end_tag),
                        insert_byte,
                        event_seq,
                    });
                }
            }
        }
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
    let seq = p.alloc_seq();
    p.media.push((anchor, seq));
    Ok(())
}

fn is_in_field_instruction(fields: &[FieldFrame]) -> bool {
    fields.iter().any(|f| !f.in_result)
}

fn is_in_dynamic_toc(
    fields: &[FieldFrame],
    sdts: &[SdtFrame],
    simple_field_toc_depth: Option<usize>,
) -> bool {
    simple_field_toc_depth.is_some()
        || sdts.iter().any(|s| s.is_toc)
        || fields.iter().any(|f| f.is_toc && f.in_result)
}

fn is_run_visible(
    cur_para: Option<&ParagraphState>,
    run: &RunState,
    styles: &StyleSheet,
    fields: &[FieldFrame],
    sdts: &[SdtFrame],
    simple_field_toc_depth: Option<usize>,
) -> bool {
    if is_in_field_instruction(fields) || is_in_dynamic_toc(fields, sdts, simple_field_toc_depth) {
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

fn is_seq_instruction(instr: &str) -> bool {
    let first_word = instr.split_whitespace().next().unwrap_or("");
    first_word.eq_ignore_ascii_case("SEQ")
}

fn finish_paragraph(
    para: ParagraphState,
    root_blocks: &mut Vec<WordBlock>,
    root_pending_merge: &mut Option<ParagraphState>,
    tables: &mut [TableFrame],
    para_ordinal: &mut u32,
    story_ctx: &mut StoryContext<'_>,
) -> Result<()> {
    let (target_blocks, pending_slot) = if let Some(t) = tables.last_mut() {
        if let Some(cell) = t.cur_cell.as_mut() {
            (&mut cell.blocks, &mut t.pending_merge_para)
        } else {
            return Ok(());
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
        Ok(())
    } else {
        emit_paragraph_into(combined, target_blocks, para_ordinal, story_ctx)
    }
}

fn flush_pending_merge(
    root_blocks: &mut Vec<WordBlock>,
    root_pending_merge: &mut Option<ParagraphState>,
    tables: &mut [TableFrame],
    para_ordinal: &mut u32,
    story_ctx: &mut StoryContext<'_>,
) -> Result<()> {
    if let Some(t) = tables.last_mut() {
        if let (Some(pm), Some(cell)) = (t.pending_merge_para.take(), t.cur_cell.as_mut()) {
            emit_paragraph_into(pm, &mut cell.blocks, para_ordinal, story_ctx)?;
        }
    } else if let Some(pm) = root_pending_merge.take() {
        emit_paragraph_into(pm, root_blocks, para_ordinal, story_ctx)?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn emit_paragraph_into(
    mut para: ParagraphState,
    out: &mut Vec<WordBlock>,
    para_ordinal: &mut u32,
    story_ctx: &mut StoryContext<'_>,
) -> Result<()> {
    let eff_style = story_ctx
        .styles
        .resolve_paragraph_style(para.style_id.as_deref());
    let is_toc = eff_style.is_toc;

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
                let marker =
                    story_ctx
                        .numbering_tracker
                        .next_marker(story_ctx.numbering_defs, id, ilvl);
                (marker.filter(|m| !m.is_empty()), Some(ilvl))
            }
            _ => (None, None),
        }
    } else {
        (None, None)
    };

    // Standalone `<m:oMath>` paragraph promotion (D25): promote ONLY when the paragraph holds a single
    // `<m:oMath>` with no media/notes/display formulas, where any hyperlink wraps SOLELY the formula
    // (zero visible prose bytes inside the link), AND surrounding text is either completely empty OR
    // an unambiguous equation label lying exclusively BEFORE or AFTER the formula (never wrapping
    // prose such as `"(see "` + `x` + `")"`!).
    let standalone_hyperlinks_wrap_only_formula = para.inline_maths.len() == 1
        && para.hyperlinks.iter().all(|sl| {
            let math_seq = para.inline_maths[0].event_seq;
            sl.link.text_range.0 == sl.link.text_range.1
                && sl.start_seq < math_seq
                && math_seq < sl.end_seq
        });
    let standalone_label: Option<Option<String>> = if para.display_formulas.is_empty()
        && para.inline_maths.len() == 1
        && para.media.is_empty()
        && para.text_boxes.is_empty()
        && para.footnote_refs.is_empty()
        && para.endnote_refs.is_empty()
        && standalone_hyperlinks_wrap_only_formula
    {
        let split_at = para.inline_maths[0].insert_byte.min(para.text.len());
        let (before_raw, after_raw) = para.text.split_at(split_at);
        let before = before_raw.trim();
        let after = after_raw.trim();
        match (before.is_empty(), after.is_empty()) {
            (true, true) => Some(None),
            (true, false) if looks_like_formula_label(after, para.has_seq_field) => {
                Some(Some(after.to_owned()))
            }
            (false, true) if looks_like_formula_label(before, para.has_seq_field) => {
                Some(Some(before.to_owned()))
            }
            _ => None,
        }
    } else {
        None
    };

    if let Some(label) = standalone_label {
        let standalone = para.inline_maths.remove(0);
        let hyperlink_url = para.hyperlinks.first().map(|sl| sl.link.url.clone());
        if let Some(occ_id) = story_ctx.alloc_formula_occurrence_id()? {
            para.display_formulas.push(WordFormulaBlock {
                occurrence_id: occ_id,
                omml_xml: standalone.parsed.standalone_xml,
                equation_count: standalone.parsed.equation_count.max(1),
                linear_text: standalone.parsed.linear_text,
                latex_equations: standalone.parsed.latex_equations,
                label,
                hyperlink_url,
                has_unsupported_construct: standalone.parsed.has_unsupported_construct,
                unsupported_reason: standalone.parsed.unsupported_reason,
                xml_byte_range: standalone.xml_byte_range,
            });
            para.text.clear();
            para.hyperlinks.clear();
        }
    } else if !para.inline_maths.is_empty() {
        // Splice remaining inline `<m:oMath>` linearizations into `para.text`, shifting ONLY anchors
        // and link endpoints whose recorded event sequence strictly follows the math event (D13).
        let mut delta = 0usize;
        for m in para.inline_maths.drain(..) {
            if m.parsed.linear_text.is_empty() {
                continue;
            }
            let pos = (m.insert_byte + delta).min(para.text.len());
            let added = m.parsed.linear_text.len();
            para.text.insert_str(pos, &m.parsed.linear_text);
            for sl in &mut para.hyperlinks {
                if sl.start_seq > m.event_seq {
                    sl.link.text_range.0 += added;
                }
                if sl.end_seq > m.event_seq {
                    sl.link.text_range.1 += added;
                }
            }
            for (anchor, seq) in &mut para.media {
                if *seq > m.event_seq {
                    anchor.para_byte_offset += added;
                }
            }
            for (nref, seq) in &mut para.footnote_refs {
                if *seq > m.event_seq {
                    nref.para_byte_offset += added;
                }
            }
            for (nref, seq) in &mut para.endnote_refs {
                if *seq > m.event_seq {
                    nref.para_byte_offset += added;
                }
            }
            delta += added;
        }
    }

    // Detect equation label on display-formula paragraphs (e.g. `\t(1.2)` or SEQ result next to `<m:oMathPara>`).
    let trimmed_text = para.text.trim().to_owned();
    let formula_label = if !para.display_formulas.is_empty()
        && !trimmed_text.is_empty()
        && looks_like_formula_label(&trimmed_text, para.has_seq_field)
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
        let hyperlinks = para
            .hyperlinks
            .into_iter()
            .filter(|sl| sl.link.text_range.1 > sl.link.text_range.0)
            .map(|sl| sl.link)
            .collect();
        let media = para.media.into_iter().map(|(a, _)| a).collect();
        let footnote_refs = para.footnote_refs.into_iter().map(|(r, _)| r).collect();
        let endnote_refs = para.endnote_refs.into_iter().map(|(r, _)| r).collect();
        out.push(WordBlock::Paragraph(WordParagraph {
            ordinal: ord,
            body_para_index: para.body_para_index,
            body_para_end_index: para.body_para_end_index,
            cached_page: para.cached_page,
            heading_level,
            is_toc,
            list_marker,
            list_level,
            text: para.text,
            hyperlinks,
            media,
            footnote_refs,
            endnote_refs,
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
    Ok(())
}

/// Strict equation-number label recognizer (D25): accepts bracketed equation numbers (`(1)`, `(2.1)`,
/// `(A.3)`, `[3a]`, `（1.2）`, `【2】`), explicit prefixes (`Eq. (1)`, `Equation 3`, `式(1)`, `公式（2）`),
/// or SEQ-field numeric cores — never arbitrary parenthesized prose such as `(see )` or `(note)`.
fn looks_like_formula_label(s: &str, has_seq_field: bool) -> bool {
    let t = s.trim();
    if t.is_empty() || t.len() > 24 {
        return false;
    }
    if let Some(inner) = strip_matching_brackets(t)
        && is_equation_number_core(inner.trim())
    {
        return true;
    }
    if let Some(rest) = strip_equation_prefix(t) {
        let rest = rest
            .trim_start_matches([':', '：', '-', '–', '—', ' '])
            .trim();
        let core = strip_matching_brackets(rest).map_or(rest, str::trim);
        if is_equation_number_core(core) {
            return true;
        }
    }
    if has_seq_field {
        let core = strip_matching_brackets(t).map_or(t, str::trim);
        if is_equation_number_core(core) {
            return true;
        }
    }
    false
}

fn strip_matching_brackets(s: &str) -> Option<&str> {
    if let Some(inner) = s.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        return Some(inner);
    }
    if let Some(inner) = s.strip_prefix('（').and_then(|r| r.strip_suffix('）')) {
        return Some(inner);
    }
    if let Some(inner) = s.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        return Some(inner);
    }
    if let Some(inner) = s.strip_prefix('【').and_then(|r| r.strip_suffix('】')) {
        return Some(inner);
    }
    None
}

fn strip_equation_prefix(s: &str) -> Option<&str> {
    for cjk_prefix in ["公式", "式"] {
        if let Some(rest) = s.strip_prefix(cjk_prefix) {
            return Some(rest);
        }
    }
    let lower = s.to_ascii_lowercase();
    for ascii_prefix in ["equation ", "formula ", "eq.", "eq "] {
        if lower.starts_with(ascii_prefix) {
            return Some(&s[ascii_prefix.len()..]);
        }
    }
    None
}

fn is_equation_number_core(core: &str) -> bool {
    if core.is_empty() || core.len() > 16 {
        return false;
    }
    let mut has_digit = false;
    let mut run_letters = 0usize;
    for ch in core.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
            run_letters = 0;
        } else if ch.is_ascii_alphabetic() {
            run_letters += 1;
            // Reject prose words (>= 3 consecutive letters like "see", "note", "fig").
            if run_letters > 2 {
                return false;
            }
        } else if matches!(ch, '.' | '-' | '_' | '\'') {
            run_letters = 0;
        } else {
            return false;
        }
    }
    has_digit
}

fn clear_cached_pages(blocks: &mut [WordBlock]) {
    for block in blocks {
        match block {
            WordBlock::Paragraph(p) => p.cached_page = None,
            WordBlock::Table(t) => {
                t.cached_page = None;
                for row in &mut t.rows {
                    for cell in &mut row.cells {
                        clear_cached_pages(&mut cell.blocks);
                    }
                }
            }
            WordBlock::TextBox { blocks: inner, .. } => clear_cached_pages(inner),
            WordBlock::Formula(_) => {}
        }
    }
}
