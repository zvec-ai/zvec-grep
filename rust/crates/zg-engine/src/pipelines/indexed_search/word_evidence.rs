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
        Content, EntityMetadata, FtsConfig, PageLocateAggregate, Range, WordFieldOrigin,
        WordPageCompleteness, WordPageUnavailableReason, WordSourceMap,
    },
};

use super::pipeline::{SearchEvidence, SearchHit};
use crate::pipelines::fts::{AlignedBody, aligned_bodies};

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

    let aligned = if hit
        .evidence
        .iter()
        .any(|ev| ev.path == ContextRouteMode::Fts)
    {
        aligned_bodies(
            std::slice::from_ref(&hit.entity),
            fts_config.map_or("standard", |cfg| cfg.tokenizer.as_str()),
        )?
    } else {
        std::collections::HashMap::new()
    };
    for ev in &hit.evidence {
        let original_query_group_id = ev
            .original_group_id
            .clone()
            .unwrap_or_else(|| fallback_group_id.to_owned());
        let (entry, ev_agg, span_bounds) = evaluate_single_evidence(
            hit,
            ev,
            original_query_group_id,
            fts_config,
            aligned.get(&ev.fragment.id),
        )?;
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
    aligned: Option<&AlignedBody>,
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
    let is_non_verbatim_field =
        field_origin.is_some_and(|origin| !origin.allows_verbatim_matched_pages());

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

    let doc_bounds = (
        map.document_start + frag_start,
        map.document_start + frag_end,
    );

    // 3. Vector route OR non-verbatim field OR retrieval-only proxy -> coarse evidence ONLY (T05).
    if ev.path == ContextRouteMode::Vector || is_retrieval_only_entity || is_non_verbatim_field {
        let resolved_origin =
            field_origin.or_else(|| resolve_unique_origin_in_span(map, text, frag_start..frag_end));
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
            field_origin: resolved_origin,
            match_ranges: Vec::new(),
            matched_pages: Vec::new(),
            evidence_pages: coarse_agg.coarse_evidence_pages.clone(),
            completeness: Some(coarse_agg.completeness),
            unavailable_reasons: coarse_agg.unavailable_reasons.clone(),
        };
        return Ok((entry, Some(coarse_agg), Some(doc_bounds)));
    }

    // 4. FTS route on verbatim Word text: analyzer-aligned exact UTF-8 re-verification (D03 / D04).
    let (frag_slice, fts_start) = match aligned {
        Some(AlignedBody {
            start,
            content: Content::Text(body),
        }) => (body.as_str(), *start),
        _ => (
            crate::utils::slice_text(text, frag_start, frag_end)?,
            frag_start,
        ),
    };
    if let Some(verified_spans) =
        locate_verified_fts_spans(frag_slice, fts_start, &ev.query, fts_config)
    {
        let mut agg: Option<PageLocateAggregate> = None;
        let mut match_ranges = Vec::with_capacity(verified_spans.len());
        let mut non_synthetic_spans = Vec::with_capacity(verified_spans.len());
        let mut span_min = usize::MAX;
        let mut span_max = 0usize;
        let mut saw_synthetic_only = false;
        for span in verified_spans {
            // Never allow matches that land inside or cross synthetic framing separators (D04).
            if span_overlaps_synthetic(map, &span) {
                saw_synthetic_only = true;
                continue;
            }
            let outcome = map.locate_for_match_in_text(text, span.clone())?;
            if matches!(outcome, crate::domain::WordLocateOutcome::NoTextEvidence) {
                continue;
            }
            let span_agg = outcome.into_aggregate();
            span_min = span_min.min(map.document_start + span.start);
            span_max = span_max.max(map.document_start + span.end);
            non_synthetic_spans.push(span.clone());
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
            // Derive actual matched field origin from intersecting WordSourcePart spans (D04).
            let resolved_origin =
                resolve_origin_for_spans(map, text, &non_synthetic_spans).or(field_origin);
            let entry = ContextRetrievalEvidence {
                original_query_group_id,
                route_id: ev.route_id.clone(),
                route_mode: ev.path,
                query: ev.query.clone(),
                fragment_id: ev.fragment.id.as_str().to_owned(),
                occurrence_id: None,
                field_origin: resolved_origin,
                match_ranges,
                matched_pages: final_agg.verified_pages.clone(),
                evidence_pages: final_agg.coarse_evidence_pages.clone(),
                completeness: Some(final_agg.completeness),
                unavailable_reasons: final_agg.unavailable_reasons.clone(),
            };
            let bounds = (span_min <= span_max).then_some((span_min, span_max));
            return Ok((entry, Some(final_agg), bounds));
        }
        if saw_synthetic_only {
            let entry = ContextRetrievalEvidence {
                original_query_group_id,
                route_id: ev.route_id.clone(),
                route_mode: ev.path,
                query: ev.query.clone(),
                fragment_id: ev.fragment.id.as_str().to_owned(),
                occurrence_id: None,
                field_origin: None,
                match_ranges: Vec::new(),
                matched_pages: Vec::new(),
                evidence_pages: Vec::new(),
                completeness: Some(WordPageCompleteness::Unavailable),
                unavailable_reasons: vec![WordPageUnavailableReason::NoTextEvidence],
            };
            return Ok((entry, None, None));
        }
    }

    // 5. Conservative fallback when FTS terms cannot be reliably re-verified in exact UTF-8 (T04④ / D03).
    // Account for `heading` / `scope` prefixes injected into `fts_text` by `lexical_text()`:
    // if the fragment body provably does NOT match while the injected heading/scope DOES match,
    // attribute `WordFieldOrigin::Heading` (NEVER `Body`!); if ambiguity remains across injected
    // prefix + body, leave `field_origin = None` rather than misattributing the hit to `Body`.
    let resolved_origin = resolve_fallback_fts_field_origin(
        entity,
        map,
        text,
        (fts_start, frag_slice),
        field_origin,
        &ev.query,
        fts_config,
    );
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
        field_origin: resolved_origin,
        match_ranges: Vec::new(),
        matched_pages: Vec::new(),
        evidence_pages: coarse_agg.coarse_evidence_pages.clone(),
        completeness: Some(coarse_agg.completeness),
        unavailable_reasons: coarse_agg.unavailable_reasons.clone(),
    };
    Ok((entry, Some(coarse_agg), Some(doc_bounds)))
}

