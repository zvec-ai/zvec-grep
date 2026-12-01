//! Rerank recalled code within the positions assigned to code by fusion.
mod paths;
pub(super) mod pool_select;
pub(super) use pool_select::{PoolSelectionPolicy, SelectionPool};
pub(super) mod query;
mod support;

use std::{cmp::Ordering, collections::HashMap, path::Path};

use super::{
    graph_search,
    graph_search::appendix::AppendixMode,
    pipeline::{ResolvedSearchRoute, SearchHit},
    stage_trace::StageTraceCollector,
    storage::SearchStorage,
};
use crate::{
    EngineResult,
    api::context::{
        options::{ContextSourcePreview, GraphSearchMode, GraphSearchOptions, QueryFilter},
        result::{GraphSearchDiagnostics, RelatedGraphItem, SearchAppendix, SearchRankingTrace},
    },
    domain::{ContentKind, EntityMetadata, FileId},
    storage::types::StorageSearchFilter,
};
pub(super) use paths::Roles;
pub(super) use query::QueryFeatures;

pub(super) const FILE_DECAY: f64 = 0.50;

/// Internal policy values also provide a fixed-pool ablation seam for tests.
#[derive(Clone, Copy)]
pub(super) struct Policy {
    pub(super) name: &'static str,
    path_weight: f64,
    weak_names: bool,
    definition_intent: bool,
    support_weight: f64,
    bonus_cap: f64,
}

impl Policy {
    pub(super) const CURRENT: Self = Self {
        name: "code-rules",
        path_weight: 0.35,
        weak_names: true,
        definition_intent: true,
        support_weight: 0.15,
        bonus_cap: 1.25,
    };

    #[cfg(test)]
    const BASELINE: Self = Self {
        name: "code-rules-baseline",
        path_weight: 0.0,
        weak_names: false,
        definition_intent: false,
        support_weight: 0.0,
        bonus_cap: 0.50,
    };
}

#[derive(Clone)]
pub(super) struct Scored {
    pub(super) hit: SearchHit,
    pub(super) base: f64,
    pub(super) static_score: f64,
    pub(super) symbol_match: &'static str,
    pub(super) symbol_bonus: f64,
    pub(super) definition_bonus: f64,
    pub(super) path_bonus: f64,
    pub(super) support_bonus: f64,
    pub(super) support_count: u32,
    pub(super) roles: Roles,
    pub(super) overrides: Roles,
}

/// Rank without widening recall, inspecting source files, or loading a model.
#[cfg(test)]
pub(super) fn rank(
    hits: Vec<SearchHit>,
    routes: &[ResolvedSearchRoute],
    filter: &QueryFilter,
    maximum_rrf: f64,
    limit: usize,
    observation: Option<&mut StageTraceCollector>,
) -> Vec<SearchHit> {
    rank_with_policy(
        hits,
        routes,
        filter,
        maximum_rrf,
        limit,
        Policy::CURRENT,
        observation,
    )
}

#[derive(Default)]
pub(super) struct RankedSearch {
    pub hits: Vec<SearchHit>,
    pub related: Vec<RelatedGraphItem>,
    pub graph_diagnostics: Option<GraphSearchDiagnostics>,
    pub appendix: Option<SearchAppendix>,
}

