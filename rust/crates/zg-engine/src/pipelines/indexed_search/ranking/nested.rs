//! Deduplicate a nested hit only when another hit carries its source evidence.
use std::collections::{BTreeSet, HashMap, HashSet};

use super::{ResolvedSearchRoute, SearchHit, query::informative};
use crate::{
    api::context::result::MatchedBy,
    domain::{Content, EntityMetadata, FileId, Range},
};

struct Evidence<'a> {
    index: usize,
    extent: std::ops::Range<usize>,
    named: Option<&'a str>,
    /// Absolute source offsets of matching identifiers in recalled fragments.
    anchors: BTreeSet<usize>,
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
}

fn extent(hit: &SearchHit) -> Option<std::ops::Range<usize>> {
    let Range::Text(range) = hit.entity.source_range() else {
        return None;
    };
    Some(range.start_byte_offset()..range.end_byte_offset())
}

fn evidence<'a>(index: usize, hit: &'a SearchHit, terms: &HashSet<String>) -> Option<Evidence<'a>> {
    let Content::Code(source) = hit.entity.content() else {
        return None;
    };
    let Some(EntityMetadata::Code(code)) = hit.entity.metadata() else {
        return None;
    };
    let name = code.symbol_name.as_deref()?;
    let named = terms.contains(&name.to_lowercase());
    // With only a dense score the matching token is unknown unless the query
    // explicitly names this symbol. Keep unlocalized evidence independent.
    if hit.matched_by == MatchedBy::Vector && !named {
        return None;
    }
    if code.documentation.as_ref().is_some_and(|doc| {
        !source.contains(doc) && words(doc).any(|word| terms.contains(&word.to_lowercase()))
    }) {
        return None;
    }
    let extent = extent(hit)?;
    let mut anchors = BTreeSet::new();
    let mut visited = HashSet::new();
    let mut scan = |span: std::ops::Range<usize>| {
        if let Some(text) = source.get(span.clone()) {
            for word in words(text) {
                if terms.contains(&word.to_lowercase()) {
                    let local = word.as_ptr() as usize - text.as_ptr() as usize;
                    anchors.insert(extent.start + span.start + local);
                }
            }
        }
    };
    for evidence in &hit.evidence {
        let fragment = &evidence.fragment;
        if !visited.insert(&fragment.id) {
            continue;
        }
        if let Some(projection) = &fragment.projection {
            for span in &projection.spans {
                scan(span.clone());
            }
        } else {
            match fragment.range {
                Range::Full => scan(0..source.len()),
                Range::Byte(bytes) => scan(
                    usize::try_from(bytes.start_offset()).ok()?
                        ..usize::try_from(bytes.end_offset()).ok()?,
                ),
                _ => {}
            }
        }
    }
    (!anchors.is_empty()).then_some(Evidence {
        index,
        extent,
        named: named.then_some(name),
        anchors,
    })
}

fn contains(outer: &std::ops::Range<usize>, inner: &std::ops::Range<usize>) -> bool {
    outer != inner && outer.start <= inner.start && outer.end >= inner.end
}

pub(super) fn distinct_hits(
    hits: Vec<SearchHit>,
    routes: &[ResolvedSearchRoute],
) -> Vec<SearchHit> {
    let terms: HashSet<_> = routes
        .iter()
        .flat_map(|r| words(&r.query))
        .filter(|w| informative(w))
        .map(str::to_lowercase)
        .collect();
    if terms.is_empty() {
        return hits;
    }
    let mut files: HashMap<FileId, Vec<_>> = HashMap::new();
    for (index, hit) in hits.iter().enumerate() {
        if let Some(span) = extent(hit)
            && matches!(hit.entity.metadata(), Some(EntityMetadata::Code(_)))
        {
            files.entry(hit.file.id()).or_default().push((index, span));
        }
    }
    let mut removed = HashSet::new();
    for group in files.values_mut().filter(|g| g.len() > 1) {
        group.sort_unstable_by_key(|(_, span)| (span.start, std::cmp::Reverse(span.end)));
        let mut nested = HashSet::new();
        for (pos, (index, parent)) in group.iter().enumerate() {
            for (child, span) in group[pos + 1..]
                .iter()
                .take_while(|(_, span)| span.start < parent.end)
            {
                if contains(parent, span) {
                    nested.insert(*index);
                    nested.insert(*child);
                }
            }
        }
        let mut candidates: Vec<_> = nested
            .into_iter()
            .filter_map(|i| evidence(i, &hits[i], &terms))
            .collect();
        // A named symbol wins ties, then independent matching locations, then
        // the narrower owner. A discarded hit never suppresses another hit.
        candidates.sort_by_key(|e| {
            (
                e.named.is_none(),
                std::cmp::Reverse(e.anchors.len()),
                e.extent.len(),
                e.index,
            )
        });
        let mut kept: Vec<Evidence<'_>> = Vec::new();
        for candidate in candidates {
            if kept.iter().any(|other| {
                // A query can name both a type and its member. Each definition
                // answers that request even when their signature evidence overlaps.
                if candidate
                    .named
                    .zip(other.named)
                    .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
                {
                    return false;
                }
                (contains(&other.extent, &candidate.extent)
                    || contains(&candidate.extent, &other.extent))
                    && candidate.anchors.is_subset(&other.anchors)
            }) {
                removed.insert(candidate.index);
            } else {
                kept.push(candidate);
            }
        }
    }
    hits.into_iter()
        .enumerate()
        .filter_map(|(index, hit)| (!removed.contains(&index)).then_some(hit))
        .collect()
}