fn resolve_fallback_fts_field_origin(
    entity: &crate::domain::IndexedEntity,
    map: &WordSourceMap,
    text: &str,
    (fts_start, frag_slice): (usize, &str),
    explicit_origin: Option<WordFieldOrigin>,
    query: &str,
    fts_config: Option<&FtsConfig>,
) -> Option<WordFieldOrigin> {
    let injected_prefix = match entity.metadata() {
        Some(EntityMetadata::Word(word)) => {
            let mut prefix = String::new();
            for value in [&word.heading, &word.scope].into_iter().flatten() {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    if !prefix.is_empty() {
                        prefix.push('\n');
                    }
                    prefix.push_str(trimmed);
                }
            }
            (!prefix.is_empty()).then_some(prefix)
        }
        _ => None,
    };

    if let Some(ref prefix) = injected_prefix {
        let body_match = query_may_match_text_under_fts(frag_slice, query, fts_config);
        let heading_match = query_may_match_text_under_fts(prefix, query, fts_config);
        if body_match == QueryTextMatch::ProvenNone && heading_match == QueryTextMatch::VerifiedFull
        {
            return Some(WordFieldOrigin::Heading);
        }
        if heading_match != QueryTextMatch::ProvenNone {
            // Injected heading/scope may have contributed to FTS recall; never mislabel as Body!
            return None;
        }
    }

    explicit_origin.or_else(|| {
        resolve_unique_origin_in_span(map, text, fts_start..fts_start + frag_slice.len())
    })
}

fn span_overlaps_synthetic(map: &WordSourceMap, span: &ByteSpan<usize>) -> bool {
    map.parts.iter().any(|part| {
        part.origin == WordFieldOrigin::SyntheticSeparator
            && part.range.start < span.end
            && span.start < part.range.end
    })
}

fn resolve_origin_for_spans(
    map: &WordSourceMap,
    text: &str,
    spans: &[ByteSpan<usize>],
) -> Option<WordFieldOrigin> {
    let mut first: Option<WordFieldOrigin> = None;
    for part in &map.parts {
        if part.origin == WordFieldOrigin::SyntheticSeparator {
            continue;
        }
        let overlaps = spans.iter().any(|span| {
            let s = span.start.max(part.range.start);
            let e = span.end.min(part.range.end);
            s < e && !text[s..e].trim().is_empty()
        });
        if overlaps {
            first.get_or_insert(part.origin);
        }
    }
    first
}

fn resolve_unique_origin_in_span(
    map: &WordSourceMap,
    text: &str,
    range: ByteSpan<usize>,
) -> Option<WordFieldOrigin> {
    let mut unique: Option<WordFieldOrigin> = None;
    for part in &map.parts {
        if part.origin == WordFieldOrigin::SyntheticSeparator {
            continue;
        }
        let s = range.start.max(part.range.start);
        let e = range.end.min(part.range.end);
        if s >= e || text[s..e].trim().is_empty() {
            continue;
        }
        match unique {
            None => unique = Some(part.origin),
            Some(prev) if prev == part.origin => {}
            Some(_) => return None,
        }
    }
    unique
}

fn first_attached_occurrence_id(entity: &crate::domain::IndexedEntity) -> Option<String> {
    if let Some(EntityMetadata::Word(word)) = entity.metadata() {
        return word.attached_media.first().map(|m| m.occurrence_id.clone());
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

/// Tri-state analyzer-equivalence check between an FTS query and a candidate field slice (D03 / D22).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum QueryTextMatch {
    /// Analyzer equivalence is proven and EVERY query term matches `text` at unambiguous boundaries.
    VerifiedFull,
    /// At least one query term matches (or analyzer/boundary ambiguity prevents proving non-match).
    PossibleOrPartial,
    /// Analyzer equivalence is proven and ZERO query terms match `text` (including ambiguous boundaries).
    ProvenNone,
}

/// Evaluate whether `query` matches `text` under `fts_config` with proven analyzer equivalence (D03 / D22).
#[allow(clippy::too_many_lines)]
pub(super) fn query_may_match_text_under_fts(
    text: &str,
    query: &str,
    fts_config: Option<&FtsConfig>,
) -> QueryTextMatch {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return QueryTextMatch::PossibleOrPartial;
    }
    if trimmed.chars().any(|c| {
        matches!(
            c,
            '*' | '?' | '~' | '(' | ')' | '^' | '[' | ']' | '"' | ':' | '+' | '|' | '\\'
        )
    }) {
        return QueryTextMatch::PossibleOrPartial;
    }

    let default_cfg = FtsConfig::default();
    let cfg = fts_config.unwrap_or(&default_cfg);
    if !cfg.extra_params.is_empty() {
        return QueryTextMatch::PossibleOrPartial;
    }
    let tokenizer = cfg.tokenizer.as_str();
    if !matches!(tokenizer, "standard" | "whitespace" | "default" | "jieba") {
        return QueryTextMatch::PossibleOrPartial;
    }

    let mut case_insensitive = false;
    for filter in &cfg.filters {
        match filter.as_str() {
            "lowercase" => case_insensitive = true,
            _ => return QueryTextMatch::PossibleOrPartial,
        }
    }

    if tokenizer == "whitespace" {
        let query_tokens: Vec<&str> = tokenize_whitespace_with_spans(trimmed)
            .into_iter()
            .map(|(_, tok)| tok)
            .collect();
        if query_tokens.is_empty() {
            return QueryTextMatch::PossibleOrPartial;
        }
        for &q_tok in &query_tokens {
            if matches!(q_tok, "AND" | "OR" | "NOT") || q_tok.starts_with('-') {
                return QueryTextMatch::PossibleOrPartial;
            }
            if case_insensitive && has_non_ascii_cased_letter(q_tok) {
                return QueryTextMatch::PossibleOrPartial;
            }
        }
        let doc_tokens = tokenize_whitespace_with_spans(text);
        let mut matched_terms = 0usize;
        for &q_tok in &query_tokens {
            let mut found = false;
            for &(_, doc_tok) in &doc_tokens {
                if case_insensitive
                    && has_non_ascii_cased_letter(doc_tok)
                    && doc_tok.to_lowercase() == q_tok.to_lowercase()
                {
                    return QueryTextMatch::PossibleOrPartial;
                }
                let matched = if case_insensitive {
                    doc_tok.eq_ignore_ascii_case(q_tok)
                } else {
                    doc_tok == q_tok
                };
                if matched {
                    found = true;
                }
            }
            if found {
                matched_terms += 1;
            }
        }
        return if matched_terms == 0 {
            QueryTextMatch::ProvenNone
        } else if matched_terms == query_tokens.len() {
            QueryTextMatch::VerifiedFull
        } else {
            QueryTextMatch::PossibleOrPartial
        };
    }

    let Some(terms) = extract_strict_alnum_terms(trimmed) else {
        return QueryTextMatch::PossibleOrPartial;
    };
    if terms.is_empty() {
        return QueryTextMatch::PossibleOrPartial;
    }
    for term in &terms {
        if tokenizer == "jieba" && !term.is_ascii() {
            return QueryTextMatch::PossibleOrPartial;
        }
        if case_insensitive && has_non_ascii_cased_letter(term) {
            return QueryTextMatch::PossibleOrPartial;
        }
        if term.chars().any(is_cjk_ideograph) && term.chars().count() > 1 {
            return QueryTextMatch::PossibleOrPartial;
        }
    }

    let doc_tokens = tokenize_alnum_with_spans(text);
    let mut matched_terms = 0usize;
    let mut saw_ambiguous = false;
    for term in &terms {
        let mut found_clean = false;
        for &(ref span, doc_tok) in &doc_tokens {
            if case_insensitive
                && has_non_ascii_cased_letter(doc_tok)
                && doc_tok.to_lowercase() == term.to_lowercase()
            {
                return QueryTextMatch::PossibleOrPartial;
            }
            let matched = if case_insensitive {
                doc_tok.eq_ignore_ascii_case(term)
            } else {
                doc_tok == *term
            };
            if matched {
                if is_unambiguous_standard_doc_boundary(text, span.start, span.end, tokenizer) {
                    found_clean = true;
                } else {
                    saw_ambiguous = true;
                }
            }
        }
        if found_clean {
            matched_terms += 1;
        }
    }
    if saw_ambiguous {
        return QueryTextMatch::PossibleOrPartial;
    }
    if matched_terms == 0 {
        QueryTextMatch::ProvenNone
    } else if matched_terms == terms.len() {
        QueryTextMatch::VerifiedFull
    } else {
        QueryTextMatch::PossibleOrPartial
    }
}

