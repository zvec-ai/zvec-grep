//! Overlapping document entities may recall the same source words twice.
use unicode_segmentation::UnicodeSegmentation;

use super::{Content, FtsConfig, MatchedBy, ResolvedSearchRoute, SearchHit, SearchRouteMode};
use crate::{domain::EntityMetadata, pipelines::document::is_document};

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
    // A new heading leaves a gap even if it has the very same title.
    // Never infer section identity from the title or the file alone.
    for section in windows.chunk_by(|left, right| {
        left.0 == right.0
            && right.1 <= left.2
            && hits[left.3].entity.metadata() == hits[right.3].entity.metadata()
    }) {
        if section.len() < 2 {
            continue;
        }
        let heading_match = matches!(hits[section[0].3].entity.metadata(),
            Some(EntityMetadata::Markdown(markdown))
            if !terms.is_empty() && markdown.heading.as_ref()
                .is_some_and(|heading| Evidence::collect(heading, 0, &terms).complete));
        let mut best_title = None;
        let mut visible = false;
        let mut previous: Option<(u64, usize, Evidence)> = None;
        for &(_, start, end, index, text) in section {
            let evidence = Evidence::collect(text, start, &terms);
            if heading_match && evidence.sites.is_empty() {
                // Every fragment inherits this title. Prefer the original
                // text, retaining one fallback if it wasn't recalled.
                keep[index] = false;
                best_title = Some(index.min(best_title.unwrap_or(index)));
            }
            visible |= evidence.complete;
            if let Some((prev_end, prev, other)) = previous
                && prev_end > start
            {
                // Only suppress repeated source words in a lower-ranked hit.
                if prev < index && other.covers(&evidence) {
                    keep[index] = false;
                } else if index < prev && evidence.covers(&other) {
                    keep[prev] = false;
                }
            }
            previous = Some((end, index, evidence));
        }
        if !visible && let Some(index) = best_title {
            keep[index] = true;
        }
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
