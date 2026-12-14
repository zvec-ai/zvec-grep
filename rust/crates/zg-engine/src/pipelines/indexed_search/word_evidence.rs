//! Structured multi-route retrieval evidence, candidate-level FTS exact-span
//! re-verification, and lossless Word page aggregation (v2.2 §7.1, T04/T05/T07/T21).

use std::ops::Range as ByteSpan;

use crate::{
    EngineError, EngineResult,
    api::context::{
        options::ContextRouteMode,
        result::{ContentRange, ContextRetrievalEvidence},
    },
    domain::{
        Content, EntityMetadata, FtsConfig, PageLocateAggregate, Range, WordPageCompleteness,
        WordPageUnavailableReason,
    },
};

use super::pipeline::{SearchEvidence, SearchHit};

/// Computed Word evidence, aggregated excerpt range, and deduplicated match ranges for one hit.
pub(super) struct WordHitEvidenceSummary {
    pub retrieval_evidence: Vec<ContextRetrievalEvidence>,
    pub excerpt_range: Option<ContentRange>,
    pub match_ranges: Vec<ContentRange>,
}

/// Build lossless per-route [`ContextRetrievalEvidence`] entries and aggregated Word coordinates
/// for a single indexed [`SearchHit`].
///
/// Enforces v2.2 §7.1:
/// - Vector routes NEVER emit verbatim `matched_pages` (only `evidence_pages`).
/// - Visual `Content::MediaRef` and non-verbatim fields (`AltText`, `FormulaLinear`,
///   `SyntheticLabel`) NEVER emit verbatim `matched_pages`.
/// - FTS routes on verbatim Word fields emit `matched_pages` ONLY when all query terms map
///   cleanly back to exact UTF-8 byte spans inside the hit fragment; otherwise they downgrade
///   conservatively to `evidence_pages` (T04).
pub(super) fn build_word_hit_evidence(
    hit: &SearchHit,
    fallback_group_id: &str,
    fts_config: Option<&FtsConfig>,
) -> EngineResult<WordHitEvidenceSummary> {
    let mut retrieval_evidence = Vec::with_capacity(hit.evidence.len());
    let mut all_match_ranges: Vec<ContentRange> = Vec::new();
    let mut combined_agg: Option<PageLocateAggregate> = None;
    let mut min_offset = usize::MAX;
    let mut max_offset = 0usize;

    let doc_start = hit
        .entity
        .word_source_map()
        .map_or(0usize, |m| m.document_start);

    for ev in &hit.evidence {
        let original_query_group_id = ev
            .original_group_id
            .clone()
            .unwrap_or_else(|| fallback_group_id.to_owned());
        let (entry, ev_agg, span_bounds) =
            evaluate_single_evidence(hit, ev, original_query_group_id, fts_config)?;
        for mr in &entry.match_ranges {
            all_match_ranges.push(mr.clone());
        }
        if let Some((s, e)) = span_bounds {
            min_offset = min_offset.min(s);
            max_offset = max_offset.max(e);
        }
        if let Some(agg) = ev_agg {
            match combined_agg.as_mut() {
                Some(existing) => existing.merge(&agg),
                None => combined_agg = Some(agg),
            }
        }
        retrieval_evidence.push(entry);
    }

    dedup_and_sort_match_ranges(&mut all_match_ranges);

    let excerpt_range = combined_agg.map(|agg| {
        let (start_byte_offset, end_byte_offset) = if min_offset <= max_offset {
            (min_offset, max_offset)
        } else {
            (doc_start, doc_start)
        };
        ContentRange::Word {
            verified_pages: agg.verified_pages,
            coarse_evidence_pages: agg.coarse_evidence_pages,
            completeness: agg.completeness,
            unavailable_reasons: agg.unavailable_reasons,
            start_byte_offset,
            end_byte_offset,
        }
    });

    Ok(WordHitEvidenceSummary {
        retrieval_evidence,
        excerpt_range,
        match_ranges: all_match_ranges,
    })
}

type EvaluatedEvidence = (
    ContextRetrievalEvidence,
    Option<PageLocateAggregate>,
    Option<(usize, usize)>,
);