/// Rank code hits with optional bounded graph expansion and two-track fusion.
#[allow(clippy::too_many_arguments)]
pub(super) fn rank_with_graph(
    mut hits: Vec<SearchHit>,
    routes: &[ResolvedSearchRoute],
    filter: &QueryFilter,
    storage_filter: Option<&StorageSearchFilter>,
    workspace_root: &Path,
    storage: &dyn SearchStorage,
    maximum_rrf: f64,
    limit: usize,
    graph_options: &GraphSearchOptions,
    pool_policy: PoolSelectionPolicy,
    anchor_request: Option<&graph_search::anchor_tail::Request>,
    requested_graph_mode: GraphSearchMode,
    appendix: Option<(AppendixMode, ContextSourcePreview)>,
    mut observation: Option<&mut StageTraceCollector>,
) -> EngineResult<RankedSearch> {
    let mut result = RankedSearch::default();
    let result_count = limit.min(hits.len());
    let is_code = |hit: &SearchHit| hit.entity.content().kind() == ContentKind::Code;
    let slot_count = if observation.is_some() {
        hits.len()
    } else {
        result_count
    };
    let code_ranks: Vec<_> = hits
        .iter()
        .take(slot_count)
        .enumerate()
        .filter_map(|(index, hit)| is_code(hit).then_some(index + 1))
        .collect();

    let mut ranked_code = Vec::new();
    let visible = code_ranks.partition_point(|rank| *rank <= result_count);
    if visible > 0 {
        let code = hits.extract_if(.., |hit| is_code(hit)).collect();
        let (query, scored) = score_code(code, routes, filter, maximum_rrf, Policy::CURRENT);
        if let Some(obs) = observation.as_deref_mut() {
            let mut order = scored.iter().collect::<Vec<_>>();
            order.sort_by(|a, b| compare(a, b, a.static_score, b.static_score));
            for (item, &rank) in order.into_iter().zip(&code_ranks) {
                obs.static_rank(&item.hit, rank);
            }
        }
        let ranks = &code_ranks[..visible];
        ranked_code = if let Some((selected, related, diagnostics)) =
            graph_search::run_graph_ranking(
                &scored,
                &query,
                ranks,
                Policy::CURRENT,
                filter,
                storage_filter,
                workspace_root,
                storage,
                graph_options,
                pool_policy,
                anchor_request,
                observation.as_deref_mut(),
            )? {
            result.related = related;
            result.graph_diagnostics = Some(diagnostics);
            selected
        } else {
            pool_select::select_with_pool_policy(
                &scored,
                &query,
                ranks,
                Policy::CURRENT,
                pool_policy,
            )
        };
        if let Some((mode, preview)) = appendix {
            let continuation = if mode == AppendixMode::Pool {
                pool_continuation(&scored, &ranked_code)
            } else {
                Vec::new()
            };
            // The process can turn off graph ranking for the main results while
            // a request using Auto still permits graph evidence in the appendix.
            let appendix_graph = GraphSearchOptions {
                mode: requested_graph_mode,
                ..graph_options.clone()
            };
            result.appendix = Some(graph_search::appendix::evaluate(
                mode,
                preview,
                &scored,
                &ranked_code,
                &continuation,
                routes,
                &query,
                filter,
                storage_filter,
                workspace_root,
                storage,
                &appendix_graph,
            )?);
        }
    } else if let Some((mode, _)) = appendix {
        result.appendix = Some(graph_search::appendix::empty(mode));
    }
    let mut ranked_code = ranked_code.into_iter().peekable();
    let mut documents = hits.into_iter();
    let mut output = Vec::with_capacity(result_count);
    for rank in 1..=result_count {
        let Some(mut hit) = ranked_code
            .next_if(|hit| hit.rank == rank)
            .or_else(|| documents.next())
            .or_else(|| ranked_code.next())
        else {
            break;
        };
        hit.rank = output.len() + 1;
        if let Some(trace) = &mut hit.trace {
            trace.final_selection.returned_by_limit = true;
            trace.final_selection.cutoff_rank = limit;
        }
        output.push(hit);
    }
    result.hits = output;
    Ok(result)
}

