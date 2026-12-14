//! Word (`.docx`) structured entity, table, media-occurrence, and provenance extractor.
//!
//! Enforces v2.2 §3.2, §5.2, §6.1:
//! - Reuses shared `sectioning::split_sections` with native OOXML heading levels.
//! - Preserves preamble before first heading and handles untitled documents via
//!   non-overlapping `WordUnitKind::Body` fallback (R3-B1 / T10).
//! - Separates logical table headers (`tblHeader`) into retrieval-only `vector_prefix`
//!   without duplicating headers into canonical `Content::Text`!
//! - Never stores raw image bytes inside persisted entities (`Content::MediaRef` +
//!   deduplicated external `ExtractedBlob` + file-level `MediaOccurrence`s).
//! - Supports image-only documents in text-only workspaces (0 retrieval entities while
//!   retaining file-level `MediaOccurrence`s per T22).

pub(crate) mod paginator;
pub(crate) mod service;

use std::collections::{HashMap, HashSet};
use std::ops::Range as ByteSpan;
use std::sync::Arc;

use zg_ooxml::docx::table::WordTable;
use zg_ooxml::{WordBlock, WordFormulaBlock, WordMediaAnchor, WordParagraph};

use crate::EngineError;
use crate::domain::{
    Content, EntityMetadata, EntitySourceMap, LocalPageLocation, MediaEntityRef,
    MediaOccurrence, MediaRenderStatus, Range, WordAttachedMedia, WordEntityHyperlink,
    WordFieldOrigin, WordMediaKind, WordMetadata, WordNoteCitation, WordRange, WordSourceMap,
    WordSourcePart, WordUnitKind,
};
use crate::extraction::chunking::text_fragments;
use crate::extraction::sectioning::{Heading, split_sections};
use crate::extraction::{
    ChunkOptions, ExtractedBlob, ExtractedEntity, ExtractedFragment, ExtractionOutput,
    chunk_options_for_metadata,
};
use crate::utils::utf16_len;

#[cfg(test)]
pub(crate) use paginator::{
    DisabledWordPaginator, LibreOfficePaginatorConfig, LibreOfficePdfPaginator, RenderedMediaProof,
    WordPaginationResult, WordPaginatorPort, align_document_with_page_texts,
    align_document_with_page_texts_and_media_proof,
};
pub(crate) use service::{WordExtractionPort, WordExtractionService, WordPreparedSource};

const DEFAULT_WORD_CHUNK_CHARS: usize = 3_600;
const DEFAULT_WORD_CHUNK_OVERLAP_CHARS: usize = 540;

/// Extracted canonical text, provenance parts, headings, media anchors, and table spans
/// assembled from one [`WordPreparedSource`].
struct AssembledWordDoc {
    text: String,
    parts: Vec<WordSourcePart>,
    headings: Vec<Heading>,
    /// Table body spans inside `text` that have a logical header row prefix for vector fragments.
    table_header_spans: Vec<(ByteSpan<usize>, String, u32, u32)>,
    /// Preserved external hyperlinks positioned in main document `text` (D13).
    hyperlinks: Vec<WordEntityHyperlink>,
    /// Preserved footnote/endnote citation sites positioned in main document `text` (D13).
    note_citations: Vec<WordNoteCitation>,
    /// Separately assembled footnotes and endnotes with independent provenance (D13).
    notes: Vec<AssembledWordNote>,
    /// Media occurrences positioned at their anchor byte offset inside `text` (when anchored in text).
    occurrences: Vec<PositionedOccurrence>,
    /// Deduplicated binary blobs to write to `.zvec-grep/index/blobs/<ab>/<sha256>`.
    blobs: Vec<ExtractedBlob>,
}

struct AssembledWordNote {
    note_id: i64,
    is_endnote: bool,
    text: String,
    parts: Vec<WordSourcePart>,
    hyperlinks: Vec<WordEntityHyperlink>,
    /// Indices into `AssembledWordDoc::occurrences` belonging to this note.
    occurrence_indices: Vec<(usize, Option<usize>)>,
}

struct PositionedOccurrence {
    occurrence: MediaOccurrence,
    /// Anchor offset in assembled `text` (`None` for orphan/image-only docs with empty text).
    doc_byte_offset: Option<usize>,
    /// Optional caption text discovered from an adjacent paragraph (e.g. `Figure 1:` / `图 1`).
    nearby_context: Option<String>,
}

type CitingSectionInfo = (Option<String>, Option<usize>, Option<String>);

