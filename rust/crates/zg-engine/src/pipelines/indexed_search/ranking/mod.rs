//! Rerank recalled code within the positions assigned to code by fusion.
mod paths;
mod query;
mod support;

use std::{
    cmp::{Ordering, Reverse},
    collections::{HashMap, HashSet},
};

use super::{
    pipeline::{ResolvedSearchRoute, SearchHit},
    stage_trace::StageTraceCollector,
};
use crate::{
    api::context::{
        options::QueryFilter,
        result::{ContentRange, MatchedBy, SearchRankingTrace},
    },
    domain::{CodeMetadata, Content, ContentKind, EntityMetadata, FileId, Range, SymbolType},
};
use paths::Roles;
use query::QueryFeatures;

const FILE_DECAY: f64 = 0.20;
const FALLBACK_CONTENT_SCAN_BYTES: usize = 4096;
const SEED_REF_SCAN_BYTES: usize = 6144;
const SEED_REF_COUNT: usize = 5;
const MAX_SYMBOL_DEF_POOL_FREQ: usize = 4;
const MAX_REF_TARGET_BYTES: u64 = 24 * 1024;

#[derive(Clone, Copy)]
pub(super) struct GroupSelection {
    pub limit: usize,
    pub retain_covered_hits: bool,
}

/// Internal policy values also provide a fixed-pool ablation seam for tests.
#[derive(Clone, Copy)]
struct Policy {
    name: &'static str,
    path_weight: f64,
    weak_names: bool,
    definition_intent: bool,
    support_weight: f64,
    enclosing_support_weight: f64,
    lexical_weight: f64,
    ref_bridge_weight: f64,
    value_prior: f64,
    bonus_cap: f64,
    anchored_functions: bool,
    hybrid_decay: Option<f64>,
}

impl Policy {
    const CURRENT: Self = Self {
        name: "code-rules",
        path_weight: 0.35,
        weak_names: true,
        definition_intent: true,
        support_weight: 0.15,
        enclosing_support_weight: 0.15,
        lexical_weight: 0.28,
        ref_bridge_weight: 0.25,
        value_prior: 0.85,
        bonus_cap: 1.35,
        anchored_functions: true,
        hybrid_decay: Some(0.10),
    };

    #[cfg(test)]
    const BASELINE: Self = Self {
        name: "code-rules-baseline",
        path_weight: 0.0,
        weak_names: false,
        definition_intent: false,
        support_weight: 0.0,
        enclosing_support_weight: 0.0,
        lexical_weight: 0.0,
        ref_bridge_weight: 0.0,
        value_prior: 1.0,
        bonus_cap: 0.50,
        anchored_functions: false,
        hybrid_decay: None,
    };
}

#[derive(Clone, Copy)]
enum FileDecay {
    Piecewise,
    Anchored,
    Hybrid(f64),
}

struct Scored {
    hit: SearchHit,
    file_count_at_selection: u32,
    base: f64,
    static_score: f64,
    nested_score: Option<f64>,
    file_decay: FileDecay,
    /// A conflict with any earlier selection lasts for the rest of the pass.
    conflicted: bool,
    /// The last applied divisor can precede an exempt same-file selection.
    file_divisor: f64,
    symbol_match: &'static str,
    symbol_bonus: f64,
    definition_bonus: f64,
    path_bonus: f64,
    lexical_bonus: f64,
    support_bonus: f64,
    support_count: u32,
    roles: Roles,
    overrides: Roles,
}

impl Scored {
    fn selection_base(&self) -> f64 {
        self.nested_score.unwrap_or(self.static_score)
    }

    fn reset_selection(&mut self) {
        self.conflicted = false;
        self.file_divisor = 1.0;
        self.hit.score = self.selection_base();
    }