#[cfg(test)]
fn rank_with_policy(
    mut hits: Vec<SearchHit>,
    routes: &[ResolvedSearchRoute],
    filter: &QueryFilter,
    maximum_rrf: f64,
    limit: usize,
    policy: Policy,
    observation: Option<&mut StageTraceCollector>,
) -> Vec<SearchHit> {
    let result_count = limit.min(hits.len());
    let is_code = |hit: &SearchHit| hit.entity.content().kind() == ContentKind::Code;
    // Stage diagnostics also report static ranks below the result cutoff.
    let slot_count = if observation.is_some() {
        hits.len()
    } else {
        result_count
    };
    let code_ranks: Vec<_> = hits
        .iter()
        .take(slot_count)
        .enumerate()
        .filter_map(|(index, hit)| is_code(hit).then_some(index + 1))
        .collect();

    // Only the visible positions are fixed. Any recalled code hit can fill them.
    let mut ranked_code = Vec::new();
    let visible = code_ranks.partition_point(|rank| *rank <= result_count);
    if visible > 0 {
        let code = hits.extract_if(.., |hit| is_code(hit)).collect();
        let (query, scored) = score_code(code, routes, filter, maximum_rrf, policy);
        if let Some(observation) = observation {
            let mut order = scored.iter().collect::<Vec<_>>();
            order.sort_by(|a, b| compare(a, b, a.static_score, b.static_score));
            for (item, &rank) in order.into_iter().zip(&code_ranks) {
                observation.static_rank(&item.hit, rank);
            }
        }
        ranked_code = select(&scored, &query, &code_ranks[..visible], policy);
    }
    let mut ranked_code = ranked_code.into_iter().peekable();
    let mut documents = hits.into_iter();
    (1..=result_count)
        .map(|rank| {
            let mut hit = ranked_code
                .next_if(|hit| hit.rank == rank)
                .or_else(|| documents.next())
                .expect("each result position has a loaded hit");
            hit.rank = rank;
            if let Some(trace) = &mut hit.trace {
                trace.final_selection.returned_by_limit = true;
                trace.final_selection.cutoff_rank = limit;
            }
            hit
        })
        .collect()
}

fn score_code(
    hits: Vec<SearchHit>,
    routes: &[ResolvedSearchRoute],
    filter: &QueryFilter,
    maximum_rrf: f64,
    policy: Policy,
) -> (QueryFeatures, Vec<Scored>) {
    let mut queries = routes.iter().map(|r| r.query.as_str()).collect::<Vec<_>>();
    queries.sort_unstable();
    queries.dedup();
    let query = QueryFeatures::new(&queries.join("\n"));
    let mut overrides = Roles::overrides(&query, filter);
    let roles = hits
        .iter()
        .map(|hit| Roles::from_path(&hit.file.relative_path().display().to_string()))
        .collect::<Vec<_>>();
    // A common dependency prior carries no information within this search scope.
    overrides.dependency |= roles.iter().all(|r| r.dependency);
    let mut scored = hits
        .into_iter()
        .zip(roles)
        .map(|(hit, roles)| {
            let (symbol_match, symbol_bonus, definition_bonus) = match hit.entity.metadata() {
                Some(EntityMetadata::Code(code)) => query.symbol_bonus_with(code, policy),
                _ => ("none", 0.0, 0.0),
            };
            let base = hit.score / maximum_rrf;
            let mut path_bonus = policy.path_weight
                * query.path_affinity(&hit.file.relative_path().display().to_string());
            // Weak lexical coverage is one signal even when repeated in the path.
            if symbol_match == "tokens" {
                path_bonus = (path_bonus - symbol_bonus).max(0.0);
            }
            let static_score = (base
                + (symbol_bonus + definition_bonus + path_bonus).min(policy.bonus_cap))
                * roles.factor(overrides);
            Scored {
                hit,
                base,
                static_score,
                symbol_match,
                symbol_bonus,
                definition_bonus,
                path_bonus,
                support_bonus: 0.0,
                support_count: 0,
                roles,
                overrides,
            }
        })
        .collect::<Vec<_>>();
    if policy.support_weight > 0.0 {
        support::apply(&mut scored, policy.support_weight);
    }
    (query, scored)
}

pub(super) fn compare(a: &Scored, b: &Scored, a_score: f64, b_score: f64) -> Ordering {
    b_score
        .total_cmp(&a_score)
        .then_with(|| a.hit.rank.cmp(&b.hit.rank))
        .then_with(|| a.hit.entity.id().as_str().cmp(b.hit.entity.id().as_str()))
}