/// Analyzer-aligned candidate-level exact UTF-8 span verifier for FTS queries (D03).
///
/// Honors the workspace's actual [`FtsConfig`] (tokenizer, filters, and `extra_params`):
/// - Conservatively returns `None` (downgrading to `coarse_evidence_pages`) whenever
///   `extra_params` is non-empty, an unsupported filter (e.g. `"stemmer"`, `"code"`) or
///   unknown tokenizer is configured, or FTS query syntax (`*`, `?`, `~`, `"`, `:`, `+`, `|`,
///   leading `-`, boolean `AND`/`OR`/`NOT`) cannot be mirrored with proven equivalence.
/// - `"whitespace"` tokenizes BOTH query and document strictly on `char::is_whitespace`, preserving
///   punctuation-bearing tokens such as `alpha-beta` and non-ASCII whitespace boundaries identically
///   to the FTS index (D03).
/// - `"standard"` / `"default"` / `"jieba"` accept ONLY unambiguous alphanumeric tokens whose
///   document-side boundaries are also provably unambiguous (conservatively downgrading decimals
///   like `3.14`, thousands separators `1,000`, contractions `don't`, hyphenated `foo-bar`, and
///   underscore compounds `foo_bar` to `coarse_evidence_pages`!).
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
    // Reject FTS query operators & phrase/field syntax whose semantics cannot be mirrored verbatim.
    if trimmed.chars().any(|c| {
        matches!(
            c,
            '*' | '?' | '~' | '(' | ')' | '^' | '[' | ']' | '"' | ':' | '+' | '|' | '\\'
        )
    }) {
        return None;
    }

    let default_cfg = FtsConfig::default();
    let cfg = fts_config.unwrap_or(&default_cfg);
    if !cfg.extra_params.is_empty() {
        return None;
    }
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

    // Exact `"whitespace"` tokenizer path: split BOTH query and fragment text strictly on
    // `char::is_whitespace` so tokens like `alpha-beta` or non-ASCII hyphenated words match
    // verbatim token-for-token (D03).
    if tokenizer == "whitespace" {
        let query_tokens: Vec<&str> = tokenize_whitespace_with_spans(trimmed)
            .into_iter()
            .map(|(_, tok)| tok)
            .collect();
        if query_tokens.is_empty() {
            return None;
        }
        for &q_tok in &query_tokens {
            if matches!(q_tok, "AND" | "OR" | "NOT") || q_tok.starts_with('-') {
                return None;
            }
            if case_insensitive && has_non_ascii_cased_letter(q_tok) {
                return None;
            }
        }
        let doc_tokens = tokenize_whitespace_with_spans(frag_slice);
        let mut spans: Vec<ByteSpan<usize>> = Vec::new();
        for &q_tok in &query_tokens {
            let mut found_term = false;
            for &(ref span, doc_tok) in &doc_tokens {
                let matched = if case_insensitive {
                    doc_tok.eq_ignore_ascii_case(q_tok)
                } else {
                    doc_tok == q_tok
                };
                if matched {
                    found_term = true;
                    spans.push((base_offset + span.start)..(base_offset + span.end));
                }
            }
            if !found_term {
                return None;
            }
        }
        if spans.is_empty() {
            return None;
        }
        spans.sort_by_key(|r| (r.start, r.end));
        spans.dedup();
        return Some(spans);
    }

    // `"standard"` / `"default"` / `"jieba"` path: accept ONLY unambiguous whitespace-separated
    // pure alphanumeric words AND require provably unambiguous document-side token boundaries (D03).
    let terms = extract_strict_alnum_terms(trimmed)?;
    if terms.is_empty() {
        return None;
    }
    for term in &terms {
        if tokenizer == "jieba" && !term.is_ascii() {
            return None;
        }
        if case_insensitive && has_non_ascii_cased_letter(term) {
            return None;
        }
        // Standard UAX #29 tokenizes each CJK ideograph individually, so multi-char CJK queries
        // can match characters on different pages; downgrade conservatively!
        if term.chars().any(is_cjk_ideograph) && term.chars().count() > 1 {
            return None;
        }
    }

    let doc_tokens = tokenize_alnum_with_spans(frag_slice);
    let mut spans: Vec<ByteSpan<usize>> = Vec::new();
    for term in &terms {
        let mut found_term = false;
        for &(ref span, doc_tok) in &doc_tokens {
            let matched = if case_insensitive {
                doc_tok.eq_ignore_ascii_case(term)
            } else {
                doc_tok == *term
            };
            if matched {
                // If ANY candidate match sits next to token-joining punctuation (e.g. `3` in `3.14`,
                // `don` in `don't`, `foo` in `foo-bar` or `foo_bar`), downgrade conservatively to
                // `CoarseEvidenceOnly` rather than guessing how the native analyzer segmented it!
                if !is_unambiguous_standard_doc_boundary(
                    frag_slice, span.start, span.end, tokenizer,
                ) {
                    return None;
                }
                found_term = true;
                spans.push((base_offset + span.start)..(base_offset + span.end));
            }
        }
        if !found_term {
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

fn tokenize_whitespace_with_spans(input: &str) -> Vec<(ByteSpan<usize>, &str)> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in input.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                out.push((s..idx, &input[s..idx]));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(s) = start {
        out.push((s..input.len(), &input[s..]));
    }
    out
}

fn tokenize_alnum_with_spans(input: &str) -> Vec<(ByteSpan<usize>, &str)> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in input.char_indices() {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            out.push((s..idx, &input[s..idx]));
        }
    }
    if let Some(s) = start {
        out.push((s..input.len(), &input[s..]));
    }
    out
}

