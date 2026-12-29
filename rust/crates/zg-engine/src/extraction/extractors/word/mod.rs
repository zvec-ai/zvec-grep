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
mod traversal;

use std::collections::{HashMap, HashSet};
use std::ops::Range as ByteSpan;
use std::sync::Arc;

use zg_ooxml::docx::table::WordTable;
use zg_ooxml::{WordBlock, WordFormulaBlock, WordMediaAnchor, WordParagraph};

use crate::EngineError;
use crate::domain::{
    Content, EntityMetadata, EntitySourceMap, LocalPageLocation, MediaEntityRef, MediaKind,
    MediaOccurrence, MediaRenderStatus, Range, WordAttachedMedia, WordEntityHyperlink,
    WordFieldOrigin, WordLocationPart, WordMetadata, WordNoteCitation, WordRange, WordSourceMap,
    WordSourcePart, WordTableCellMeta, WordTableMeta, WordUnitKind,
};
use crate::extraction::chunking::text_fragments;
use crate::extraction::sectioning::{Heading, split_sections};
use crate::extraction::{
    ChunkOptions, ExtractedBlob, ExtractedEntity, ExtractedFragment, ExtractionOutput,
    chunk_options_for_metadata,
};
use crate::utils::{take_utf16, utf16_len};

#[cfg(test)]
pub(crate) use paginator::{
    DisabledWordPaginator, LibreOfficePaginatorConfig, LibreOfficePdfPaginator, RenderedMediaProof,
    WordPaginationResult, WordPaginatorPort, align_document_with_page_texts,
    align_document_with_page_texts_and_media_proof,
};
#[cfg(test)]
pub(crate) use service::WordPrepareOutcome;
pub(crate) use service::{WordExtractionPort, WordExtractionService, WordPreparedSource};

const DEFAULT_WORD_CHUNK_CHARS: usize = 3_600;
const DEFAULT_WORD_CHUNK_OVERLAP_CHARS: usize = 540;
/// Maximum UTF-16 code units carried by a logical table header `vector_prefix` (D15).
const MAX_TABLE_HEADER_VECTOR_PREFIX_CHARS: usize = 1_024;
/// Target byte window around an occurrence anchor for focused `context_span_refs` (D16).
const MAX_CONTEXT_SPAN_REF_BYTES: usize = 800;

/// Structural coordinate record for an emitted paragraph in the assembled document.
#[derive(Clone, Debug)]
struct AssembledParaLoc {
    doc_span: ByteSpan<usize>,
    body_para_start: Option<u32>,
    body_para_end: Option<u32>,
    cached_page: Option<u32>,
}

/// Full structured table provenance collected during document assembly (D14).
#[derive(Clone, Debug)]
struct AssembledTableInfo {
    table_id: u32,
    body_table_index: Option<u32>,
    cached_page: Option<u32>,
    col_count: u32,
    logical_header_rows: u32,
    parent_cell: Option<(u32, u32, u32)>,
    doc_span: ByteSpan<usize>,
    header_doc_span: Option<ByteSpan<usize>>,
    row_spans: Vec<(u32, bool, ByteSpan<usize>)>,
    cells: Vec<WordTableCellMeta>,
}

/// Extracted canonical text, provenance parts, headings, media anchors, and structured tables
/// assembled from one [`WordPreparedSource`].
struct AssembledWordDoc {
    text: String,
    parts: Vec<WordSourcePart>,
    para_locs: Vec<AssembledParaLoc>,
    headings: Vec<Heading>,
    /// Structured tables (including nested child tables) with doc-relative byte spans (D14).
    tables: Vec<AssembledTableInfo>,
    /// Preserved external hyperlinks positioned in main document `text` (D13).
    hyperlinks: Vec<WordEntityHyperlink>,
    /// Preserved footnote/endnote citation sites positioned in main document `text` (D13).
    note_citations: Vec<WordNoteCitation>,
    /// Separately assembled footnotes and endnotes with independent provenance (D13).
    notes: Vec<AssembledWordNote>,
    /// Media occurrences positioned at their anchor byte offset inside `text` (when anchored in text).
    occurrences: Vec<PositionedOccurrence>,
    /// Deduplicated binary blobs to write to the index's `media.sqlite`.
    blobs: Vec<ExtractedBlob>,
}

struct AssembledWordNote {
    note_id: i64,
    is_endnote: bool,
    text: String,
    parts: Vec<WordSourcePart>,
    tables: Vec<AssembledTableInfo>,
    hyperlinks: Vec<WordEntityHyperlink>,
    /// Indices into `AssembledWordDoc::occurrences` belonging to this note.
    occurrence_indices: Vec<(usize, Option<usize>)>,
}

struct PositionedOccurrence {
    occurrence: MediaOccurrence,
    /// Anchor offset in assembled `text` (`None` for orphan/image-only docs with empty text).
    doc_byte_offset: Option<usize>,
    /// Owning section breadcrumb (`scope → heading`) populated during section/note binding (D16 / D22).
    owner_section_path: Option<String>,
}

type CitingSectionInfo = (Option<String>, Option<usize>, Option<String>);

/// Parse only the text needed by grep. No layout engine, media rendering or embedding inputs.
pub(crate) fn extract_for_search(
    bytes: &[u8],
    limits: &zg_ooxml::OoxmlLimits,
) -> Result<Vec<ExtractedEntity>, EngineError> {
    let parsed = zg_ooxml::parse_docx(bytes, limits)
        .map_err(|err| EngineError::invalid_argument(format!("Cannot parse DOCX: {err}")))?;
    let source = WordPreparedSource {
        document: parsed.document,
        pagination: paginator::WordPaginationResult::unavailable(
            crate::domain::WordPageUnavailableReason::PaginationDisabled,
            None,
            false,
        ),
        normalized_images: HashMap::new(),
        rendered_formulas: HashMap::new(),
        derivation_fingerprint: String::new(),
        derived_status: crate::domain::FileDerivedStatus::Complete,
        warnings: Vec::new(),
    };
    Ok(extract_document(&source, None, false)?.fragments)
}

/// Extract searchable entities, lossless [`WordSourceMap`]s, file-level [`MediaOccurrence`]s,
/// and content-addressed [`ExtractedBlob`]s from a prepared Word document.
pub(crate) fn extract(
    source: &WordPreparedSource,
    options: ChunkOptions,
    multimodal_enabled: bool,
) -> Result<ExtractionOutput, EngineError> {
    extract_document(source, Some(options), multimodal_enabled)
}