#[allow(clippy::too_many_lines)]
fn evaluate_single_evidence(
    hit: &SearchHit,
    ev: &SearchEvidence,
    original_query_group_id: String,
    fts_config: Option<&FtsConfig>,
) -> EngineResult<EvaluatedEvidence> {
    let entity = &hit.entity;
    let field_origin = ev.fragment.field_origin;

    // 1. Visual / MediaRef entities never fabricate verbatim text matched_pages.
    if let Content::MediaRef(media_ref) = entity.content() {
        let base_agg = match entity.source_range() {
            Range::Word(wr) => wr.pages.clone().into_coarse_only(),
            _ => PageLocateAggregate {
                verified_pages: Vec::new(),
                coarse_evidence_pages: Vec::new(),
                completeness: WordPageCompleteness::Unavailable,
                unavailable_reasons: vec![WordPageUnavailableReason::LayoutEngineUnavailable],
            },
        };
        let entry = ContextRetrievalEvidence {
            original_query_group_id,
            route_id: ev.route_id.clone(),
            route_mode: ev.path,
            query: ev.query.clone(),
            fragment_id: ev.fragment.id.as_str().to_owned(),
            occurrence_id: Some(media_ref.occurrence_id.clone()),
            field_origin,
            match_ranges: Vec::new(),
            matched_pages: Vec::new(),
            evidence_pages: base_agg.coarse_evidence_pages.clone(),
            completeness: Some(base_agg.completeness),
            unavailable_reasons: base_agg.unavailable_reasons.clone(),
        };
        return Ok((entry, Some(base_agg), None));
    }

    // 2. Non-verbatim retrieval-only Word proxy entities (AltText / FormulaLinear / SyntheticLabel).
    let is_retrieval_only_entity = matches!(
        entity.metadata(),
        Some(EntityMetadata::Word(word)) if word.retrieval_only
    );
    let is_non_verbatim_field = field_origin.is_some_and(|origin| !origin.allows_verbatim_matched_pages());

    let (Content::Text(text) | Content::Code(text)) = entity.content() else {
        let entry = ContextRetrievalEvidence {
            original_query_group_id,
            route_id: ev.route_id.clone(),
            route_mode: ev.path,
            query: ev.query.clone(),
            fragment_id: ev.fragment.id.as_str().to_owned(),
            occurrence_id: first_attached_occurrence_id(entity),
            field_origin,
            match_ranges: Vec::new(),
            matched_pages: Vec::new(),
            evidence_pages: Vec::new(),
            completeness: Some(WordPageCompleteness::Unavailable),
            unavailable_reasons: vec![WordPageUnavailableReason::NoTextEvidence],
        };
        return Ok((entry, None, None));
    };

    let (frag_start, frag_end) = fragment_byte_span(&ev.fragment.range, text.len())?;
    let Some(map) = entity.word_source_map() else {
        let base_agg = match entity.source_range() {
            Range::Word(wr) => wr.pages.clone().into_coarse_only(),
            _ => PageLocateAggregate {
                verified_pages: Vec::new(),
                coarse_evidence_pages: Vec::new(),
                completeness: WordPageCompleteness::Unavailable,
                unavailable_reasons: vec![WordPageUnavailableReason::LocalAlignmentFailed],
            },
        };
        let entry = ContextRetrievalEvidence {
            original_query_group_id,
            route_id: ev.route_id.clone(),
            route_mode: ev.path,
            query: ev.query.clone(),
            fragment_id: ev.fragment.id.as_str().to_owned(),
            occurrence_id: first_attached_occurrence_id(entity),
            field_origin,
            match_ranges: Vec::new(),
            matched_pages: Vec::new(),
            evidence_pages: base_agg.coarse_evidence_pages.clone(),
            completeness: Some(base_agg.completeness),
            unavailable_reasons: base_agg.unavailable_reasons.clone(),
        };
        return Ok((entry, Some(base_agg), None));
    };

    let doc_bounds = (map.document_start + frag_start, map.document_start + frag_end);

    // 3. Vector route OR non-verbatim field OR retrieval-only proxy -> coarse evidence ONLY (T05).
    if ev.path == ContextRouteMode::Vector || is_retrieval_only_entity || is_non_verbatim_field {
        let coarse_agg = map
            .locate_in_text(text, frag_start..frag_end)?
            .into_aggregate()
            .into_coarse_only();
        let entry = ContextRetrievalEvidence {
            original_query_group_id,
            route_id: ev.route_id.clone(),
            route_mode: ev.path,
            query: ev.query.clone(),
            fragment_id: ev.fragment.id.as_str().to_owned(),
            occurrence_id: is_retrieval_only_entity
                .then(|| first_attached_occurrence_id(entity))
                .flatten(),
            field_origin,
            match_ranges: Vec::new(),
            matched_pages: Vec::new(),
            evidence_pages: coarse_agg.coarse_evidence_pages.clone(),
            completeness: Some(coarse_agg.completeness),
            unavailable_reasons: coarse_agg.unavailable_reasons.clone(),
        };
        return Ok((entry, Some(coarse_agg), Some(doc_bounds)));
    }

    // 4. FTS route on verbatim Word text: analyzer-aligned exact UTF-8 re-verification (D03).
    let frag_slice = crate::utils::slice_text(text, frag_start, frag_end)?;
    if let Some(verified_spans) =
        locate_verified_fts_spans(frag_slice, frag_start, &ev.query, fts_config)
    {
        let mut agg: Option<PageLocateAggregate> = None;
        let mut match_ranges = Vec::with_capacity(verified_spans.len());
        let mut span_min = usize::MAX;
        let mut span_max = 0usize;
        for span in verified_spans {
            let outcome = map.locate_for_match_in_text(text, span.clone())?;
            if matches!(outcome, crate::domain::WordLocateOutcome::NoTextEvidence) {
                continue;
            }
            let span_agg = outcome.into_aggregate();
            span_min = span_min.min(map.document_start + span.start);
            span_max = span_max.max(map.document_start + span.end);
            match_ranges.push(ContentRange::Word {
                verified_pages: span_agg.verified_pages.clone(),
                coarse_evidence_pages: span_agg.coarse_evidence_pages.clone(),
                completeness: span_agg.completeness,
                unavailable_reasons: span_agg.unavailable_reasons.clone(),
                start_byte_offset: map.document_start + span.start,
                end_byte_offset: map.document_start + span.end,
            });
            match agg.as_mut() {
                Some(existing) => existing.merge(&span_agg),
                None => agg = Some(span_agg),
            }
        }
        if let Some(final_agg) = agg {
            let entry = ContextRetrievalEvidence {
                original_query_group_id,
                route_id: ev.route_id.clone(),
                route_mode: ev.path,
                query: ev.query.clone(),
                fragment_id: ev.fragment.id.as_str().to_owned(),
                occurrence_id: None,
                field_origin,
                match_ranges,
                matched_pages: final_agg.verified_pages.clone(),
                evidence_pages: final_agg.coarse_evidence_pages.clone(),
                completeness: Some(final_agg.completeness),
                unavailable_reasons: final_agg.unavailable_reasons.clone(),
            };
            let bounds = (span_min <= span_max).then_some((span_min, span_max));
            return Ok((entry, Some(final_agg), bounds));
        }
    }

    // 5. Conservative fallback when FTS terms cannot be reliably re-verified in exact UTF-8 (T04④ / D03).
    let coarse_agg = map
        .locate_in_text(text, frag_start..frag_end)?
        .into_aggregate()
        .into_coarse_only();
    let entry = ContextRetrievalEvidence {
        original_query_group_id,
        route_id: ev.route_id.clone(),
        route_mode: ev.path,
        query: ev.query.clone(),
        fragment_id: ev.fragment.id.as_str().to_owned(),
        occurrence_id: None,
        field_origin,
        match_ranges: Vec::new(),
        matched_pages: Vec::new(),
        evidence_pages: coarse_agg.coarse_evidence_pages.clone(),
        completeness: Some(coarse_agg.completeness),
        unavailable_reasons: coarse_agg.unavailable_reasons.clone(),
    };
    Ok((entry, Some(coarse_agg), Some(doc_bounds)))
}

