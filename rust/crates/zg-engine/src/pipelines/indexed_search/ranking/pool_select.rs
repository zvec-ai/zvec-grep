//! Opt-in fixed-pool Top-K selection ablation (`ZG_SELECTION_POLICY`):
//! - `baseline` (A, default): original greedy `FILE_DECAY` selection
//! - `dedup` (B): protect #1/exact hits, release lower-ranked contained slots, backfill from
//!   static top-20 within exact rendered byte budget
//! - `complement` (C): B + up to 2 net-coverage-verified complementary swaps (1-for-1 or
//!   feasible 2-slot combinations) within exact rendered byte budget
//! - `complement_nested`: C with query-aware nested representatives

use std::collections::{HashMap, HashSet};

use crate::{
    api::context::result::{ContentRange, SearchRankingTrace},
    domain::{Content, EntityId, EntityMetadata, FileId, Range},
};

use super::{FILE_DECAY, Policy, QueryFeatures, Scored, compare};
use crate::pipelines::indexed_search::pipeline::SearchHit;

const STATIC_WINDOW: usize = 20;
const MAX_COMPLEMENT_SWAPS: usize = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::pipelines::indexed_search) enum PoolSelectionPolicy {
    Baseline,
    Dedup,
    Complement,
    ComplementNested,
}

impl PoolSelectionPolicy {
    pub(in crate::pipelines::indexed_search) fn from_env() -> Self {
        let Ok(raw) = std::env::var("ZG_SELECTION_POLICY") else {
            return Self::Baseline;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "b" | "dedup" => Self::Dedup,
            "c" | "complement" => Self::Complement,
            "complement_nested" => Self::ComplementNested,
            _ => Self::Baseline,
        }
    }

    pub(in crate::pipelines::indexed_search) const fn uses_complement(self) -> bool {
        matches!(self, Self::Complement | Self::ComplementNested)
    }

    const fn suffix(self) -> &'static str {
        match self {
            Self::Baseline => "",
            Self::Dedup => "+pool_dedup",
            Self::Complement => "+pool_complement",
            Self::ComplementNested => "+pool_complement_nested",
        }
    }
}

/// Lightweight per-candidate metadata so we never deep-clone the entire candidate pool.
#[derive(Clone, Copy)]
struct ScoredMeta {
    base: f64,
    symbol_match: &'static str,
}

pub(in crate::pipelines::indexed_search) struct SelectionPool {
    static_pool: Vec<Scored>,
    meta_by_id: HashMap<EntityId, ScoredMeta>,
}

/// Apply opt-in fixed-pool selection policy (B or C) on top of the exact baseline A selection.
pub(super) fn select_with_pool_policy(
    scored: &[Scored],
    query: &QueryFeatures,
    code_ranks: &[usize],
    policy: Policy,
    pool_policy: PoolSelectionPolicy,
) -> Vec<SearchHit> {
    if pool_policy == PoolSelectionPolicy::Baseline || scored.is_empty() || code_ranks.is_empty() {
        return super::select(scored, query, code_ranks, policy);
    }

    let mut order: Vec<usize> = (0..scored.len()).collect();
    order.sort_by(|&a, &b| {
        compare(
            &scored[a],
            &scored[b],
            scored[a].static_score,
            scored[b].static_score,
        )
    });
    let pool = SelectionPool::from_order(scored, &order);
    let baseline = super::select(scored, query, code_ranks, policy);
    pool.apply(baseline, query, code_ranks, policy, pool_policy)
}

impl SelectionPool {
    pub(in crate::pipelines::indexed_search) fn from_order(
        scored: &[Scored],
        order: &[usize],
    ) -> Self {
        let meta_by_id = scored
            .iter()
            .map(|s| {
                (
                    s.hit.entity.id().clone(),
                    ScoredMeta {
                        base: s.base,
                        symbol_match: s.symbol_match,
                    },
                )
            })
            .collect();

        let static_pool = order
            .iter()
            .take(STATIC_WINDOW)
            .map(|&i| scored[i].clone())
            .collect();
        Self {
            static_pool,
            meta_by_id,
        }
    }

