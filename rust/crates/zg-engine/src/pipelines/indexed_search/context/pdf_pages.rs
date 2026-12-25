//! Rerank distinct physical pages without splitting the underlying indexed entities.

use std::{collections::BTreeSet, path::Path};

use super::{
    ContentRange, ContextItem, ContextItemKind, NormalizedContextGroup, PDF_PAGE_POOL, SearchHit,
    context_item_from_hit, hit_source_ranges,
};
use crate::{
    EngineError, EngineResult,
    pipelines::indexed_search::{pdf_rank, pdf_text},
};

pub(super) fn items(
    hits: &[SearchHit],
    root: &Path,
    group: &NormalizedContextGroup,
    limit: usize,
) -> EngineResult<Vec<ContextItem>> {
    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();
    'pool: for hit in hits {
        let (whole, matched) = hit_source_ranges(hit)?;
        let ContentRange::Pdf { pages, .. } = matched.unwrap_or(whole) else {
            continue;
        };
        for page in pages {
            let key = (hit.entity.file_id(), page);
            if seen.insert(key) {
                candidates.push((key, hit));
                if candidates.len() == PDF_PAGE_POOL {
                    break 'pool;
                }
            }
        }
    }

    let text = pdf_text::collect(hits, &seen)?;
    let pool: Vec<_> = candidates
        .iter()
        .map(|(key, hit)| (hit.rank, text[key].as_str()))
        .collect();
    pdf_rank::rank_pages(&group.query, &pool)
        .into_iter()
        .take(limit)
        .enumerate()
        .map(|(index, (candidate, score))| {
            let ((_, page), hit) = candidates[candidate];
            let mut item = context_item_from_hit(hit, root, group)?;
            select_page(&mut item, hit, page)?;
            item.rank = index + 1;
            item.query_groups[0].rank = item.rank;
            item.score = Some(score);
            Ok(item)
        })
        .collect()
}

// Scoring can use several overlapping windows. Display one contiguous original
// slice so that byte offsets, preview text and boxes all describe the same page.
fn select_page(item: &mut ContextItem, hit: &SearchHit, page: u32) -> EngineResult<()> {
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

    item.kind = ContextItemKind::PdfPage;
    item.entity_id = None;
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