    fn into_ranked_hit(mut self, rank: usize, query: &QueryFeatures, policy: Policy) -> SearchHit {
        let factor = 1.0 / self.file_divisor;
        self.hit.score = self.selection_base() * factor;
        self.hit.rank = rank;
        if let Some(trace) = self.hit.trace.as_mut() {
            trace.ranking = Some(SearchRankingTrace {
                policy: policy.name.to_owned(),
                query_features: query.describe(),
                normalized_base: self.base,
                symbol_match: self.symbol_match.to_owned(),
                symbol_bonus: self.symbol_bonus,
                definition_bonus: self.definition_bonus,
                path_bonus: self.path_bonus,
                file_support_bonus: self.support_bonus,
                file_support_count: self.support_count,
                path_roles: self.roles.names(),
                path_overrides: self.overrides.names(),
                path_factor: self.roles.factor(self.overrides),
                static_score: self.static_score,
                nested_score: self.nested_score,
                file_count_at_selection: self.file_count_at_selection,
                diversity_factor: factor,
                score: self.hit.score,
                rank,
            });
        }
        self.hit
    }
}

/// Rank without widening recall, inspecting source files, or loading a model.
pub(super) fn rank(
    hits: Vec<SearchHit>,
    routes: &[ResolvedSearchRoute],
    filter: &QueryFilter,
    maximum_rrf: f64,
    selection: GroupSelection,
    observation: Option<&mut StageTraceCollector>,
) -> Vec<SearchHit> {
    rank_with_policy(
        hits,
        routes,
        filter,
        maximum_rrf,
        selection,
        Policy::CURRENT,
        observation,
    )
}