fn select(
    scored: &[Scored],
    query: &QueryFeatures,
    code_ranks: &[usize],
    policy: Policy,
) -> Vec<SearchHit> {
    let mut output = Vec::with_capacity(code_ranks.len());
    select_entries(
        scored.iter().collect(),
        code_ranks.len(),
        HashMap::new(),
        scored
            .iter()
            .all(|item| item.hit.file.id() == scored[0].hit.file.id()),
        |item, count, factor| {
            let rank = code_ranks[output.len()];
            output.push(selected_hit(
                item.clone(),
                query,
                rank,
                policy,
                count,
                factor,
            ));
        },
    );
    output
}

fn pool_continuation<'a>(scored: &'a [Scored], primary: &[SearchHit]) -> Vec<(&'a Scored, f64)> {
    const CONTINUATION_LIMIT: usize = 24;
    let primary_ids: std::collections::HashSet<_> =
        primary.iter().map(|hit| hit.entity.id()).collect();
    let mut selected_per_file = HashMap::new();
    for hit in primary {
        *selected_per_file.entry(hit.file.id()).or_default() += 1;
    }
    let remaining: Vec<_> = scored
        .iter()
        .filter(|item| !primary_ids.contains(item.hit.entity.id()))
        .collect();
    let count = remaining.len().min(CONTINUATION_LIMIT);
    let single_file = scored
        .iter()
        .all(|item| item.hit.file.id() == scored[0].hit.file.id())
        && primary
            .iter()
            .all(|hit| hit.file.id() == scored[0].hit.file.id());
    let mut continuation = Vec::with_capacity(count);
    select_entries(
        remaining,
        count,
        selected_per_file,
        single_file,
        |item, _, factor| continuation.push((item, item.static_score * factor)),
    );
    continuation
}

fn select_entries<'a>(
    mut remaining: Vec<&'a Scored>,
    count: usize,
    mut selected_per_file: HashMap<FileId, u32>,
    single_file: bool,
    mut on_selected: impl FnMut(&'a Scored, u32, f64),
) {
    for _ in 0..count {
        let effective = |item: &Scored| {
            let count = if single_file {
                0
            } else {
                selected_per_file
                    .get(&item.hit.file.id())
                    .copied()
                    .unwrap_or(0)
            };
            item.static_score / (1.0 + FILE_DECAY * f64::from(count))
        };
        let best = remaining
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| compare(a, b, effective(a), effective(b)))
            .map_or(0, |(index, _)| index);
        let item = remaining.swap_remove(best);
        let count = selected_per_file.entry(item.hit.file.id()).or_default();
        let factor = if single_file {
            1.0
        } else {
            1.0 / (1.0 + FILE_DECAY * f64::from(*count))
        };
        on_selected(item, *count, factor);
        *count = count.saturating_add(1);
    }
}

pub(super) fn selected_hit(
    mut item: Scored,
    query: &QueryFeatures,
    rank: usize,
    policy: Policy,
    file_count: u32,
    factor: f64,
) -> SearchHit {
    item.hit.score = item.static_score * factor;
    item.hit.rank = rank;
    if let Some(trace) = item.hit.trace.as_mut() {
        trace.ranking = Some(SearchRankingTrace {
            policy: policy.name.to_owned(),
            query_features: query.describe(),
            normalized_base: item.base,
            symbol_match: item.symbol_match.to_owned(),
            symbol_bonus: item.symbol_bonus,
            definition_bonus: item.definition_bonus,
            path_bonus: item.path_bonus,
            file_support_bonus: item.support_bonus,
            file_support_count: item.support_count,
            path_roles: item.roles.names(),
            path_overrides: item.overrides.names(),
            path_factor: item.roles.factor(item.overrides),
            static_score: item.static_score,
            file_count_at_selection: file_count,
            diversity_factor: factor,
            graph_bonus: 0.0,
            graph_backfilled: false,
            score: item.hit.score,
            rank: item.hit.rank,
        });
    }
    item.hit
}

#[cfg(test)]
mod replay;
#[cfg(test)]
mod tests;