    pub(in crate::pipelines::indexed_search) fn apply(
        &self,
        baseline_hits: Vec<SearchHit>,
        query: &QueryFeatures,
        code_ranks: &[usize],
        policy: Policy,
        pool_policy: PoolSelectionPolicy,
    ) -> Vec<SearchHit> {
        let byte_budget = total_rendered_bytes(&baseline_hits, code_ranks);

        // Release covered slots before looking for complementary evidence.
        let mut selected = apply_dedup_backfill(
            baseline_hits,
            &self.static_pool,
            code_ranks,
            byte_budget,
            query,
            policy,
            pool_policy,
        );

        if pool_policy.uses_complement() {
            apply_complementary_swaps(
                &mut selected,
                &self.static_pool,
                &self.meta_by_id,
                code_ranks,
                byte_budget,
                query,
                policy,
                pool_policy,
            );
        }

        for (hit, &rank) in selected.iter_mut().zip(code_ranks) {
            hit.rank = rank;
            if let Some(trace) = hit.trace.as_mut()
                && let Some(ranking) = trace.ranking.as_mut()
            {
                ranking.rank = rank;
            }
        }
        selected
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_dedup_backfill(
    mut selected: Vec<SearchHit>,
    static_pool: &[Scored],
    code_ranks: &[usize],
    byte_budget: usize,
    query: &QueryFeatures,
    policy: Policy,
    pool_policy: PoolSelectionPolicy,
) -> Vec<SearchHit> {
    let nested = pool_policy == PoolSelectionPolicy::ComplementNested;
    if nested {
        prioritize_nested_representatives(&mut selected, query);
    }

    // Only release a slot `j > 0` (always protecting #1) when a higher-ranked item `i < j`
    // in the same file 100% covers `j`'s byte span. Higher-ranked exact methods are never
    // evicted by lower-ranked parent classes because we require `i < j`.
    let mut redundant_indices = Vec::new();
    for j in 1..selected.len() {
        if selected[j].graph_evidence.is_some() {
            continue;
        }
        let Some((s_j, e_j)) = byte_interval(&selected[j].entity.source_range()) else {
            continue;
        };
        let f_j = selected[j].file.id();
        let representative = (0..j).find(|&i| {
            let earlier = &selected[i];
            if nested && directly_named(query, &selected[j]) {
                return false;
            }
            if earlier.file.id() != f_j {
                return false;
            }
            byte_interval(&earlier.entity.source_range()).is_some_and(|(s_i, e_i)| {
                (s_i <= s_j && e_j <= e_i)
                    || (nested && directly_named(query, earlier) && s_j <= s_i && e_i <= e_j)
            })
        });
        if let Some(representative) = representative {
            redundant_indices.push((j, representative));
        }
    }

    if redundant_indices.is_empty() {
        return selected;
    }

    let single_file = selected
        .iter()
        .all(|h| h.file.id() == selected[0].file.id());
    let mut current_bytes = total_rendered_bytes(&selected, code_ranks);

    for (slot_idx, representative) in redundant_indices {
        if nested
            && !covers(&selected[representative], &selected[slot_idx])
            && !(directly_named(query, &selected[representative])
                && covers(&selected[slot_idx], &selected[representative]))
        {
            continue;
        }
        let rank = code_ranks[slot_idx];
        let old_bytes = rendered_item_bytes(&selected[slot_idx], rank);
        let kept_ids: HashSet<EntityId> = selected
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != slot_idx)
            .map(|(_, h)| h.entity.id().clone())
            .collect();
        let kept_ranges = collect_ranges(&selected, &[slot_idx]);
        let kept_file_counts = collect_file_counts(&selected, &[slot_idx]);

        let mut best_cand: Option<(&Scored, f64)> = None;
        for cand in static_pool {
            let cid = cand.hit.entity.id();
            if kept_ids.contains(cid) {
                continue;
            }
            if is_contained_in_ranges(
                cand.hit.file.id(),
                &cand.hit.entity.source_range(),
                &kept_ranges,
            ) {
                continue;
            }
            if nested
                && selected.iter().enumerate().any(|(index, hit)| {
                    index != slot_idx && directly_named(query, hit) && covers(&cand.hit, hit)
                })
            {
                continue;
            }
            let cand_bytes = rendered_item_bytes(&cand.hit, rank);
            if current_bytes
                .saturating_sub(old_bytes)
                .saturating_add(cand_bytes)
                > byte_budget
            {
                continue;
            }
            let count = if single_file {
                0
            } else {
                kept_file_counts
                    .get(&cand.hit.file.id())
                    .copied()
                    .unwrap_or(0)
            };
            let eff = cand.static_score / (1.0 + FILE_DECAY * f64::from(count));
            if best_cand.is_none_or(|(prev, prev_eff)| {
                compare(cand, prev, eff, prev_eff) == std::cmp::Ordering::Less
            }) {
                best_cand = Some((cand, eff));
            }
        }

        if let Some((cand, eff)) = best_cand {
            let cand_bytes = rendered_item_bytes(&cand.hit, rank);
            let want_trace = selected[slot_idx].trace.is_some();
            if nested {
                let (kept, replaced) = selected.split_at_mut(slot_idx);
                inherit_nested_excerpt(&mut kept[representative], &replaced[0], query);
            }
            selected[slot_idx] = materialize_candidate(
                cand,
                eff,
                rank,
                want_trace,
                &kept_file_counts,
                single_file,
                query,
                policy,
                pool_policy,
            );
            current_bytes = current_bytes
                .saturating_sub(old_bytes)
                .saturating_add(cand_bytes);
        }
    }

    selected
}

fn covers(outer: &SearchHit, inner: &SearchHit) -> bool {
    outer.file.id() == inner.file.id()
        && matches!(outer.entity.metadata(), Some(EntityMetadata::Code(_)))
        && matches!(inner.entity.metadata(), Some(EntityMetadata::Code(_)))
        && outer
            .entity
            .source_range()
            .byte_offsets()
            .zip(inner.entity.source_range().byte_offsets())
            .is_some_and(|((start, end), (inner_start, inner_end))| {
                start <= inner_start && inner_end <= end
            })
}

pub(in crate::pipelines::indexed_search) fn directly_named(
    query: &QueryFeatures,
    hit: &SearchHit,
) -> bool {
    match hit.entity.metadata() {
        Some(EntityMetadata::Code(code)) => query.directly_names_symbol(code),
        _ => false,
    }
}

/// Let a covering result inherit the earliest slot in the shortlist while
/// keeping an explicitly requested symbol or a result that carries graph evidence.
fn prioritize_nested_representatives(selected: &mut [SearchHit], query: &QueryFeatures) {
    for index in 0..selected.len() {
        let current = &selected[index];
        if current.graph_evidence.is_some() || directly_named(query, current) {
            continue;
        }
        let preferred = (index + 1..selected.len())
            .filter(|&other| {
                let candidate = &selected[other];
                if directly_named(query, candidate) {
                    return covers(current, candidate) || covers(candidate, current);
                }
                covers(candidate, current) && !covers(current, candidate)
            })
            .max_by_key(|&other| {
                let candidate = &selected[other];
                let width = candidate
                    .entity
                    .source_range()
                    .byte_offsets()
                    .map_or(0, |(start, end)| end.saturating_sub(start));
                (
                    directly_named(query, candidate),
                    width,
                    std::cmp::Reverse(other),
                )
            });
        if let Some(other) = preferred {
            selected.swap(index, other);
            // The representative still holds the earlier slot when no refill fits.
            let (earlier, later) = selected.split_at_mut(other);
            inherit_nested_excerpt(&mut earlier[index], &later[0], query);
        }
    }
}

fn inherit_nested_excerpt(parent: &mut SearchHit, child: &SearchHit, query: &QueryFeatures) {
    if parent.nested_excerpt.is_none()
        && !directly_named(query, parent)
        && covers(parent, child)
        && let Ok(target) = super::super::context::context_item_target(child)
    {
        parent.nested_excerpt = Some(target.excerpt_range.unwrap_or(target.content_range));
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn apply_complementary_swaps(
    selected: &mut [SearchHit],
    static_pool: &[Scored],
    meta_by_id: &HashMap<EntityId, ScoredMeta>,
    code_ranks: &[usize],
    byte_budget: usize,
    query: &QueryFeatures,
    policy: Policy,
    pool_policy: PoolSelectionPolicy,
) {
    if selected.len() < 3 || query.query_tokens().is_empty() {
        return;
    }

    let mut swaps_used = 0usize;
    let mut current_bytes = total_rendered_bytes(selected, code_ranks);
    let single_file = selected
        .iter()
        .all(|h| h.file.id() == selected[0].file.id());

    while swaps_used < MAX_COMPLEMENT_SWAPS {
        let selected_ids: HashSet<EntityId> =
            selected.iter().map(|h| h.entity.id().clone()).collect();
        let selected_ranges = collect_ranges(selected, &[]);

        // Precompute per-slot token coverage so net post-swap coverage is exact and fast.
        let slot_tokens: Vec<HashSet<String>> = selected
            .iter()
            .map(|h| matched_query_tokens(h, query))
            .collect();
        let before_global: HashSet<String> =
            slot_tokens.iter().flat_map(|s| s.iter().cloned()).collect();
        let mut per_file_covered = HashMap::<FileId, HashSet<String>>::new();
        for (hit, toks) in selected.iter().zip(&slot_tokens) {
            per_file_covered
                .entry(hit.file.id())
                .or_default()
                .extend(toks.iter().cloned());
        }

        // Collect complementary candidates from static top-20.
        let mut comp_cands: Vec<(&Scored, usize, usize, HashSet<String>)> = static_pool
            .iter()
            .filter_map(|cand| {
                let cid = cand.hit.entity.id();
                if selected_ids.contains(cid) {
                    return None;
                }
                if is_contained_in_ranges(
                    cand.hit.file.id(),
                    &cand.hit.entity.source_range(),
                    &selected_ranges,
                ) {
                    return None;
                }
                let matches_query_target = cand.symbol_match != "none"
                    || cand.path_bonus > 0.0
                    || symbol_or_scope_matches_query(&cand.hit, query);
                if !matches_query_target {
                    return None;
                }
                let all_toks = matched_query_tokens(&cand.hit, query);
                let body_toks = matched_body_query_tokens(&cand.hit, query);
                let global_new = body_toks
                    .iter()
                    .filter(|t| !before_global.contains(*t))
                    .count();
                let same_file_new = per_file_covered
                    .get(&cand.hit.file.id())
                    .map_or(0, |file_toks| {
                        body_toks.iter().filter(|t| !file_toks.contains(*t)).count()
                    });
                if global_new == 0 && same_file_new == 0 {
                    return None;
                }
                Some((cand, global_new, same_file_new, all_toks))
            })
            .collect();

        if comp_cands.is_empty() {
            break;
        }
        comp_cands.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| compare(a.0, b.0, a.0.static_score, b.0.static_score))
        });

        // Replaceable slots ordered bottom-up (lowest rank first), protecting #1 and exact/strong hits.
        // Rely on `net_coverage_preserves_all` (not a blanket FtsAndVector file guard) to prevent
        // dropping unique query evidence while allowing positive complementary swaps.
        let replaceable: Vec<usize> = (1..selected.len())
            .rev()
            .filter(|&idx| {
                !(is_protected_slot(&selected[idx], meta_by_id)
                    || pool_policy == PoolSelectionPolicy::ComplementNested
                        && directly_named(query, &selected[idx]))
            })
            .collect();
        if replaceable.is_empty() {
            break;
        }

        let mut did_swap = false;
        for (cand, _, _, cand_toks) in comp_cands {
            // 1) Try 1-for-1 swap against the lowest-ranked replaceable slot that:
            //    - fits exact rendered byte budget, AND
            //    - preserves 100% of `before_global` tokens (zero unique evidence loss!).
            let mut chosen_single: Option<usize> = None;
            for &slot_idx in &replaceable {
                let rank = code_ranks[slot_idx];
                let old_bytes = rendered_item_bytes(&selected[slot_idx], rank);
                let new_bytes = rendered_item_bytes(&cand.hit, rank);
                if current_bytes
                    .saturating_sub(old_bytes)
                    .saturating_add(new_bytes)
                    > byte_budget
                {
                    continue;
                }
                if net_coverage_preserves_all(
                    &slot_tokens,
                    &[slot_idx],
                    &[&cand_toks],
                    &before_global,
                ) {
                    chosen_single = Some(slot_idx);
                    break;
                }
            }

            if let Some(slot_idx) = chosen_single {
                let rank = code_ranks[slot_idx];
                let old_bytes = rendered_item_bytes(&selected[slot_idx], rank);
                let new_bytes = rendered_item_bytes(&cand.hit, rank);
                let kept_file_counts = collect_file_counts(selected, &[slot_idx]);
                let want_trace = selected[slot_idx].trace.is_some();
                let count = if single_file {
                    0
                } else {
                    kept_file_counts
                        .get(&cand.hit.file.id())
                        .copied()
                        .unwrap_or(0)
                };
                let eff = cand.static_score / (1.0 + FILE_DECAY * f64::from(count));
                selected[slot_idx] = materialize_candidate(
                    cand,
                    eff,
                    rank,
                    want_trace,
                    &kept_file_counts,
                    single_file,
                    query,
                    policy,
                    pool_policy,
                );
                current_bytes = current_bytes
                    .saturating_sub(old_bytes)
                    .saturating_add(new_bytes);
                swaps_used += 1;
                did_swap = true;
                break;
            }

            // 2) If 1-for-1 exceeds budget and we still have 2 swaps left, search ALL feasible
            //    pairs (idx_lo, idx_hi) in `replaceable` (ordered lowest-ranked first) to fit
            //    `cand` + a non-redundant compact filler within `byte_budget` with zero net token loss.
            if swaps_used + 2 <= MAX_COMPLEMENT_SWAPS && replaceable.len() >= 2 {
                let mut chosen_pair: Option<(usize, usize, &Scored)> = None;
                'pair_search: for a in 0..replaceable.len() {
                    for b in (a + 1)..replaceable.len() {
                        let idx1 = replaceable[a];
                        let idx2 = replaceable[b];
                        let r1 = code_ranks[idx1];
                        let r2 = code_ranks[idx2];
                        let freed = rendered_item_bytes(&selected[idx1], r1)
                            + rendered_item_bytes(&selected[idx2], r2);
                        let cand_bytes = rendered_item_bytes(&cand.hit, r2);
                        let base_after_cand = current_bytes
                            .saturating_sub(freed)
                            .saturating_add(cand_bytes);
                        if base_after_cand > byte_budget {
                            continue;
                        }
                        let rem_budget = byte_budget - base_after_cand;
                        let mut ranges_with_cand = collect_ranges(selected, &[idx1, idx2]);
                        if let Some(span) = byte_interval(&cand.hit.entity.source_range()) {
                            ranges_with_cand
                                .entry(cand.hit.file.id())
                                .or_default()
                                .push(span);
                        }
                        for filler in static_pool {
                            let fid = filler.hit.entity.id();
                            if fid == cand.hit.entity.id() || selected_ids.contains(fid) {
                                continue;
                            }
                            if rendered_item_bytes(&filler.hit, r1) > rem_budget {
                                continue;
                            }
                            if is_contained_in_ranges(
                                filler.hit.file.id(),
                                &filler.hit.entity.source_range(),
                                &ranges_with_cand,
                            ) {
                                continue;
                            }
                            let filler_toks = matched_query_tokens(&filler.hit, query);
                            if net_coverage_preserves_all(
                                &slot_tokens,
                                &[idx1, idx2],
                                &[&cand_toks, &filler_toks],
                                &before_global,
                            ) {
                                chosen_pair = Some((idx1, idx2, filler));
                                break 'pair_search;
                            }
                        }
                    }
                }

                if let Some((idx1, idx2, filler)) = chosen_pair {
                    let r1 = code_ranks[idx1];
                    let r2 = code_ranks[idx2];
                    let freed = rendered_item_bytes(&selected[idx1], r1)
                        + rendered_item_bytes(&selected[idx2], r2);
                    let kept_file_counts = collect_file_counts(selected, &[idx1, idx2]);
                    let wt2 = selected[idx2].trace.is_some();
                    selected[idx2] = materialize_candidate(
                        cand,
                        cand.static_score,
                        r2,
                        wt2,
                        &kept_file_counts,
                        single_file,
                        query,
                        policy,
                        pool_policy,
                    );
                    let wt1 = selected[idx1].trace.is_some();
                    selected[idx1] = materialize_candidate(
                        filler,
                        filler.static_score,
                        r1,
                        wt1,
                        &kept_file_counts,
                        single_file,
                        query,
                        policy,
                        pool_policy,
                    );
                    let added =
                        rendered_item_bytes(&cand.hit, r2) + rendered_item_bytes(&filler.hit, r1);
                    current_bytes = current_bytes.saturating_sub(freed).saturating_add(added);
                    swaps_used += 2;
                    did_swap = true;
                    break;
                }
            }
        }

