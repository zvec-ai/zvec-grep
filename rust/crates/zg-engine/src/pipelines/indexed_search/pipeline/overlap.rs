//! Overlapping document entities may recall the same source words twice.
use unicode_segmentation::UnicodeSegmentation;

use super::{Content, FtsConfig, MatchedBy, ResolvedSearchRoute, SearchHit, SearchRouteMode};
use crate::pipelines::document::is_document;

/// Compare adjacent windows in source order, then filter in fusion order
/// before the result cutoff. Independent routes may carry other evidence.
pub(super) fn deduplicate(
    mut hits: Vec<SearchHit>,
    routes: &[ResolvedSearchRoute],
    fts: Option<&FtsConfig>,
) -> Vec<SearchHit> {
    // Storage returns fragment IDs, not analyzed token offsets. A literal
    // match in the overlap cannot rule out stemmed or identifier matches
    // outside it. Only compare sites for the analyzer modeled by Evidence.
    if fts != Some(&FtsConfig::default()) {
        return hits;
    }
    let mut queries = routes.iter().filter(|r| r.mode == SearchRouteMode::Fts);
    let (Some(route), None) = (queries.next(), queries.next()) else {
        return hits;
    };
    let mut windows = Vec::new();
    for (index, hit) in hits.iter().enumerate() {
        let entity = &hit.entity;
        if hit.matched_by == MatchedBy::Fts
            && is_document(entity)
            && let (Content::Text(text), Some((start, end))) =
                (entity.content(), entity.source_byte_offsets())
        {
            windows.push((entity.file_id(), start, end, index, text));
        }
    }
    if windows.len() < 2 {
        return hits;
    }
    windows.sort_unstable_by_key(|&(file, start, _, _, _)| (file, start));
    let mut terms = route
        .query
        .unicode_words()
        .map(str::to_lowercase)
        .collect::<Vec<_>>();
    terms.sort_unstable();
    terms.dedup();
    let mut keep = vec![true; hits.len()];
    let mut previous = None;
    for pair in windows.windows(2) {
        let (file, start, end, left, a) = pair[0];
        let (other, next, _, right, b) = pair[1];
        if file != other || end <= next {
            previous = None;
            continue;
        }
        let a = previous
            .take()
            .unwrap_or_else(|| Evidence::collect(a, start, &terms));
        let b = Evidence::collect(b, next, &terms);
        // A lower-ranked window may add evidence, but must never displace
        // a higher-ranked one and let another file take its result slot.
        if left < right && a.covers(&b) {
            keep[right] = false;
        } else if right < left && b.covers(&a) {
            keep[left] = false;
        }
        previous = Some(b);
    }
    let mut keep = keep.into_iter();
    hits.retain(|_| keep.next().expect("one decision per loaded hit"));
    hits
}

struct Evidence {
    /// Original UTF-8 start and end, and the matched query term.
    sites: Vec<(u64, u64, usize)>,
    complete: bool,
}

impl Evidence {
    fn collect(text: &str, origin: u64, terms: &[String]) -> Self {
        let mut found = vec![false; terms.len()];
        let mut sites = Vec::new();
        for (offset, word) in text.unicode_word_indices() {
            if let Ok(term) = terms.binary_search(&word.to_lowercase()) {
                found[term] = true;
                let start = origin + offset as u64;
                sites.push((start, start + word.len() as u64, term));
            }
        }
        Self {
            sites,
            complete: found.into_iter().all(|matched| matched),
        }
    }

    /// The retained window needs all query words and every occurrence from
    /// the other window. Metadata-only and analyzer-only matches stay distinct.
    fn covers(&self, other: &Self) -> bool {
        let Some(first) = other.sites.first() else {
            return false;
        };
        let index = self.sites.partition_point(|site| site < first);
        self.complete && self.sites[index..].starts_with(&other.sites)
    }
}

#[cfg(test)]
mod tests {
    use super::Evidence;

    #[test]
    fn shared_words_require_the_same_original_position_and_complete_evidence() {
        let terms = ["café".to_owned(), "juniper".to_owned()];
        let first = Evidence::collect("😀 CAFÉ", 10, &terms);
        let second = Evidence::collect("CAFÉ\nJuniper", 15, &terms);
        assert!(second.covers(&first));
        assert!(!first.covers(&second));
        assert!(!first.covers(&first));
        assert!(!second.covers(&Evidence::collect("CAFÉ", 55, &terms)));
        assert!(!second.covers(&Evidence::collect("metadata only", 15, &terms)));
        assert!(!second.covers(&Evidence::collect("CAFÉ\nJuniper Juniper", 15, &terms)));
    }
}
