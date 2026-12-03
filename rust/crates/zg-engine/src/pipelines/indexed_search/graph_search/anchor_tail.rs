//! One guarded Top-10 substitution from query anchors and their resolved graph neighbors.
use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
    sync::LazyLock,
};

use rust_stemmers::{Algorithm, Stemmer};

use super::super::{
    format_filter::compile_format_filter,
    pipeline::{ResolvedSearchRoute, SearchHit},
    ranking::{
        Policy, QueryFeatures, Scored, compare,
        pool_select::{matched_query_tokens, rendered_item_bytes},
        query::tokens,
        selected_hit,
    },
};
use crate::{
    EngineResult,
    api::context::{
        options::{ContextRouteMode, GraphSearchDirection, GraphSearchOptions, QueryFilter},
        result::{MatchedBy, SearchRecallTrace},
    },
    domain::{CodeMetadata, Direction, EntityId, EntityMetadata, GraphEdgeKind, SymbolType},
    file_selection::GlobMatcher,
    storage::{ReadView, types::StorageSearchFilter},
};

static STEMMER: LazyLock<Stemmer> = LazyLock::new(|| Stemmer::create(Algorithm::English));
static STOP: LazyLock<HashSet<String>> = LazyLock::new(|| {
    stems(
        "the a an is was and of in out on into or as at with by how what where when why who does do which are should can could be this that then to from for its it using used between while across new get set method function class type object implementation implements system process handle value data flow code return returned",
    )
});