fn rank_with_policy(
    mut hits: Vec<SearchHit>,
    routes: &[ResolvedSearchRoute],
    filter: &QueryFilter,
    maximum_rrf: f64,
    selection: GroupSelection,
    policy: Policy,
    observation: Option<&mut StageTraceCollector>,
) -> Vec<SearchHit> {
    let result_count = selection.limit.min(hits.len());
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
        ranked_code = select(scored, &query, &code_ranks[..visible], policy, selection);
    }
    let mut ranked_code = ranked_code.into_iter().peekable();
    let mut documents = hits.into_iter();
    (1..=result_count)
        .map_while(|rank| {
            let mut hit = ranked_code
                .next_if(|hit| hit.rank == rank)
                .or_else(|| documents.next())?;
            hit.rank = rank;
            if let Some(trace) = &mut hit.trace {
                trace.final_selection.returned_by_limit = true;
                trace.final_selection.cutoff_rank = selection.limit;
            }
            Some(hit)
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
    let query = QueryFeatures::from_queries(&queries);
    let mut overrides = Roles::overrides(&query, filter);
    let roles = hits
        .iter()
        .map(|hit| Roles::from_path(&hit.file.relative_path().display().to_string()))
        .collect::<Vec<_>>();
    // A common dependency prior carries no information within this search scope.
    overrides.dependency |= roles.iter().all(|r| r.dependency);
    let lexical_bonuses = if policy.lexical_weight > 0.0 {
        compute_lexical_bonuses(&hits, &query, policy.lexical_weight)
    } else {
        vec![0.0; hits.len()]
    };
    let prefer_behavioral = query.prefers_behavioral_symbols();
    let mut scored = hits
        .into_iter()
        .zip(roles)
        .zip(lexical_bonuses)
        .map(|((hit, roles), lexical_bonus)| {
            let path = hit.file.relative_path().display().to_string();
            let (symbol_match, symbol_bonus, definition_bonus, file_decay, is_value) =
                match hit.entity.metadata() {
                    Some(EntityMetadata::Code(code)) => {
                        let (kind, symbol, definition) = query.symbol_bonus_with(code, policy);
                        let decay = file_decay(&hit, code, &path, &query, policy);
                        (
                            kind,
                            symbol,
                            definition,
                            decay,
                            code.symbol_type == Some(SymbolType::Value),
                        )
                    }
                    _ => ("none", 0.0, 0.0, FileDecay::Piecewise, false),
                };
            let base = hit.score / maximum_rrf;
            let mut path_bonus = policy.path_weight * query.path_affinity(&path);
            // Discount overlap between weak symbol-token coverage and path affinity
            // without completely erasing the symbol's advantage over unnamed siblings.
            if symbol_match == "tokens" {
                path_bonus = (path_bonus - 0.5 * symbol_bonus).max(0.0);
            }
            let value_factor = if prefer_behavioral && is_value {
                policy.value_prior
            } else {
                1.0
            };
            let static_score = (base
                + (symbol_bonus + definition_bonus + path_bonus + lexical_bonus)
                    .min(policy.bonus_cap))
                * roles.factor(overrides)
                * value_factor;
            Scored {
                hit,
                file_count_at_selection: 0,
                base,
                static_score,
                nested_score: None,
                file_decay,
                conflicted: false,
                file_divisor: 1.0,
                symbol_match,
                symbol_bonus,
                definition_bonus,
                path_bonus,
                lexical_bonus,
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
    if policy.enclosing_support_weight > 0.0 {
        support::apply_enclosing_child_support(&mut scored, policy.enclosing_support_weight);
    }
    if policy.ref_bridge_weight > 0.0 {
        apply_seed_reference_boost(&mut scored, policy.ref_bridge_weight);
    }
    (query, scored)
}

/// Propagate 1-hop symbol/module citation evidence from top-ranked seed candidates
/// to recalled candidates in the same pool whose distinctive symbol name or file
/// stem is explicitly referenced by those seeds.
fn apply_seed_reference_boost(scored: &mut [Scored], weight: f64) {
    if scored.len() < 3 {
        return;
    }
    let seed_token_sets = extract_seed_identifier_sets(scored);
    if seed_token_sets.is_empty() {
        return;
    }
    let (symbol_def_freq, stem_file_freq) = pool_symbol_and_stem_frequencies(scored);

    let mut boosts = vec![(0.0_f64, 0.0_f64); scored.len()];
    for (idx, item) in scored.iter().enumerate() {
        let role_factor = item.roles.factor(item.overrides);
        if role_factor < 0.9 {
            continue;
        }
        // Do not boost huge God classes via incidental base-class references.
        if support::interval(&item.hit.entity.source_range())
            .is_some_and(|(start, end)| end - start > MAX_REF_TARGET_BYTES)
        {
            continue;
        }
        let raw_sym_name = match item.hit.entity.metadata() {
            Some(EntityMetadata::Code(code)) if code.symbol_type != Some(SymbolType::Value) => code
                .symbol_name
                .as_deref()
                .filter(|name| is_distinctive_identifier(name)),
            _ => None,
        };
        let globally_distinctive_sym = raw_sym_name.filter(|name| {
            symbol_def_freq.get(name).copied().unwrap_or(usize::MAX) <= MAX_SYMBOL_DEF_POOL_FREQ
        });
        let file_stem = item
            .hit
            .file
            .relative_path()
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|stem| {
                stem.len() >= 5
                    && (stem.contains('_') || stem.chars().any(char::is_uppercase))
                    && stem_file_freq
                        .get(*stem)
                        .is_some_and(|files| files.len() <= 2)
            });
        if raw_sym_name.is_none() && file_stem.is_none() {
            continue;
        }
        let mut signal = 0.0_f64;
        let mut cap_score = 0.0_f64;
        for &(seed_idx, seed_w, ref idents) in &seed_token_sets {
            if seed_idx == idx {
                continue;
            }
            let same_file = scored[seed_idx].hit.file.id() == item.hit.file.id();
            if same_file
                && support::overlaps(
                    &scored[seed_idx].hit.entity.source_range(),
                    &item.hit.entity.source_range(),
                )
            {
                continue;
            }
            // Same-file symbol citations are lexically scoped and unambiguous even when
            // multiple files in the repo define the same symbol name (e.g. ConsensusState).
            let matched_signal = if (same_file && raw_sym_name.is_some_and(|n| idents.contains(n)))
                || globally_distinctive_sym.is_some_and(|n| idents.contains(n))
            {
                seed_w
            } else if file_stem.is_some_and(|stem| idents.contains(stem)) {
                0.65 * seed_w
            } else {
                0.0
            };
            if matched_signal > signal {
                signal = matched_signal;
                cap_score = 0.95 * scored[seed_idx].static_score;
            }
        }
        if signal > 0.0 {
            boosts[idx] = (weight * signal * role_factor, cap_score);
        }
    }
    for (item, (bonus, cap_score)) in scored.iter_mut().zip(boosts) {
        if bonus > 0.0 {
            let next = (item.static_score + bonus).min(cap_score.max(item.static_score));
            item.static_score = next;
        }
    }
}

fn pool_symbol_and_stem_frequencies(
    scored: &[Scored],
) -> (HashMap<&str, usize>, HashMap<String, HashSet<FileId>>) {
    let mut symbol_def_freq = HashMap::<&str, usize>::new();
    let mut stem_file_freq = HashMap::<String, HashSet<FileId>>::new();
    for item in scored {
        if let Some(EntityMetadata::Code(code)) = item.hit.entity.metadata()
            && let Some(name) = code.symbol_name.as_deref()
        {
            *symbol_def_freq.entry(name).or_default() += 1;
        }
        if let Some(stem) = item
            .hit
            .file
            .relative_path()
            .file_stem()
            .and_then(|s| s.to_str())
        {
            stem_file_freq
                .entry(stem.to_owned())
                .or_default()
                .insert(item.hit.file.id());
        }
    }
    (symbol_def_freq, stem_file_freq)
}

fn extract_seed_identifier_sets(scored: &[Scored]) -> Vec<(usize, f64, HashSet<&str>)> {
    let mut order = (0..scored.len()).collect::<Vec<_>>();
    order.sort_by(|&a, &b| {
        compare(
            &scored[a],
            &scored[b],
            scored[a].static_score,
            scored[b].static_score,
        )
    });

    // Pick up to SEED_REF_COUNT diverse, non-penalized seeds (at most 1 per file).
    let mut seeds = Vec::<usize>::with_capacity(SEED_REF_COUNT);
    let mut seed_files = HashSet::<FileId>::with_capacity(SEED_REF_COUNT);
    for idx in order {
        if scored[idx].roles.factor(scored[idx].overrides) < 0.9 {
            continue;
        }
        if !seed_files.insert(scored[idx].hit.file.id()) {
            continue;
        }
        seeds.push(idx);
        if seeds.len() == SEED_REF_COUNT {
            break;
        }
    }

    let mut seed_token_sets = Vec::with_capacity(seeds.len());
    for (rank, &seed_idx) in seeds.iter().enumerate() {
        let mut idents = HashSet::<&str>::new();
        let hit = &scored[seed_idx].hit;
        if let Some(EntityMetadata::Code(code)) = hit.entity.metadata() {
            for field in [code.signature.as_deref(), code.documentation.as_deref()]
                .into_iter()
                .flatten()
            {
                collect_exact_identifiers(field, &mut idents);
            }
        }
        if let Some(slice) = bounded_best_evidence_slice(hit, SEED_REF_SCAN_BYTES) {
            collect_exact_identifiers(slice, &mut idents);
        }
        let seed_w = 1.0 / (1.0 + 0.35 * f64::from(u32::try_from(rank).unwrap_or(u32::MAX)));
        seed_token_sets.push((seed_idx, seed_w, idents));
    }
    seed_token_sets
}

fn bounded_best_evidence_slice(hit: &SearchHit, max_bytes: usize) -> Option<&str> {
    let (Content::Code(text) | Content::Text(text)) = hit.entity.content() else {
        return None;
    };
    let raw = if let Some(Range::Byte(range)) = hit.evidence.first().map(|e| &e.fragment.range) {
        let start = usize::try_from(range.start_offset()).unwrap_or(0);
        let end = usize::try_from(range.end_offset()).unwrap_or(text.len());
        crate::utils::slice_text(text, start, end).unwrap_or(text)
    } else {
        text
    };
    Some(truncate_utf8_prefix(raw, max_bytes))
}

fn is_distinctive_identifier(name: &str) -> bool {
    let chars = name.chars().count();
    if chars < 4 {
        return chars >= 3 && name.chars().all(|c| c.is_ascii_uppercase());
    }
    let has_code_shape = name.contains('_')
        || name.chars().skip(1).any(char::is_uppercase)
        || (name.starts_with(char::is_uppercase) && chars >= 5);
    has_code_shape || chars >= 7
}

fn collect_exact_identifiers<'a>(text: &'a str, out: &mut HashSet<&'a str>) {
    for token in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if token.len() >= 3
            && token
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        {
            out.insert(token);
        }
    }
}

fn compute_lexical_bonuses(hits: &[SearchHit], query: &QueryFeatures, weight: f64) -> Vec<f64> {
    let matcher = query.lexical_matcher();
    let term_count = matcher.term_count();
    if term_count < 2 || hits.is_empty() {
        return vec![0.0; hits.len()];
    }
    let mut masks = Vec::with_capacity(hits.len());
    let mut df = vec![0_u32; term_count];
    let mut ascii_buf = Vec::with_capacity(64);
    let mut unicode_buf = String::with_capacity(64);
    for hit in hits {
        let mut hit_mask = 0_u64;
        let path = hit.file.relative_path().display().to_string();
        matcher.mark_text(&path, &mut hit_mask, &mut ascii_buf, &mut unicode_buf);
        if let Some(EntityMetadata::Code(code)) = hit.entity.metadata() {
            for field in [
                code.symbol_name.as_deref(),
                code.scope.as_deref(),
                code.signature.as_deref(),
                code.documentation.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                matcher.mark_text(field, &mut hit_mask, &mut ascii_buf, &mut unicode_buf);
            }
        }
        // Scan only the highest-ranked evidence fragment (bounded) so large classes cannot
        // accumulate unrelated query words scattered thousands of lines apart.
        if let Some(slice) = bounded_best_evidence_slice(hit, FALLBACK_CONTENT_SCAN_BYTES) {
            matcher.mark_text(slice, &mut hit_mask, &mut ascii_buf, &mut unicode_buf);
        }
        for (idx, count) in df.iter_mut().enumerate() {
            if (hit_mask & (1_u64 << idx)) != 0 {
                *count = count.saturating_add(1);
            }
        }
        masks.push(hit_mask);
    }
    let pool_size = f64::from(u32::try_from(hits.len()).unwrap_or(u32::MAX)).max(1.0);
    // True discriminative pool-local IDF: terms present in nearly every candidate
    // carry near-zero weight while rare discriminating query terms dominate.
    let idf = df
        .iter()
        .map(|&freq| {
            let freq = f64::from(freq);
            ((pool_size + 1.0) / (freq + 1.0)).ln().max(0.05)
        })
        .collect::<Vec<_>>();
    let total_idf = idf.iter().sum::<f64>().max(f64::EPSILON);
    masks
        .into_iter()
        .map(|mask| {
            if mask == 0 {
                return 0.0;
            }
            let covered = idf
                .iter()
                .enumerate()
                .filter(|&(idx, _)| (mask & (1_u64 << idx)) != 0)
                .map(|(_, &value)| value)
                .sum::<f64>();
            weight * (covered / total_idf)
        })
        .collect()
}

fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn file_decay(
    hit: &SearchHit,
    code: &CodeMetadata,
    path: &str,
    query: &QueryFeatures,
    policy: Policy,
) -> FileDecay {
    if !matches!(
        code.symbol_type,
        Some(SymbolType::Function | SymbolType::Class)
    ) || code.symbol_name.as_ref().is_none_or(String::is_empty)
        || support::interval(&hit.entity.source_range()).is_none()
    {
        return FileDecay::Piecewise;
    }
    if code.symbol_type == Some(SymbolType::Function)
        && policy.anchored_functions
        && query.names_function_file_or_scope(
            path,
            code.qualified_scope().as_deref(),
            code.symbol_name.as_deref(),
        )
    {
        return FileDecay::Anchored;
    }
    // Agreement between both routes is weaker evidence than an explicit anchor.
    if hit.matched_by == MatchedBy::FtsAndVector
        && let Some(decay) = policy.hybrid_decay
    {
        return FileDecay::Hybrid(decay);
    }
    FileDecay::Piecewise
}

fn compare(a: &Scored, b: &Scored, a_score: f64, b_score: f64) -> Ordering {
    b_score
        .total_cmp(&a_score)
        .then_with(|| a.hit.rank.cmp(&b.hit.rank))
        .then_with(|| a.hit.entity.id().as_str().cmp(b.hit.entity.id().as_str()))
}

fn take_best(
    pool: &mut Vec<Scored>,
    counts: &mut HashMap<FileId, u32>,
    single_file: bool,
    query: &QueryFeatures,
) -> Option<Scored> {
    let (best, _) = pool
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| compare(a, b, a.hit.score, b.hit.score))?;
    let mut best = pool.swap_remove(best);
    best.file_count_at_selection = record_selection(&best, pool, counts, single_file, query);
    Some(best)
}