        if !did_swap {
            break;
        }
    }
}

/// True if removing `evicted_indices` and adding `added_token_sets` preserves 100% of
/// `before_global` query tokens (zero loss of unique query evidence).
fn net_coverage_preserves_all(
    slot_tokens: &[HashSet<String>],
    evicted_indices: &[usize],
    added_token_sets: &[&HashSet<String>],
    before_global: &HashSet<String>,
) -> bool {
    let mut after = HashSet::<&str>::with_capacity(before_global.len() + 4);
    for (idx, toks) in slot_tokens.iter().enumerate() {
        if evicted_indices.contains(&idx) {
            continue;
        }
        for t in toks {
            after.insert(t.as_str());
        }
    }
    for toks in added_token_sets {
        for t in *toks {
            after.insert(t.as_str());
        }
    }
    before_global.iter().all(|t| after.contains(t.as_str()))
}

fn is_protected_slot(hit: &SearchHit, meta_by_id: &HashMap<EntityId, ScoredMeta>) -> bool {
    if hit.graph_evidence.is_some() {
        return true;
    }
    let Some(meta) = meta_by_id.get(hit.entity.id()) else {
        return true;
    };
    meta.base >= 0.80 || matches!(meta.symbol_match, "exact" | "qualified_exact")
}

/// Exact compact rendered byte length matching `zg-cli/src/render/compact.rs` (header + metadata +
/// numbered source lines). Guarantees post-swap output never exceeds baseline rendered bytes.
pub(in crate::pipelines::indexed_search) fn rendered_item_bytes(
    hit: &SearchHit,
    rank: usize,
) -> usize {
    let path_len = hit.file.relative_path().as_os_str().len();
    let range = ContentRange::from_entity(&hit.entity);
    let range_suffix_len = match (&range, range.start_line(), range.last_line()) {
        (_, Some(first), Some(last)) => 1 + decimal_len(first) + 1 + decimal_len(last),
        _ => 5, // ":file"
    };
    // "#{rank} {path}{suffix}\n"
    let mut total = 1 + decimal_len(rank) + 1 + path_len + range_suffix_len + 1;

    if let Some(EntityMetadata::Code(code)) = hit.entity.metadata()
        && let Some(name) = &code.symbol_name
    {
        // "symbol: "
        total += 8 + name.len() + 1;
        if let Some(kind) = code.symbol_type {
            // "[function] " etc.
            let kind_len = format!("{kind:?}").len();
            total += kind_len + 3;
        }
        if let Some(scope) = &code.scope {
            // " scope: {scope}"
            total += 8 + scope.len();
        }
    }

    let first_line = range.start_line();
    match hit.entity.content() {
        Content::Code(text) | Content::Text(text) => {
            for (offset, line) in text.lines().enumerate() {
                if let Some(start) = first_line {
                    // "  {line_no}: {line}\n"
                    total += 2 + decimal_len(start + offset) + 2 + line.len() + 1;
                } else {
                    total += 2 + line.len() + 1;
                }
            }
        }
        Content::Image(_) => {}
    }
    total
}