/// Extract searchable entities, lossless [`WordSourceMap`]s, file-level [`MediaOccurrence`]s,
/// and content-addressed [`ExtractedBlob`]s from a prepared Word document.
#[allow(clippy::too_many_lines)]
pub(crate) fn extract(
    source: &WordPreparedSource,
    options: ChunkOptions,
    multimodal_enabled: bool,
) -> Result<ExtractionOutput, EngineError> {
    let (max_chars, overlap_chars) = resolve_options(options)?;
    let mut assembled = assemble_document(source);

    let mut entities: Vec<ExtractedEntity> = Vec::new();
    let mut unit_ordinal = 0u32;
    // Map `(is_endnote, note_id) -> citing section (heading, level, scope)` so footnotes/endnotes
    // are associated with their citing section rather than the trailing chapter (D13).
    let mut note_citing_section: HashMap<(bool, i64), CitingSectionInfo> = HashMap::new();

    if !assembled.text.trim().is_empty() {
        type WordSectionUnit = (
            ByteSpan<usize>,
            Option<String>,
            Option<usize>,
            Option<String>,
            WordUnitKind,
        );
        let section_spans: Vec<WordSectionUnit> = if assembled.headings.is_empty() {
            // Untitled-document fallback (R3-B1 / T10): partition non-overlapping paragraphs
            // into section-sized `WordUnitKind::Body` units — NEVER yields 0 entities when text exists!
            let body_unit_budget = max_chars.saturating_mul(4).max(max_chars);
            partition_untitled_body(&assembled.text, &assembled.parts, body_unit_budget)
                .into_iter()
                .map(|span| (span, None, None, None, WordUnitKind::Body))
                .collect()
        } else {
            split_sections(&assembled.text, &assembled.headings)?
                .into_iter()
                .map(|section| {
                    let heading = section.heading.map(|h| h.title.clone());
                    let level = section.heading.map(|h| h.level);
                    let scope =
                        (!section.ancestors.is_empty()).then(|| section.ancestors.join("::"));
                    (section.range, heading, level, scope, WordUnitKind::Section)
                })
                .collect()
        };

        for (span, heading, level, scope, unit_kind) in section_spans {
            let trimmed_span = trim_byte_span(&assembled.text, span);
            if trimmed_span.start >= trimmed_span.end {
                continue;
            }
            let section_text = assembled.text[trimmed_span.clone()].to_owned();
            if section_text.trim().is_empty() {
                continue;
            }

            // Rebase overlapping `WordSourcePart`s to entity-local offsets.
            let local_parts = rebase_parts(&assembled.parts, &trimmed_span, &section_text);
            if local_parts.is_empty() {
                continue;
            }

            let source_map = WordSourceMap {
                document_start: trimmed_span.start,
                text_len: section_text.len(),
                document_pagination: source.pagination.document_status.clone(),
                parts: local_parts,
            };
            source_map.validate(&section_text)?;

            // Collect media occurrences anchored inside this section span.
            let mut attached_media = Vec::new();
            for pos_occ in &mut assembled.occurrences {
                if let Some(off) = pos_occ.doc_byte_offset
                    && off >= trimmed_span.start
                    && off <= trimmed_span.end
                {
                    let local_off = off.saturating_sub(trimmed_span.start);
                    pos_occ.occurrence.context_span_refs.push(0..section_text.len());
                    attached_media.push(to_attached_media(&pos_occ.occurrence, Some(local_off)));
                }
            }

            // Check if this section overlaps a single table with logical header rows.
            let overlapping_tables: Vec<_> = assembled
                .table_header_spans
                .iter()
                .filter(|(t_span, _, _, _)| {
                    t_span.start < trimmed_span.end && trimmed_span.start < t_span.end
                })
                .collect();
            let (table_id, logical_header_rows) = if overlapping_tables.len() == 1 {
                (
                    Some(overlapping_tables[0].2),
                    Some(overlapping_tables[0].3),
                )
            } else {
                (None, None)
            };

            let section_hyperlinks: Vec<WordEntityHyperlink> = assembled
                .hyperlinks
                .iter()
                .filter(|h| h.start >= trimmed_span.start && h.end <= trimmed_span.end)
                .map(|h| WordEntityHyperlink {
                    start: h.start.saturating_sub(trimmed_span.start),
                    end: h.end.saturating_sub(trimmed_span.start),
                    url: h.url.clone(),
                })
                .collect();
            let section_note_citations: Vec<WordNoteCitation> = assembled
                .note_citations
                .iter()
                .filter(|c| c.byte_offset >= trimmed_span.start && c.byte_offset <= trimmed_span.end)
                .map(|c| {
                    note_citing_section
                        .entry((c.is_endnote, c.note_id))
                        .or_insert_with(|| (heading.clone(), level, scope.clone()));
                    WordNoteCitation {
                        note_id: c.note_id,
                        is_endnote: c.is_endnote,
                        byte_offset: c.byte_offset.saturating_sub(trimmed_span.start),
                    }
                })
                .collect();

            let metadata = EntityMetadata::Word(WordMetadata {
                heading,
                level,
                scope,
                unit_kind,
                retrieval_only: false,
                table_id,
                logical_header_rows,
                attached_media,
                hyperlinks: section_hyperlinks,
                note_citations: section_note_citations,
                note_id: None,
                pagination_status: Some(source.pagination.document_status.clone()),
            });

            let (content_max, content_overlap) =
                chunk_options_for_metadata(max_chars, overlap_chars, Some(&metadata));
            let mut fragments = text_fragments(&section_text, content_max, content_overlap);

            // Attach logical table header `vector_prefix` to body-row fragments inside tables
            // without duplicating header text into canonical `Content::Text`!
            for frag in &mut fragments {
                let f_start = match &frag.range {
                    Range::Full => trimmed_span.start,
                    Range::Byte(br) => {
                        trimmed_span.start + usize::try_from(br.start_offset()).unwrap_or(0)
                    }
                    _ => continue,
                };
                if let Some((_, header_prefix, _, _)) =
                    overlapping_tables.iter().find(|(t_span, _, _, _)| {
                        f_start > t_span.start && f_start < t_span.end
                    })
                {
                    frag.vector_prefix = Some(header_prefix.clone());
                }
            }

            let pages = source_map.locate(0..section_text.len())?.into_aggregate();
            let range = Range::Word(Arc::new(WordRange {
                unit_ordinal,
                pages,
            }));
            unit_ordinal = unit_ordinal.saturating_add(1);

            entities.push(ExtractedEntity {
                source_range: range,
                source_map: Some(EntitySourceMap::Word(Arc::new(source_map))),
                content: Content::Text(section_text),
                metadata: Some(metadata),
                fragments,
            });
        }
    }

    // --- Independent Footnote / Endnote Entities associated with citing section (D13) ---
    for note in &assembled.notes {
        let trimmed_span = trim_byte_span(&note.text, 0..note.text.len());
        if trimmed_span.start >= trimmed_span.end {
            continue;
        }
        let note_text = note.text[trimmed_span.clone()].to_owned();
        if note_text.trim().is_empty() {
            continue;
        }
        let local_parts = rebase_parts(&note.parts, &trimmed_span, &note_text);
        if local_parts.is_empty() {
            continue;
        }
        let source_map = WordSourceMap {
            document_start: 0,
            text_len: note_text.len(),
            document_pagination: source.pagination.document_status.clone(),
            parts: local_parts,
        };
        source_map.validate(&note_text)?;

        let (heading, level, scope) = note_citing_section
            .get(&(note.is_endnote, note.note_id))
            .cloned()
            .unwrap_or((None, None, None));

        let mut attached_media = Vec::new();
        for &(occ_idx, local_off_raw) in &note.occurrence_indices {
            if let Some(pos_occ) = assembled.occurrences.get_mut(occ_idx) {
                let local_off = local_off_raw
                    .map(|off| off.saturating_sub(trimmed_span.start).min(note_text.len()));
                pos_occ.occurrence.context_span_refs.push(0..note_text.len());
                attached_media.push(to_attached_media(&pos_occ.occurrence, local_off));
            }
        }
        let note_hyperlinks: Vec<WordEntityHyperlink> = note
            .hyperlinks
            .iter()
            .filter(|h| h.start >= trimmed_span.start && h.end <= trimmed_span.end)
            .map(|h| WordEntityHyperlink {
                start: h.start.saturating_sub(trimmed_span.start),
                end: h.end.saturating_sub(trimmed_span.start),
                url: h.url.clone(),
            })
            .collect();

        let unit_kind = if note.is_endnote {
            WordUnitKind::Endnote
        } else {
            WordUnitKind::Footnote
        };
        let metadata = EntityMetadata::Word(WordMetadata {
            heading,
            level,
            scope,
            unit_kind,
            retrieval_only: false,
            table_id: None,
            logical_header_rows: None,
            attached_media,
            hyperlinks: note_hyperlinks,
            note_citations: Vec::new(),
            note_id: Some(note.note_id),
            pagination_status: Some(source.pagination.document_status.clone()),
        });
        let (content_max, content_overlap) =
            chunk_options_for_metadata(max_chars, overlap_chars, Some(&metadata));
        let fragments = text_fragments(&note_text, content_max, content_overlap);
        let pages = source_map.locate(0..note_text.len())?.into_aggregate();
        let range = Range::Word(Arc::new(WordRange {
            unit_ordinal,
            pages,
        }));
        unit_ordinal = unit_ordinal.saturating_add(1);
        entities.push(ExtractedEntity {
            source_range: range,
            source_map: Some(EntitySourceMap::Word(Arc::new(source_map))),
            content: Content::Text(note_text),
            metadata: Some(metadata),
            fragments,
        });
    }

    // --- Media & Formula Entities (v2.2 §5.2 four-layer representation) ---
    for pos_occ in &assembled.occurrences {
        let occ = &pos_occ.occurrence;
        let proxy_text = build_media_proxy_text(occ, pos_occ.nearby_context.as_deref());

        if multimodal_enabled {
            // Multimodal workspace: emit visual `Content::MediaRef` (zero inline bytes!) for every
            // ready image or rendered display formula PNG.
            if occ.render_status == MediaRenderStatus::Ready
                && let (Some(sha), Some(mime), Some(w), Some(h), Some(byte_size)) = (
                    occ.blob_sha256.as_ref(),
                    occ.mime.as_ref(),
                    occ.width,
                    occ.height,
                    occ.byte_size,
                )
            {
                let media_ref = MediaEntityRef {
                    occurrence_id: occ.occurrence_id.clone(),
                    kind: occ.kind,
                    blob_sha256: sha.clone(),
                    mime: mime.clone(),
                    width: w,
                    height: h,
                    byte_size,
                    proxy_text: proxy_text.clone(),
                };
                let pages = occ.location.to_aggregate().into_coarse_only();
                let range = Range::Word(Arc::new(WordRange {
                    unit_ordinal,
                    pages,
                }));
                unit_ordinal = unit_ordinal.saturating_add(1);

                let unit_kind = match occ.kind {
                    WordMediaKind::Image => WordUnitKind::Media,
                    WordMediaKind::Formula => WordUnitKind::Formula,
                };
                entities.push(ExtractedEntity {
                    source_range: range,
                    source_map: None,
                    content: Content::MediaRef(media_ref),
                    metadata: Some(EntityMetadata::Word(WordMetadata {
                        unit_kind,
                        attached_media: vec![to_attached_media(occ, None)],
                        pagination_status: Some(source.pagination.document_status.clone()),
                        ..WordMetadata::default()
                    })),
                    fragments: vec![ExtractedFragment::from_range(Range::Full)],
                });
            } else if let Some(text) = proxy_text {
                // Local render/normalization failed in multimodal workspace -> degrade locally to
                // retrieval-only text proxy if caption/alt/OMML linear text exists (v2.2 §5.4)!
                emit_text_media_proxy(
                    &mut entities,
                    &mut unit_ordinal,
                    occ,
                    text,
                    &source.pagination.document_status,
                );
            }
        } else {
            // Text-only workspace (T22):
            // - Never emit visual `Content::MediaRef`.
            // - Emit retrieval-only text proxy ONLY when alt-text / title / OMML linear text exists.
            // - Uncaptioned image with no alt text produces ZERO entities (retained solely in `media_occurrences`!).
            if let Some(text) = proxy_text {
                emit_text_media_proxy(
                    &mut entities,
                    &mut unit_ordinal,
                    occ,
                    text,
                    &source.pagination.document_status,
                );
            }
        }
    }

    Ok(ExtractionOutput {
        fragments: entities,
        graph: None,
        derivation_fingerprint: Some(source.derivation_fingerprint.clone()),
        derived_status: Some(source.derived_status),
        media_occurrences: assembled
            .occurrences
            .into_iter()
            .map(|p| p.occurrence)
            .collect(),
        media_blobs: assembled.blobs,
    })
}