fn stems(text: &str) -> HashSet<String> {
    tokens(text)
        .into_iter()
        .filter(|s| s.len() > 1)
        .map(|s| STEMMER.stem(&s).into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_top_ten_or_two_top_twenty_routes_protect_a_tail_hit() {
        for (fts, vector, strong) in [
            (10, usize::MAX, true),
            (usize::MAX, 10, true),
            (20, 20, true),
            (11, 21, false),
            (21, 11, false),
        ] {
            assert_eq!(Ranks { fts, vector }.strong(), strong);
        }
    }

    #[test]
    fn named_and_semantic_anchor_signals_are_distinct() {
        let route = ResolvedSearchRoute {
            id: "fts".into(),
            mode: ContextRouteMode::Fts,
            query: "Where does CookieStore call fetch() for cookie extraction?".into(),
        };
        let request = Request::new(&[route], std::iter::empty());
        assert_eq!(
            request.explicit,
            BTreeSet::from(["CookieStore".into(), "fetch".into()])
        );
        assert_eq!(request.overlap("extract_cookies"), 2);
    }
}

struct Ranks {
    fts: usize,
    vector: usize,
}

impl Ranks {
    fn strong(&self) -> bool {
        self.fts.min(self.vector) <= 10 || self.fts.max(self.vector) <= 20
    }
}

pub(in crate::pipelines::indexed_search) struct Request {
    names: HashSet<String>,
    explicit: BTreeSet<String>,
    terms: HashSet<String>,
    ranks: HashMap<EntityId, Ranks>,
}

impl Request {
    pub(in crate::pipelines::indexed_search) fn new<'a>(
        routes: &[ResolvedSearchRoute],
        recall: impl Iterator<Item = (&'a EntityId, &'a [SearchRecallTrace])>,
    ) -> Self {
        let text = routes
            .iter()
            .map(|r| r.query.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(" ");
        let mut names = HashSet::new();
        let mut explicit = BTreeSet::new();
        let mut chars = text.char_indices().peekable();
        while let Some((start, c)) = chars.next() {
            if !c.is_ascii_alphabetic() && c != '_' {
                continue;
            }
            while chars
                .next_if(|(_, c)| c.is_ascii_alphanumeric() || *c == '_')
                .is_some()
            {}
            let end = chars.peek().map_or(text.len(), |(i, _)| *i);
            let name = &text[start..end];
            names.insert(name.to_owned());
            if name.contains('_')
                || name.bytes().skip(1).any(|c| c.is_ascii_uppercase())
                || text[end..].trim_start().starts_with('(')
                || (text[..start].ends_with('`') && text[end..].starts_with('`'))
            {
                explicit.insert(name.to_owned());
            }
        }
        let ranks = recall
            .filter_map(|(id, entries)| {
                let best = |mode| {
                    entries
                        .iter()
                        .filter(|e| e.path == mode && e.found)
                        .filter_map(|e| e.rank)
                        .min()
                        .unwrap_or(usize::MAX)
                };
                let ranks = Ranks {
                    fts: best(ContextRouteMode::Fts),
                    vector: best(ContextRouteMode::Vector),
                };
                (ranks.fts.min(ranks.vector) < usize::MAX).then(|| (id.clone(), ranks))
            })
            .collect();
        let mut terms = stems(&text);
        terms.retain(|s| !STOP.contains(s));
        Self {
            names,
            explicit,
            terms,
            ranks,
        }
    }

    fn overlap(&self, name: &str) -> usize {
        stems(name).intersection(&self.terms).count()
    }

    fn anchors(
        &self,
        view: &ReadView<'_>,
        window: &[&Scored],
        filter: Option<&StorageSearchFilter>,
    ) -> EngineResult<HashMap<EntityId, bool>> {
        let mut anchors = HashMap::new();
        for name in self.explicit.iter().take(8) {
            let ids = view.find_symbol_entity_ids(name, filter)?;
            let metadata = view.fetch_code_metadata(&ids)?;
            let mut defs: Vec<_> = metadata
                .into_iter()
                .filter_map(|(id, (_, m))| {
                    (!m.is_declaration && m.symbol_name.as_ref() == Some(name)).then_some(id)
                })
                .collect();
            if defs.len() > 1 {
                defs.retain(|id| {
                    window.iter().any(|s| s.hit.entity.id() == id)
                        && self.ranks.get(id).is_some_and(|r| r.vector <= 20)
                });
            }
            if let [id] = defs.as_slice() {
                anchors.insert(id.clone(), true);
            }
        }
        let mut semantic = Vec::new();
        for (rank, item) in window.iter().enumerate() {
            let id = item.hit.entity.id();
            let Some(meta) = definition(&item.hit) else {
                continue;
            };
            let name = meta.symbol_name.as_deref().unwrap_or_default();
            let Some(r) = self.ranks.get(id) else {
                continue;
            };
            let overlap = self.overlap(name);
            if !anchors.contains_key(id)
                && r.vector <= 12
                && (overlap >= 2 || (overlap == 1 && self.names.contains(name) && r.fts <= 12))
            {
                semantic.push((Reverse(overlap), r.vector, rank, id));
            }
        }
        semantic.sort_unstable();
        anchors.extend(
            semantic
                .into_iter()
                .take(3)
                .map(|(_, _, _, id)| (id.clone(), false)),
        );
        Ok(anchors)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn collect(
        &self,
        view: &ReadView<'_>,
        scored: &[Scored],
        query: &QueryFeatures,
        filter: &QueryFilter,
        storage_filter: Option<&StorageSearchFilter>,
        root: &Path,
        options: &GraphSearchOptions,
    ) -> EngineResult<Selection> {
        let mut window: Vec<_> = scored.iter().collect();
        window.sort_by(|a, b| compare(a, b, a.static_score, b.static_score));
        window.truncate(20);
        let anchors = self.anchors(view, &window, storage_filter)?;
        let mut selection = Selection::default();
        if anchors.is_empty() {
            return Ok(selection);
        }
        let links = expand(view, &anchors, options)?;
        let metadata = view.fetch_code_metadata(&links.keys().cloned().collect::<Vec<_>>())?;
        let in_pool: HashMap<_, _> = scored.iter().map(|s| (s.hit.entity.id(), s)).collect();
        let mut priorities = HashMap::new();
        for (id, support) in links {
            let Some((_, meta)) = metadata.get(&id) else {
                continue;
            };
            let Some(name) = meta.symbol_name.as_ref().filter(|_| !meta.is_declaration) else {
                continue;
            };
            let overlap = self.overlap(name);
            let named = self.explicit.contains(name);
            if anchors.contains_key(&id)
                || named
                || overlap >= 2
                || (support.seeds.len() >= 2 && overlap > 0)
            {
                let pos = window
                    .iter()
                    .position(|s| s.hit.entity.id() == &id)
                    .unwrap_or(usize::MAX);
                priorities.insert(
                    id.clone(),
                    (
                        anchors.get(&id) == Some(&true),
                        named,
                        overlap,
                        support.seeds.len(),
                        anchors.contains_key(&id),
                        support.call,
                        Reverse(pos),
                    ),
                );
            }
        }
        let external = priorities
            .keys()
            .filter(|id| !in_pool.contains_key(*id))
            .cloned()
            .collect::<Vec<_>>();
        let mut external_entities = view.fetch_stored_entities(&external)?;
        let matcher = GlobMatcher::new(root, &filter.globs)?;
        let types =
            crate::file_selection::file_types(&filter.file_types, &filter.excluded_file_types)?;
        let formats = compile_format_filter(filter);
        let mut candidates = Vec::new();
        for (id, priority) in priorities {
            let hit = if let Some(s) = in_pool.get(&id) {
                selected_hit((**s).clone(), query, 0, Policy::CURRENT, 0, 1.0)
            } else {
                let Some(s) = external_entities.remove(&id) else {
                    continue;
                };
                if !super::expand::file_matches_query_filter(
                    filter,
                    &matcher,
                    &types,
                    formats.as_ref(),
                    &s.file,
                ) || (!filter.symbol_types.is_empty()
                    && !metadata[&id]
                        .1
                        .symbol_type
                        .is_some_and(|k| filter.symbol_types.contains(&k)))
                {
                    continue;
                }
                SearchHit {
                    entity: s.entity,
                    file: s.file,
                    evidence: Vec::new(),
                    rank: 0,
                    score: 0.0,
                    matched_by: MatchedBy::Graph,
                    trace: None,
                    graph_evidence: None,
                    nested_excerpt: None,
                }
            };
            if anchors.get(&id) == Some(&true) {
                selection
                    .named
                    .push((hit.file.id(), hit.entity.source_range().byte_offsets()));
            }
            candidates.push(((priority, Reverse(rendered_item_bytes(&hit, 1)), id), hit));
        }
        candidates.sort_by(|a, b| b.0.cmp(&a.0));
        selection.candidates = candidates.into_iter().map(|(_, hit)| hit).collect();
        if !selection.candidates.is_empty() {
            for s in scored {
                let id = s.hit.entity.id();
                let Some(r) = self.ranks.get(id) else {
                    continue;
                };
                let Some(name) = definition(&s.hit).and_then(|m| m.symbol_name.as_deref()) else {
                    continue;
                };
                if !r.strong()
                    && s.base < 0.80
                    && !matches!(s.symbol_match, "exact" | "qualified_exact")
                    && !self.names.contains(name)
                    && self.overlap(name) < 2
                {
                    selection.replaceable.insert(id.clone());
                }
            }
        }
        Ok(selection)
    }
}

fn definition(hit: &SearchHit) -> Option<&CodeMetadata> {
    match hit.entity.metadata() {
        Some(EntityMetadata::Code(meta)) if !meta.is_declaration && meta.symbol_name.is_some() => {
            Some(meta)
        }
        _ => None,
    }
}

#[derive(Default)]
struct Support {
    seeds: HashSet<EntityId>,
    call: bool,
}

fn neighbors(
    view: &ReadView<'_>,
    id: &EntityId,
    kind: GraphEdgeKind,
    dir: Direction,
) -> EngineResult<BTreeSet<EntityId>> {
    view.neighborhood(id.as_str(), dir, Some(&[kind]), |rows| {
        let mut result = BTreeSet::new();
        for row in rows {
            let edge = row?;
            let other = if edge.source == id.as_str() {
                edge.target
            } else {
                edge.source
            };
            result.insert(EntityId::from_string(other));
            if result.len() > 32 {
                return Ok(BTreeSet::new());
            }
        }
        Ok(result)
    })
}

fn expand(
    view: &ReadView<'_>,
    anchors: &HashMap<EntityId, bool>,
    options: &GraphSearchOptions,
) -> EngineResult<HashMap<EntityId, Support>> {
    let mut links = HashMap::<EntityId, Support>::new();
    let metadata = view.fetch_code_metadata(&anchors.keys().cloned().collect::<Vec<_>>())?;
    for id in anchors.keys() {
        let mut add = |target: EntityId, call: bool| {
            let support = links.entry(target).or_default();
            support.seeds.insert(id.clone());
            support.call |= call;
        };
        add(id.clone(), false);
        for (kind, dir) in [
            (GraphEdgeKind::Calls, Direction::Out),
            (GraphEdgeKind::Calls, Direction::In),
            (GraphEdgeKind::Extends, Direction::In),
            (GraphEdgeKind::Implements, Direction::In),
        ] {
            if matches!(
                (options.direction, dir),
                (GraphSearchDirection::Incoming, Direction::Out)
                    | (GraphSearchDirection::Outgoing, Direction::In)
            ) {
                continue;
            }
            for n in neighbors(view, id, kind, dir)? {
                add(n, kind == GraphEdgeKind::Calls);
            }
        }
        if options.direction != GraphSearchDirection::Incoming
            && metadata.get(id).is_some_and(|(_, m)| {
                matches!(
                    m.symbol_type,
                    Some(SymbolType::Class | SymbolType::Interface | SymbolType::Enum)
                )
            })
        {
            for member in neighbors(view, id, GraphEdgeKind::Contains, Direction::Out)? {
                if options.max_hops.unwrap_or(2) >= 2 {
                    for target in neighbors(view, &member, GraphEdgeKind::Calls, Direction::Out)? {
                        add(target, false);
                    }
                }
                add(member, false);
            }
        }
    }
    Ok(links)
}

type Span = (crate::domain::FileId, Option<(u64, u64)>);
fn contains(hit: &SearchHit, (file, span): Span) -> bool {
    hit.file.id() == file
        && hit
            .entity
            .source_range()
            .byte_offsets()
            .zip(span)
            .is_some_and(|((a, b), (c, d))| a <= c && c < d && d <= b)
}

#[derive(Default)]
pub(super) struct Selection {
    candidates: Vec<SearchHit>,
    replaceable: HashSet<EntityId>,
    named: Vec<Span>,
}

impl Selection {
    pub(super) fn apply(self, hits: &mut [SearchHit], query: &QueryFeatures, budget: usize) {
        if self.candidates.is_empty() {
            return;
        }
        let tokens: Vec<_> = hits
            .iter()
            .map(|h| matched_query_tokens(h, query))
            .collect();
        let total: usize = hits.iter().map(|h| rendered_item_bytes(h, h.rank)).sum();
        let slots: Vec<_> = hits
            .iter()
            .enumerate()
            .rev()
            .filter(|(i, h)| {
                *i > 0
                    && (8..=10).contains(&h.rank)
                    && h.graph_evidence.is_none()
                    && self.replaceable.contains(h.entity.id())
                    && !self.named.iter().any(|s| contains(h, *s))
            })
            .map(|(i, h)| {
                let unique = tokens[i]
                    .iter()
                    .filter(|t| {
                        !tokens
                            .iter()
                            .enumerate()
                            .any(|(j, other)| i != j && other.contains(*t))
                    })
                    .cloned()
                    .collect::<HashSet<_>>();
                (i, total - rendered_item_bytes(h, h.rank), unique)
            })
            .collect();
        for mut candidate in self.candidates {
            if hits.iter().any(|h| {
                h.entity.id() == candidate.entity.id()
                    || contains(
                        h,
                        (
                            candidate.file.id(),
                            candidate.entity.source_range().byte_offsets(),
                        ),
                    )
            }) {
                continue;
            }
            let words = matched_query_tokens(&candidate, query);
            for (i, kept_bytes, needed) in &slots {
                let rank = hits[*i].rank;
                if kept_bytes + rendered_item_bytes(&candidate, rank) > budget
                    || !needed.is_subset(&words)
                {
                    continue;
                }
                candidate.rank = rank;
                if hits[*i].trace.is_some() && candidate.trace.is_none() {
                    candidate.trace = Some(super::backfilled_trace(rank, 10));
                }
                if let Some(ranking) = candidate.trace.as_mut().and_then(|t| t.ranking.as_mut()) {
                    ranking.rank = rank;
                    ranking.policy.push_str("+graph_anchor_tail");
                }
                hits[*i] = candidate;
                return;
            }
        }
    }
}
