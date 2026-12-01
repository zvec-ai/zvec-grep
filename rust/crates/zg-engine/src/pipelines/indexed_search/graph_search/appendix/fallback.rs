use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use crate::{
    EngineResult,
    api::context::result::{ContentRange, GraphEvidence, GraphHop},
    domain::{Content, Direction, EdgeProvenance, Entity, EntityId, FileRecord, GraphEdgeKind},
    pipelines::indexed_search::{
        pipeline::SearchHit,
        ranking::{QueryFeatures, Roles},
        storage::SearchSnapshotVisitor,
    },
    storage::{ReadView, types::StorageSearchFilter},
};

use super::{
    HEADING, MAX_BYTES, MAX_ITEM_BYTES, Projection, Selection, blocked_by_test_barrier,
    display_symbol_name, project_rows,
};

const MAX_INITIALISMS: usize = 2;
const FTS_DEPTH: usize = 20;
const MAX_CALLS_PER_SEED: usize = 8;

/// Form bounded initialisms from consecutive title-case words in each query.
pub(super) fn initialisms<'a>(queries: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut terms = Vec::new();
    for query in queries {
        let mut letters = String::new();
        for word in query.split_whitespace().chain(std::iter::once("")) {
            let bytes = word.as_bytes();
            if bytes.len() >= 2
                && bytes[0].is_ascii_uppercase()
                && bytes[1..].iter().all(u8::is_ascii_lowercase)
            {
                letters.push(char::from(bytes[0]));
            } else {
                if (3..=5).contains(&letters.len()) && !terms.contains(&letters) {
                    terms.push(std::mem::take(&mut letters));
                    if terms.len() == MAX_INITIALISMS {
                        return terms;
                    }
                }
                letters.clear();
            }
        }
    }
    terms
}

pub(super) struct Match {
    pub(super) entity: Entity,
    pub(super) path: PathBuf,
    pub(super) seed_ids: Vec<String>,
    pub(super) evidence: GraphEvidence,
    pub(super) projection: Projection,
}

pub(super) struct Lookup<'a, 's> {
    query: &'a QueryFeatures,
    primary: &'a [SearchHit],
    overrides: Roles,
    filter: Option<&'a StorageSearchFilter>,
    selection: &'a Selection<'s>,
    terms: &'a [String],
    pub(super) found: Option<Match>,
}

impl<'a, 's> Lookup<'a, 's> {
    pub(super) fn new(
        query: &'a QueryFeatures,
        primary: &'a [SearchHit],
        overrides: Roles,
        filter: Option<&'a StorageSearchFilter>,
        selection: &'a Selection<'s>,
        terms: &'a [String],
    ) -> Self {
        Self {
            query,
            primary,
            overrides,
            filter,
            selection,
            terms,
            found: None,
        }
    }

    fn corroborated_scope(&self, path: &Path) -> bool {
        let Some(parent) = path.parent() else {
            return false;
        };
        let scope: PathBuf = parent.components().take(2).collect();
        !scope.as_os_str().is_empty()
            && self
                .primary
                .iter()
                .filter(|item| item.file.relative_path().as_path().starts_with(&scope))
                .map(|item| item.file.id())
                .collect::<HashSet<_>>()
                .len()
                >= 2
    }