fn emit_text_media_proxy(
    entities: &mut Vec<ExtractedEntity>,
    unit_ordinal: &mut u32,
    occ: &MediaOccurrence,
    proxy_text: String,
    pagination_status: &crate::domain::WordDocumentPaginationStatus,
) {
    if proxy_text.trim().is_empty() {
        return;
    }
    let origin = match occ.kind {
        WordMediaKind::Formula => WordFieldOrigin::FormulaLinear,
        WordMediaKind::Image => WordFieldOrigin::AltText,
    };
    let part = WordSourcePart {
        range: 0..proxy_text.len(),
        block_id: *unit_ordinal + 1,
        origin,
        location: occ.location.clone(),
    };
    let source_map = WordSourceMap {
        document_start: 0,
        text_len: proxy_text.len(),
        document_pagination: pagination_status.clone(),
        parts: vec![part],
    };
    let pages = occ.location.to_aggregate();
    let range = Range::Word(Arc::new(WordRange {
        unit_ordinal: *unit_ordinal,
        pages,
    }));
    *unit_ordinal = unit_ordinal.saturating_add(1);

    entities.push(ExtractedEntity {
        source_range: range,
        source_map: Some(EntitySourceMap::Word(Arc::new(source_map))),
        content: Content::Text(proxy_text),
        metadata: Some(EntityMetadata::Word(WordMetadata {
            unit_kind: WordUnitKind::MediaProxy,
            retrieval_only: true, // Skipped by `--rg` literal search per T13!
            attached_media: vec![to_attached_media(occ, None)],
            pagination_status: Some(pagination_status.clone()),
            ..WordMetadata::default()
        })),
        fragments: vec![ExtractedFragment {
            range: Range::Full,
            field_origin: Some(origin),
            vector_prefix: None,
        }],
    });
}