pub(in crate::pipelines::indexed_search) fn total_rendered_bytes(
    hits: &[SearchHit],
    code_ranks: &[usize],
) -> usize {
    hits.iter()
        .zip(code_ranks)
        .map(|(h, &r)| rendered_item_bytes(h, r))
        .sum()
}

fn decimal_len(mut n: usize) -> usize {
    if n == 0 {
        return 1;
    }
    let mut digits = 0;
    while n > 0 {
        digits += 1;
        n /= 10;
    }
    digits
}

#[allow(clippy::too_many_arguments)]
fn materialize_candidate(
    cand: &Scored,
    effective_score: f64,
    rank: usize,
    want_trace: bool,
    file_counts: &HashMap<FileId, u32>,
    single_file: bool,
    query: &QueryFeatures,
    policy: Policy,
    pool_policy: PoolSelectionPolicy,
) -> SearchHit {
    let mut hit = cand.hit.clone();
    let count = file_counts.get(&hit.file.id()).copied().unwrap_or(0);
    let factor = if single_file {
        1.0
    } else {
        1.0 / (1.0 + FILE_DECAY * f64::from(count))
    };
    hit.score = effective_score;
    hit.rank = rank;
    if want_trace && let Some(trace) = hit.trace.as_mut() {
        trace.ranking = Some(SearchRankingTrace {
            policy: format!("{}{}", policy.name, pool_policy.suffix()),
            query_features: query.describe(),
            normalized_base: cand.base,
            symbol_match: cand.symbol_match.to_owned(),
            symbol_bonus: cand.symbol_bonus,
            definition_bonus: cand.definition_bonus,
            path_bonus: cand.path_bonus,
            file_support_bonus: cand.support_bonus,
            file_support_count: cand.support_count,
            path_roles: cand.roles.names(),
            path_overrides: cand.overrides.names(),
            path_factor: cand.roles.factor(cand.overrides),
            static_score: cand.static_score,
            file_count_at_selection: count,
            diversity_factor: factor,
            graph_bonus: 0.0,
            graph_backfilled: false,
            score: hit.score,
            rank,
        });
    }
    hit
}