fn first_attached_occurrence_id(entity: &crate::domain::Entity) -> Option<String> {
    if let Some(EntityMetadata::Word(word)) = entity.metadata() {
        return word
            .attached_media
            .first()
            .map(|m| m.occurrence_id.clone());
    }
    None
}

fn fragment_byte_span(range: &Range, text_len: usize) -> EngineResult<(usize, usize)> {
    match range {
        Range::Full => Ok((0, text_len)),
        Range::Byte(br) => {
            let start = usize::try_from(br.start_offset()).map_err(|_| {
                EngineError::storage_failure("fragment start offset exceeds platform limits")
            })?;
            let end = usize::try_from(br.end_offset()).map_err(|_| {
                EngineError::storage_failure("fragment end offset exceeds platform limits")
            })?;
            Ok((start, end))
        }
        _ => Err(EngineError::storage_failure(
            "word text fragments must use Full or Byte ranges",
        )),
    }
}

/// Analyzer-aligned candidate-level exact UTF-8 span verifier for FTS queries (D03).
///
/// Honors the workspace's actual [`FtsConfig`] (tokenizer and filters):
/// - Case-sensitive when `"lowercase"` is NOT in `fts_config.filters` (`"Rust"` does NOT match `"rust"`!).
/// - Conservatively returns `None` (downgrading to `coarse_evidence_pages`) whenever the configured
///   analyzer uses stemming (`"stemmer"`), code-identifier splitting (`"code"`), non-mirrorable
///   tokenizers (`"jieba"` for non-ASCII CJK segmentation, or unknown tokenizers/filters), or
///   FTS query operators (`*`, `?`, `~`, boolean operators) whose offsets cannot be deterministically
///   reproduced verbatim.
#[allow(clippy::too_many_lines)]
pub(super) fn locate_verified_fts_spans(
    frag_slice: &str,
    base_offset: usize,
    query: &str,
    fts_config: Option<&FtsConfig>,
) -> Option<Vec<ByteSpan<usize>>> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Reject FTS query syntax whose match semantics cannot be reliably mirrored verbatim.
    if trimmed
        .chars()
        .any(|c| matches!(c, '*' | '?' | '~' | '(' | ')' | '^' | '[' | ']'))
    {
        return None;
    }

    let default_cfg = FtsConfig::default();
    let cfg = fts_config.unwrap_or(&default_cfg);
    let tokenizer = cfg.tokenizer.as_str();
    if !matches!(tokenizer, "standard" | "whitespace" | "default" | "jieba") {
        return None;
    }

    // Only allow verbatim re-verification when every configured filter can be mirrored
    // deterministically with exact UTF-8 byte offsets (no stemmer / code / unknown filters — D03).
    let mut case_insensitive = false;
    for filter in &cfg.filters {
        match filter.as_str() {
            "lowercase" => case_insensitive = true,
            _ => return None,
        }
    }

    let terms = extract_verifiable_terms(trimmed)?;
    if terms.is_empty() {
        return None;
    }

    // Under `jieba` tokenizer, non-ASCII/CJK compound segmentation cannot be mirrored by naive
    // substring search (may false-match inside longer compound words); downgrade conservatively!
    if tokenizer == "jieba" && terms.iter().any(|t| !t.is_ascii()) {
        return None;
    }

    let haystack = if case_insensitive {
        fold_ascii_lowercase(frag_slice)
    } else {
        frag_slice.to_owned()
    };
    let mut spans: Vec<ByteSpan<usize>> = Vec::new();

    for term in &terms {
        let mut found_term = false;
        if term.is_ascii() {
            let needle = if case_insensitive {
                term.to_ascii_lowercase()
            } else {
                term.clone()
            };
            let mut search_from = 0usize;
            while let Some(pos) = haystack[search_from..].find(&needle) {
                let abs_start = search_from + pos;
                let abs_end = abs_start + needle.len();
                let left_ok = match tokenizer {
                    "whitespace" => {
                        abs_start == 0
                            || frag_slice[..abs_start]
                                .chars()
                                .next_back()
                                .is_some_and(char::is_whitespace)
                    }
                    _ => {
                        abs_start == 0
                            || !frag_slice[..abs_start]
                                .chars()
                                .next_back()
                                .is_some_and(|c| c.is_alphanumeric() || c == '_')
                    }
                };
                let right_ok = match tokenizer {
                    "whitespace" => {
                        abs_end == frag_slice.len()
                            || frag_slice[abs_end..]
                                .chars()
                                .next()
                                .is_some_and(char::is_whitespace)
                    }
                    _ => {
                        abs_end == frag_slice.len()
                            || !frag_slice[abs_end..]
                                .chars()
                                .next()
                                .is_some_and(|c| c.is_alphanumeric() || c == '_')
                    }
                };
                if left_ok && right_ok {
                    found_term = true;
                    spans.push((base_offset + abs_start)..(base_offset + abs_end));
                }
                search_from = abs_start + 1;
                while search_from < frag_slice.len() && !frag_slice.is_char_boundary(search_from) {
                    search_from += 1;
                }
            }
        } else {
            // Non-ASCII term under standard/whitespace tokenizer: require exact word boundaries
            // (reject matches embedded inside a longer non-ASCII word — D03) and reject non-ASCII
            // case-folding ambiguity when case_insensitive is enabled.
            if case_insensitive && term.chars().any(|c| !c.is_ascii() && c.is_alphabetic() && (c.is_uppercase() || c.is_lowercase())) {
                return None;
            }
            let needle = if case_insensitive {
                fold_ascii_lowercase(term)
            } else {
                term.clone()
            };
            let mut search_from = 0usize;
            while let Some(pos) = haystack[search_from..].find(&needle) {
                let abs_start = search_from + pos;
                let abs_end = abs_start + needle.len();
                let left_ok = abs_start == 0
                    || !frag_slice[..abs_start]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_alphanumeric);
                let right_ok = abs_end == frag_slice.len()
                    || !frag_slice[abs_end..]
                        .chars()
                        .next()
                        .is_some_and(char::is_alphanumeric);
                if frag_slice.is_char_boundary(abs_start)
                    && frag_slice.is_char_boundary(abs_end)
                    && left_ok
                    && right_ok
                {
                    found_term = true;
                    spans.push((base_offset + abs_start)..(base_offset + abs_end));
                }
                search_from = abs_start + term.chars().next().map_or(1, char::len_utf8);
                while search_from < frag_slice.len() && !frag_slice.is_char_boundary(search_from) {
                    search_from += 1;
                }
            }
        }
        if !found_term {
            // At least one query term matched outside exact verbatim boundaries (e.g. heading/scope
            // injection or non-verbatim analyzer expansion) -> downgrade conservatively!
            return None;
        }
    }

    if spans.is_empty() {
        return None;
    }
    spans.sort_by_key(|r| (r.start, r.end));
    spans.dedup();
    Some(spans)
}