/// Update only candidates in the newly selected file. A definition keeps its
/// discount until a selection overlaps it or shares its scoped name.
fn record_selection(
    selected: &Scored,
    pool: &mut [Scored],
    counts: &mut HashMap<FileId, u32>,
    single_file: bool,
    query: &QueryFeatures,
) -> u32 {
    let file = selected.hit.file.id();
    let count = counts.entry(file).or_default();
    let previous = *count;
    *count = count.saturating_add(1);
    if !single_file {
        let selected_code = match selected.hit.entity.metadata() {
            Some(EntityMetadata::Code(code)) => Some(code),
            _ => None,
        };
        let selected_is_value =
            selected_code.is_some_and(|code| code.symbol_type == Some(SymbolType::Value));
        let selected_direct = selected_code.is_some_and(|code| query.directly_names_symbol(code));
        let divisor = diversity_divisor(*count);
        for other in pool.iter_mut().filter(|other| other.hit.file.id() == file) {
            // A selected nested child must not decay its own enclosing container before
            // nested representative deduplication runs (unless directly named).
            let protect_parent = !selected_direct
                && support::strictly_encloses(
                    &other.hit.entity.source_range(),
                    &selected.hit.entity.source_range(),
                );
            // A constant/field selection should not suppress behavioral definitions in the same file.
            let protect_definition = selected_is_value
                && matches!(
                    other.hit.entity.metadata(),
                    Some(EntityMetadata::Code(code))
                        if code.symbol_type.is_some_and(|kind| kind != SymbolType::Value)
                );
            let exempt = protect_parent || protect_definition;
            // Record conflicts even on exempt steps so an earlier overlapping or
            // same-named selection clears both anchored and hybrid discounts for
            // the rest of the pass, while skipping this step's score update.
            if !matches!(other.file_decay, FileDecay::Piecewise) && !other.conflicted {
                let same_symbol = matches!((other.hit.entity.metadata(), selected_code),
                    (Some(EntityMetadata::Code(a)), Some(b))
                    if a.symbol_name == b.symbol_name && a.declaring_scope() == b.declaring_scope());
                other.conflicted = same_symbol
                    || support::overlaps(
                        &other.hit.entity.source_range(),
                        &selected.hit.entity.source_range(),
                    );
            }
            if exempt {
                continue;
            }
            other.file_divisor = match other.file_decay {
                FileDecay::Anchored if !other.conflicted => 1.0,
                FileDecay::Hybrid(decay) if !other.conflicted => 1.0 + decay * f64::from(*count),
                _ => divisor,
            };
            other.hit.score = other.selection_base() / other.file_divisor;
        }
    }
    previous
}