fn symbol_or_scope_matches_query(hit: &SearchHit, query: &QueryFeatures) -> bool {
    let Some(EntityMetadata::Code(code)) = hit.entity.metadata() else {
        return false;
    };
    code.symbol_name
        .as_deref()
        .is_some_and(|n| query.has_informative_token_match(n))
        || code
            .scope
            .as_deref()
            .is_some_and(|s| query.has_informative_token_match(s))
}

pub(in crate::pipelines::indexed_search) fn matched_query_tokens(
    hit: &SearchHit,
    query: &QueryFeatures,
) -> HashSet<String> {
    let mut text = hit.file.relative_path().to_string_lossy().to_lowercase();
    if let Some(EntityMetadata::Code(code)) = hit.entity.metadata() {
        if let Some(n) = code.symbol_name.as_deref() {
            text.push(' ');
            text.push_str(&n.to_lowercase());
        }
        if let Some(s) = code.scope.as_deref() {
            text.push(' ');
            text.push_str(&s.to_lowercase());
        }
    }
    if let Content::Code(body) | Content::Text(body) = hit.entity.content() {
        let cap = body.floor_char_boundary(body.len().min(8192));
        text.push(' ');
        text.push_str(&body[..cap].to_lowercase());
    }
    query
        .query_tokens()
        .iter()
        .filter(|qt| text.contains(qt.as_str()))
        .cloned()
        .collect()
}

fn matched_body_query_tokens(hit: &SearchHit, query: &QueryFeatures) -> HashSet<String> {
    let body_lower = match hit.entity.content() {
        Content::Code(body) | Content::Text(body) => {
            let cap = body.floor_char_boundary(body.len().min(8192));
            body[..cap].to_lowercase()
        }
        Content::Image(_) => return HashSet::new(),
    };
    query
        .query_tokens()
        .iter()
        .filter(|qt| body_lower.contains(qt.as_str()))
        .cloned()
        .collect()
}

fn byte_interval(range: &Range) -> Option<(u64, u64)> {
    range.byte_offsets().filter(|(start, end)| start < end)
}

fn collect_ranges(
    selected: &[SearchHit],
    skip_indices: &[usize],
) -> HashMap<FileId, Vec<(u64, u64)>> {
    let mut map = HashMap::<FileId, Vec<(u64, u64)>>::new();
    for (idx, hit) in selected.iter().enumerate() {
        if skip_indices.contains(&idx) {
            continue;
        }
        if let Some(span) = byte_interval(&hit.entity.source_range()) {
            map.entry(hit.file.id()).or_default().push(span);
        }
    }
    map
}