/// Verify that `input[start..end]` has provably unambiguous token boundaries under `standard` /
/// `default` / `jieba` tokenizers (D03): rejects decimals (`3.14`), grouped numbers (`1,000`),
/// contractions (`don't`), hyphenated or underscored compounds (`foo-bar`, `foo_bar`), paths
/// (`a/b`), and non-ASCII/combining adjacency that could tokenize differently in the FTS index.
fn is_unambiguous_standard_doc_boundary(
    input: &str,
    start: usize,
    end: usize,
    tokenizer: &str,
) -> bool {
    let is_clear_delimiter = |ch: char| -> bool {
        ch.is_whitespace()
            || matches!(
                ch,
                '(' | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '<'
                    | '>'
                    | ';'
                    | '!'
                    | '?'
                    | '"'
                    | '«'
                    | '»'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
                    | '「'
                    | '」'
                    | '『'
                    | '』'
                    | '。'
                    | '，'
                    | '；'
                    | '！'
                    | '？'
                    | '：'
                    | '、'
            )
    };

    let left_ok = match input[..start].chars().next_back() {
        None => true,
        Some(ch) if tokenizer == "jieba" && !ch.is_ascii() => ch.is_whitespace(),
        Some(ch) => is_clear_delimiter(ch),
    };
    if !left_ok {
        return false;
    }

    let mut right_chars = input[end..].chars();
    match right_chars.next() {
        None => true,
        Some(ch) if tokenizer == "jieba" && !ch.is_ascii() => ch.is_whitespace(),
        Some(ch) if is_clear_delimiter(ch) => true,
        // Sentence-final period/comma/colon followed immediately by whitespace or EOF never joins
        // into the preceding alphanumeric token; conversely `3.14`, `1,000`, `a:b` are rejected!
        Some('.' | ',' | ':') => right_chars.next().is_none_or(char::is_whitespace),
        Some(_) => false,
    }
}

fn extract_strict_alnum_terms(query: &str) -> Option<Vec<&str>> {
    let mut terms = Vec::new();
    for raw in query.split_whitespace() {
        if matches!(raw, "AND" | "OR" | "NOT") {
            return None;
        }
        if !raw.chars().all(char::is_alphanumeric) {
            return None;
        }
        terms.push(raw);
    }
    Some(terms)
}

fn has_non_ascii_cased_letter(s: &str) -> bool {
    s.chars()
        .any(|c| !c.is_ascii() && c.is_alphabetic() && (c.is_uppercase() || c.is_lowercase()))
}