fn diversity_divisor(count: u32) -> f64 {
    let c = f64::from(count);
    if count <= 2 {
        1.0 + FILE_DECAY * c
    } else {
        1.0 + FILE_DECAY * 2.0 + 0.45 * (c - 2.0)
    }
}

fn nested_symbols(left: &Scored, right: &Scored) -> bool {
    left.hit.file.id() == right.hit.file.id()
        && matches!(left.hit.entity.metadata(), Some(EntityMetadata::Code(_)))
        && matches!(right.hit.entity.metadata(), Some(EntityMetadata::Code(_)))
        && ContentRange::from(left.hit.entity.source_range())
            .is_nested_with(&right.hit.entity.source_range().into())
}

/// Resolve conflicts only between candidates that made the original cutoff.
fn retain_representatives(
    shortlist: &mut Vec<Scored>,
    query: &QueryFeatures,
    code_ranks: &[usize],
    policy: Policy,
    selection: GroupSelection,
) {
    let mut priority: Vec<_> = shortlist
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let Some(EntityMetadata::Code(code)) = item.hit.entity.metadata() else {
                return None;
            };
            let range = ContentRange::from(item.hit.entity.source_range());
            let (start, end) = range.byte_interval()?;
            let direct = query.directly_names_symbol(code);
            Some((index, direct, end - start))
        })
        .collect();
    // Stable ties keep the original selection order for identical ranges.
    priority.sort_by_key(|&(_, direct, width)| (Reverse(direct), Reverse(width)));
    let mut winners = Vec::<(usize, bool, u64)>::new();
    let mut covered_by = vec![None; shortlist.len()];
    for (index, direct, width) in priority {
        if let Some(&(winner, winner_direct, winner_width)) = winners
            .iter()
            .find(|&&(other, _, _)| nested_symbols(&shortlist[index], &shortlist[other]))
        {
            covered_by[index] = Some((winner, winner_direct, winner_width > width));
            // Only an enclosing result can stand in for the stronger hit.
            let score = shortlist[index].static_score;
            if winner_width > width && score > shortlist[winner].selection_base() {
                shortlist[winner].nested_score = Some(score);
            }
        } else {
            winners.push((index, direct, width));
        }
    }

    // An exact symbol keeps its own preview. Otherwise use the earliest covered
    // hit unless the representative already has a higher-ranked fragment.
    for (index, &winner) in covered_by.iter().enumerate() {
        let Some((parent, false, _)) = winner else {
            continue;
        };
        let hit = &shortlist[parent].hit;
        let has_fragment = hit
            .evidence
            .first()
            .is_some_and(|e| matches!(e.fragment.range, Range::Byte(_)));
        if hit.nested_excerpt.is_none()
            && (index < parent || !has_fragment)
            && let Ok((source @ ContentRange::Text { .. }, excerpt)) =
                super::context::hit_source_ranges(&shortlist[index].hit)
        {
            shortlist[parent].hit.nested_excerpt = Some(excerpt.unwrap_or(source));
        }
    }
    if selection.retain_covered_hits && covered_by.iter().flatten().any(|&(_, _, inside)| inside) {
        // A child may precede or follow its representative in the original shortlist.
        let mut entries: Vec<_> = shortlist.drain(..).map(Some).collect();
        for (index, covered) in covered_by.into_iter().enumerate() {
            if let Some((winner, _, inside)) = covered {
                let entry = entries[index].take().expect("covered candidate");
                if inside {
                    let mut child = entry.into_ranked_hit(code_ranks[index], query, policy);
                    if let Some(trace) = child.trace.as_mut() {
                        trace.final_selection.returned_by_limit = false;
                        trace.final_selection.cutoff_rank = selection.limit;
                    }
                    entries[winner]
                        .as_mut()
                        .expect("enclosing representative")
                        .hit
                        .covered_hits
                        .push(child);
                }
            }
        }
        shortlist.extend(entries.into_iter().flatten());
    } else {
        let mut covered_by = covered_by.into_iter();
        shortlist.retain(|_| {
            covered_by
                .next()
                .expect("one coverage entry per hit")
                .is_none()
        });
    }
}