fn build_media_proxy_text(occ: &MediaOccurrence, nearby: Option<&str>) -> Option<String> {
    let mut parts = Vec::new();
    match occ.kind {
        WordMediaKind::Formula => {
            if let Some(ref lin) = occ.formula_linear
                && !lin.trim().is_empty()
            {
                parts.push(lin.trim().to_owned());
            }
            if let Some(ref lbl) = occ.formula_label
                && !lbl.trim().is_empty()
            {
                parts.push(lbl.trim().to_owned());
            }
        }
        WordMediaKind::Image => {
            if let Some(ref title) = occ.title
                && !title.trim().is_empty()
            {
                parts.push(title.trim().to_owned());
            }
            if let Some(ref alt) = occ.alt_text
                && !alt.trim().is_empty()
            {
                parts.push(alt.trim().to_owned());
            }
            if let Some(ref cap) = occ.caption
                && !cap.trim().is_empty()
            {
                parts.push(cap.trim().to_owned());
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    if let Some(ctx) = nearby
        && !ctx.trim().is_empty()
        && !parts.iter().any(|p| p == ctx.trim())
    {
        parts.push(ctx.trim().to_owned());
    }
    Some(parts.join(" — "))
}

fn to_attached_media(
    occ: &MediaOccurrence,
    anchor_byte_offset: Option<usize>,
) -> WordAttachedMedia {
    WordAttachedMedia {
        occurrence_id: occ.occurrence_id.clone(),
        kind: occ.kind,
        blob_sha256: occ.blob_sha256.clone(),
        mime: occ.mime.clone(),
        width: occ.width,
        height: occ.height,
        byte_size: occ.byte_size,
        alt_text: occ.alt_text.clone(),
        title: occ.title.clone(),
        caption: occ.caption.clone(),
        formula_linear: occ.formula_linear.clone(),
        formula_label: occ.formula_label.clone(),
        location: occ.location.clone(),
        render_status: occ.render_status.clone(),
        anchor_byte_offset,
    }
}

#[allow(clippy::too_many_lines)]
fn assemble_document(source: &WordPreparedSource) -> AssembledWordDoc {
    let mut text = String::new();
    let mut parts: Vec<WordSourcePart> = Vec::new();
    let mut headings: Vec<Heading> = Vec::new();
    let mut table_header_spans: Vec<(ByteSpan<usize>, String, u32, u32)> = Vec::new();
    let mut hyperlinks: Vec<WordEntityHyperlink> = Vec::new();
    let mut note_citations: Vec<WordNoteCitation> = Vec::new();
    let mut occurrences: Vec<PositionedOccurrence> = Vec::new();
    let mut blobs: Vec<ExtractedBlob> = Vec::new();
    let mut seen_blob_shas: HashSet<String> = HashSet::new();
    let mut next_block_id = 1u32;

    {
        let mut ctx = AssembleCtx {
            source,
            text: &mut text,
            parts: &mut parts,
            headings: &mut headings,
            table_header_spans: &mut table_header_spans,
            hyperlinks: &mut hyperlinks,
            note_citations: &mut note_citations,
            occurrences: &mut occurrences,
            blobs: &mut blobs,
            seen_blob_shas: &mut seen_blob_shas,
            next_block_id: &mut next_block_id,
        };
        visit_top_blocks(&source.document.blocks, false, WordFieldOrigin::Body, &mut ctx);
    }

    // Assemble each footnote and endnote into its own buffer (keeping `next_block_id` strictly in sync
    // with `paginator.rs`!) so notes associate with their citing section rather than trailing chapter (D13).
    let mut notes: Vec<AssembledWordNote> = Vec::new();
    for (is_endnote, origin, note_list) in [
        (false, WordFieldOrigin::Footnote, &source.document.footnotes),
        (true, WordFieldOrigin::Endnote, &source.document.endnotes),
    ] {
        for note in note_list {
            let mut note_text = String::new();
            let mut note_parts = Vec::new();
            let mut note_headings = Vec::new();
            let mut note_table_headers = Vec::new();
            let mut note_hyperlinks = Vec::new();
            let mut note_cites = Vec::new();
            let occ_start = occurrences.len();
            {
                let mut note_ctx = AssembleCtx {
                    source,
                    text: &mut note_text,
                    parts: &mut note_parts,
                    headings: &mut note_headings,
                    table_header_spans: &mut note_table_headers,
                    hyperlinks: &mut note_hyperlinks,
                    note_citations: &mut note_cites,
                    occurrences: &mut occurrences,
                    blobs: &mut blobs,
                    seen_blob_shas: &mut seen_blob_shas,
                    next_block_id: &mut next_block_id,
                };
                visit_top_blocks(&note.blocks, true, origin, &mut note_ctx);
            }
            // Note-scoped occurrences carry note-local byte offsets, NOT main body offsets!
            let mut occ_indices = Vec::new();
            for (idx, pos_occ) in occurrences.iter_mut().enumerate().skip(occ_start) {
                let local_off = pos_occ.doc_byte_offset.take();
                occ_indices.push((idx, local_off));
            }
            if !note_text.trim().is_empty() {
                notes.push(AssembledWordNote {
                    note_id: note.id,
                    is_endnote,
                    text: note_text,
                    parts: note_parts,
                    hyperlinks: note_hyperlinks,
                    occurrence_indices: occ_indices,
                });
            }
        }
    }

    AssembledWordDoc {
        text,
        parts,
        headings,
        table_header_spans,
        hyperlinks,
        note_citations,
        notes,
        occurrences,
        blobs,
    }
}

struct AssembleCtx<'a> {
    source: &'a WordPreparedSource,
    text: &'a mut String,
    parts: &'a mut Vec<WordSourcePart>,
    headings: &'a mut Vec<Heading>,
    table_header_spans: &'a mut Vec<(ByteSpan<usize>, String, u32, u32)>,
    hyperlinks: &'a mut Vec<WordEntityHyperlink>,
    note_citations: &'a mut Vec<WordNoteCitation>,
    occurrences: &'a mut Vec<PositionedOccurrence>,
    blobs: &'a mut Vec<ExtractedBlob>,
    seen_blob_shas: &'a mut HashSet<String>,
    next_block_id: &'a mut u32,
}

impl AssembleCtx<'_> {
    fn register_blob(&mut self, sha: &str, bytes: &[u8]) {
        if self.seen_blob_shas.insert(sha.to_owned()) {
            self.blobs.push(ExtractedBlob {
                sha256: sha.to_owned(),
                bytes: bytes.to_vec(),
            });
        }
    }

    fn append_block_separator(&mut self) -> usize {
        let prev_end = self.text.len();
        if !self.text.is_empty() && !self.text.ends_with("\n\n") {
            if self.text.ends_with('\n') {
                self.text.push('\n');
            } else {
                self.text.push_str("\n\n");
            }
        }
        prev_end
    }
}

fn visit_top_blocks(
    blocks: &[WordBlock],
    in_subcontainer: bool,
    default_origin: WordFieldOrigin,
    ctx: &mut AssembleCtx<'_>,
) {
    for (idx, block) in blocks.iter().enumerate() {
        match block {
            WordBlock::Paragraph(p) => {
                let bid = *ctx.next_block_id;
                *ctx.next_block_id = ctx.next_block_id.saturating_add(1);
                let loc = ctx.source.pagination.location_for_block(bid);

                let nearby_caption = detect_adjacent_caption(blocks, idx);
                let anchor_offset = emit_paragraph(
                    p,
                    bid,
                    &loc,
                    in_subcontainer,
                    default_origin,
                    ctx,
                );

                // Register visible non-hidden embedded image occurrences anchored in this paragraph.
                for anchor in &p.media {
                    if anchor.hidden {
                        continue;
                    }
                    register_image_anchor(
                        anchor,
                        anchor_offset,
                        nearby_caption.as_deref(),
                        ctx,
                    );
                }
            }
            WordBlock::Table(table) => {
                emit_table(table, ctx);
            }
            WordBlock::Formula(formula) => {
                let bid = *ctx.next_block_id;
                *ctx.next_block_id = ctx.next_block_id.saturating_add(1);
                let anchor_offset = if ctx.text.is_empty() {
                    None
                } else {
                    Some(ctx.text.len())
                };
                let nearby = detect_adjacent_text(blocks, idx);
                register_formula_occurrence(formula, anchor_offset, nearby.as_deref(), ctx);
                let _ = bid;
            }
            WordBlock::TextBox { blocks: inner, .. } => {
                visit_top_blocks(inner, true, WordFieldOrigin::TextBox, ctx);
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
fn emit_paragraph(
    p: &WordParagraph,
    block_id: u32,
    location: &LocalPageLocation,
    in_subcontainer: bool,
    default_origin: WordFieldOrigin,
    ctx: &mut AssembleCtx<'_>,
) -> Option<usize> {
    let leading_trim = p.text.len().saturating_sub(p.text.trim_start().len());
    let trimmed = p.text.trim();
    if trimmed.is_empty() {
        let cite_off = ctx.text.len();
        for fn_ref in &p.footnote_refs {
            ctx.note_citations.push(WordNoteCitation {
                note_id: fn_ref.id,
                is_endnote: false,
                byte_offset: cite_off,
            });
        }
        for en_ref in &p.endnote_refs {
            ctx.note_citations.push(WordNoteCitation {
                note_id: en_ref.id,
                is_endnote: true,
                byte_offset: cite_off,
            });
        }
        return (!ctx.text.is_empty()).then_some(ctx.text.len());
    }

    let previous_end = ctx.append_block_separator();
    let start = ctx.text.len();

    if let Some(ref marker) = p.list_marker {
        ctx.text.push_str(marker);
        ctx.text.push(' ');
    }
    let body_text_start = ctx.text.len();
    ctx.text.push_str(trimmed);
    let end = ctx.text.len();

    // Preserve hyperlinks and footnote/endnote citation offsets adjusted for trim + list prefix (D13).
    for link in &p.hyperlinks {
        let adj_start = body_text_start
            + link
                .text_range
                .0
                .saturating_sub(leading_trim)
                .min(trimmed.len());
        let adj_end = body_text_start
            + link
                .text_range
                .1
                .saturating_sub(leading_trim)
                .min(trimmed.len());
        if adj_end > adj_start {
            ctx.hyperlinks.push(WordEntityHyperlink {
                start: adj_start,
                end: adj_end,
                url: link.url.clone(),
            });
        }
    }
    for fn_ref in &p.footnote_refs {
        let adj = body_text_start
            + fn_ref
                .para_byte_offset
                .saturating_sub(leading_trim)
                .min(trimmed.len());
        ctx.note_citations.push(WordNoteCitation {
            note_id: fn_ref.id,
            is_endnote: false,
            byte_offset: adj,
        });
    }
    for en_ref in &p.endnote_refs {
        let adj = body_text_start
            + en_ref
                .para_byte_offset
                .saturating_sub(leading_trim)
                .min(trimmed.len());
        ctx.note_citations.push(WordNoteCitation {
            note_id: en_ref.id,
            is_endnote: true,
            byte_offset: adj,
        });
    }

    let origin = if !in_subcontainer && p.heading_level.is_some() {
        WordFieldOrigin::Heading
    } else if looks_like_caption(trimmed) {
        WordFieldOrigin::Caption
    } else {
        default_origin
    };

    emit_paragraph_subspan_parts(
        block_id,
        location,
        origin,
        start,
        body_text_start,
        leading_trim,
        trimmed.len(),
        end,
        ctx,
    );

    if !in_subcontainer
        && let Some(level) = p.heading_level
        && !p.is_toc
    {
        ctx.headings.push(Heading {
            title: trimmed.to_owned(),
            level: usize::from(level),
            start,
            previous_end: if start == 0 { 0 } else { previous_end },
        });
    }

    Some(start)
}

#[allow(clippy::too_many_arguments)]
fn emit_paragraph_subspan_parts(
    block_id: u32,
    fallback_location: &LocalPageLocation,
    origin: WordFieldOrigin,
    start: usize,
    body_text_start: usize,
    leading_trim: usize,
    trimmed_len: usize,
    end: usize,
    ctx: &mut AssembleCtx<'_>,
) {
    let Some(subspans) = ctx.source.pagination.subspans_for_block(block_id) else {
        ctx.parts.push(WordSourcePart {
            range: start..end,
            block_id,
            origin,
            location: fallback_location.clone(),
        });
        return;
    };
    if subspans.is_empty() {
        ctx.parts.push(WordSourcePart {
            range: start..end,
            block_id,
            origin,
            location: fallback_location.clone(),
        });
        return;
    }

    let trim_end = leading_trim + trimmed_len;
    let mut emitted_any = false;
    if body_text_start > start {
        let marker_loc = subspans
            .first()
            .map_or_else(|| fallback_location.clone(), |s| s.location.clone());
        ctx.parts.push(WordSourcePart {
            range: start..body_text_start,
            block_id,
            origin,
            location: marker_loc,
        });
        emitted_any = true;
    }

    let mut cursor = body_text_start;
    for sub in subspans {
        let s = sub.raw_range.start.max(leading_trim);
        let e = sub.raw_range.end.min(trim_end);
        if s >= e {
            continue;
        }
        let doc_s = (body_text_start + (s - leading_trim)).max(cursor);
        let doc_e = (body_text_start + (e - leading_trim)).min(end);
        if doc_s >= doc_e {
            continue;
        }
        if doc_s > cursor && !ctx.text[cursor..doc_s].trim().is_empty() {
            ctx.parts.push(WordSourcePart {
                range: cursor..doc_s,
                block_id,
                origin,
                location: LocalPageLocation::Unavailable {
                    reason: crate::domain::WordPageUnavailableReason::LocalAlignmentFailed,
                },
            });
        }
        ctx.parts.push(WordSourcePart {
            range: doc_s..doc_e,
            block_id,
            origin,
            location: sub.location.clone(),
        });
        emitted_any = true;
        cursor = doc_e;
    }
    if cursor < end && !ctx.text[cursor..end].trim().is_empty() {
        ctx.parts.push(WordSourcePart {
            range: cursor..end,
            block_id,
            origin,
            location: LocalPageLocation::Unavailable {
                reason: crate::domain::WordPageUnavailableReason::LocalAlignmentFailed,
            },
        });
        emitted_any = true;
    }
    if !emitted_any {
        ctx.parts.push(WordSourcePart {
            range: start..end,
            block_id,
            origin,
            location: fallback_location.clone(),
        });
    }
}

struct CellSegment {
    text: String,
    block_id: u32,
    location: LocalPageLocation,
    is_space: bool,
}

#[derive(Default)]
struct CollectedCell {
    segments: Vec<CellSegment>,
    media: Vec<WordMediaAnchor>,
    formulas: Vec<WordFormulaBlock>,
    hyperlinks: Vec<(usize, usize, String)>,
    note_citations: Vec<(i64, bool, usize)>,
}

impl CollectedCell {
    fn has_visible_text(&self) -> bool {
        self.segments
            .iter()
            .any(|seg| !seg.is_space && !seg.text.trim().is_empty())
    }
}

#[allow(clippy::too_many_lines)]
fn emit_table(table: &WordTable, ctx: &mut AssembleCtx<'_>) {
    // Collect per-cell segments in exact block-ID lockstep with `paginator::collect_block_alignment_units`.
    // Block formulas inside cells are NEVER concatenated into canonical cell text (D04).
    let mut collected_rows: Vec<(bool, Vec<CollectedCell>)> = Vec::with_capacity(table.rows.len());
    for row in &table.rows {
        let mut cells = Vec::new();
        for cell in &row.cells {
            if cell.merged_master.is_some() {
                continue;
            }
            let mut collected = CollectedCell::default();
            collect_cell_segments(&cell.blocks, ctx.source, ctx.next_block_id, &mut collected);
            cells.push(collected);
        }
        collected_rows.push((row.is_logical_header, cells));
    }

    let any_visible_row = collected_rows
        .iter()
        .any(|(_, cells)| cells.iter().any(CollectedCell::has_visible_text));

    if !any_visible_row {
        let fallback_offset = (!ctx.text.is_empty()).then_some(ctx.text.len());
        for (_, cells) in &collected_rows {
            for cell in cells {
                register_cell_attachments(cell, fallback_offset, ctx);
            }
        }
        return;
    }

    let _ = ctx.append_block_separator();
    let table_start = ctx.text.len();
    let mut header_lines = Vec::new();
    let mut emitted_row_count = 0usize;

    for (is_header, cells) in &collected_rows {
        let row_has_text = cells.iter().any(CollectedCell::has_visible_text);
        if !row_has_text {
            let off = Some(ctx.text.len());
            for cell in cells {
                register_cell_attachments(cell, off, ctx);
            }
            continue;
        }
        if emitted_row_count > 0 {
            ctx.text.push('\n');
        }
        emitted_row_count += 1;
        let row_start = ctx.text.len();

        // Framing pipes are marked `WordFieldOrigin::SyntheticSeparator` so they never fabricate
        // verbatim text hits or borrow real cell page numbers (D04).
        push_synthetic_separator("| ", ctx);
        for (ci, cell) in cells.iter().enumerate() {
            if ci > 0 {
                push_synthetic_separator(" | ", ctx);
            }
            let cell_doc_start = ctx.text.len();
            for seg in &cell.segments {
                let s = ctx.text.len();
                ctx.text.push_str(&seg.text);
                let e = ctx.text.len();
                if !seg.is_space && !seg.text.trim().is_empty() {
                    ctx.parts.push(WordSourcePart {
                        range: s..e,
                        block_id: seg.block_id,
                        origin: WordFieldOrigin::TableCell,
                        location: seg.location.clone(),
                    });
                }
            }
            register_cell_attachments(cell, Some(cell_doc_start), ctx);
        }
        push_synthetic_separator(" |", ctx);
        let row_end = ctx.text.len();

        if *is_header {
            header_lines.push(ctx.text[row_start..row_end].to_owned());
        }
    }
    let table_end = ctx.text.len();

    if !header_lines.is_empty() {
        ctx.table_header_spans.push((
            table_start..table_end,
            header_lines.join("\n"),
            table.table_id,
            table.logical_header_rows,
        ));
    }
}

fn push_synthetic_separator(sep: &str, ctx: &mut AssembleCtx<'_>) {
    let start = ctx.text.len();
    ctx.text.push_str(sep);
    let end = ctx.text.len();
    ctx.parts.push(WordSourcePart {
        range: start..end,
        block_id: 0,
        origin: WordFieldOrigin::SyntheticSeparator,
        location: LocalPageLocation::Unavailable {
            reason: crate::domain::WordPageUnavailableReason::NoTextEvidence,
        },
    });
}

fn register_cell_attachments(
    cell: &CollectedCell,
    cell_doc_start: Option<usize>,
    ctx: &mut AssembleCtx<'_>,
) {
    let base = cell_doc_start.unwrap_or(0);
    for (s, e, url) in &cell.hyperlinks {
        if cell_doc_start.is_some() && e > s {
            ctx.hyperlinks.push(WordEntityHyperlink {
                start: base + *s,
                end: base + *e,
                url: url.clone(),
            });
        }
    }
    for &(note_id, is_endnote, rel_off) in &cell.note_citations {
        ctx.note_citations.push(WordNoteCitation {
            note_id,
            is_endnote,
            byte_offset: base + rel_off,
        });
    }
    for anchor in &cell.media {
        if !anchor.hidden {
            register_image_anchor(anchor, cell_doc_start, None, ctx);
        }
    }
    for formula in &cell.formulas {
        register_formula_occurrence(formula, cell_doc_start, None, ctx);
    }
}

#[allow(clippy::too_many_lines)]
fn collect_cell_segments(
    blocks: &[WordBlock],
    source: &WordPreparedSource,
    next_block_id: &mut u32,
    out: &mut CollectedCell,
) {
    for b in blocks {
        match b {
            WordBlock::Paragraph(p) => {
                let bid = *next_block_id;
                *next_block_id = next_block_id.saturating_add(1);
                let leading_trim = p.text.len().saturating_sub(p.text.trim_start().len());
                let trimmed = p.text.trim();
                let cell_byte_before: usize = out.segments.iter().map(|s| s.text.len()).sum();
                if !trimmed.is_empty() {
                    if out.has_visible_text() {
                        out.segments.push(CellSegment {
                            text: " ".to_owned(),
                            block_id: bid,
                            location: LocalPageLocation::Unavailable {
                                reason: crate::domain::WordPageUnavailableReason::NoTextEvidence,
                            },
                            is_space: true,
                        });
                    }
                    let para_rel_start: usize = out.segments.iter().map(|s| s.text.len()).sum();
                    let trim_end = leading_trim + trimmed.len();
                    let fallback = source.pagination.location_for_block(bid);
                    if let Some(subspans) = source.pagination.subspans_for_block(bid)
                        && !subspans.is_empty()
                    {
                        let mut cursor = leading_trim;
                        for sub in subspans {
                            let s = sub.raw_range.start.max(leading_trim).max(cursor);
                            let e = sub.raw_range.end.min(trim_end);
                            if s >= e {
                                continue;
                            }
                            if s > cursor {
                                let gap_text = sanitize_cell_text(&p.text[cursor..s]);
                                let is_space = gap_text.trim().is_empty();
                                out.segments.push(CellSegment {
                                    text: gap_text,
                                    block_id: bid,
                                    location: LocalPageLocation::Unavailable {
                                        reason: crate::domain::WordPageUnavailableReason::LocalAlignmentFailed,
                                    },
                                    is_space,
                                });
                            }
                            let seg_text = sanitize_cell_text(&p.text[s..e]);
                            let is_space = seg_text.trim().is_empty();
                            out.segments.push(CellSegment {
                                text: seg_text,
                                block_id: bid,
                                location: sub.location.clone(),
                                is_space,
                            });
                            cursor = e;
                        }
                        if cursor < trim_end {
                            let tail = sanitize_cell_text(&p.text[cursor..trim_end]);
                            let is_space = tail.trim().is_empty();
                            out.segments.push(CellSegment {
                                text: tail,
                                block_id: bid,
                                location: LocalPageLocation::Unavailable {
                                    reason: crate::domain::WordPageUnavailableReason::LocalAlignmentFailed,
                                },
                                is_space,
                            });
                        }
                    } else {
                        out.segments.push(CellSegment {
                            text: sanitize_cell_text(trimmed),
                            block_id: bid,
                            location: fallback,
                            is_space: false,
                        });
                    }
                    for link in &p.hyperlinks {
                        let s = para_rel_start
                            + link
                                .text_range
                                .0
                                .saturating_sub(leading_trim)
                                .min(trimmed.len());
                        let e = para_rel_start
                            + link
                                .text_range
                                .1
                                .saturating_sub(leading_trim)
                                .min(trimmed.len());
                        if e > s {
                            out.hyperlinks.push((s, e, link.url.clone()));
                        }
                    }
                }
                for fn_ref in &p.footnote_refs {
                    out.note_citations.push((fn_ref.id, false, cell_byte_before));
                }
                for en_ref in &p.endnote_refs {
                    out.note_citations.push((en_ref.id, true, cell_byte_before));
                }
                out.media.extend(p.media.iter().cloned());
            }
            WordBlock::Table(nested) => {
                for r in &nested.rows {
                    let mut first_cell = true;
                    for c in &r.cells {
                        if c.merged_master.is_none() {
                            if !first_cell && out.has_visible_text() {
                                out.segments.push(CellSegment {
                                    text: "; ".to_owned(),
                                    block_id: 0,
                                    location: LocalPageLocation::Unavailable {
                                        reason: crate::domain::WordPageUnavailableReason::NoTextEvidence,
                                    },
                                    is_space: true,
                                });
                            }
                            first_cell = false;
                            collect_cell_segments(&c.blocks, source, next_block_id, out);
                        }
                    }
                }
            }
            WordBlock::Formula(f) => {
                *next_block_id = next_block_id.saturating_add(1);
                // Display formulas inside cells NEVER enter canonical cell text (D04)!
                out.formulas.push(f.clone());
            }
            WordBlock::TextBox { blocks: inner, .. } => {
                collect_cell_segments(inner, source, next_block_id, out);
            }
        }
    }
}

fn sanitize_cell_text(s: &str) -> String {
    s.replace(['\n', '\r', '\u{000C}'], " ")
}

fn register_image_anchor(
    anchor: &WordMediaAnchor,
    doc_byte_offset: Option<usize>,
    nearby_caption: Option<&str>,
    ctx: &mut AssembleCtx<'_>,
) {
    let location = ctx.source.pagination.location_for_media(&anchor.occurrence_id);
    let (blob_sha256, mime, width, height, byte_size, render_status) =
        match ctx.source.normalized_images.get(&anchor.part_path) {
            Some(Ok(img)) => {
                ctx.register_blob(&img.blob_sha256, &img.bytes);
                (
                    Some(img.blob_sha256.clone()),
                    Some(img.mime.clone()),
                    Some(img.width),
                    Some(img.height),
                    Some(img.bytes.len() as u64),
                    MediaRenderStatus::Ready,
                )
            }
            Some(Err(reason)) => (
                None,
                None,
                None,
                None,
                None,
                MediaRenderStatus::Skipped {
                    reason: format!("{reason:?}"),
                },
            ),
            None => (
                None,
                None,
                None,
                None,
                None,
                MediaRenderStatus::Skipped {
                    reason: "unloaded_media_part".to_owned(),
                },
            ),
        };

    // Skip explicitly decorative images or 1–4px spacers ONLY when they lack alt text, title,
    // AND nearby caption (D25).
    if (anchor.decorative
        || matches!(
            ctx.source.normalized_images.get(&anchor.part_path),
            Some(Err(zg_ooxml::media::ImageSkipReason::DecorativeSpacer { .. }))
        ))
        && anchor.alt_text.is_none()
        && anchor.title.is_none()
        && nearby_caption.is_none()
    {
        return;
    }

    ctx.occurrences.push(PositionedOccurrence {
        occurrence: MediaOccurrence {
            occurrence_id: anchor.occurrence_id.clone(),
            kind: WordMediaKind::Image,
            blob_sha256,
            mime,
            width,
            height,
            byte_size,
            alt_text: anchor.alt_text.clone(),
            title: anchor.title.clone(),
            caption: nearby_caption.map(str::to_owned),
            formula_linear: None,
            formula_label: None,
            section_entity_id: None,
            context_span_refs: Vec::new(),
            location,
            render_status,
            source_part: Some(anchor.part_path.clone()),
        },
        doc_byte_offset,
        nearby_context: nearby_caption.map(str::to_owned),
    });
}

fn register_formula_occurrence(
    formula: &WordFormulaBlock,
    doc_byte_offset: Option<usize>,
    nearby: Option<&str>,
    ctx: &mut AssembleCtx<'_>,
) {
    let location = ctx.source.pagination.location_for_media(&formula.occurrence_id);
    let (blob_sha256, mime, width, height, byte_size, render_status) =
        match ctx.source.rendered_formulas.get(&formula.occurrence_id) {
            Some(Ok(png)) => {
                ctx.register_blob(&png.blob_sha256, &png.bytes);
                (
                    Some(png.blob_sha256.clone()),
                    Some(png.mime.clone()),
                    Some(png.width),
                    Some(png.height),
                    Some(png.bytes.len() as u64),
                    MediaRenderStatus::Ready,
                )
            }
            Some(Err(failure)) => (
                None,
                None,
                None,
                None,
                None,
                MediaRenderStatus::Failed {
                    reason: format!("{failure:?}"),
                },
            ),
            None => (
                None,
                None,
                None,
                None,
                None,
                MediaRenderStatus::Failed {
                    reason: "formula_not_rendered".to_owned(),
                },
            ),
        };

    ctx.occurrences.push(PositionedOccurrence {
        occurrence: MediaOccurrence {
            occurrence_id: formula.occurrence_id.clone(),
            kind: WordMediaKind::Formula,
            blob_sha256,
            mime,
            width,
            height,
            byte_size,
            alt_text: None,
            title: None,
            caption: None,
            formula_linear: (!formula.linear_text.trim().is_empty())
                .then(|| formula.linear_text.trim().to_owned()),
            formula_label: formula.label.clone(),
            section_entity_id: None,
            context_span_refs: Vec::new(),
            location,
            render_status,
            source_part: None,
        },
        doc_byte_offset,
        nearby_context: nearby.map(str::to_owned),
    });
}

/// Partition an untitled document's canonical text into non-overlapping `WordUnitKind::Body`
/// spans aligned on source-part (paragraph/table) boundaries (R3-B1 / T10).
fn partition_untitled_body(
    text: &str,
    parts: &[WordSourcePart],
    max_chars: usize,
) -> Vec<ByteSpan<usize>> {
    if parts.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut cur_start = parts[0].range.start;
    let mut cur_end = parts[0].range.end;

    for part in &parts[1..] {
        let candidate_len = utf16_len(&text[cur_start..part.range.end]);
        if candidate_len > max_chars && cur_end > cur_start {
            spans.push(cur_start..cur_end);
            cur_start = part.range.start;
        }
        cur_end = part.range.end;
    }
    if cur_end > cur_start {
        spans.push(cur_start..cur_end);
    }
    spans
}

fn trim_byte_span(text: &str, span: ByteSpan<usize>) -> ByteSpan<usize> {
    let slice = &text[span.clone()];
    let lead = slice.len() - slice.trim_start().len();
    let trimmed_end = slice.trim_end().len();
    if lead >= trimmed_end {
        span.start..span.start
    } else {
        (span.start + lead)..(span.start + trimmed_end)
    }
}

fn rebase_parts(
    all_parts: &[WordSourcePart],
    span: &ByteSpan<usize>,
    section_text: &str,
) -> Vec<WordSourcePart> {
    let mut out = Vec::new();
    for part in all_parts {
        if part.range.end <= span.start || part.range.start >= span.end {
            continue;
        }
        let s = part.range.start.max(span.start) - span.start;
        let e = part.range.end.min(span.end) - span.start;
        if s < e
            && e <= section_text.len()
            && section_text.is_char_boundary(s)
            && section_text.is_char_boundary(e)
        {
            out.push(WordSourcePart {
                range: s..e,
                block_id: part.block_id,
                origin: part.origin,
                location: part.location.clone(),
            });
        }
    }
    out
}

fn detect_adjacent_caption(blocks: &[WordBlock], idx: usize) -> Option<String> {
    if let Some(WordBlock::Paragraph(next)) = blocks.get(idx + 1) {
        let t = next.text.trim();
        if looks_like_caption(t) {
            return Some(t.to_owned());
        }
    }
    if idx > 0
        && let Some(WordBlock::Paragraph(prev)) = blocks.get(idx - 1)
    {
        let t = prev.text.trim();
        if looks_like_caption(t) {
            return Some(t.to_owned());
        }
    }
    None
}

fn detect_adjacent_text(blocks: &[WordBlock], idx: usize) -> Option<String> {
    if idx > 0
        && let Some(WordBlock::Paragraph(prev)) = blocks.get(idx - 1)
    {
        let t = prev.text.trim();
        if !t.is_empty() {
            return Some(t.chars().take(160).collect());
        }
    }
    if let Some(WordBlock::Paragraph(next)) = blocks.get(idx + 1) {
        let t = next.text.trim();
        if !t.is_empty() {
            return Some(t.chars().take(160).collect());
        }
    }
    None
}

fn looks_like_caption(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.starts_with("figure ")
        || lower.starts_with("fig.")
        || lower.starts_with("fig ")
        || lower.starts_with("table ")
        || s.trim().starts_with("图")
        || s.trim().starts_with("表")
}

fn resolve_options(options: ChunkOptions) -> Result<(usize, usize), EngineError> {
    let max_chars = options.max_chunk_chars.unwrap_or(DEFAULT_WORD_CHUNK_CHARS);
    let overlap_chars = options
        .chunk_overlap_chars
        .unwrap_or(DEFAULT_WORD_CHUNK_OVERLAP_CHARS);
    if max_chars == 0 {
        return Err(EngineError::invalid_argument(
            "Word extractor requires a positive integer chunk size",
        ));
    }
    if overlap_chars >= max_chars {
        return Err(EngineError::invalid_argument(
            "Word extractor requires overlap to be smaller than chunk size",
        ));
    }
    Ok((max_chars, overlap_chars))
}

/// Bind `MediaOccurrence::section_entity_id` after final `EntityId`s are assigned during indexing.
pub(crate) fn bind_occurrence_section_ids(
    entities: &[crate::domain::Entity],
    occurrences: &mut [MediaOccurrence],
) {
    let mut occ_to_entity: HashMap<&str, String> = HashMap::new();
    for entity in entities {
        if let Some(EntityMetadata::Word(meta)) = entity.metadata()
            && !meta.retrieval_only
            && matches!(meta.unit_kind, WordUnitKind::Section | WordUnitKind::Body)
        {
            for attached in &meta.attached_media {
                occ_to_entity
                    .entry(attached.occurrence_id.as_str())
                    .or_insert_with(|| entity.id().as_str().to_owned());
            }
        }
    }
    for occ in occurrences {
        if occ.section_entity_id.is_none()
            && let Some(eid) = occ_to_entity.get(occ.occurrence_id.as_str())
        {
            occ.section_entity_id = Some(eid.clone());
        }
    }
}

#[cfg(test)]
mod tests;