fn extract_verifiable_terms(query: &str) -> Option<Vec<String>> {
    let mut terms = Vec::new();
    let mut current = String::new();
    for ch in query.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            current.push(ch);
        } else if !current.is_empty() {
            if matches!(current.as_str(), "AND" | "OR" | "NOT") {
                return None;
            }
            terms.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        if matches!(current.as_str(), "AND" | "OR" | "NOT") {
            return None;
        }
        terms.push(current);
    }
    Some(terms)
}

/// Lowercase ASCII bytes only, preserving exact 1-to-1 UTF-8 byte offsets with `input`.
fn fold_ascii_lowercase(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_ascii_uppercase() {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Losslessly merge an additional [`ContentRange`] into an existing `excerpt_range`
/// during cross-group deduplication (preserving both verified and coarse Word pages).
pub(super) fn merge_excerpt_ranges(
    target: &mut Option<ContentRange>,
    additional: Option<&ContentRange>,
) {
    let Some(add) = additional else {
        return;
    };
    match (target.as_mut(), add) {
        (
            Some(ContentRange::Word {
                verified_pages: tv,
                coarse_evidence_pages: tc,
                completeness: tcomp,
                unavailable_reasons: tr,
                start_byte_offset: ts,
                end_byte_offset: te,
            }),
            ContentRange::Word {
                verified_pages: av,
                coarse_evidence_pages: ac,
                completeness: acomp,
                unavailable_reasons: ar,
                start_byte_offset: as_,
                end_byte_offset: ae,
            },
        ) => {
            let mut merged = PageLocateAggregate {
                verified_pages: std::mem::take(tv),
                coarse_evidence_pages: std::mem::take(tc),
                completeness: *tcomp,
                unavailable_reasons: std::mem::take(tr),
            };
            let other = PageLocateAggregate {
                verified_pages: av.clone(),
                coarse_evidence_pages: ac.clone(),
                completeness: *acomp,
                unavailable_reasons: ar.clone(),
            };
            merged.merge(&other);
            *tv = merged.verified_pages;
            *tc = merged.coarse_evidence_pages;
            *tcomp = merged.completeness;
            *tr = merged.unavailable_reasons;
            *ts = (*ts).min(*as_);
            *te = (*te).max(*ae);
        }
        (None, _) => {
            *target = Some(add.clone());
        }
        _ => {}
    }
}

/// Merge structured retrieval evidence vectors without losing any `(group_id, route_id, fragment_id)`.
pub(super) fn merge_retrieval_evidence(
    target: &mut Vec<ContextRetrievalEvidence>,
    additional: &[ContextRetrievalEvidence],
) {
    for ev in additional {
        let duplicate = target.iter().any(|existing| {
            existing.original_query_group_id == ev.original_query_group_id
                && existing.route_id == ev.route_id
                && existing.fragment_id == ev.fragment_id
        });
        if !duplicate {
            target.push(ev.clone());
        }
    }
}

/// Merge and deduplicate `match_ranges` by byte interval.
pub(super) fn merge_match_ranges(target: &mut Vec<ContentRange>, additional: &[ContentRange]) {
    for range in additional {
        if !target.contains(range) {
            target.push(range.clone());
        }
    }
    dedup_and_sort_match_ranges(target);
}

fn dedup_and_sort_match_ranges(ranges: &mut Vec<ContentRange>) {
    ranges.sort_by_key(|r| r.byte_interval().unwrap_or((u64::MAX, u64::MAX)));
    ranges.dedup();
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        api::context::result::MatchedBy,
        domain::{
            ByteRange, Entity, EntityFragment, EntityId, FileId, FileIndexStatus, FileRecord,
            FileSnapshot, FragmentId, LocalPageLocation, MediaEntityRef, SourcePath,
            WordDocumentPaginationStatus, WordFieldOrigin, WordMediaKind, WordMetadata,
            WordPageLocatorMethod, WordRange, WordSourceMap, WordSourcePart, WordUnitKind,
        },
    };

    fn dummy_file(name: &str) -> FileRecord {
        FileRecord::new(
            FileId::new(1),
            SourcePath::new(name).expect("path"),
            FileSnapshot {
                size_bytes: 128,
                modified_epoch_ms: Some(0),
                content_hash: Some(crate::utils::sha256_hex(name.as_bytes())),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 0,
                entity_count: 1,
            },
        )
        .expect("file")
    }

    fn make_word_entity(
        text: &str,
        parts: Vec<WordSourcePart>,
        metadata: WordMetadata,
        fragments: Vec<(Range, Option<WordFieldOrigin>)>,
    ) -> (Entity, Vec<EntityFragment>) {
        let map = WordSourceMap {
            document_start: 0,
            text_len: text.len(),
            document_pagination: WordDocumentPaginationStatus::Verified {
                backend: "test:v1".to_owned(),
                page_count: 12,
            },
            parts,
        };
        map.validate(text).expect("valid source map");
        let whole_agg = map.locate(0..text.len()).expect("whole").into_aggregate();
        let range = Range::Word(Arc::new(WordRange {
            unit_ordinal: 0,
            pages: whole_agg,
        }));
        let content = Content::Text(text.to_owned());
        let id = EntityId::new(FileId::new(1), &content, &range).expect("entity id");
        let ent_frags: Vec<EntityFragment> = fragments
            .into_iter()
            .enumerate()
            .map(|(i, (r, origin))| EntityFragment {
                id: FragmentId::new(&id, u32::try_from(i).expect("idx")),
                range: r,
                field_origin: origin,
                vector_prefix: None,
                embedding_truncated: false,
            })
            .collect();
        let entity = Entity::new(
            id,
            FileId::new(1),
            range,
            content,
            Some(EntityMetadata::Word(metadata)),
            ent_frags.clone(),
        )
        .expect("entity")
        .with_source_map(Some(Arc::new(map)))
        .expect("word source map");
        (entity, ent_frags)
    }

    fn verified(page: u32) -> LocalPageLocation {
        LocalPageLocation::VerifiedSpan {
            pages: vec![page],
            method: WordPageLocatorMethod::DirectLayout,
        }
    }

    #[test]
    fn t04_all_five_cross_page_and_mixed_localization_subcases() {
        // Build a single section spanning pages 8, 9, coarse 9..10, and an unaligned tail:
        // "canary alpha shared " (p8) + "shared rollback " (p9) + "cross" (p8) + "bound " (p9)
        // + "coarse block " (coarse 9,10) + "unaligned tail" (unavailable)
        let p1 = "canary alpha shared ";
        let p2 = "shared rollback ";
        let p3a = "cross";
        let p3b = "bound ";
        let p4 = "coarse block ";
        let p5 = "unaligned tail";
        let text = format!("{p1}{p2}{p3a}{p3b}{p4}{p5}");
        let mut off = 0usize;
        let part = |off: &mut usize, s: &str, block_id: u32, loc: LocalPageLocation| {
            let start = *off;
            *off += s.len();
            WordSourcePart {
                range: start..*off,
                block_id,
                origin: WordFieldOrigin::Body,
                location: loc,
            }
        };
        let parts = vec![
            part(&mut off, p1, 1, verified(8)),
            part(&mut off, p2, 2, verified(9)),
            part(&mut off, p3a, 3, verified(8)),
            part(&mut off, p3b, 4, verified(9)),
            part(
                &mut off,
                p4,
                5,
                LocalPageLocation::CoarseEvidenceOnly {
                    pages: vec![9, 10],
                    reason: WordPageUnavailableReason::LocalAlignmentFailed,
                },
            ),
            part(
                &mut off,
                p5,
                6,
                LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::LocalAlignmentFailed,
                },
            ),
        ];
        let meta = WordMetadata {
            heading: Some("Rollback".to_owned()),
            level: Some(2),
            scope: Some("Deployment".to_owned()),
            unit_kind: WordUnitKind::Section,
            ..WordMetadata::default()
        };
        let (entity, frags) = make_word_entity(
            &text,
            parts,
            meta,
            vec![(Range::Full, Some(WordFieldOrigin::Body))],
        );
        let run_fts = |query: &str| {
            let hit = SearchHit {
                entity: entity.clone(),
                file: dummy_file("deploy.docx"),
                evidence: vec![SearchEvidence {
                    fragment: frags[0].clone(),
                    path: ContextRouteMode::Fts,
                    route_id: "fts".to_owned(),
                    query: query.to_owned(),
                    original_group_id: Some("Q1".to_owned()),
                }],
                nested_excerpt: None,
                covered_hits: Vec::new(),
                rank: 1,
                score: 1.0,
                matched_by: MatchedBy::Fts,
                trace: None,
            };
            build_word_hit_evidence(&hit, "Q1", None).expect("evidence")
        };

        // (1) Keyword only on page 9 -> matched_pages = [9]
        let s1 = run_fts("rollback");
        assert_eq!(s1.retrieval_evidence[0].matched_pages, vec![9]);
        assert!(s1.retrieval_evidence[0].evidence_pages.is_empty());

        // (2) Same keyword on pages 8 AND 9 -> matched_pages = [8, 9]
        let s2 = run_fts("shared");
        assert_eq!(s2.retrieval_evidence[0].matched_pages, vec![8, 9]);

        // (3) Single matched token crossing boundary 8->9 -> matched_pages = [8, 9]
        let s3 = run_fts("crossbound");
        assert_eq!(s3.retrieval_evidence[0].matched_pages, vec![8, 9]);

        // (4) Analyzer-unverifiable FTS query (stemmed/wildcard) -> matched_pages = [], evidence_pages only!
        let s4 = run_fts("rollingback*");
        assert!(s4.retrieval_evidence[0].matched_pages.is_empty());
        assert_eq!(s4.retrieval_evidence[0].evidence_pages, vec![8, 9, 10]);

        // (5) Mixed exact p8 ("canary") + coarse p9-10 ("coarse") + unaligned ("unaligned") -> lossless!
        let s5 = run_fts("canary coarse unaligned");
        assert_eq!(s5.retrieval_evidence[0].matched_pages, vec![8]);
        assert_eq!(s5.retrieval_evidence[0].evidence_pages, vec![9, 10]);
        assert_eq!(
            s5.retrieval_evidence[0].completeness,
            Some(WordPageCompleteness::Incomplete)
        );
        assert!(
            s5.retrieval_evidence[0]
                .unavailable_reasons
                .contains(&WordPageUnavailableReason::LocalAlignmentFailed)
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn t05_fuse_multi_route_and_vector_never_fabricates_verbatim_matched_pages() {
        let p8 = "canary check failed on node eight\n";
        let p11 = "semantic fallback procedure on page eleven\n";
        let text = format!("{p8}{p11}");
        let parts = vec![
            WordSourcePart {
                range: 0..p8.len(),
                block_id: 1,
                origin: WordFieldOrigin::Body,
                location: verified(8),
            },
            WordSourcePart {
                range: p8.len()..text.len(),
                block_id: 2,
                origin: WordFieldOrigin::Body,
                location: verified(11),
            },
        ];
        let meta = WordMetadata {
            heading: Some("Recovery".to_owned()),
            level: Some(1),
            scope: None,
            unit_kind: WordUnitKind::Section,
            ..WordMetadata::default()
        };
        let frag0_range = Range::Byte(ByteRange::new(0, p8.len() as u64).expect("r0"));
        let frag1_range =
            Range::Byte(ByteRange::new(p8.len() as u64, text.len() as u64).expect("r1"));
        let (entity, frags) = make_word_entity(
            &text,
            parts,
            meta,
            vec![
                (frag0_range, Some(WordFieldOrigin::Body)),
                (frag1_range, Some(WordFieldOrigin::Body)),
            ],
        );

        // Under `--fuse`: route "fts" (Q1) hits p8, route "fts-2" (Q2) hits p11, route "vector" (Q1) hits p11.
        let hit = SearchHit {
            entity,
            file: dummy_file("ops.docx"),
            evidence: vec![
                SearchEvidence {
                    fragment: frags[0].clone(),
                    path: ContextRouteMode::Fts,
                    route_id: "fts".to_owned(),
                    query: "canary".to_owned(),
                    original_group_id: Some("Q1".to_owned()),
                },
                SearchEvidence {
                    fragment: frags[1].clone(),
                    path: ContextRouteMode::Fts,
                    route_id: "fts-2".to_owned(),
                    query: "fallback".to_owned(),
                    original_group_id: Some("Q2".to_owned()),
                },
                SearchEvidence {
                    fragment: frags[1].clone(),
                    path: ContextRouteMode::Vector,
                    route_id: "vector".to_owned(),
                    query: "how to recover".to_owned(),
                    original_group_id: Some("Q1".to_owned()),
                },
            ],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::FtsAndVector,
            trace: None,
        };

        let summary = build_word_hit_evidence(&hit, "Q1", None).expect("summary");
        assert_eq!(summary.retrieval_evidence.len(), 3);
        assert_eq!(summary.retrieval_evidence[0].original_query_group_id, "Q1");
        assert_eq!(summary.retrieval_evidence[0].route_id, "fts");
        assert_eq!(summary.retrieval_evidence[0].matched_pages, vec![8]);

        assert_eq!(summary.retrieval_evidence[1].original_query_group_id, "Q2");
        assert_eq!(summary.retrieval_evidence[1].route_id, "fts-2");
        assert_eq!(summary.retrieval_evidence[1].matched_pages, vec![11]);

        // Vector route MUST NEVER produce matched_pages — only evidence_pages=[11]!
        assert_eq!(summary.retrieval_evidence[2].route_id, "vector");
        assert!(summary.retrieval_evidence[2].matched_pages.is_empty());
        assert_eq!(summary.retrieval_evidence[2].evidence_pages, vec![11]);

        // Visual MediaRef formula entity on page 10 -> matched_pages=[], evidence_pages=[10]!
        let media_range = Range::Word(Arc::new(WordRange {
            unit_ordinal: 1,
            pages: verified(10).to_aggregate().into_coarse_only(),
        }));
        let media_content = Content::MediaRef(MediaEntityRef {
            occurrence_id: "doc_occ:0".to_owned(),
            kind: WordMediaKind::Formula,
            blob_sha256: crate::utils::sha256_hex(b"formula-png"),
            mime: "image/png".to_owned(),
            width: 200,
            height: 60,
            byte_size: 1024,
            proxy_text: Some("E = mc^2".to_owned()),
        });
        let media_id =
            EntityId::new(FileId::new(1), &media_content, &media_range).expect("media id");
        let media_frag = EntityFragment {
            id: FragmentId::new(&media_id, 0),
            range: Range::Full,
            field_origin: Some(WordFieldOrigin::FormulaLinear),
            vector_prefix: None,
            embedding_truncated: false,
        };
        let media_entity = Entity::new(
            media_id,
            FileId::new(1),
            media_range,
            media_content,
            None,
            vec![media_frag.clone()],
        )
        .expect("media entity");
        let media_hit = SearchHit {
            entity: media_entity,
            file: dummy_file("ops.docx"),
            evidence: vec![SearchEvidence {
                fragment: media_frag,
                path: ContextRouteMode::Vector,
                route_id: "vector".to_owned(),
                query: "energy equation".to_owned(),
                original_group_id: Some("Q1".to_owned()),
            }],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Vector,
            trace: None,
        };
        let media_summary = build_word_hit_evidence(&media_hit, "Q1", None).expect("media summary");
        assert!(media_summary.retrieval_evidence[0].matched_pages.is_empty());
        assert_eq!(media_summary.retrieval_evidence[0].evidence_pages, vec![10]);
        assert_eq!(
            media_summary.retrieval_evidence[0].occurrence_id.as_deref(),
            Some("doc_occ:0")
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn t21_heading_image_and_caption_preserve_distinct_pages() {
        let heading = "# Architecture Overview\n";
        let caption = "Figure 1: System topology diagram\n";
        let text = format!("{heading}{caption}");
        let parts = vec![
            WordSourcePart {
                range: 0..heading.len(),
                block_id: 1,
                origin: WordFieldOrigin::Heading,
                location: verified(3),
            },
            WordSourcePart {
                range: heading.len()..text.len(),
                block_id: 2,
                origin: WordFieldOrigin::Caption,
                location: verified(8),
            },
        ];
        let meta = WordMetadata {
            heading: Some("Architecture Overview".to_owned()),
            level: Some(1),
            scope: None,
            unit_kind: WordUnitKind::Section,
            retrieval_only: false,
            table_id: None,
            logical_header_rows: None,
            attached_media: vec![crate::domain::WordAttachedMedia {
                occurrence_id: "doc_occ:0".to_owned(),
                kind: WordMediaKind::Image,
                blob_sha256: Some("deadbeef".to_owned()),
                mime: Some("image/png".to_owned()),
                width: Some(100),
                height: Some(100),
                byte_size: Some(500),
                alt_text: None,
                title: None,
                caption: Some("Figure 1: System topology diagram".to_owned()),
                formula_linear: None,
                formula_label: None,
                location: verified(7),
                render_status: crate::domain::MediaRenderStatus::Ready,
                anchor_byte_offset: Some(heading.len()),
            }],
            ..WordMetadata::default()
        };
        let (entity, frags) = make_word_entity(
            &text,
            parts,
            meta,
            vec![(Range::Full, Some(WordFieldOrigin::Body))],
        );

        let hit_heading = SearchHit {
            entity: entity.clone(),
            file: dummy_file("arch.docx"),
            evidence: vec![SearchEvidence {
                fragment: frags[0].clone(),
                path: ContextRouteMode::Fts,
                route_id: "fts".to_owned(),
                query: "Architecture".to_owned(),
                original_group_id: Some("Q1".to_owned()),
            }],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
        };
        assert_eq!(
            build_word_hit_evidence(&hit_heading, "Q1", None)
                .expect("heading")
                .retrieval_evidence[0]
                .matched_pages,
            vec![3]
        );

        let hit_caption = SearchHit {
            entity: entity.clone(),
            file: dummy_file("arch.docx"),
            evidence: vec![SearchEvidence {
                fragment: frags[0].clone(),
                path: ContextRouteMode::Fts,
                route_id: "fts".to_owned(),
                query: "topology".to_owned(),
                original_group_id: Some("Q1".to_owned()),
            }],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
        };
        assert_eq!(
            build_word_hit_evidence(&hit_caption, "Q1", None)
                .expect("caption")
                .retrieval_evidence[0]
                .matched_pages,
            vec![8]
        );
        // Meanwhile the attached image keeps its own page [7]!
        let EntityMetadata::Word(w) = entity.metadata().expect("meta") else {
            unreachable!();
        };
        assert_eq!(w.attached_media[0].location, verified(7));
    }

    #[test]
    fn d03_fts_reverification_honors_case_sensitivity_stemmer_and_jieba() {
        let p8 = "Rust compiler guarantees memory safety.\n";
        let p9 = "rust ecosystem tooling overview.\n";
        let text = format!("{p8}{p9}");
        let parts = vec![
            WordSourcePart {
                range: 0..p8.len(),
                block_id: 1,
                origin: WordFieldOrigin::Body,
                location: verified(8),
            },
            WordSourcePart {
                range: p8.len()..text.len(),
                block_id: 2,
                origin: WordFieldOrigin::Body,
                location: verified(9),
            },
        ];
        let (entity, frags) = make_word_entity(
            &text,
            parts,
            WordMetadata::default(),
            vec![(Range::Full, Some(WordFieldOrigin::Body))],
        );
        let hit = SearchHit {
            entity,
            file: dummy_file("lang.docx"),
            evidence: vec![SearchEvidence {
                fragment: frags[0].clone(),
                path: ContextRouteMode::Fts,
                route_id: "fts".to_owned(),
                query: "Rust".to_owned(),
                original_group_id: Some("Q1".to_owned()),
            }],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
        };

        // 1. Case-sensitive FTS (`filters: []`): "Rust" MUST match ONLY page 8, NOT page 9 ("rust")!
        let case_sensitive = FtsConfig {
            tokenizer: "standard".into(),
            filters: Vec::new(),
            extra_params: serde_json::Map::new(),
        };
        let cs = build_word_hit_evidence(&hit, "Q1", Some(&case_sensitive)).expect("case-sensitive");
        assert_eq!(cs.retrieval_evidence[0].matched_pages, vec![8]);

        // 2. Lowercase FTS (`filters: ["lowercase"]`): "Rust" matches both pages [8, 9].
        let default_cfg = FtsConfig::default();
        let ci = build_word_hit_evidence(&hit, "Q1", Some(&default_cfg)).expect("case-insensitive");
        assert_eq!(ci.retrieval_evidence[0].matched_pages, vec![8, 9]);

        // 3. Stemmer FTS (`filters: ["lowercase", "stemmer"]`): conservatively downgrades to coarse evidence!
        let stemmer_cfg = FtsConfig {
            tokenizer: "standard".into(),
            filters: vec!["lowercase".into(), "stemmer".into()],
            extra_params: serde_json::Map::new(),
        };
        let stemmed = build_word_hit_evidence(&hit, "Q1", Some(&stemmer_cfg)).expect("stemmed");
        assert!(stemmed.retrieval_evidence[0].matched_pages.is_empty());
        assert_eq!(stemmed.retrieval_evidence[0].evidence_pages, vec![8, 9]);

        // 4. Jieba FTS on non-ASCII/CJK query conservatively downgrades instead of raw substring match!
        let jieba_cfg = FtsConfig::jieba_lowercase();
        assert!(locate_verified_fts_spans("灰度发布回滚策略", 0, "发布", Some(&jieba_cfg)).is_none());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn t04_end_to_end_real_docx_cross_page_and_missing_middle_evidence() {
        use std::collections::HashMap;
        use std::io::Write;

        use crate::extraction::{
            ChunkOptions, WordPreparedSource, align_document_with_page_texts, extract_word,
        };

        // Build a real minimal DOCX containing a cross-page paragraph (spanning pages 1 & 2)
        // and a paragraph whose middle keyword is missing from PDF page 3 (D01 anti-example).
        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:pPr><w:outlineLvl w:val="0"/></w:pPr>
      <w:r><w:t>Deployment Rollback Guide</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>Alpha canary metrics stay healthy during initial rollout. Beta rollback switches traffic back immediately.</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>ABCDEFGHIJKLMNOP MissingMiddleKeyword QRSTUVWXYZabcdef</w:t></w:r>
    </w:p>
  </w:body>
</w:document>"#;
        let content_types = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;
        let root_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", opts).expect("ct");
            zip.write_all(content_types.as_bytes()).expect("ct bytes");
            zip.start_file("_rels/.rels", opts).expect("rels");
            zip.write_all(root_rels.as_bytes()).expect("rels bytes");
            zip.start_file("word/document.xml", opts).expect("doc");
            zip.write_all(doc_xml.as_bytes()).expect("doc bytes");
            zip.finish().expect("finish");
        }
        let docx_bytes = cursor.into_inner();
        let parsed = zg_ooxml::parse_docx(&docx_bytes, &zg_ooxml::OoxmlLimits::default())
            .expect("parse real docx");

        let pdf_pages = vec![
            "Deployment Rollback Guide\nAlpha canary metrics stay healthy during initial rollout."
                .to_owned(),
            "Beta rollback switches traffic back immediately.".to_owned(),
            "ABCDEFGHIJKLMNOP QRSTUVWXYZabcdef".to_owned(),
        ];
        let pagination =
            align_document_with_page_texts(&parsed.document, &pdf_pages, "mock-pdf:v1", false);
        let prepared = WordPreparedSource {
            document: parsed.document,
            pagination,
            normalized_images: HashMap::new(),
            rendered_formulas: HashMap::new(),
            derivation_fingerprint: "word-test:v1".to_owned(),
            derived_status: crate::domain::FileDerivedStatus::Complete,
            warnings: Vec::new(),
        };
        let out = extract_word(&prepared, ChunkOptions::default(), false).expect("extract real docx");
        assert_eq!(out.fragments.len(), 1);
        let extracted = &out.fragments[0];
        let file = dummy_file("rollback.docx");
        let id = EntityId::new_with_entity_source_map(
            file.id(),
            &extracted.content,
            &extracted.source_range,
            extracted.source_map.as_ref(),
        )
        .expect("entity id");
        let ent_frags: Vec<EntityFragment> = extracted
            .fragments
            .iter()
            .enumerate()
            .map(|(i, f)| EntityFragment {
                id: FragmentId::new(&id, u32::try_from(i).expect("idx")),
                range: f.range.clone(),
                field_origin: f.field_origin,
                vector_prefix: f.vector_prefix.clone(),
                embedding_truncated: false,
            })
            .collect();
        let frag = ent_frags[0].clone();
        let entity = Entity::new(
            id,
            file.id(),
            extracted.source_range.clone(),
            extracted.content.clone(),
            extracted.metadata.clone(),
            ent_frags,
        )
        .expect("entity")
        .with_source_map(extracted.source_map.clone())
        .expect("source map");

        // 1. Cross-page paragraph hit on "switches" MUST pinpoint ONLY exact page 2 (never page 1),
        //    while "canary" pinpoints ONLY page 1, and "rollback" (heading p.1 + body p.2) hits [1, 2]!
        let hit_p2 = SearchHit {
            entity: entity.clone(),
            file: file.clone(),
            evidence: vec![SearchEvidence {
                fragment: frag.clone(),
                path: ContextRouteMode::Fts,
                route_id: "fts".to_owned(),
                query: "switches".to_owned(),
                original_group_id: Some("Q1".to_owned()),
            }],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
        };
        let ev_p2 =
            build_word_hit_evidence(&hit_p2, "Q1", Some(&FtsConfig::default())).expect("ev p2");
        assert_eq!(ev_p2.retrieval_evidence[0].matched_pages, vec![2]);

        let hit_p1 = SearchHit {
            entity: entity.clone(),
            file: file.clone(),
            evidence: vec![SearchEvidence {
                fragment: frag.clone(),
                path: ContextRouteMode::Fts,
                route_id: "fts".to_owned(),
                query: "canary".to_owned(),
                original_group_id: Some("Q1".to_owned()),
            }],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
        };
        let ev_p1 =
            build_word_hit_evidence(&hit_p1, "Q1", Some(&FtsConfig::default())).expect("ev p1");
        assert_eq!(ev_p1.retrieval_evidence[0].matched_pages, vec![1]);

        let hit_both = SearchHit {
            entity: entity.clone(),
            file: file.clone(),
            evidence: vec![SearchEvidence {
                fragment: frag.clone(),
                path: ContextRouteMode::Fts,
                route_id: "fts".to_owned(),
                query: "rollback".to_owned(),
                original_group_id: Some("Q1".to_owned()),
            }],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
        };
        let ev_both =
            build_word_hit_evidence(&hit_both, "Q1", Some(&FtsConfig::default())).expect("ev both");
        assert_eq!(ev_both.retrieval_evidence[0].matched_pages, vec![1, 2]);

        // 2. D01 anti-example: "MissingMiddleKeyword" has NO PDF proof -> MUST yield NO exact page!
        let hit_missing = SearchHit {
            entity,
            file,
            evidence: vec![SearchEvidence {
                fragment: frag,
                path: ContextRouteMode::Fts,
                route_id: "fts".to_owned(),
                query: "MissingMiddleKeyword".to_owned(),
                original_group_id: Some("Q1".to_owned()),
            }],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
        };
        let ev_missing = build_word_hit_evidence(&hit_missing, "Q1", Some(&FtsConfig::default()))
            .expect("ev missing");
        assert!(
            ev_missing.retrieval_evidence[0].matched_pages.is_empty(),
            "D01/T04: unaligned middle keyword must never receive exact page 3: {:?}",
            ev_missing.retrieval_evidence[0]
        );
    }
}