fn order_selected(
    mut items: Vec<Scored>,
    counts: &mut HashMap<FileId, u32>,
    single_file: bool,
    query: &QueryFeatures,
) -> Vec<Scored> {
    for item in &mut items {
        item.reset_selection();
    }
    counts.clear();
    std::iter::from_fn(|| take_best(&mut items, counts, single_file, query)).collect()
}

fn replay_pool(
    selected: &[Scored],
    pool: &mut [Scored],
    counts: &mut HashMap<FileId, u32>,
    single_file: bool,
    query: &QueryFeatures,
) {
    counts.clear();
    for item in pool.iter_mut() {
        item.reset_selection();
    }
    for item in selected {
        record_selection(item, pool, counts, single_file, query);
    }
}

fn select(
    mut scored: Vec<Scored>,
    query: &QueryFeatures,
    code_ranks: &[usize],
    policy: Policy,
    selection: GroupSelection,
) -> Vec<SearchHit> {
    let single_file = scored
        .iter()
        .all(|s| s.hit.file.id() == scored[0].hit.file.id());
    let mut selected_per_file = HashMap::<FileId, u32>::new();
    for item in &mut scored {
        item.reset_selection();
    }
    let mut selected: Vec<_> = code_ranks
        .iter()
        .map_while(|_| take_best(&mut scored, &mut selected_per_file, single_file, query))
        .collect();
    let original_len = selected.len();
    retain_representatives(&mut selected, query, code_ranks, policy, selection);
    if selected.len() < original_len {
        // Reorder surviving representatives before replaying selection state onto
        // backfill candidates, since per-step exemptions are order-dependent.
        selected = order_selected(selected, &mut selected_per_file, single_file, query);
        scored.retain(|other| !selected.iter().any(|item| nested_symbols(item, other)));
        replay_pool(
            &selected,
            &mut scored,
            &mut selected_per_file,
            single_file,
            query,
        );
        while selected.len() < code_ranks.len() {
            let Some(item) = take_best(&mut scored, &mut selected_per_file, single_file, query)
            else {
                break;
            };
            scored.retain(|other| !nested_symbols(&item, other));
            let inserted_file = item.hit.file.id();
            let had_same_file = selected.iter().any(|s| s.hit.file.id() == inserted_file);
            selected.push(item);
            // If a backfilled hit moves ahead of an earlier hit in the same file,
            // recompute remaining candidate divisors before picking the next slot.
            if had_same_file && selected.len() < code_ranks.len() && !scored.is_empty() {
                let prev_file_order: Vec<_> = selected
                    .iter()
                    .filter(|s| s.hit.file.id() == inserted_file)
                    .map(|s| s.hit.entity.id().clone())
                    .collect();
                selected = order_selected(selected, &mut selected_per_file, single_file, query);
                let next_file_order = selected
                    .iter()
                    .filter(|s| s.hit.file.id() == inserted_file)
                    .map(|s| s.hit.entity.id());
                if !prev_file_order.iter().eq(next_file_order) {
                    replay_pool(
                        &selected,
                        &mut scored,
                        &mut selected_per_file,
                        single_file,
                        query,
                    );
                }
            }
        }

        // The removed symbols influenced the original per-file penalties.
        // Rank the surviving and backfilled hits with only their own counts.
        selected = order_selected(selected, &mut selected_per_file, single_file, query);
    }

    selected
        .into_iter()
        .zip(code_ranks)
        .map(|(item, &rank)| item.into_ranked_hit(rank, query, policy))
        .collect()
}

#[cfg(test)]
mod replay;
#[cfg(test)]
mod tests;
