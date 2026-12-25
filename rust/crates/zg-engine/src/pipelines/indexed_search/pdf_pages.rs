//! Project indexed PDF hits onto physical pages before applying the result limit.

use std::collections::BTreeSet;

use super::{
    context::hit_source_ranges,
    pdf_rank, pdf_text,
    pipeline::{ResolvedSearchRoute, SearchHit},
};
use crate::{
    EngineError, EngineResult,
    api::context::{
        options::ContextRouteMode,
        result::{ContentRange, ContextItem},
    },
};

const RERANK_PAGES: usize = 20;
const TEXT_WINDOWS: usize = 40;

pub(super) fn project(
    hits: Vec<SearchHit>,
    routes: &[ResolvedSearchRoute],
    limit: usize,
) -> EngineResult<Vec<SearchHit>> {
    let pdf = |hit: &SearchHit| hit.entity.source_map().is_some();
    // Suppressing a nested symbol can expose a document below the cutoff.
    if !hits.iter().any(pdf) {
        return Ok(hits);
    }

    // Keep the first supporting hit. Later windows can supply additional
    // scoring text without multiplying a page's contribution to the ranking.
    let mut seen = BTreeSet::new();
    let mut pages = Vec::new();
    'pool: for (index, hit) in hits.iter().enumerate().filter(|(_, hit)| pdf(hit)) {
        let (whole, matched) = hit_source_ranges(hit)?;
        let ContentRange::Pdf {
            pages: selected, ..
        } = matched.unwrap_or(whole)
        else {
            continue;
        };
        for page in selected {
            let key = (hit.entity.file_id(), page);
            if seen.insert(key) {
                pages.push((index, key, hit.score));
                if pages.len() == limit.max(RERANK_PAGES) {
                    break 'pool;
                }
            }
        }
    }

    let has = |mode| routes.iter().any(|route| route.mode == mode);
    if has(ContextRouteMode::Fts) && has(ContextRouteMode::Vector) {
        let query = routes
            .iter()
            .map(|r| r.query.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let count = pages.len().min(RERANK_PAGES);
        let prefix = &pages[..count];
        let keys = prefix.iter().map(|&(_, key, _)| key).collect();
        // Even heavy overlap must not crowd out a candidate's own text.
        let first: BTreeSet<_> = prefix.iter().map(|&(i, _, _)| i).collect();
        let windows = hits
            .iter()
            .enumerate()
            .filter(|(_, hit)| pdf(hit))
            .enumerate()
            .filter(|(n, (i, _))| *n < TEXT_WINDOWS || first.contains(i))
            .map(|(_, (_, hit))| hit);
        let text = pdf_text::collect(windows, &keys)?;
        let pool: Vec<_> = prefix
            .iter()
            .map(|(index, key, _)| (index + 1, text[key].as_str()))
            .collect();
        let ranked: Vec<_> = pdf_rank::rank_pages(&query, &pool)
            .into_iter()
            .map(|(i, score)| (prefix[i].0, prefix[i].1, score))
            .collect();
        pages[..count].copy_from_slice(&ranked);
    }

    // Replace only PDF slots. Keep all code candidates available to the
    // subsequent code reranker. Extra pages can fill otherwise unused slots.
    let mut replacements = pages
        .into_iter()
        .take(limit)
        .map(|(index, (_, page), score)| {
            let mut hit = hits[index].clone();
            hit.pdf_page = Some(page);
            hit.score = score;
            hit
        })
        .collect::<Vec<_>>()
        .into_iter();
    let mut ranked = Vec::with_capacity(hits.len());
    for hit in hits {
        if !pdf(&hit) {
            ranked.push(hit);
        } else if let Some(page) = replacements.next() {
            ranked.push(page);
        }
    }
    ranked.extend(replacements);
    Ok(ranked)
}

// Scoring can use several overlapping windows. Display one contiguous original
// slice so that byte offsets, preview text and boxes all describe the same page.
pub(super) fn select_page(item: &mut ContextItem, hit: &SearchHit, page: u32) -> EngineResult<()> {
    let invalid = || EngineError::storage_failure("invalid source map for PDF page result");
    let map = hit.entity.source_map().ok_or_else(invalid)?;
    let mut parts = map.parts.iter().filter(|part| part.block.page == page);
    let first = parts.next().ok_or_else(invalid)?;
    let start = first.range.start;
    let end = parts.next_back().unwrap_or(first).range.end;
    let range = ContentRange::project_pdf(map, start..end)?;
    if !matches!(&range, ContentRange::Pdf { pages, .. } if pages == &[page]) {
        return Err(invalid());
    }

    item.metadata = None;
    item.range = range.clone();
    item.content_range = range;
    item.content = item.content[start..end].to_owned();
    item.pdf_boxes.retain(|b| b.page == page);
    // A fallback page is context, not a new fragment match.
    item.excerpt_range = item.excerpt_range.as_ref().and_then(|excerpt| {
        let start = excerpt.start_byte_offset()?.max(map.markdown_start + start);
        let end = excerpt.end_byte_offset()?.min(map.markdown_start + end);
        (start < end).then(|| ContentRange::Pdf {
            pages: vec![page],
            start_byte_offset: start,
            end_byte_offset: end,
        })
    });
    Ok(())
}