const fn is_cjk_ideograph(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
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
                && existing.query == ev.query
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
            FileSnapshot, FragmentId, LocalPageLocation, MediaEntityRef, MediaKind, SourcePath,
            WordDocumentPaginationStatus, WordFieldOrigin, WordMetadata, WordPageLocatorMethod,
            WordRange, WordSourceMap, WordSourcePart, WordUnitKind,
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
    fn word_fts_uses_whole_tokens_and_only_literal_pipes_for_index_and_evidence() {
        let text = "| unemployment tail | |";
        let part = |range, origin| WordSourcePart {
            range,
            block_id: u32::from(origin == WordFieldOrigin::TableCell),
            origin,
            location: verified(4),
        };
        let parts = vec![
            part(0..2, WordFieldOrigin::SyntheticSeparator),
            part(2..21, WordFieldOrigin::TableCell),
            part(21..23, WordFieldOrigin::SyntheticSeparator),
        ];
        let byte = |s, e| (Range::Byte(ByteRange::new(s, e).expect("range")), None);
        let (entity, fragments) = make_word_entity(
            text,
            parts,
            WordMetadata::default(),
            vec![byte(0, 4), byte(4, 23)],
        );
        for tokenizer in ["whitespace", "standard", "ngram"] {
            let aligned = aligned_bodies(std::slice::from_ref(&entity), tokenizer).expect("bodies");
            let body = |index: usize| {
                let Content::Text(value) = &aligned[&fragments[index].id].content else {
                    panic!("expected text")
                };
                value.as_str()
            };
            if tokenizer == "ngram" {
                assert_eq!(body(0).trim(), "un");
                assert_eq!(body(1).trim(), "employment tail |");
                continue;
            }
            assert_eq!(body(0).trim(), "unemployment");
            assert_eq!(body(1).trim(), "tail |");
            let config = FtsConfig {
                tokenizer: tokenizer.into(),
                ..FtsConfig::default()
            };
            let evidence = |index: usize, query: &str| {
                let hit = SearchHit {
                    entity: entity.search_projection(),
                    file: dummy_file("split.docx"),
                    evidence: vec![SearchEvidence {
                        fragment: fragments[index].clone(),
                        path: ContextRouteMode::Fts,
                        route_id: "fts".into(),
                        query: query.into(),
                        original_group_id: None,
                    }],
                    nested_excerpt: None,
                    covered_hits: Vec::new(),
                    rank: 1,
                    score: 1.0,
                    matched_by: MatchedBy::Fts,
                    trace: None,
                };
                build_word_hit_evidence(&hit, "q", Some(&config)).expect("evidence")
            };
            let offsets = |result: WordHitEvidenceSummary| {
                let [
                    ContentRange::Word {
                        start_byte_offset,
                        end_byte_offset,
                        ..
                    },
                ] = result.match_ranges.as_slice()
                else {
                    panic!("expected one Word match")
                };
                (*start_byte_offset, *end_byte_offset)
            };
            assert_eq!(offsets(evidence(0, "unemployment")), (2, 14));
            assert!(evidence(1, "employment").match_ranges.is_empty());
            assert_eq!(offsets(evidence(1, "tail")), (15, 19));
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
                entity: entity.search_projection(),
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
            entity: entity.search_projection(),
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
            kind: MediaKind::Formula,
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
            entity: media_entity.search_projection(),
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
                kind: MediaKind::Image,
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
                projection_status: None,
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
            entity: entity.search_projection(),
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
            entity: entity.search_projection(),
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
            entity: entity.search_projection(),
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
        let cs =
            build_word_hit_evidence(&hit, "Q1", Some(&case_sensitive)).expect("case-sensitive");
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
        assert!(
            locate_verified_fts_spans("灰度发布回滚策略", 0, "发布", Some(&jieba_cfg)).is_none()
        );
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
        let out =
            extract_word(&prepared, ChunkOptions::default(), false).expect("extract real docx");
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
            entity: entity.search_projection(),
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
            entity: entity.search_projection(),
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
            entity: entity.search_projection(),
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
            entity: entity.search_projection(),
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

    #[test]
    #[allow(clippy::too_many_lines)]
    fn d03_whitespace_hyphen_non_ascii_extra_params_and_field_origin_resolution() {
        // Exact D03-R2 counterexample: whitespace tokenizer + `alpha-beta` on p.8 vs `alpha beta` on p.9!
        let p8 = "original alpha-beta value\n";
        let p9 = "second alpha beta example\n";
        let p10 = "前缀-中文-后缀 独立中文词\n";
        let text = format!("{p8}{p9}{p10}");
        let parts = vec![
            WordSourcePart {
                range: 0..p8.len(),
                block_id: 1,
                origin: WordFieldOrigin::Heading,
                location: verified(8),
            },
            WordSourcePart {
                range: p8.len()..p8.len() + p9.len(),
                block_id: 2,
                origin: WordFieldOrigin::Caption,
                location: verified(9),
            },
            WordSourcePart {
                range: p8.len() + p9.len()..text.len(),
                block_id: 3,
                origin: WordFieldOrigin::TableCell,
                location: verified(10),
            },
        ];
        // Fragment `field_origin` is intentionally `None` (matching real multi-part Word section fragments)!
        let (entity, frags) = make_word_entity(
            &text,
            parts,
            WordMetadata::default(),
            vec![(Range::Full, None)],
        );
        let ws_cfg = FtsConfig {
            tokenizer: "whitespace".into(),
            filters: Vec::new(),
            extra_params: serde_json::Map::new(),
        };
        let make_hit = |q: &str| SearchHit {
            entity: entity.search_projection(),
            file: dummy_file("ws.docx"),
            evidence: vec![SearchEvidence {
                fragment: frags[0].clone(),
                path: ContextRouteMode::Fts,
                route_id: "fts".to_owned(),
                query: q.to_owned(),
                original_group_id: Some("Q1".to_owned()),
            }],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
        };

        // 1. `alpha-beta` MUST match ONLY page 8 (NEVER page 9!) and resolve `Heading` origin (D03 + D04)!
        let ev_hyphen = build_word_hit_evidence(&make_hit("alpha-beta"), "Q1", Some(&ws_cfg))
            .expect("ws hyphen");
        assert_eq!(ev_hyphen.retrieval_evidence[0].matched_pages, vec![8]);
        assert_eq!(
            ev_hyphen.retrieval_evidence[0].field_origin,
            Some(WordFieldOrigin::Heading),
            "D04: matched_field_origin must be resolved from intersecting WordSourcePart"
        );

        // 2. Non-ASCII under `whitespace`: `"中文"` MUST NOT match inside `"前缀-中文-后缀"`,
        //    whereas `"独立中文词"` matches exact page 10 and resolves `TableCell`!
        let ev_cjk_sub = build_word_hit_evidence(&make_hit("中文"), "Q1", Some(&ws_cfg))
            .expect("ws cjk substring");
        assert!(
            ev_cjk_sub.retrieval_evidence[0].matched_pages.is_empty(),
            "D03: non-ASCII whitespace boundary must not match inside hyphenated token"
        );
        let ev_cjk_exact = build_word_hit_evidence(&make_hit("独立中文词"), "Q1", Some(&ws_cfg))
            .expect("ws cjk exact");
        assert_eq!(ev_cjk_exact.retrieval_evidence[0].matched_pages, vec![10]);
        assert_eq!(
            ev_cjk_exact.retrieval_evidence[0].field_origin,
            Some(WordFieldOrigin::TableCell)
        );

        // 3. `Caption` hit resolves `WordFieldOrigin::Caption` even when fragment field_origin is None!
        let ev_cap =
            build_word_hit_evidence(&make_hit("example"), "Q1", Some(&ws_cfg)).expect("caption");
        assert_eq!(ev_cap.retrieval_evidence[0].matched_pages, vec![9]);
        assert_eq!(
            ev_cap.retrieval_evidence[0].field_origin,
            Some(WordFieldOrigin::Caption)
        );

        // 4. Non-empty `extra_params` conservatively downgrades to `evidence_pages` (D03)!
        let mut extra = serde_json::Map::new();
        extra.insert("custom_option".into(), serde_json::json!(true));
        let extra_cfg = FtsConfig {
            tokenizer: "standard".into(),
            filters: vec!["lowercase".into()],
            extra_params: extra,
        };
        let ev_extra =
            build_word_hit_evidence(&make_hit("example"), "Q1", Some(&extra_cfg)).expect("extra");
        assert!(ev_extra.retrieval_evidence[0].matched_pages.is_empty());
        assert_eq!(
            ev_extra.retrieval_evidence[0].evidence_pages,
            vec![8, 9, 10]
        );

        // 5. Under `standard` tokenizer, hyphenated query `alpha-beta` conservatively downgrades!
        let ev_std_hyphen =
            build_word_hit_evidence(&make_hit("alpha-beta"), "Q1", Some(&FtsConfig::default()))
                .expect("std hyphen");
        assert!(ev_std_hyphen.retrieval_evidence[0].matched_pages.is_empty());
        assert_eq!(
            ev_std_hyphen.retrieval_evidence[0].evidence_pages,
            vec![8, 9, 10]
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn d03_real_index_store_fts_recall_end_to_end_word_evidence() {
        use crate::domain::{
            ContentKind, FileIndexStatus, FileSnapshot, WorkspaceLayout,
            model::{EmbeddingMetric, EmbeddingModelInfo, ModelInfo},
        };
        use crate::extraction::{
            ChunkOptions, WordPreparedSource, align_document_with_page_texts, extract_word,
        };
        use crate::storage::{
            IndexStore,
            types::{IndexedFragment, WorkspaceIndexStorageOptions},
        };
        use std::io::Write;
        use std::path::PathBuf;

        // End-to-end §4.1 row 4 test: real DOCX -> real pagination -> real `IndexStore` FTS
        // indexing & `search_fts` recall -> `build_word_hit_evidence` under `whitespace` analyzer!
        let doc_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:pPr><w:outlineLvl w:val="0"/></w:pPr>
      <w:r><w:t>Deployment Spec</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>original alpha-beta value on page one</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:t>second alpha beta example on page two</w:t></w:r>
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
            zip.write_all(content_types.as_bytes()).expect("ct");
            zip.start_file("_rels/.rels", opts).expect("rels");
            zip.write_all(root_rels.as_bytes()).expect("rels");
            zip.start_file("word/document.xml", opts).expect("doc");
            zip.write_all(doc_xml.as_bytes()).expect("doc");
            zip.finish().expect("finish");
        }
        let docx_bytes = cursor.into_inner();
        let parsed = zg_ooxml::parse_docx(&docx_bytes, &zg_ooxml::OoxmlLimits::default())
            .expect("parse docx");
        let pdf_pages = vec![
            "Deployment Spec\noriginal alpha-beta value on page one".to_owned(),
            "second alpha beta example on page two".to_owned(),
        ];
        let pagination =
            align_document_with_page_texts(&parsed.document, &pdf_pages, "mock-pdf:v1", false);
        let prepared_word = WordPreparedSource {
            document: parsed.document,
            pagination,
            normalized_images: std::collections::HashMap::new(),
            rendered_formulas: std::collections::HashMap::new(),
            derivation_fingerprint: "real-fts:v1".to_owned(),
            derived_status: crate::domain::FileDerivedStatus::Complete,
            warnings: Vec::new(),
        };
        let extracted =
            extract_word(&prepared_word, ChunkOptions::default(), false).expect("extract");

        let ws_cfg = FtsConfig {
            tokenizer: "whitespace".into(),
            filters: Vec::new(),
            extra_params: serde_json::Map::new(),
        };
        let temp = tempfile::tempdir().expect("tempdir");
        let layout = WorkspaceLayout::new(temp.path()).expect("layout");
        std::fs::create_dir_all(layout.index_dir()).expect("index dir");
        let schema = EmbeddingModelInfo::new(
            ModelInfo::new("fixture", "word-fts", [ContentKind::Text], 32).expect("model"),
            4,
            EmbeddingMetric::Cosine,
            None,
            None,
        )
        .expect("schema");
        let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            graph_enabled: false,
            storage_path: layout.index_dir().into(),
            indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
            fts: ws_cfg.clone(),
        })
        .expect("open store");

        let file_id = store
            .resolve_file_ids(&[PathBuf::from("spec.docx")])
            .expect("file id")[0];
        let mut entities = Vec::new();
        let mut indexed_fragments = Vec::new();
        for ext in extracted.fragments {
            let eid = EntityId::new_with_entity_source_map(
                file_id,
                &ext.content,
                &ext.source_range,
                ext.source_map.as_ref(),
            )
            .expect("eid");
            let mut efrags = Vec::new();
            for (i, f) in ext.fragments.iter().enumerate() {
                let fid = FragmentId::new(&eid, u32::try_from(i).expect("idx"));
                let ef = EntityFragment {
                    id: fid.clone(),
                    range: f.range.clone(),
                    field_origin: f.field_origin,
                    vector_prefix: f.vector_prefix.clone(),
                    embedding_truncated: false,
                };
                let Content::Text(ref full_text) = ext.content else {
                    panic!("text");
                };
                let frag_text = match &f.range {
                    Range::Full => full_text.as_str(),
                    Range::Byte(br) => {
                        &full_text[usize::try_from(br.start_offset()).expect("start")
                            ..usize::try_from(br.end_offset()).expect("end")]
                    }
                    _ => unreachable!(),
                };
                indexed_fragments.push(IndexedFragment {
                    entity_id: eid.clone(),
                    fragment_id: fid,
                    model: schema.model().reference(),
                    vector: vec![1.0, 0.0, 0.0, 0.0],
                    fts_text: crate::pipelines::indexing::pipeline::lexical_text(
                        &Content::Text(frag_text.to_owned()),
                        ext.metadata.as_ref(),
                    ),
                });
                efrags.push(ef);
            }
            let entity = Entity::new(
                eid,
                file_id,
                ext.source_range,
                ext.content,
                ext.metadata,
                efrags,
            )
            .expect("entity")
            .with_source_map(ext.source_map)
            .expect("map");
            entities.push(entity);
        }
        let file = FileRecord::new(
            file_id,
            SourcePath::new("spec.docx").expect("path"),
            FileSnapshot {
                size_bytes: 100,
                modified_epoch_ms: Some(1),
                content_hash: Some("sha-real-fts".to_owned()),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: u64::try_from(entities.len()).expect("u64"),
            },
        )
        .expect("file");
        store
            .replace_file(&file, &entities, &indexed_fragments)
            .expect("replace");

        // Real FTS recall through IndexStore!
        let fts_hits = store
            .search_fts("alpha-beta", 10, None)
            .expect("real search_fts");
        assert_eq!(
            fts_hits.len(),
            1,
            "real whitespace FTS must recall alpha-beta"
        );
        let recalled_entity = store
            .read_snapshot(|view| view.fetch_entities(&[fts_hits[0].entity_id.clone()]))
            .expect("fetch entity")
            .remove(&fts_hits[0].entity_id)
            .expect("entity present");
        let recalled_frag = recalled_entity
            .fragments()
            .iter()
            .find(|f| f.id.as_str() == fts_hits[0].document_id)
            .expect("fragment present")
            .clone();

        let hit = SearchHit {
            entity: recalled_entity,
            file,
            evidence: vec![SearchEvidence {
                fragment: recalled_frag,
                path: ContextRouteMode::Fts,
                route_id: "fts".to_owned(),
                query: "alpha-beta".to_owned(),
                original_group_id: Some("Q1".to_owned()),
            }],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: fts_hits[0].score,
            matched_by: MatchedBy::Fts,
            trace: None,
        };
        let summary = build_word_hit_evidence(&hit, "Q1", Some(&ws_cfg)).expect("evidence");
        assert_eq!(summary.retrieval_evidence[0].matched_pages, vec![1]);
        assert_eq!(
            summary.retrieval_evidence[0].field_origin,
            Some(WordFieldOrigin::Body)
        );
        store.close().expect("close");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn d03_r3_injected_heading_prefix_and_ambiguous_decimal_boundaries_real_index_store() {
        use crate::domain::{
            ContentKind, FileIndexStatus, FileSnapshot, WorkspaceLayout,
            model::{EmbeddingMetric, EmbeddingModelInfo, ModelInfo},
        };
        use crate::extraction::{
            ChunkOptions, WordPreparedSource, align_document_with_page_texts, extract_word,
        };
        use crate::pipelines::indexing::pipeline::lexical_text;
        use crate::storage::{
            IndexStore,
            types::{IndexedFragment, WorkspaceIndexStorageOptions},
        };
        use std::io::Write;
        use std::path::PathBuf;

        // 1. Exact R3 D03 counterexample:
        //    Heading "Architecture" on page 3, body fragment 1 on page 8 with NO "Architecture"
        //    in the body text. Indexed via REAL `lexical_text()` (which injects `word.heading`
        //    into fragment 1's `fts_text`). Recalling fragment 1 via `"Architecture"` MUST report
        //    `field_origin == Some(WordFieldOrigin::Heading)` (NEVER `Body`) and `matched_pages == []`!
        let long_pad =
            "Filler paragraph text on page three to force a second fragment. ".repeat(12);
        let doc_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:pPr><w:outlineLvl w:val="0"/></w:pPr>
      <w:r><w:t>Architecture</w:t></w:r>
    </w:p>
    <w:p><w:r><w:t>{long_pad}</w:t></w:r></w:p>
    <w:p><w:r><w:t>Rollback checklist value 3 on page eight</w:t></w:r></w:p>
    <w:p><w:r><w:t>Decimal ratio pi equals 3.14 on page nine</w:t></w:r></w:p>
  </w:body>
</w:document>"#
        );
        let ct = r#"<?xml version="1.0" encoding="UTF-8"?>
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
            zip.write_all(ct.as_bytes()).expect("ct");
            zip.start_file("_rels/.rels", opts).expect("rels");
            zip.write_all(root_rels.as_bytes()).expect("rels");
            zip.start_file("word/document.xml", opts).expect("doc");
            zip.write_all(doc_xml.as_bytes()).expect("doc");
            zip.finish().expect("finish");
        }
        let docx_bytes = cursor.into_inner();
        let parsed =
            zg_ooxml::parse_docx(&docx_bytes, &zg_ooxml::OoxmlLimits::default()).expect("parse");
        let mut pdf_pages = vec!["cover".to_owned(); 9];
        pdf_pages[2] = format!("Architecture\n{long_pad}"); // page 3
        pdf_pages[7] = "Rollback checklist value 3 on page eight".to_owned(); // page 8
        pdf_pages[8] = "Decimal ratio pi equals 3.14 on page nine".to_owned(); // page 9
        let pagination =
            align_document_with_page_texts(&parsed.document, &pdf_pages, "mock-pdf:v1", false);
        let prepared = WordPreparedSource {
            document: parsed.document,
            pagination,
            normalized_images: std::collections::HashMap::new(),
            rendered_formulas: std::collections::HashMap::new(),
            derivation_fingerprint: "d03-r3:v1".to_owned(),
            derived_status: crate::domain::FileDerivedStatus::Complete,
            warnings: Vec::new(),
        };
        let extracted = extract_word(
            &prepared,
            ChunkOptions {
                max_chunk_chars: Some(512),
                chunk_overlap_chars: Some(0),
            },
            false,
        )
        .expect("extract");

        let std_cfg = FtsConfig::default(); // standard + lowercase
        let temp = tempfile::tempdir().expect("tempdir");
        let layout = WorkspaceLayout::new(temp.path()).expect("layout");
        std::fs::create_dir_all(layout.index_dir()).expect("index dir");
        let schema = EmbeddingModelInfo::new(
            ModelInfo::new("fixture", "d03-r3", [ContentKind::Text], 32).expect("model"),
            4,
            EmbeddingMetric::Cosine,
            None,
            None,
        )
        .expect("schema");
        let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            graph_enabled: false,
            storage_path: layout.index_dir().into(),
            indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
            fts: std_cfg.clone(),
        })
        .expect("open store");

        let file_id = store
            .resolve_file_ids(&[PathBuf::from("arch.docx")])
            .expect("fid")[0];
        let mut entities = Vec::new();
        let mut indexed_frags = Vec::new();
        for ext in extracted.fragments {
            let eid = EntityId::new_with_entity_source_map(
                file_id,
                &ext.content,
                &ext.source_range,
                ext.source_map.as_ref(),
            )
            .expect("eid");
            let mut efrags = Vec::new();
            for (i, f) in ext.fragments.iter().enumerate() {
                let fid = FragmentId::new(&eid, u32::try_from(i).expect("idx"));
                let Content::Text(ref full_text) = ext.content else {
                    panic!("text");
                };
                let frag_text = match &f.range {
                    Range::Full => full_text.as_str(),
                    Range::Byte(br) => {
                        &full_text[usize::try_from(br.start_offset()).expect("s")
                            ..usize::try_from(br.end_offset()).expect("e")]
                    }
                    _ => unreachable!(),
                };
                indexed_frags.push(IndexedFragment {
                    entity_id: eid.clone(),
                    fragment_id: fid.clone(),
                    model: schema.model().reference(),
                    vector: vec![1.0, 0.0, 0.0, 0.0],
                    fts_text: lexical_text(
                        &Content::Text(frag_text.to_owned()),
                        ext.metadata.as_ref(),
                    ),
                });
                efrags.push(EntityFragment {
                    id: fid,
                    range: f.range.clone(),
                    field_origin: f.field_origin,
                    vector_prefix: f.vector_prefix.clone(),
                    embedding_truncated: false,
                });
            }
            entities.push(
                Entity::new(
                    eid,
                    file_id,
                    ext.source_range,
                    ext.content,
                    ext.metadata,
                    efrags,
                )
                .expect("ent")
                .with_source_map(ext.source_map)
                .expect("map"),
            );
        }
        let file = FileRecord::new(
            file_id,
            SourcePath::new("arch.docx").expect("path"),
            FileSnapshot {
                size_bytes: 100,
                modified_epoch_ms: Some(1),
                content_hash: Some("sha-d03-r3".to_owned()),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: u64::try_from(entities.len()).expect("u64"),
            },
        )
        .expect("file");
        store
            .replace_file(&file, &entities, &indexed_frags)
            .expect("replace");

        // Recall via real IndexStore FTS for `"Architecture"`: later body fragment (pages 8, 9)
        // is recalled ONLY via the injected heading prefix!
        let arch_hits = store
            .search_fts("Architecture", 10, None)
            .expect("search arch");
        assert!(
            arch_hits.len() >= 2,
            "real lexical_text heading injection must recall body fragments too: {arch_hits:?}"
        );
        let recalled_ent = store
            .read_snapshot(|view| view.fetch_entities(&[arch_hits[0].entity_id.clone()]))
            .expect("fetch")
            .remove(&arch_hits[0].entity_id)
            .expect("entity");
        let Content::Text(ent_text) = recalled_ent.content() else {
            panic!("text");
        };
        let tail_frag = recalled_ent
            .fragments()
            .iter()
            .find(|f| match &f.range {
                Range::Byte(br) => {
                    let slice = &ent_text[usize::try_from(br.start_offset()).expect("s")
                        ..usize::try_from(br.end_offset()).expect("e")];
                    slice.contains("Rollback") && !slice.contains("Architecture")
                }
                _ => false,
            })
            .expect("page-8/9 tail fragment without 'Architecture' in body slice")
            .clone();
        assert!(
            arch_hits
                .iter()
                .any(|h| h.document_id == tail_frag.id.as_str()),
            "tail fragment must actually be recalled by IndexStore FTS via injected heading prefix"
        );

        let heading_only_hit = SearchHit {
            entity: recalled_ent.clone(),
            file: file.clone(),
            evidence: vec![SearchEvidence {
                fragment: tail_frag.clone(),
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
        let heading_summary =
            build_word_hit_evidence(&heading_only_hit, "Q1", Some(&std_cfg)).expect("ev");
        assert_eq!(
            heading_summary.retrieval_evidence[0].field_origin,
            Some(WordFieldOrigin::Heading),
            "D03-R3: injected-heading-only FTS recall on page-8 body fragment MUST report Heading, NEVER Body!"
        );
        assert!(
            heading_summary.retrieval_evidence[0]
                .matched_pages
                .is_empty(),
            "D03-R3: injected heading hit on page-8 body fragment must NEVER fabricate verbatim page 8!"
        );

        // 2. Ambiguous document-side boundaries under `standard`:
        //    Querying `"3"` on tail fragment containing both `3` (p.8) and `3.14` (p.9) MUST
        //    conservatively downgrade to CoarseEvidenceOnly (`matched_pages == []`, `evidence_pages == [8, 9]`)!
        let decimal_hit = SearchHit {
            entity: recalled_ent,
            file,
            evidence: vec![SearchEvidence {
                fragment: tail_frag,
                path: ContextRouteMode::Fts,
                route_id: "fts".to_owned(),
                query: "3".to_owned(),
                original_group_id: Some("Q1".to_owned()),
            }],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
        };
        let decimal_summary =
            build_word_hit_evidence(&decimal_hit, "Q1", Some(&std_cfg)).expect("dec ev");
        assert!(
            decimal_summary.retrieval_evidence[0]
                .matched_pages
                .is_empty(),
            "D03-R3: query '3' alongside '3.14' must conservatively downgrade instead of guessing boundary: {:?}",
            decimal_summary.retrieval_evidence[0]
        );
        assert_eq!(
            decimal_summary.retrieval_evidence[0].evidence_pages,
            vec![8, 9]
        );

        // Also check contractions (`don't`) and hyphen/underscore compounds (`foo-bar`, `foo_bar`).
        assert!(locate_verified_fts_spans("we don't allow it", 0, "don", Some(&std_cfg)).is_none());
        assert!(
            locate_verified_fts_spans("prefix foo-bar suffix", 0, "foo", Some(&std_cfg)).is_none()
        );
        assert!(
            locate_verified_fts_spans("prefix foo_bar suffix", 0, "foo", Some(&std_cfg)).is_none()
        );
        assert!(
            locate_verified_fts_spans(
                "clean sentence ends with alpha.",
                0,
                "alpha",
                Some(&std_cfg)
            )
            .is_some(),
            "sentence-final period followed by EOF must remain cleanly verifiable"
        );
        store.close().expect("close");
    }
}