    fn match_file(
        &self,
        view: &ReadView<'_>,
        term: &str,
        file: &FileRecord,
    ) -> EngineResult<Option<Match>> {
        let mut filter = self.filter.cloned().unwrap_or_default();
        filter.file_ids = Some(vec![file.id()]);
        let hits = view.search_fts(term, FTS_DEPTH, Some(&filter))?;
        let mut seen = HashSet::new();
        let mut callers = HashMap::<EntityId, Vec<(EntityId, Option<usize>)>>::new();
        for hit in hits {
            if !seen.insert(hit.entity_id.clone()) {
                continue;
            }
            let edges = view.neighborhood_paged(
                hit.entity_id.as_str(),
                Direction::Out,
                &[GraphEdgeKind::Calls],
                0,
                MAX_CALLS_PER_SEED,
            )?;
            for edge in edges {
                let to = EntityId::from_string(edge.edge.target);
                if edge.edge.provenance != EdgeProvenance::FileLocal || to == hit.entity_id {
                    continue;
                }
                let sources = callers.entry(to).or_default();
                if sources.last().is_none_or(|(id, _)| id != &hit.entity_id) {
                    sources.push((hit.entity_id.clone(), edge.edge.line));
                }
            }
        }
        // Multiple distinct callers must support the same implementation.
        let mut targets: Vec<_> = callers
            .into_iter()
            .filter(|(_, sources)| sources.len() >= 2)
            .collect();
        targets.sort_by(|(a, a_sources), (b, b_sources)| {
            b_sources
                .len()
                .cmp(&a_sources.len())
                .then_with(|| a.as_str().cmp(b.as_str()))
        });
        let ids: Vec<_> = targets.iter().map(|(id, _)| id.clone()).collect();
        let mut stored = view.fetch_stored_entities(&ids)?;
        let path = file.relative_path().as_path();
        for (target, sources) in targets {
            let Some(item) = stored.remove(&target).filter(|item| item.file == *file) else {
                continue;
            };
            let Some(focus) = calculation_focus(&item.entity, self.query) else {
                continue;
            };
            let (seed, line) = &sources[0];
            let Some(caller) = view
                .fetch_entities(std::slice::from_ref(seed))?
                .remove(seed)
            else {
                continue;
            };
            let evidence = GraphEvidence {
                hops: vec![GraphHop {
                    kind: GraphEdgeKind::Calls,
                    direction: Direction::Out,
                    from_symbol: display_symbol_name(&caller),
                    from_path: path.to_path_buf(),
                    from_line: *line,
                    to_symbol: display_symbol_name(&item.entity),
                    to_path: path.to_path_buf(),
                }],
                graph_score: 1.0,
                pattern: "corroborated_file_local".into(),
                backfilled: false,
                source_focus: None,
            };
            let budget = MAX_ITEM_BYTES.min(MAX_BYTES - HEADING.len());
            let projection = project_rows(
                &item.entity,
                path,
                Some(&evidence),
                budget,
                Some((focus, 4)),
            )
            .or_else(|| {
                project_rows(
                    &item.entity,
                    path,
                    Some(&evidence),
                    budget,
                    Some((focus, 0)),
                )
            });
            if let Some(projection) = projection
                && !self.selection.covers(file.id(), &projection)
            {
                return Ok(Some(Match {
                    entity: item.entity,
                    path: path.to_path_buf(),
                    seed_ids: sources
                        .into_iter()
                        .map(|(id, _)| id.as_str().to_owned())
                        .collect(),
                    evidence,
                    projection,
                }));
            }
        }
        Ok(None)
    }
}

impl SearchSnapshotVisitor for Lookup<'_, '_> {
    fn visit(&mut self, view: &ReadView<'_>) -> EngineResult<()> {
        // A graph target need not be in an explicit symbol or entity allowlist.
        if self.filter.is_some_and(|filter| {
            filter.entity_ids.is_some()
                || filter.symbol_names.is_some()
                || filter.symbol_types.is_some()
        }) {
            return Ok(());
        }
        for term in self.terms {
            let hits = view.search_fts(term, FTS_DEPTH, self.filter)?;
            let ids: Vec<_> = hits.into_iter().map(|hit| hit.entity_id).collect();
            let files = view.visible_endpoint_files(&ids)?;
            let candidate = ids.iter().filter_map(|id| files.get(id)).find(|file| {
                let path = file.relative_path().as_path();
                path.file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|stem| stem.eq_ignore_ascii_case(term))
                    && self.corroborated_scope(path)
                    && !blocked_by_test_barrier(path, self.overrides, false)
            });
            if let Some(file) = candidate
                && let Some(found) = self.match_file(view, term, file)?
            {
                self.found = Some(found);
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::initialisms;

    #[test]
    fn supplemental_terms_use_distinct_phrases_without_crossing_query_boundaries() {
        assert_eq!(
            initialisms([
                "How does Local Packet Router change the data",
                "Local Packet Router uses a Fast Lookup Table",
                "Single Extra Example",
            ]),
            ["LPR", "FLT"]
        );
        assert!(initialisms(["Common Data", "Router handles input"]).is_empty());
    }
}

/// Focus on a query-linked arithmetic assignment inside the implementation.
pub(super) fn calculation_focus(entity: &Entity, query: &QueryFeatures) -> Option<usize> {
    let Content::Code(body) = entity.content() else {
        return None;
    };
    let first = ContentRange::from_entity(entity).start_line()?;
    body.lines()
        .position(|line| {
            let Some((lhs, rhs)) = line.trim().split_once('=') else {
                return false;
            };
            // Leave comparisons and control-flow conditions out of this narrow fallback.
            !rhs.starts_with('=')
                && !lhs.contains(['(', '<', '>', '!', '/', '#'])
                && rhs.contains(['+', '-', '*', '/', '%'])
                && rhs
                    .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                    .any(|word| query.has_informative_token_match(word))
        })
        .map(|offset| first + offset)
}