fn collect_file_counts(selected: &[SearchHit], skip_indices: &[usize]) -> HashMap<FileId, u32> {
    let mut counts = HashMap::<FileId, u32>::new();
    for (idx, hit) in selected.iter().enumerate() {
        if skip_indices.contains(&idx) {
            continue;
        }
        *counts.entry(hit.file.id()).or_default() += 1;
    }
    counts
}

fn is_contained_in_ranges(
    file_id: FileId,
    range: &Range,
    ranges_by_file: &HashMap<FileId, Vec<(u64, u64)>>,
) -> bool {
    let Some((start, end)) = byte_interval(range) else {
        return false;
    };
    ranges_by_file
        .get(&file_id)
        .is_some_and(|ranges| ranges.iter().any(|&(s0, s1)| s0 <= start && end <= s1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::context::result::MatchedBy;
    use crate::domain::{
        CodeMetadata, Entity, EntityFragment, FileIndexStatus, FileRecord, FileSnapshot,
        FragmentId, SourcePath, SymbolType,
    };
    use crate::pipelines::indexed_search::ranking::Roles;

    #[allow(clippy::too_many_arguments)]
    fn make_scored(
        id: &str,
        file_id: u32,
        path: &str,
        start_byte: u64,
        end_byte: u64,
        body: &str,
        symbol: &str,
        symbol_match: &'static str,
        base: f64,
        static_score: f64,
        matched_by: MatchedBy,
        rank: usize,
    ) -> Scored {
        let fid = FileId::new(file_id);
        let file = FileRecord::new(
            fid,
            SourcePath::new(path).expect("path"),
            FileSnapshot {
                size_bytes: end_byte.max(body.len() as u64),
                modified_epoch_ms: Some(1000),
                content_hash: Some(crate::utils::sha256_hex(body.as_bytes())),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 0,
                entity_count: 1,
            },
        )
        .expect("file");
        let eid = EntityId::from_string(id.to_owned());
        let range =
            Range::Byte(crate::domain::ByteRange::new(start_byte, end_byte).expect("byte range"));
        let entity = Entity::new(
            eid.clone(),
            fid,
            range,
            Content::Code(body.to_owned()),
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_name: Some(symbol.to_owned()),
                symbol_type: Some(SymbolType::Function),
                scope: None,
                signature: None,
                documentation: None,
                visibility: None,
                language: None,
                arity: None,
                is_exported: false,
                is_declaration: false,
                package: None,
                has_internal_linkage: false,
                declares_type: false,
                alias_of: None,
                object_members: Vec::new(),
                overwritten_by: None,
                exported_as: Vec::new(),
            })),
            vec![EntityFragment {
                id: FragmentId::new(&eid, 0),
                range: Range::Full,
            }],
        )
        .expect("entity");
        Scored {
            hit: SearchHit {
                entity,
                file,
                evidence: Vec::new(),
                rank,
                score: static_score,
                matched_by,
                trace: None,
                graph_evidence: None,
                nested_excerpt: None,
            },
            base,
            static_score,
            symbol_match,
            symbol_bonus: 0.0,
            definition_bonus: 0.0,
            path_bonus: 0.0,
            support_bonus: 0.0,
            support_count: 0,
            roles: Roles::default(),
            overrides: Roles::default(),
        }
    }

    #[test]
    fn nested_representative_keeps_earlier_slot_and_projects_child_excerpt() {
        let child = make_scored(
            "child",
            1,
            "src/a.py",
            4,
            12,
            "def run",
            "run",
            "none",
            0.7,
            0.7,
            MatchedBy::Fts,
            1,
        );
        let parent = make_scored(
            "parent",
            1,
            "src/a.py",
            0,
            20,
            "class Parent\n    def run",
            "Parent",
            "none",
            0.5,
            0.5,
            MatchedBy::Fts,
            2,
        );
        let refill = make_scored(
            "new",
            2,
            "b.py",
            0,
            1,
            "x",
            "x",
            "none",
            0.3,
            0.3,
            MatchedBy::Fts,
            3,
        );
        let query = QueryFeatures::new("How does execution work?");
        for (candidates, expected_second) in [(&[refill][..], "new"), (&[][..], "child")] {
            let hits = apply_dedup_backfill(
                vec![child.hit.clone(), parent.hit.clone()],
                candidates,
                &[1, 2],
                usize::MAX,
                &query,
                Policy::CURRENT,
                PoolSelectionPolicy::ComplementNested,
            );
            assert_eq!(hits[0].entity.id().as_str(), "parent");
            assert_eq!(hits[1].entity.id().as_str(), expected_second);
            assert_eq!(
                hits[0].nested_excerpt,
                Some(ContentRange::Byte {
                    start_offset: 4,
                    end_offset: 12,
                })
            );
        }
    }

    #[test]
    fn directly_requested_method_wins_against_its_container() {
        let parent = make_scored(
            "parent",
            1,
            "src/a.py",
            0,
            20,
            "class Parent\n    def run",
            "Parent",
            "none",
            0.7,
            0.7,
            MatchedBy::Fts,
            1,
        );
        let child = make_scored(
            "child",
            1,
            "src/a.py",
            4,
            12,
            "def run",
            "run",
            "exact",
            0.5,
            0.5,
            MatchedBy::Fts,
            2,
        );
        let refill = make_scored(
            "new",
            2,
            "b.py",
            0,
            1,
            "x",
            "x",
            "none",
            0.3,
            0.3,
            MatchedBy::Fts,
            3,
        );
        let query = QueryFeatures::new("run()");
        let hits = apply_dedup_backfill(
            vec![parent.hit.clone(), child.hit],
            &[parent, refill],
            &[1, 2],
            usize::MAX,
            &query,
            Policy::CURRENT,
            PoolSelectionPolicy::ComplementNested,
        );
        assert_eq!(hits[0].entity.id().as_str(), "child");
        assert_eq!(hits[1].entity.id().as_str(), "new");
        assert!(hits[0].nested_excerpt.is_none());
    }

    #[test]
    fn graph_evidence_protects_a_contained_code_slot_after_graph_selection() {
        let query = QueryFeatures::new("cumprod");
        let make = |id, file, start, end, body, rank| {
            make_scored(
                id,
                file,
                "agg.py",
                start,
                end,
                body,
                "cumprod",
                "none",
                0.3,
                1.0,
                MatchedBy::Fts,
                rank,
            )
        };
        let scored = vec![
            make("parent", 1, 0, 100, "class Aggregations", 1),
            make("child", 1, 10, 40, "def cumprod(self): pass", 2),
            make("other", 2, 0, 15, "cumprod", 3),
        ];
        let pool = SelectionPool::from_order(&scored, &[0, 1, 2]);
        let mut initial = vec![scored[0].hit.clone(), scored[1].hit.clone()];
        let apply = |hits| {
            pool.apply(
                hits,
                &query,
                &[2, 4],
                Policy::CURRENT,
                PoolSelectionPolicy::Complement,
            )
        };
        assert_eq!(apply(initial.clone())[1].entity.id().as_str(), "other");
        initial[1].graph_evidence = Some(crate::api::context::result::GraphEvidence {
            hops: Vec::new(),
            graph_score: 0.8,
            pattern: "P1".into(),
            backfilled: false,
            source_focus: None,
        });
        assert!(is_protected_slot(&initial[1], &pool.meta_by_id));
        let selected = apply(initial);
        assert_eq!(selected[1].entity.id().as_str(), "child");
        assert_eq!(selected[1].rank, 4);
        assert!(selected[1].graph_evidence.is_some());
    }

    #[test]
    fn dedup_protects_top1_exact_method_covered_by_lower_ranked_parent_class() {
        let query = QueryFeatures::new("addListener");
        let scored = vec![
            // #1: exact method inside lines 10..20
            make_scored(
                "e_method",
                1,
                "src/listener.rs",
                100,
                200,
                "fn addListener() { ok }",
                "addListener",
                "exact",
                0.90,
                1.50,
                MatchedBy::FtsAndVector,
                1,
            ),
            // #2: parent class spanning 0..500 (covers #1)
            make_scored(
                "e_class",
                1,
                "src/listener.rs",
                0,
                500,
                "struct SubscribableListener { fn addListener() { ok } /* extra */ }",
                "SubscribableListener",
                "none",
                0.70,
                1.10,
                MatchedBy::Vector,
                2,
            ),
            // #3: unrelated candidate in static top-20
            make_scored(
                "e_other",
                2,
                "src/other.rs",
                0,
                100,
                "fn helper() {}",
                "helper",
                "none",
                0.50,
                0.50,
                MatchedBy::Fts,
                3,
            ),
        ];

        let out = select_with_pool_policy(
            &scored,
            &query,
            &[1, 2],
            Policy::CURRENT,
            PoolSelectionPolicy::Dedup,
        );
        assert_eq!(out[0].entity.id().as_str(), "e_method");
    }

    #[test]
    fn dedup_releases_lower_ranked_contained_slot_and_backfills_within_budget() {
        let query = QueryFeatures::new("cumprod aggregations");
        let scored = vec![
            // #1: outer class
            make_scored(
                "e_outer",
                1,
                "src/agg.py",
                0,
                1000,
                "class DataTreeAggregations:\n    def cumprod(self): pass\n",
                "DataTreeAggregations",
                "tokens",
                0.85,
                1.40,
                MatchedBy::FtsAndVector,
                1,
            ),
            // #2: contained method inside #1
            make_scored(
                "e_inner",
                1,
                "src/agg.py",
                100,
                200,
                "    def cumprod(self): pass\n",
                "cumprod",
                "tokens",
                0.60,
                1.20,
                MatchedBy::Fts,
                2,
            ),
            // #3: uncovered distinct method that fits rendered byte budget
            make_scored(
                "e_dataset",
                2,
                "src/ds.py",
                0,
                100,
                "def cumprod(self): ok\n",
                "cumprod",
                "tokens",
                0.50,
                0.70,
                MatchedBy::Fts,
                3,
            ),
        ];

        let out = select_with_pool_policy(
            &scored,
            &query,
            &[1, 2],
            Policy::CURRENT,
            PoolSelectionPolicy::Dedup,
        );
        let ids: Vec<&str> = out.iter().map(|h| h.entity.id().as_str()).collect();
        assert_eq!(ids, vec!["e_outer", "e_dataset"]);
    }

    #[test]
    fn dedup_releases_high_rrf_exact_child_covered_by_top1_parent() {
        let query = QueryFeatures::new("cumprod aggregations");
        let scored = vec![
            make_scored(
                "e_outer",
                1,
                "src/agg.py",
                0,
                1000,
                "class DataTreeAggregations:\n    def cumprod(self): pass\n",
                "DataTreeAggregations",
                "tokens",
                0.95,
                1.50,
                MatchedBy::FtsAndVector,
                1,
            ),
            // Exact match with base=0.898 (like xarray:46 #8), still 100% covered by #1
            make_scored(
                "e_inner_exact",
                1,
                "src/agg.py",
                100,
                200,
                "    def cumprod(self): pass\n",
                "cumprod",
                "exact",
                0.898,
                1.20,
                MatchedBy::FtsAndVector,
                2,
            ),
            make_scored(
                "e_dataset",
                2,
                "src/ds.py",
                0,
                100,
                "def cumprod(self): ok\n",
                "cumprod",
                "exact",
                0.80,
                0.90,
                MatchedBy::FtsAndVector,
                3,
            ),
        ];

        let out = select_with_pool_policy(
            &scored,
            &query,
            &[1, 2],
            Policy::CURRENT,
            PoolSelectionPolicy::Dedup,
        );
        let ids: Vec<&str> = out.iter().map(|h| h.entity.id().as_str()).collect();
        assert_eq!(ids, vec!["e_outer", "e_dataset"]);
    }

    #[test]
    fn complement_rejects_swap_that_drops_unique_query_token_evidence() {
        let query = QueryFeatures::new("alpha beta gamma");
        let scored = vec![
            make_scored(
                "e1",
                1,
                "src/a.rs",
                0,
                100,
                "fn alpha() { /* alpha */ }",
                "alpha",
                "exact",
                0.90,
                1.50,
                MatchedBy::FtsAndVector,
                1,
            ),
            make_scored(
                "e2",
                2,
                "src/b.rs",
                0,
                100,
                "fn mid_helper() { /* unrelated filler padding */ }",
                "mid_helper",
                "none",
                0.60,
                1.00,
                MatchedBy::Vector,
                2,
            ),
            // #3 is the SOLE provider of token "beta"
            make_scored(
                "e3_unique_beta",
                3,
                "src/c.rs",
                0,
                100,
                "fn check_beta() { /* beta */ }",
                "check_beta",
                "tokens",
                0.50,
                0.80,
                MatchedBy::Fts,
                3,
            ),
            // #4 provides "gamma" but NOT "beta"; swapping it into #3 would drop "beta"!
            make_scored(
                "e4_gamma_only",
                4,
                "src/d.rs",
                0,
                100,
                "fn check_gamma() { /* gamma */ }",
                "check_gamma",
                "tokens",
                0.45,
                0.70,
                MatchedBy::Fts,
                4,
            ),
        ];

        let out = select_with_pool_policy(
            &scored,
            &query,
            &[1, 2, 3],
            Policy::CURRENT,
            PoolSelectionPolicy::Complement,
        );
        // Should replace #2 (filler) instead of #3 (unique provider of "beta")!
        let ids: Vec<&str> = out.iter().map(|h| h.entity.id().as_str()).collect();
        assert!(
            ids.contains(&"e3_unique_beta"),
            "must not drop unique token provider: {ids:?}"
        );
        assert!(
            ids.contains(&"e4_gamma_only"),
            "should swap into non-unique filler slot #2: {ids:?}"
        );
    }

    #[test]
    fn complement_finds_non_adjacent_two_slot_combination_for_larger_candidate() {
        let query = QueryFeatures::new("addListener callback completed");
        let long_filler = "fn filler() { /* ".to_owned() + &"x".repeat(220) + " */ }";
        let med_filler = "fn b_filler() { /* ".to_owned() + &"z".repeat(80) + " */ }";
        let big_comp = "fn addListener() { if completed { callback(); } /* ".to_owned()
            + &"y".repeat(220)
            + " */ }";
        let scored = vec![
            make_scored(
                "e1",
                1,
                "src/future.rs",
                0,
                100,
                "fn addListener();",
                "addListener",
                "exact",
                0.95,
                1.60,
                MatchedBy::FtsAndVector,
                1,
            ),
            // #2 is a large low-relevance filler (230+ bytes)
            make_scored(
                "e2_big_filler",
                2,
                "src/noise2.rs",
                0,
                300,
                &long_filler,
                "filler",
                "none",
                0.55,
                0.95,
                MatchedBy::Vector,
                2,
            ),
            // #3 is a tiny filler
            make_scored(
                "e3_tiny",
                3,
                "src/noise3.rs",
                0,
                20,
                "fn a(){}",
                "a",
                "none",
                0.50,
                0.85,
                MatchedBy::Vector,
                3,
            ),
            // #4 is a medium filler (so (#3, #4) together is STILL too small for big_comp,
            // while (#2, #4) together fits big_comp + compact filler!)
            make_scored(
                "e4_tiny",
                4,
                "src/noise4.rs",
                0,
                120,
                &med_filler,
                "b_filler",
                "none",
                0.45,
                0.75,
                MatchedBy::Vector,
                4,
            ),
            // #5 is the large complementary candidate covering "completed" + "callback"
            make_scored(
                "e5_big_comp",
                5,
                "src/impl.rs",
                0,
                300,
                &big_comp,
                "addListener",
                "tokens",
                0.40,
                0.65,
                MatchedBy::Fts,
                5,
            ),
            // #6 is a compact filler
            make_scored(
                "e6_compact",
                6,
                "src/c.rs",
                0,
                15,
                "fn c(){}",
                "c",
                "none",
                0.30,
                0.50,
                MatchedBy::Fts,
                6,
            ),
        ];

        let baseline = select_with_pool_policy(
            &scored,
            &query,
            &[1, 2, 3, 4],
            Policy::CURRENT,
            PoolSelectionPolicy::Baseline,
        );
        let baseline_bytes = total_rendered_bytes(&baseline, &[1, 2, 3, 4]);

        let out = select_with_pool_policy(
            &scored,
            &query,
            &[1, 2, 3, 4],
            Policy::CURRENT,
            PoolSelectionPolicy::Complement,
        );
        let out_bytes = total_rendered_bytes(&out, &[1, 2, 3, 4]);
        let ids: Vec<&str> = out.iter().map(|h| h.entity.id().as_str()).collect();
        assert!(
            ids.contains(&"e5_big_comp"),
            "should find non-adjacent pair (#2, #4) to fit big_comp: {ids:?}"
        );
        assert!(
            out_bytes <= baseline_bytes,
            "rendered bytes {out_bytes} must not exceed baseline {baseline_bytes}"
        );
    }
}