#[allow(clippy::too_many_lines)]
fn extract_document(
    source: &WordPreparedSource,
    chunks: Option<ChunkOptions>,
    multimodal_enabled: bool,
) -> Result<ExtractionOutput, EngineError> {
    let (max_chars, overlap_chars) = resolve_options(chunks.unwrap_or_default())?;
    let fragments_for =
        |text: &str, map: &WordSourceMap, tables: &[WordTableMeta], metadata: &EntityMetadata| {
            if chunks.is_none() {
                return vec![ExtractedFragment::from_range(Range::Full)];
            }
            let (max, overlap) =
                chunk_options_for_metadata(max_chars, overlap_chars, Some(metadata));
            word_structure_fragments(text, map, tables, max, overlap)
        };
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
        // Pre-sort anchored occurrence indices by doc byte offset for O(log M) per-section binding (D27).
        let mut anchored_occ_indices: Vec<(usize, usize)> = assembled
            .occurrences
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.doc_byte_offset.map(|off| (off, i)))
            .collect();
        anchored_occ_indices.sort_by_key(|&(off, idx)| (off, idx));
        let mut claimed_occs = vec![false; assembled.occurrences.len()];
        let section_spans: Vec<WordSectionUnit> = if assembled.headings.is_empty() {
            // Untitled-document fallback (R3-B1 / T10 / D15): partition on atomic table/row and
            // paragraph boundaries so fitting table rows are NEVER split across body entities!
            let body_unit_budget = max_chars.saturating_mul(4).max(max_chars);
            partition_untitled_body(
                &assembled.text,
                &assembled.parts,
                &assembled.tables,
                body_unit_budget,
            )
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
            let trimmed_span = trim_byte_span(&assembled.text, span.clone());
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

            // Collect media occurrences anchored inside this section span via binary search (D27),
            // attaching focused nearby paragraph span references via pre-indexed paragraph spans (D16 / D27).
            let sec_path = format_section_path(scope.as_deref(), heading.as_deref());
            let section_para_spans = split_paragraph_spans(&section_text);
            let mut attached_media = Vec::new();
            let occ_lo = anchored_occ_indices.partition_point(|&(off, _)| off < span.start);
            for &(off, occ_idx) in &anchored_occ_indices[occ_lo..] {
                if off > span.end {
                    break;
                }
                if claimed_occs[occ_idx] {
                    continue;
                }
                claimed_occs[occ_idx] = true;
                let pos_occ = &mut assembled.occurrences[occ_idx];
                let local_off = off
                    .saturating_sub(trimmed_span.start)
                    .min(section_text.len());
                let ctx_span =
                    focused_context_span_indexed(&section_text, &section_para_spans, local_off);
                if !ctx_span.is_empty() && !pos_occ.occurrence.context_span_refs.contains(&ctx_span)
                {
                    pos_occ.occurrence.context_span_refs.push(ctx_span);
                }
                if pos_occ.owner_section_path.is_none() {
                    pos_occ.owner_section_path.clone_from(&sec_path);
                }
                attached_media.push(to_attached_media(&pos_occ.occurrence, Some(local_off)));
            }

            // Rebase ALL overlapping structured tables (including multi-table sections, merges,
            // cross-entity logical headers, and nested child tables) into entity-local coordinates (D14 / D15).
            let section_tables = rebase_tables(
                &assembled.tables,
                &assembled.text,
                &trimmed_span,
                section_text.len(),
            );
            let top_level_tables: Vec<&WordTableMeta> = section_tables
                .iter()
                .filter(|t| t.parent_cell.is_none())
                .collect();
            let (table_id, logical_header_rows) = if top_level_tables.len() == 1 {
                (
                    Some(top_level_tables[0].table_id),
                    Some(top_level_tables[0].logical_header_rows),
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
                .filter(|c| {
                    c.byte_offset >= trimmed_span.start && c.byte_offset <= trimmed_span.end
                })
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

            let (location_part, body_para_range, body_table_index, table_row_range) =
                resolve_entity_location(
                    &source_map.parts,
                    &assembled.para_locs,
                    &top_level_tables,
                    &trimmed_span,
                );
            let approx_page = if source.document.has_cached_page_breaks {
                resolve_entity_approx_page(&assembled.para_locs, &assembled.tables, &trimmed_span)
            } else {
                None
            };

            let metadata = EntityMetadata::Word(WordMetadata {
                heading,
                level,
                scope,
                owner_section_path: None,
                unit_kind,
                retrieval_only: false,
                table_id,
                logical_header_rows,
                tables: section_tables.clone(),
                attached_media,
                hyperlinks: section_hyperlinks,
                note_citations: section_note_citations,
                note_id: None,
                pagination_status: Some(source.pagination.document_status.clone()),
                location_part,
                body_para_range,
                body_table_index,
                table_row_range,
                approx_page,
                author: None,
            });

            let fragments = fragments_for(&section_text, &source_map, &section_tables, &metadata);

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
        let note_sec_path = format_section_path(scope.as_deref(), heading.as_deref());

        let note_para_spans = split_paragraph_spans(&note_text);
        let mut attached_media = Vec::new();
        for &(occ_idx, local_off_raw) in &note.occurrence_indices {
            if let Some(pos_occ) = assembled.occurrences.get_mut(occ_idx) {
                let local_off = local_off_raw
                    .map(|off| off.saturating_sub(trimmed_span.start).min(note_text.len()));
                let ctx_span = focused_context_span_indexed(
                    &note_text,
                    &note_para_spans,
                    local_off.unwrap_or(0),
                );
                if !ctx_span.is_empty() && !pos_occ.occurrence.context_span_refs.contains(&ctx_span)
                {
                    pos_occ.occurrence.context_span_refs.push(ctx_span);
                }
                if pos_occ.owner_section_path.is_none() {
                    pos_occ.owner_section_path.clone_from(&note_sec_path);
                }
                attached_media.push(to_attached_media(&pos_occ.occurrence, local_off));
            }
        }
        let note_tables = rebase_tables(&note.tables, &note.text, &trimmed_span, note_text.len());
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
            owner_section_path: None,
            unit_kind,
            retrieval_only: false,
            table_id: None,
            logical_header_rows: None,
            tables: note_tables.clone(),
            attached_media,
            hyperlinks: note_hyperlinks,
            note_citations: Vec::new(),
            note_id: Some(note.note_id),
            pagination_status: Some(source.pagination.document_status.clone()),
            location_part: WordLocationPart::Footnote,
            body_para_range: None,
            body_table_index: None,
            table_row_range: None,
            approx_page: None,
            author: None,
        });
        let fragments = fragments_for(&note_text, &source_map, &note_tables, &metadata);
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

    if chunks.is_none() {
        return Ok(ExtractionOutput::simple(entities, None));
    }

    // --- Media & Formula Entities (v2.2 §5.2 four-layer representation) ---
    for pos_occ in &assembled.occurrences {
        let occ = &pos_occ.occurrence;
        let proxy_text = build_media_proxy_text(occ);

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
                let pages = occ
                    .location
                    .to_word_aggregate()
                    .unwrap_or_else(|| {
                        crate::domain::PageLocateAggregate::unavailable(
                            crate::domain::WordPageUnavailableReason::LocalAlignmentFailed,
                        )
                    })
                    .into_coarse_only();
                let range = Range::Word(Arc::new(WordRange {
                    unit_ordinal,
                    pages,
                }));
                unit_ordinal = unit_ordinal.saturating_add(1);

                let unit_kind = match occ.kind {
                    MediaKind::Image => WordUnitKind::Media,
                    MediaKind::Formula => WordUnitKind::Formula,
                };
                entities.push(ExtractedEntity {
                    source_range: range,
                    source_map: None,
                    content: Content::MediaRef(media_ref),
                    metadata: Some(EntityMetadata::Word(WordMetadata {
                        owner_section_path: pos_occ.owner_section_path.clone(),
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
                    pos_occ.owner_section_path.clone(),
                    text,
                    &source.pagination.document_status,
                );
            }
        } else {
            // Text-only workspace (T22):
            // - Never emit visual `Content::MediaRef`.
            // - Emit retrieval-only text proxy ONLY when alt-text / title / caption / OMML linear text exists.
            // - Uncaptioned image with no alt text produces ZERO entities (retained solely in `media_occurrences`!).
            if let Some(text) = proxy_text {
                emit_text_media_proxy(
                    &mut entities,
                    &mut unit_ordinal,
                    occ,
                    pos_occ.owner_section_path.clone(),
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
    owner_section_path: Option<String>,
    proxy_text: String,
    pagination_status: &crate::domain::WordDocumentPaginationStatus,
) {
    if proxy_text.trim().is_empty() {
        return;
    }
    let origin = match occ.kind {
        MediaKind::Formula => WordFieldOrigin::FormulaLinear,
        MediaKind::Image => WordFieldOrigin::AltText,
    };
    let word_loc = occ
        .location
        .as_word()
        .cloned()
        .unwrap_or(LocalPageLocation::Unavailable {
            reason: crate::domain::WordPageUnavailableReason::LocalAlignmentFailed,
        });
    let part = WordSourcePart {
        range: 0..proxy_text.len(),
        block_id: *unit_ordinal + 1,
        origin,
        location: word_loc.clone(),
    };
    let source_map = WordSourceMap {
        document_start: 0,
        text_len: proxy_text.len(),
        document_pagination: pagination_status.clone(),
        parts: vec![part],
    };
    let pages = word_loc.to_aggregate();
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
            owner_section_path,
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

/// Build native proxy text for a media or formula occurrence without duplicating shared
/// adjacent section prose into multiple formula FTS documents (D16).
/// Adjacent prose is linked via focused `context_span_refs` and hydrated on demand.
fn build_media_proxy_text(occ: &MediaOccurrence) -> Option<String> {
    let mut parts = Vec::new();
    match occ.kind {
        MediaKind::Formula => {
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
        MediaKind::Image => {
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
        location: occ
            .location
            .as_word()
            .cloned()
            .unwrap_or(LocalPageLocation::Unavailable {
                reason: crate::domain::WordPageUnavailableReason::LocalAlignmentFailed,
            }),
        render_status: occ.render_status.clone(),
        projection_status: occ.projection_status.clone(),
        anchor_byte_offset,
    }
}

#[allow(clippy::too_many_lines)]
fn assemble_document(source: &WordPreparedSource) -> AssembledWordDoc {
    let mut text = String::new();
    let mut parts: Vec<WordSourcePart> = Vec::new();
    let mut para_locs: Vec<AssembledParaLoc> = Vec::new();
    let mut headings: Vec<Heading> = Vec::new();
    let mut tables: Vec<AssembledTableInfo> = Vec::new();
    let mut hyperlinks: Vec<WordEntityHyperlink> = Vec::new();
    let mut note_citations: Vec<WordNoteCitation> = Vec::new();
    let mut occurrences: Vec<PositionedOccurrence> = Vec::new();
    let mut blobs: Vec<ExtractedBlob> = Vec::new();
    let mut seen_blob_shas: HashSet<String> = HashSet::new();
    // D27: Single canonical block-ID cursor shared with `paginator.rs`!
    let mut block_cursor = traversal::CanonicalBlockCursor::new(&source.document);

    {
        let mut ctx = AssembleCtx {
            source,
            text: &mut text,
            parts: &mut parts,
            para_locs: &mut para_locs,
            headings: &mut headings,
            tables: &mut tables,
            hyperlinks: &mut hyperlinks,
            note_citations: &mut note_citations,
            occurrences: &mut occurrences,
            blobs: &mut blobs,
            seen_blob_shas: &mut seen_blob_shas,
            block_cursor: &mut block_cursor,
        };
        visit_top_blocks(
            &source.document.blocks,
            false,
            WordFieldOrigin::Body,
            &mut ctx,
        );
    }

    // Assemble each footnote and endnote into its own buffer (consuming block IDs in exact
    // lockstep from `block_cursor`!) so notes associate with their citing section (D13 / D27).
    let mut notes: Vec<AssembledWordNote> = Vec::new();
    for (is_endnote, origin, note_list) in [
        (false, WordFieldOrigin::Footnote, &source.document.footnotes),
        (true, WordFieldOrigin::Endnote, &source.document.endnotes),
    ] {
        for note in note_list {
            let mut note_text = String::new();
            let mut note_parts = Vec::new();
            let mut note_para_locs = Vec::new();
            let mut note_headings = Vec::new();
            let mut note_tables = Vec::new();
            let mut note_hyperlinks = Vec::new();
            let mut note_cites = Vec::new();
            let occ_start = occurrences.len();
            {
                let mut note_ctx = AssembleCtx {
                    source,
                    text: &mut note_text,
                    parts: &mut note_parts,
                    para_locs: &mut note_para_locs,
                    headings: &mut note_headings,
                    tables: &mut note_tables,
                    hyperlinks: &mut note_hyperlinks,
                    note_citations: &mut note_cites,
                    occurrences: &mut occurrences,
                    blobs: &mut blobs,
                    seen_blob_shas: &mut seen_blob_shas,
                    block_cursor: &mut block_cursor,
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
                    tables: note_tables,
                    hyperlinks: note_hyperlinks,
                    occurrence_indices: occ_indices,
                });
            }
        }
    }

    AssembledWordDoc {
        text,
        parts,
        para_locs,
        headings,
        tables,
        hyperlinks,
        note_citations,
        notes,
        occurrences,
        blobs,
    }
}

struct AssembleCtx<'a, 'doc> {
    source: &'doc WordPreparedSource,
    text: &'a mut String,
    parts: &'a mut Vec<WordSourcePart>,
    para_locs: &'a mut Vec<AssembledParaLoc>,
    headings: &'a mut Vec<Heading>,
    tables: &'a mut Vec<AssembledTableInfo>,
    hyperlinks: &'a mut Vec<WordEntityHyperlink>,
    note_citations: &'a mut Vec<WordNoteCitation>,
    occurrences: &'a mut Vec<PositionedOccurrence>,
    blobs: &'a mut Vec<ExtractedBlob>,
    seen_blob_shas: &'a mut HashSet<String>,
    block_cursor: &'a mut traversal::CanonicalBlockCursor<'doc>,
}

impl AssembleCtx<'_, '_> {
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

struct ParagraphEmitInfo {
    body_text_start: usize,
    leading_trim: usize,
    trimmed_len: usize,
    fallback_offset: Option<usize>,
}

impl ParagraphEmitInfo {
    fn anchor_offset(&self, para_byte_offset: usize) -> Option<usize> {
        if self.trimmed_len == 0 {
            self.fallback_offset
        } else {
            let rel = para_byte_offset
                .saturating_sub(self.leading_trim)
                .min(self.trimmed_len);
            Some(self.body_text_start + rel)
        }
    }
}

// A floating drawing belongs to its anchor paragraph. Only inline drawings have
// a reliable insertion point within the text of the run.
fn image_offset(anchor: &WordMediaAnchor, paragraph: &WordParagraph) -> usize {
    match anchor.placement {
        zg_ooxml::MediaPlacement::Inline => anchor.para_byte_offset,
        zg_ooxml::MediaPlacement::FloatingAnchor | zg_ooxml::MediaPlacement::Vml => {
            paragraph.text.len()
        }
    }
}

fn visit_top_blocks(
    blocks: &[WordBlock],
    in_subcontainer: bool,
    default_origin: WordFieldOrigin,
    ctx: &mut AssembleCtx<'_, '_>,
) {
    for (idx, block) in blocks.iter().enumerate() {
        match block {
            WordBlock::Paragraph(p) => {
                let bid = ctx.block_cursor.next_paragraph_id(p);
                let loc = ctx.source.pagination.location_for_block(bid);

                let nearby_caption = detect_adjacent_caption(blocks, idx);
                let emit_info = emit_paragraph(p, bid, &loc, in_subcontainer, default_origin, ctx);

                // Register visible images after adjusting for paragraph trimming and list prefixes (D16).
                for anchor in &p.media {
                    if anchor.hidden {
                        continue;
                    }
                    let anchor_offset = emit_info.anchor_offset(image_offset(anchor, p));
                    register_image_anchor(anchor, anchor_offset, nearby_caption.as_deref(), ctx);
                }
            }
            WordBlock::Table(table) => {
                emit_table(table, ctx);
            }
            WordBlock::Formula(formula) => {
                let bid = ctx.block_cursor.next_formula_id(formula);
                // Preserve offset 0 even at document start so subsequent prose/captions bind
                // context_span_refs and section_entity_id (D16; pure formula-only docs still
                // skip the text-section loop when `assembled.text` stays empty!).
                let anchor_offset = Some(ctx.text.len());
                register_formula_occurrence(formula, anchor_offset, ctx);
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
    ctx: &mut AssembleCtx<'_, '_>,
) -> ParagraphEmitInfo {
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
        return ParagraphEmitInfo {
            body_text_start: cite_off,
            leading_trim,
            trimmed_len: 0,
            // Preserve `Some(0)` at document start so leading standalone images still anchor into
            // the opening section / adjacent forward caption when subsequent text exists (D16)!
            fallback_offset: Some(cite_off),
        };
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

    if p.body_para_index.is_some() || p.cached_page.is_some() {
        ctx.para_locs.push(AssembledParaLoc {
            doc_span: start..end,
            body_para_start: p.body_para_index,
            body_para_end: p.body_para_end_index.or(p.body_para_index),
            cached_page: p.cached_page,
        });
    }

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

    ParagraphEmitInfo {
        body_text_start,
        leading_trim,
        trimmed_len: trimmed.len(),
        fallback_offset: Some(start),
    }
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
    ctx: &mut AssembleCtx<'_, '_>,
) {
    let emit_marker = |ctx: &mut AssembleCtx<'_, '_>| {
        if body_text_start > start {
            // Independently verified list marker location (D01): never blindly inherits body text pages!
            let marker_loc = ctx.source.pagination.location_for_list_marker(block_id);
            ctx.parts.push(WordSourcePart {
                range: start..body_text_start,
                block_id,
                origin,
                location: marker_loc,
            });
            return true;
        }
        false
    };

    let Some(subspans) = ctx.source.pagination.subspans_for_block(block_id) else {
        let _ = emit_marker(ctx);
        if end > body_text_start {
            ctx.parts.push(WordSourcePart {
                range: body_text_start..end,
                block_id,
                origin,
                location: fallback_location.clone(),
            });
        }
        return;
    };
    if subspans.is_empty() {
        let _ = emit_marker(ctx);
        if end > body_text_start {
            ctx.parts.push(WordSourcePart {
                range: body_text_start..end,
                block_id,
                origin,
                location: fallback_location.clone(),
            });
        }
        return;
    }

    let trim_end = leading_trim + trimmed_len;
    let mut emitted_any = emit_marker(ctx);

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
    row_index: u32,
    col_index: u32,
    row_span: u32,
    col_span: u32,
    merged_master: Option<(u32, u32)>,
    segments: Vec<CellSegment>,
    /// Cell-relative `(anchor, byte_offset, adjacent_caption)` (D16).
    media: Vec<(WordMediaAnchor, usize, Option<String>)>,
    /// Cell-relative `(formula, byte_offset)` (D16).
    formulas: Vec<(WordFormulaBlock, usize)>,
    hyperlinks: Vec<(usize, usize, String)>,
    note_citations: Vec<(i64, bool, usize)>,
    /// Nested child tables recorded with cell-relative spans (D14).
    nested_tables: Vec<AssembledTableInfo>,
}

impl CollectedCell {
    fn has_visible_text(&self) -> bool {
        self.segments
            .iter()
            .any(|seg| !seg.is_space && !seg.text.trim().is_empty())
    }

    fn current_byte_len(&self) -> usize {
        self.segments.iter().map(|s| s.text.len()).sum()
    }
}

struct CollectedRow {
    row_index: u32,
    is_logical_header: bool,
    cells: Vec<CollectedCell>,
}

#[allow(clippy::too_many_lines)]
fn emit_table(table: &WordTable, ctx: &mut AssembleCtx<'_, '_>) {
    // Collect per-cell segments in exact block-ID lockstep with `paginator::collect_block_alignment_units`.
    // Block formulas inside cells are NEVER concatenated into canonical cell text (D04).
    let mut collected_rows: Vec<CollectedRow> = Vec::with_capacity(table.rows.len());
    for row in &table.rows {
        let mut cells = Vec::with_capacity(row.cells.len());
        for cell in &row.cells {
            if cell.merged_master.is_some() {
                // Keep continuation cell coordinate metadata for D14 without duplicating master text.
                cells.push(CollectedCell {
                    row_index: cell.row_index,
                    col_index: cell.col_index,
                    row_span: cell.row_span,
                    col_span: cell.col_span,
                    merged_master: cell.merged_master,
                    ..CollectedCell::default()
                });
                continue;
            }
            let mut collected = CollectedCell {
                row_index: cell.row_index,
                col_index: cell.col_index,
                row_span: cell.row_span,
                col_span: cell.col_span,
                merged_master: None,
                ..CollectedCell::default()
            };
            collect_cell_segments(
                &cell.blocks,
                Some((table.table_id, cell.row_index, cell.col_index)),
                ctx.source,
                ctx.block_cursor,
                &mut collected,
            );
            cells.push(collected);
        }
        collected_rows.push(CollectedRow {
            row_index: row.row_index,
            is_logical_header: row.is_logical_header,
            cells,
        });
    }

    let any_visible_row = collected_rows
        .iter()
        .any(|row| row.cells.iter().any(CollectedCell::has_visible_text));

    if !any_visible_row {
        let fallback_offset = Some(ctx.text.len());
        for row in &collected_rows {
            for cell in &row.cells {
                register_cell_attachments(cell, fallback_offset, ctx);
            }
        }
        return;
    }

    let _ = ctx.append_block_separator();
    let table_start = ctx.text.len();
    let mut header_start: Option<usize> = None;
    let mut header_end: Option<usize> = None;
    let mut row_spans: Vec<(u32, bool, ByteSpan<usize>)> = Vec::new();
    let mut cell_metas: Vec<WordTableCellMeta> = Vec::new();
    let mut nested_to_push: Vec<AssembledTableInfo> = Vec::new();
    let mut emitted_row_count = 0usize;

    for row in &collected_rows {
        let row_has_text = row.cells.iter().any(CollectedCell::has_visible_text);
        if !row_has_text {
            // D14: Record zero-length structured cell metadata EVEN for pure vertical-merge
            // continuation rows or empty rows so continuation coordinates & `merged_master`
            // are never dropped!
            let anchor_off = ctx.text.len();
            for cell in &row.cells {
                cell_metas.push(WordTableCellMeta {
                    row_index: cell.row_index,
                    col_index: cell.col_index,
                    row_span: cell.row_span,
                    col_span: cell.col_span,
                    merged_master: cell.merged_master,
                    is_logical_header: row.is_logical_header,
                    start: anchor_off,
                    end: anchor_off,
                });
                register_cell_attachments(cell, Some(anchor_off), ctx);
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
        let mut rendered_cell_idx = 0usize;
        for cell in &row.cells {
            if cell.merged_master.is_some() {
                // Record vertical-merge continuation cell coordinates in structured table metadata (D14).
                cell_metas.push(WordTableCellMeta {
                    row_index: cell.row_index,
                    col_index: cell.col_index,
                    row_span: cell.row_span,
                    col_span: cell.col_span,
                    merged_master: cell.merged_master,
                    is_logical_header: row.is_logical_header,
                    start: row_start,
                    end: row_start,
                });
                continue;
            }
            if rendered_cell_idx > 0 {
                push_synthetic_separator(" | ", ctx);
            }
            rendered_cell_idx += 1;
            let cell_doc_start = ctx.text.len();
            for seg in &cell.segments {
                let s = ctx.text.len();
                ctx.text.push_str(&seg.text);
                let e = ctx.text.len();
                if !seg.text.trim().is_empty() {
                    let origin = if seg.is_space || seg.block_id == 0 {
                        WordFieldOrigin::SyntheticSeparator
                    } else {
                        WordFieldOrigin::TableCell
                    };
                    ctx.parts.push(WordSourcePart {
                        range: s..e,
                        block_id: seg.block_id,
                        origin,
                        location: seg.location.clone(),
                    });
                }
            }
            let cell_doc_end = ctx.text.len();
            cell_metas.push(WordTableCellMeta {
                row_index: cell.row_index,
                col_index: cell.col_index,
                row_span: cell.row_span,
                col_span: cell.col_span,
                merged_master: None,
                is_logical_header: row.is_logical_header,
                start: cell_doc_start,
                end: cell_doc_end,
            });
            for nested in &cell.nested_tables {
                nested_to_push.push(shift_assembled_table(nested, cell_doc_start));
            }
            register_cell_attachments(cell, Some(cell_doc_start), ctx);
        }
        push_synthetic_separator(" |", ctx);
        let row_end = ctx.text.len();
        row_spans.push((row.row_index, row.is_logical_header, row_start..row_end));

        if row.is_logical_header {
            if header_start.is_none() {
                header_start = Some(row_start);
            }
            header_end = Some(row_end);
        }
    }
    let table_end = ctx.text.len();
    let header_doc_span = header_start.zip(header_end).map(|(s, e)| s..e);

    ctx.tables.push(AssembledTableInfo {
        table_id: table.table_id,
        body_table_index: table.body_table_index,
        cached_page: table.cached_page,
        col_count: table.col_count,
        logical_header_rows: table.logical_header_rows,
        parent_cell: table.parent_cell,
        doc_span: table_start..table_end,
        header_doc_span,
        row_spans,
        cells: cell_metas,
    });
    ctx.tables.extend(nested_to_push);
}

fn shift_assembled_table(t: &AssembledTableInfo, offset: usize) -> AssembledTableInfo {
    AssembledTableInfo {
        table_id: t.table_id,
        body_table_index: t.body_table_index,
        cached_page: t.cached_page,
        col_count: t.col_count,
        logical_header_rows: t.logical_header_rows,
        parent_cell: t.parent_cell,
        doc_span: (t.doc_span.start + offset)..(t.doc_span.end + offset),
        header_doc_span: t
            .header_doc_span
            .as_ref()
            .map(|r| (r.start + offset)..(r.end + offset)),
        row_spans: t
            .row_spans
            .iter()
            .map(|(ri, h, r)| (*ri, *h, (r.start + offset)..(r.end + offset)))
            .collect(),
        cells: t
            .cells
            .iter()
            .map(|c| WordTableCellMeta {
                start: c.start + offset,
                end: c.end + offset,
                ..c.clone()
            })
            .collect(),
    }
}

fn push_synthetic_separator(sep: &str, ctx: &mut AssembleCtx<'_, '_>) {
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
    ctx: &mut AssembleCtx<'_, '_>,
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
    for (anchor, rel_off, nearby_caption) in &cell.media {
        if !anchor.hidden {
            let off = cell_doc_start.map(|b| b + *rel_off);
            register_image_anchor(anchor, off, nearby_caption.as_deref(), ctx);
        }
    }
    for (formula, rel_off) in &cell.formulas {
        let off = cell_doc_start.map(|b| b + *rel_off);
        register_formula_occurrence(formula, off, ctx);
    }
}

#[allow(clippy::too_many_lines)]
fn collect_cell_segments(
    blocks: &[WordBlock],
    parent_cell: Option<(u32, u32, u32)>,
    source: &WordPreparedSource,
    block_cursor: &mut traversal::CanonicalBlockCursor<'_>,
    out: &mut CollectedCell,
) {
    for (block_idx, b) in blocks.iter().enumerate() {
        match b {
            WordBlock::Paragraph(p) => {
                let bid = block_cursor.next_paragraph_id(p);
                let nearby_caption = (!p.media.is_empty())
                    .then(|| detect_adjacent_caption(blocks, block_idx))
                    .flatten();
                let leading_trim = p.text.len().saturating_sub(p.text.trim_start().len());
                let trimmed = p.text.trim();
                let cell_byte_before = out.current_byte_len();
                let para_rel_start = if trimmed.is_empty() {
                    cell_byte_before
                } else {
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
                    let rel_start = out.current_byte_len();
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
                        let s = rel_start
                            + link
                                .text_range
                                .0
                                .saturating_sub(leading_trim)
                                .min(trimmed.len());
                        let e = rel_start
                            + link
                                .text_range
                                .1
                                .saturating_sub(leading_trim)
                                .min(trimmed.len());
                        if e > s {
                            out.hyperlinks.push((s, e, link.url.clone()));
                        }
                    }
                    rel_start
                };
                for fn_ref in &p.footnote_refs {
                    let rel = para_rel_start
                        + fn_ref
                            .para_byte_offset
                            .saturating_sub(leading_trim)
                            .min(trimmed.len());
                    out.note_citations.push((fn_ref.id, false, rel));
                }
                for en_ref in &p.endnote_refs {
                    let rel = para_rel_start
                        + en_ref
                            .para_byte_offset
                            .saturating_sub(leading_trim)
                            .min(trimmed.len());
                    out.note_citations.push((en_ref.id, true, rel));
                }
                for anchor in &p.media {
                    let rel = para_rel_start
                        + image_offset(anchor, p)
                            .saturating_sub(leading_trim)
                            .min(trimmed.len());
                    out.media
                        .push((anchor.clone(), rel, nearby_caption.clone()));
                }
            }
            WordBlock::Table(nested) => {
                // Record nested table structured coordinates & cell spans (D14)!
                let nested_start = out.current_byte_len();
                let mut nested_rows = Vec::new();
                let mut nested_cells = Vec::new();
                let mut nested_header_start: Option<usize> = None;
                let mut nested_header_end: Option<usize> = None;
                for r in &nested.rows {
                    let row_start = out.current_byte_len();
                    let mut first_cell = true;
                    for c in &r.cells {
                        if c.merged_master.is_some() {
                            nested_cells.push(WordTableCellMeta {
                                row_index: c.row_index,
                                col_index: c.col_index,
                                row_span: c.row_span,
                                col_span: c.col_span,
                                merged_master: c.merged_master,
                                is_logical_header: r.is_logical_header,
                                start: row_start,
                                end: row_start,
                            });
                            continue;
                        }
                        if !first_cell && out.has_visible_text() {
                            out.segments.push(CellSegment {
                                text: "; ".to_owned(),
                                block_id: 0,
                                location: LocalPageLocation::Unavailable {
                                    reason:
                                        crate::domain::WordPageUnavailableReason::NoTextEvidence,
                                },
                                is_space: true,
                            });
                        }
                        first_cell = false;
                        let nc_start = out.current_byte_len();
                        collect_cell_segments(
                            &c.blocks,
                            Some((nested.table_id, c.row_index, c.col_index)),
                            source,
                            block_cursor,
                            out,
                        );
                        let nc_end = out.current_byte_len();
                        nested_cells.push(WordTableCellMeta {
                            row_index: c.row_index,
                            col_index: c.col_index,
                            row_span: c.row_span,
                            col_span: c.col_span,
                            merged_master: None,
                            is_logical_header: r.is_logical_header,
                            start: nc_start,
                            end: nc_end,
                        });
                    }
                    let row_end = out.current_byte_len();
                    if row_end > row_start {
                        nested_rows.push((r.row_index, r.is_logical_header, row_start..row_end));
                        if r.is_logical_header {
                            if nested_header_start.is_none() {
                                nested_header_start = Some(row_start);
                            }
                            nested_header_end = Some(row_end);
                        }
                    }
                }
                let nested_end = out.current_byte_len();
                out.nested_tables.push(AssembledTableInfo {
                    table_id: nested.table_id,
                    body_table_index: nested.body_table_index,
                    cached_page: nested.cached_page,
                    col_count: nested.col_count,
                    logical_header_rows: nested.logical_header_rows,
                    parent_cell: nested.parent_cell.or(parent_cell),
                    doc_span: nested_start..nested_end,
                    header_doc_span: nested_header_start
                        .zip(nested_header_end)
                        .map(|(s, e)| s..e),
                    row_spans: nested_rows,
                    cells: nested_cells,
                });
            }
            WordBlock::Formula(f) => {
                let _ = block_cursor.next_formula_id(f);
                // Display formulas inside cells NEVER enter canonical cell text (D04)!
                let rel = out.current_byte_len();
                out.formulas.push((f.clone(), rel));
            }
            WordBlock::TextBox { blocks: inner, .. } => {
                collect_cell_segments(inner, parent_cell, source, block_cursor, out);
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
    ctx: &mut AssembleCtx<'_, '_>,
) {
    let location = ctx
        .source
        .pagination
        .location_for_media(&anchor.occurrence_id);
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
            Some(Err(
                zg_ooxml::media::ImageSkipReason::DecorativeSpacer { .. }
            ))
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
            kind: MediaKind::Image,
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
            location: crate::domain::MediaLocation::Word(location),
            render_status,
            projection_status: None,
            source_part: Some(anchor.part_path.clone()),
        },
        doc_byte_offset,
        owner_section_path: None,
    });
}

fn register_formula_occurrence(
    formula: &WordFormulaBlock,
    doc_byte_offset: Option<usize>,
    ctx: &mut AssembleCtx<'_, '_>,
) {
    let location = ctx
        .source
        .pagination
        .location_for_media(&formula.occurrence_id);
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
            kind: MediaKind::Formula,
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
            location: crate::domain::MediaLocation::Word(location),
            render_status,
            projection_status: None,
            source_part: None,
        },
        doc_byte_offset,
        owner_section_path: None,
    });
}

/// Partition an untitled document's canonical text into non-overlapping `WordUnitKind::Body`
/// spans respecting complete table and logical row boundaries (R3-B1 / T10 / D15).
///
/// Guarantees:
/// - A whole table fitting within `max_chars` is kept intact in one entity.
/// - A table exceeding `max_chars` is split strictly BETWEEN whole `row_spans` (NEVER splitting
///   a fitting table row mid-row across two body entities!).
fn partition_untitled_body(
    text: &str,
    parts: &[WordSourcePart],
    tables: &[AssembledTableInfo],
    max_chars: usize,
) -> Vec<ByteSpan<usize>> {
    if parts.is_empty() {
        return Vec::new();
    }
    let mut top_tables: Vec<&AssembledTableInfo> = tables
        .iter()
        .filter(|t| t.parent_cell.is_none() && t.doc_span.end > t.doc_span.start)
        .collect();
    top_tables.sort_by_key(|t| (t.doc_span.start, t.doc_span.end));

    // Build ordered atomic partition units: whole tables (when fitting), whole table rows
    // (when table exceeds `max_chars`), and paragraph/part spans outside tables.
    let mut units: Vec<ByteSpan<usize>> = Vec::new();
    let mut t_idx = 0usize;
    let mut p_idx = 0usize;

    while p_idx < parts.len() {
        while t_idx < top_tables.len() && top_tables[t_idx].doc_span.end <= parts[p_idx].range.start
        {
            t_idx += 1;
        }
        if let Some(table) = top_tables.get(t_idx)
            && parts[p_idx].range.start >= table.doc_span.start
            && parts[p_idx].range.start < table.doc_span.end
        {
            if utf16_len(&text[table.doc_span.clone()]) <= max_chars || table.row_spans.is_empty() {
                units.push(table.doc_span.clone());
            } else {
                for (_, _, rr) in &table.row_spans {
                    if rr.end > rr.start {
                        units.push(rr.clone());
                    }
                }
            }
            while p_idx < parts.len() && parts[p_idx].range.end <= table.doc_span.end {
                p_idx += 1;
            }
            t_idx += 1;
            continue;
        }
        // Group consecutive parts sharing the same `block_id` (same paragraph) outside tables.
        let bid = parts[p_idx].block_id;
        let u_start = parts[p_idx].range.start;
        let mut u_end = parts[p_idx].range.end;
        p_idx += 1;
        while p_idx < parts.len() && parts[p_idx].block_id == bid && bid != 0 {
            if top_tables
                .get(t_idx)
                .is_some_and(|t| parts[p_idx].range.start >= t.doc_span.start)
            {
                break;
            }
            u_end = parts[p_idx].range.end;
            p_idx += 1;
        }
        units.push(u_start..u_end);
    }

    if units.is_empty() {
        return Vec::new();
    }

    let mut spans = Vec::new();
    let mut cur_start = units[0].start;
    let mut cur_end = units[0].end;
    for unit in &units[1..] {
        let candidate_len = utf16_len(&text[cur_start..unit.end]);
        if candidate_len > max_chars && cur_end > cur_start {
            spans.push(cur_start..cur_end);
            cur_start = unit.start;
        }
        cur_end = unit.end;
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
    // D27: `all_parts` are emitted strictly monotonically by byte range -> binary search start!
    let start_idx = all_parts.partition_point(|part| part.range.end <= span.start);
    let mut out = Vec::new();
    for part in &all_parts[start_idx..] {
        if part.range.start >= span.end {
            break;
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

pub(super) fn looks_like_caption(s: &str) -> bool {
    let t = s.trim();
    let lower = t.to_ascii_lowercase();
    lower.starts_with("figure ")
        || lower.starts_with("fig.")
        || lower.starts_with("fig ")
        || lower.starts_with("diagram ")
        || lower.starts_with("chart ")
        || lower.starts_with("table ")
        || t.starts_with('图')
        || t.starts_with('表')
}

/// Format display section breadcrumb (`scope → heading`).
fn format_section_path(scope: Option<&str>, heading: Option<&str>) -> Option<String> {
    match (scope, heading) {
        (Some(s), Some(h)) if !s.is_empty() => Some(format!("{} > {h}", s.replace("::", " > "))),
        (None | Some(""), Some(h)) => Some(h.to_owned()),
        (Some(s), None) if !s.is_empty() => Some(s.replace("::", " > ")),
        _ => None,
    }
}

type ResolvedWordEntityLocation = (
    WordLocationPart,
    Option<(u32, u32)>,
    Option<u32>,
    Option<(u32, u32)>,
);

/// Derive the canonical Word container part and `python-docx`-aligned structural coordinates
/// for a section or untitled-body entity.
fn resolve_entity_location(
    local_parts: &[WordSourcePart],
    para_locs: &[AssembledParaLoc],
    top_level_tables: &[&WordTableMeta],
    span: &ByteSpan<usize>,
) -> ResolvedWordEntityLocation {
    let mut non_heading_origins = local_parts.iter().filter_map(|p| {
        if matches!(
            p.origin,
            WordFieldOrigin::Heading | WordFieldOrigin::SyntheticSeparator
        ) {
            None
        } else {
            Some(p.origin)
        }
    });
    let first_non_heading = non_heading_origins.next();
    let all_table_cells = first_non_heading == Some(WordFieldOrigin::TableCell)
        && non_heading_origins
            .clone()
            .all(|o| o == WordFieldOrigin::TableCell);
    let all_textbox = first_non_heading == Some(WordFieldOrigin::TextBox)
        && non_heading_origins.all(|o| o == WordFieldOrigin::TextBox);

    if all_table_cells && top_level_tables.len() == 1 {
        let tbl = top_level_tables[0];
        let row_range = tbl
            .row_ranges
            .iter()
            .map(|(ri, _, _, _)| ri.saturating_add(1))
            .fold(None, |acc: Option<(u32, u32)>, r| match acc {
                Some((lo, hi)) => Some((lo.min(r), hi.max(r))),
                None => Some((r, r)),
            });
        return (
            WordLocationPart::Table,
            None,
            tbl.body_table_index,
            row_range,
        );
    }

    if all_textbox {
        return (WordLocationPart::Textbox, None, None, None);
    }

    let body_para_range = para_locs
        .iter()
        .filter(|pl| pl.doc_span.end > span.start && pl.doc_span.start < span.end)
        .filter_map(|pl| {
            Some((
                pl.body_para_start?,
                pl.body_para_end.or(pl.body_para_start)?,
            ))
        })
        .fold(None, |acc: Option<(u32, u32)>, (s, e)| match acc {
            Some((lo, hi)) => Some((lo.min(s), hi.max(e))),
            None => Some((s, e)),
        });
    (WordLocationPart::Body, body_para_range, None, None)
}

/// Minimum one-based cached page among overlapping paragraphs and tables when the document
/// contains `<w:lastRenderedPageBreak/>` markers.
fn resolve_entity_approx_page(
    para_locs: &[AssembledParaLoc],
    tables: &[AssembledTableInfo],
    span: &ByteSpan<usize>,
) -> Option<u32> {
    let para_min = para_locs
        .iter()
        .filter(|pl| pl.doc_span.end > span.start && pl.doc_span.start < span.end)
        .filter_map(|pl| pl.cached_page)
        .min();
    let table_min = tables
        .iter()
        .filter(|t| t.doc_span.end > span.start && t.doc_span.start < span.end)
        .filter_map(|t| t.cached_page)
        .min();
    match (para_min, table_min) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Pre-index non-empty `\n\n`-delimited paragraph byte spans ONCE per section (D27).
fn split_paragraph_spans(text: &str) -> Vec<ByteSpan<usize>> {
    let mut para_spans = Vec::new();
    let mut cursor = 0usize;
    for chunk in text.split("\n\n") {
        let end = cursor + chunk.len();
        if !chunk.trim().is_empty() {
            para_spans.push(cursor..end);
        }
        cursor = (end + 2).min(text.len());
    }
    para_spans
}

/// Compute a focused UTF-8 byte span around `local_offset` using pre-indexed paragraph spans
/// and O(log P) binary search (D16 / D27).
fn focused_context_span_indexed(
    text: &str,
    para_spans: &[ByteSpan<usize>],
    local_offset: usize,
) -> ByteSpan<usize> {
    if text.is_empty() {
        return 0..0;
    }
    if para_spans.is_empty() {
        return 0..text.len();
    }
    let anchor = clamp_to_char_boundary(text, local_offset.min(text.len()));
    let pos = para_spans.partition_point(|span| span.end < anchor);
    let target_idx = if pos >= para_spans.len() {
        para_spans.len() - 1
    } else if pos > 0 {
        let prev_dist = anchor.saturating_sub(para_spans[pos - 1].end);
        let cur_dist = para_spans[pos].start.saturating_sub(anchor);
        if prev_dist < cur_dist { pos - 1 } else { pos }
    } else {
        0
    };

    let mut span = para_spans[target_idx].clone();
    if target_idx > 0 {
        let cand_start = para_spans[target_idx - 1].start;
        if span.end.saturating_sub(cand_start) <= MAX_CONTEXT_SPAN_REF_BYTES {
            span.start = cand_start;
        }
    }
    if target_idx + 1 < para_spans.len() {
        let cand_end = para_spans[target_idx + 1].end;
        if cand_end.saturating_sub(span.start) <= MAX_CONTEXT_SPAN_REF_BYTES {
            span.end = cand_end;
        }
    }
    if span.end.saturating_sub(span.start) > MAX_CONTEXT_SPAN_REF_BYTES {
        let half = MAX_CONTEXT_SPAN_REF_BYTES / 2;
        let s = clamp_to_char_boundary(text, anchor.saturating_sub(half).max(span.start));
        let e = clamp_to_char_boundary_floor(text, (s + MAX_CONTEXT_SPAN_REF_BYTES).min(span.end));
        if e > s {
            span = s..e;
        }
    }
    span
}

fn clamp_to_char_boundary(text: &str, mut idx: usize) -> usize {
    idx = idx.min(text.len());
    while idx < text.len() && !text.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn clamp_to_char_boundary_floor(text: &str, mut idx: usize) -> usize {
    idx = idx.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Rebase structured [`AssembledTableInfo`] records into entity-local [`WordTableMeta`] (D14 / D15).
///
/// When a long table is partitioned across untitled body entities, any continuation entity whose
/// span excludes the original logical header rows preserves a bounded `logical_header_text` copy
/// from `full_text` so continuation chunks retain their vector header prefix without losing header
/// provenance (D15).
fn rebase_tables(
    all_tables: &[AssembledTableInfo],
    full_text: &str,
    span: &ByteSpan<usize>,
    section_len: usize,
) -> Vec<WordTableMeta> {
    let mut out = Vec::new();
    for t in all_tables {
        if t.doc_span.end <= span.start || t.doc_span.start >= span.end {
            continue;
        }
        let s = t.doc_span.start.max(span.start) - span.start;
        let e = (t.doc_span.end.min(span.end) - span.start).min(section_len);
        if e < s {
            continue;
        }
        let header_range = t.header_doc_span.as_ref().and_then(|hr| {
            if hr.end <= span.start || hr.start >= span.end {
                return None;
            }
            let hs = hr.start.max(span.start) - span.start;
            let he = (hr.end.min(span.end) - span.start).min(section_len);
            (he > hs).then_some((hs, he))
        });
        let logical_header_text = if header_range.is_none() {
            t.header_doc_span.as_ref().and_then(|hr| {
                let raw = full_text.get(hr.clone())?.trim();
                if raw.is_empty() {
                    return None;
                }
                let fitted = if utf16_len(raw) <= MAX_TABLE_HEADER_VECTOR_PREFIX_CHARS {
                    raw.to_owned()
                } else {
                    take_utf16(raw, MAX_TABLE_HEADER_VECTOR_PREFIX_CHARS)
                        .trim_end()
                        .to_owned()
                };
                (!fitted.is_empty()).then_some(fitted)
            })
        } else {
            None
        };
        let row_ranges = t
            .row_spans
            .iter()
            .filter_map(|(ri, is_hdr, rr)| {
                if rr.end <= span.start || rr.start >= span.end {
                    return None;
                }
                let rs = rr.start.max(span.start) - span.start;
                let re = (rr.end.min(span.end) - span.start).min(section_len);
                (re > rs).then_some((*ri, *is_hdr, rs, re))
            })
            .collect();
        let cells = t
            .cells
            .iter()
            .filter_map(|c| {
                if c.end < span.start || c.start > span.end {
                    return None;
                }
                let cs = c.start.max(span.start) - span.start;
                let ce = (c.end.min(span.end) - span.start).min(section_len);
                Some(WordTableCellMeta {
                    start: cs.min(ce),
                    end: ce,
                    ..c.clone()
                })
            })
            .collect();
        out.push(WordTableMeta {
            table_id: t.table_id,
            body_table_index: t.body_table_index,
            col_count: t.col_count,
            logical_header_rows: t.logical_header_rows,
            parent_cell: t.parent_cell,
            start: s,
            end: e,
            header_range,
            logical_header_text,
            row_ranges,
            cells,
        });
    }
    out
}

/// Structure-aware Word fragment chunker (D15 / v2.2 §6.1):
/// 1. Partitions section text into prose segments and top-level table segments so prose overlap
///    NEVER duplicates logical table headers into adjacent FTS fragments.
/// 2. Splits prose preferentially on verified page transitions -> paragraph breaks (`\n\n`)
///    -> line breaks -> UTF-8 safe fallback.
/// 3. Splits tables preferentially by whole row -> individual cell -> UTF-8 safe fallback,
///    attaching a single bounded logical header `vector_prefix` ONLY to continuation body rows.
#[allow(clippy::too_many_lines)]
fn word_structure_fragments(
    section_text: &str,
    source_map: &WordSourceMap,
    tables: &[WordTableMeta],
    content_max: usize,
    content_overlap: usize,
) -> Vec<ExtractedFragment> {
    if section_text.is_empty() {
        return Vec::new();
    }
    let mut top_tables: Vec<&WordTableMeta> = tables
        .iter()
        .filter(|t| t.parent_cell.is_none() && t.end > t.start && t.end <= section_text.len())
        .collect();
    top_tables.sort_by_key(|t| (t.start, t.end));

    // Fast path: entire entity fits in one fragment with no cross-entity table header prefix needed.
    if utf16_len(section_text) <= content_max
        && !top_tables.iter().any(|t| t.logical_header_text.is_some())
    {
        return vec![ExtractedFragment::from_range(Range::Full)];
    }

    let mut fragments: Vec<ExtractedFragment> = Vec::new();
    let mut cursor = 0usize;

    for table in top_tables {
        if table.start < cursor {
            continue;
        }
        if table.start > cursor {
            let prose_span = trim_byte_span(section_text, cursor..table.start);
            if prose_span.end > prose_span.start {
                chunk_prose_segment(
                    section_text,
                    prose_span,
                    source_map,
                    content_max,
                    content_overlap,
                    &mut fragments,
                );
            }
        }
        chunk_table_segment(section_text, source_map, table, content_max, &mut fragments);
        cursor = table.end;
    }

    if cursor < section_text.len() {
        let prose_span = trim_byte_span(section_text, cursor..section_text.len());
        if prose_span.end > prose_span.start {
            chunk_prose_segment(
                section_text,
                prose_span,
                source_map,
                content_max,
                content_overlap,
                &mut fragments,
            );
        }
    }

    if fragments.is_empty() {
        return text_fragments(section_text, content_max, content_overlap);
    }
    if fragments.len() == 1
        && fragments[0].vector_prefix.is_none()
        && let Range::Byte(br) = &fragments[0].range
        && br.start_offset() == 0
        && usize::try_from(br.end_offset()).ok() == Some(section_text.len())
    {
        fragments[0].range = Range::Full;
    }
    fragments
}

fn make_byte_fragment(
    start: usize,
    end: usize,
    vector_prefix: Option<String>,
) -> Option<ExtractedFragment> {
    if end <= start {
        return None;
    }
    let br =
        crate::domain::ByteRange::new(u64::try_from(start).ok()?, u64::try_from(end).ok()?).ok()?;
    Some(ExtractedFragment {
        range: Range::Byte(br),
        field_origin: None,
        vector_prefix,
    })
}

fn single_verified_page_at(source_map: &WordSourceMap, byte_offset: usize) -> Option<u32> {
    // D27: `source_map.parts` are strictly sorted by range -> O(log K) lookup instead of linear scan!
    let idx = source_map
        .parts
        .partition_point(|p| p.range.end <= byte_offset);
    let part = source_map.parts.get(idx)?;
    if part.range.start <= byte_offset && byte_offset < part.range.end {
        match &part.location {
            LocalPageLocation::VerifiedSpan { pages, .. } if pages.len() == 1 => Some(pages[0]),
            _ => None,
        }
    } else {
        None
    }
}

#[allow(clippy::too_many_lines)]
fn chunk_prose_segment(
    section_text: &str,
    span: ByteSpan<usize>,
    source_map: &WordSourceMap,
    content_max: usize,
    content_overlap: usize,
    out: &mut Vec<ExtractedFragment>,
) {
    let slice = &section_text[span.clone()];
    if utf16_len(slice) <= content_max {
        if let Some(frag) = make_byte_fragment(span.start, span.end, None) {
            out.push(frag);
        }
        return;
    }

    // Break prose into atomic paragraph spans, plus split at verified page transitions inside them.
    let mut units: Vec<(ByteSpan<usize>, Option<u32>)> = Vec::new();
    let mut para_cursor = span.start;
    for para in slice.split("\n\n") {
        let p_end = para_cursor + para.len();
        let trimmed = trim_byte_span(section_text, para_cursor..p_end);
        if trimmed.end > trimmed.start {
            // Check whether verified single-page parts split this paragraph cleanly (O(log K) start — D27).
            let mut sub_cursor = trimmed.start;
            let mut last_page = single_verified_page_at(source_map, sub_cursor);
            let part_start_idx = source_map
                .parts
                .partition_point(|p| p.range.end <= trimmed.start);
            for part in &source_map.parts[part_start_idx..] {
                if part.range.start >= trimmed.end {
                    break;
                }
                let ps = part.range.start.max(trimmed.start);
                let page = match &part.location {
                    LocalPageLocation::VerifiedSpan { pages, .. } if pages.len() == 1 => {
                        Some(pages[0])
                    }
                    _ => None,
                };
                if let (Some(lp), Some(cp)) = (last_page, page)
                    && cp != lp
                    && ps > sub_cursor
                {
                    let sub = trim_byte_span(section_text, sub_cursor..ps);
                    if sub.end > sub.start {
                        units.push((sub, Some(lp)));
                    }
                    sub_cursor = ps;
                }
                if page.is_some() {
                    last_page = page;
                }
            }
            let tail = trim_byte_span(section_text, sub_cursor..trimmed.end);
            if tail.end > tail.start {
                units.push((tail, last_page));
            }
        }
        para_cursor = (p_end + 2).min(span.end);
    }

    if units.is_empty() {
        push_fallback_text_fragments(section_text, span, content_max, content_overlap, None, out);
        return;
    }

    let mut idx = 0usize;
    while idx < units.len() {
        let (ref first_span, first_page) = units[idx];
        if utf16_len(&section_text[first_span.clone()]) > content_max {
            push_fallback_text_fragments(
                section_text,
                first_span.clone(),
                content_max,
                content_overlap,
                None,
                out,
            );
            idx += 1;
            continue;
        }
        let chunk_start = first_span.start;
        let mut chunk_end = first_span.end;
        let mut last_idx = idx;
        while last_idx + 1 < units.len() {
            let (ref next_span, next_page) = units[last_idx + 1];
            let cand_len = utf16_len(&section_text[chunk_start..next_span.end]);
            // Prefer stopping on verified page boundary once the chunk is at least 50% full.
            let page_break_prefer = first_page.is_some()
                && next_page.is_some()
                && next_page != first_page
                && utf16_len(&section_text[chunk_start..chunk_end]) >= content_max / 2;
            if cand_len > content_max || page_break_prefer {
                break;
            }
            chunk_end = next_span.end;
            last_idx += 1;
        }
        if let Some(frag) = make_byte_fragment(chunk_start, chunk_end, None) {
            out.push(frag);
        }
        if last_idx + 1 >= units.len() {
            break;
        }
        // Optional prose-only paragraph overlap (strictly bounded, never stepping backward infinitely).
        let mut next_idx = last_idx + 1;
        if content_overlap > 0 && last_idx > idx {
            let mut overlap_len = 0usize;
            let mut back = last_idx;
            while back > idx {
                let u_len = utf16_len(&section_text[units[back].0.clone()]);
                if overlap_len + u_len <= content_overlap {
                    overlap_len += u_len;
                    next_idx = back;
                    back -= 1;
                } else {
                    break;
                }
            }
        }
        idx = next_idx;
    }
}

#[allow(clippy::too_many_lines)]
fn chunk_table_segment(
    section_text: &str,
    source_map: &WordSourceMap,
    table: &WordTableMeta,
    content_max: usize,
    out: &mut Vec<ExtractedFragment>,
) {
    let table_span = table.start..table.end;

    // Bound logical table header `vector_prefix` ONCE per table, supporting both entity-local
    // `header_range` AND cross-entity `logical_header_text` carried from an earlier partition (D15).
    let bounded_header_prefix: Option<String> = table
        .header_range
        .and_then(|(hs, he)| section_text.get(hs..he))
        .or(table.logical_header_text.as_deref())
        .and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let budget = MAX_TABLE_HEADER_VECTOR_PREFIX_CHARS.min((content_max / 3).max(64));
            let fitted = if utf16_len(trimmed) <= budget {
                trimmed.to_owned()
            } else {
                take_utf16(trimmed, budget).trim_end().to_owned()
            };
            (!fitted.is_empty()).then_some(fitted)
        });

    let cross_entity_header = table.header_range.is_none() && table.logical_header_text.is_some();
    if utf16_len(&section_text[table_span.clone()]) <= content_max {
        let prefix = if cross_entity_header {
            bounded_header_prefix
        } else {
            None
        };
        if let Some(frag) = make_byte_fragment(table_span.start, table_span.end, prefix) {
            out.push(frag);
        }
        return;
    }

    if table.row_ranges.is_empty() {
        push_fallback_text_fragments(
            section_text,
            table_span,
            content_max,
            0,
            cross_entity_header
                .then_some(())
                .and(bounded_header_prefix.as_deref()),
            out,
        );
        return;
    }

    let mut header_rows: Vec<(u32, usize, usize)> = Vec::new();
    let mut body_rows: Vec<(u32, usize, usize)> = Vec::new();
    for &(ri, is_hdr, rs, re) in &table.row_ranges {
        if is_hdr {
            header_rows.push((ri, rs, re));
        } else {
            body_rows.push((ri, rs, re));
        }
    }

    let mut body_idx = 0usize;

    // 1. Emit logical header rows once in the first fragment, packing initial whole body rows if they fit!
    if let (Some(&(_, h_start, _)), Some(&(_, _, h_end))) =
        (header_rows.first(), header_rows.last())
    {
        if utf16_len(&section_text[h_start..h_end]) <= content_max {
            let mut end = h_end;
            while body_idx < body_rows.len() {
                let (_, _, re) = body_rows[body_idx];
                if utf16_len(&section_text[h_start..re]) <= content_max {
                    end = re;
                    body_idx += 1;
                } else {
                    break;
                }
            }
            if let Some(frag) = make_byte_fragment(h_start, end, None) {
                out.push(frag);
            }
        } else {
            for &(ri, rs, re) in &header_rows {
                emit_single_table_row(
                    section_text,
                    source_map,
                    table,
                    ri,
                    rs,
                    re,
                    content_max,
                    None,
                    out,
                );
            }
        }
    }

    // 2. Pack remaining whole body rows strictly AFTER the header (ZERO header duplication in FTS!),
    //    attaching the bounded `vector_prefix` to continuation body fragments (both intra-entity
    //    and cross-entity partitioned tables — D15)!
    let continuation_prefix = if header_rows.is_empty() && !cross_entity_header {
        None
    } else {
        bounded_header_prefix
    };
    while body_idx < body_rows.len() {
        let (row_id, row_start, row_end) = body_rows[body_idx];
        if utf16_len(&section_text[row_start..row_end]) > content_max {
            emit_single_table_row(
                section_text,
                source_map,
                table,
                row_id,
                row_start,
                row_end,
                content_max,
                continuation_prefix.as_deref(),
                out,
            );
            body_idx += 1;
            continue;
        }
        let chunk_start = row_start;
        let mut chunk_end = row_end;
        body_idx += 1;
        while body_idx < body_rows.len() {
            let (_, _, re) = body_rows[body_idx];
            if utf16_len(&section_text[chunk_start..re]) <= content_max {
                chunk_end = re;
                body_idx += 1;
            } else {
                break;
            }
        }
        if let Some(frag) = make_byte_fragment(chunk_start, chunk_end, continuation_prefix.clone())
        {
            out.push(frag);
        }
    }
}

/// Degrade a single oversized table row strictly along structural boundaries:
/// whole row -> whole cells -> cell-internal paragraphs (`block_id` groups) -> UTF-8 boundary (D15).
#[allow(clippy::too_many_arguments)]
fn emit_single_table_row(
    section_text: &str,
    source_map: &WordSourceMap,
    table: &WordTableMeta,
    row_index: u32,
    row_start: usize,
    row_end: usize,
    content_max: usize,
    vector_prefix: Option<&str>,
    out: &mut Vec<ExtractedFragment>,
) {
    if utf16_len(&section_text[row_start..row_end]) <= content_max {
        if let Some(frag) = make_byte_fragment(row_start, row_end, vector_prefix.map(str::to_owned))
        {
            out.push(frag);
        }
        return;
    }
    let row_cells: Vec<&WordTableCellMeta> = table
        .cells
        .iter()
        .filter(|c| c.row_index == row_index && c.merged_master.is_none() && c.end > c.start)
        .collect();
    if row_cells.is_empty() {
        push_fallback_text_fragments(
            section_text,
            row_start..row_end,
            content_max,
            0,
            vector_prefix,
            out,
        );
        return;
    }
    let mut ci = 0usize;
    while ci < row_cells.len() {
        let cs = row_cells[ci].start;
        let mut ce = row_cells[ci].end;
        if utf16_len(&section_text[cs..ce]) > content_max {
            emit_oversized_table_cell(
                section_text,
                source_map,
                cs..ce,
                content_max,
                vector_prefix,
                out,
            );
            ci += 1;
            continue;
        }
        ci += 1;
        while ci < row_cells.len() {
            let next_end = row_cells[ci].end;
            if utf16_len(&section_text[cs..next_end]) <= content_max {
                ce = next_end;
                ci += 1;
            } else {
                break;
            }
        }
        if let Some(frag) = make_byte_fragment(cs, ce, vector_prefix.map(str::to_owned)) {
            out.push(frag);
        }
    }
}

/// Degrade an oversized table cell by grouping its internal paragraphs (`WordSourcePart::block_id`)
/// before ever falling back to UTF-8 character splitting (D15).
fn emit_oversized_table_cell(
    section_text: &str,
    source_map: &WordSourceMap,
    cell_span: ByteSpan<usize>,
    content_max: usize,
    vector_prefix: Option<&str>,
    out: &mut Vec<ExtractedFragment>,
) {
    let start_idx = source_map
        .parts
        .partition_point(|p| p.range.end <= cell_span.start);
    let mut cell_paras: Vec<ByteSpan<usize>> = Vec::new();
    let mut cur_bid: Option<u32> = None;
    let mut cur_span: Option<ByteSpan<usize>> = None;

    for part in &source_map.parts[start_idx..] {
        if part.range.start >= cell_span.end {
            break;
        }
        if part.origin == WordFieldOrigin::SyntheticSeparator || part.block_id == 0 {
            continue;
        }
        let s = part.range.start.max(cell_span.start);
        let e = part.range.end.min(cell_span.end);
        if s >= e {
            continue;
        }
        if cur_bid == Some(part.block_id) {
            if let Some(span) = cur_span.as_mut() {
                span.end = span.end.max(e);
            }
        } else {
            if let Some(done) = cur_span.take() {
                cell_paras.push(done);
            }
            cur_bid = Some(part.block_id);
            cur_span = Some(s..e);
        }
    }
    if let Some(done) = cur_span.take() {
        cell_paras.push(done);
    }

    if cell_paras.len() <= 1 {
        push_fallback_text_fragments(section_text, cell_span, content_max, 0, vector_prefix, out);
        return;
    }

    let mut pi = 0usize;
    while pi < cell_paras.len() {
        let p_start = cell_paras[pi].start;
        let mut p_end = cell_paras[pi].end;
        if utf16_len(&section_text[p_start..p_end]) > content_max {
            push_fallback_text_fragments(
                section_text,
                p_start..p_end,
                content_max,
                0,
                vector_prefix,
                out,
            );
            pi += 1;
            continue;
        }
        pi += 1;
        while pi < cell_paras.len() {
            let next_end = cell_paras[pi].end;
            if utf16_len(&section_text[p_start..next_end]) <= content_max {
                p_end = next_end;
                pi += 1;
            } else {
                break;
            }
        }
        if let Some(frag) = make_byte_fragment(p_start, p_end, vector_prefix.map(str::to_owned)) {
            out.push(frag);
        }
    }
}

fn push_fallback_text_fragments(
    section_text: &str,
    span: ByteSpan<usize>,
    content_max: usize,
    content_overlap: usize,
    vector_prefix: Option<&str>,
    out: &mut Vec<ExtractedFragment>,
) {
    let sub = &section_text[span.clone()];
    for f in text_fragments(sub, content_max, content_overlap) {
        let (s, e) = match f.range {
            Range::Full => (span.start, span.end),
            Range::Byte(br) => (
                span.start + usize::try_from(br.start_offset()).unwrap_or(0),
                span.start + usize::try_from(br.end_offset()).unwrap_or(sub.len()),
            ),
            _ => continue,
        };
        if let Some(frag) = make_byte_fragment(s, e, vector_prefix.map(str::to_owned)) {
            out.push(frag);
        }
    }
}

fn resolve_options(options: ChunkOptions) -> Result<(usize, usize), EngineError> {
    if let (Some(max_chars), Some(overlap_chars)) =
        (options.max_chunk_chars, options.chunk_overlap_chars)
        && overlap_chars >= max_chars
    {
        return Err(EngineError::invalid_argument(
            "Word extractor requires overlap to be smaller than chunk size",
        ));
    }
    // D15: Cap Word chunk budget to `min(model_budget, DEFAULT_WORD_CHUNK_CHARS)` so large-context
    // models cannot blow up Word retrieval chunks past the designed target size!
    let max_chars = options
        .max_chunk_chars
        .map_or(DEFAULT_WORD_CHUNK_CHARS, |m| {
            m.min(DEFAULT_WORD_CHUNK_CHARS)
        });
    if max_chars == 0 {
        return Err(EngineError::invalid_argument(
            "Word extractor requires a positive integer chunk size",
        ));
    }
    let overlap_chars = options
        .chunk_overlap_chars
        .unwrap_or(DEFAULT_WORD_CHUNK_OVERLAP_CHARS)
        .min(max_chars.saturating_sub(1))
        .min(DEFAULT_WORD_CHUNK_OVERLAP_CHARS);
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
            && matches!(
                meta.unit_kind,
                WordUnitKind::Section
                    | WordUnitKind::Body
                    | WordUnitKind::Footnote
                    | WordUnitKind::Endnote
            )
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
#[cfg(test)]
pub(crate) use tests::build_docx;
