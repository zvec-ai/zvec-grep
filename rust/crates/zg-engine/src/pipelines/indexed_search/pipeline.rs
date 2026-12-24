mod overlap;

use super::storage::SearchStorage;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Instant,
};

use async_trait::async_trait;

use crate::{
    EngineError,
    api::context::{
        options::{ContextRoute as SearchRoute, ContextRouteMode as SearchRouteMode, QueryFilter},
        result::{
            ContentRange, MatchedBy, SearchFinalTrace, SearchFusionTrace, SearchHitTrace,
            SearchRecallTrace, TimingEntry,
        },
        stage_trace::StageTrace,
    },
    domain::{
        CollectionKind, Content, EntityFragment, EntityId, FileId, FileRecord, FtsConfig,
        ImageContent, IndexedEntity,
        model::{EmbeddingMetric, EmbeddingModelInfo, EmbeddingPurpose},
    },
    models::{EmbeddingOptions, ModelError, ModelRuntimeLease},
    storage::types::{StoragePathFilter, StorageSearchFilter, StorageSearchHit, StoredSearchData},
};

use super::{
    format_filter::{compile_format_filter, matches_file_name},
    path_filter::{all, resolve_glob_filter},
    stage_trace::{StageTraceCollector, configured_paths},
};

const DEFAULT_LIMIT: usize = 7;
const RRF_K: f64 = 60.0;
const RECALL_INITIAL_DEPTH: usize = 200;
const RECALL_MAX_DEPTH: usize = 2_000;
const RECALL_GROWTH_FACTOR: usize = 2;
const RECALL_TARGET_FACTOR: usize = 5;
const RECALL_MIN_TARGET_CANDIDATES: usize = 50;

#[derive(Clone, Debug)]
pub(crate) struct SearchPlan<'a> {
    pub kinds: Vec<CollectionKind>,
    pub query_image: Option<&'a ImageContent>,
    pub routes: Vec<SearchRoute>,
    /// Optional pre-fuse query-group IDs aligned with `routes` (preserves group identity under `--fuse`).
    pub route_group_ids: Vec<String>,
    pub fts: Option<FtsConfig>,
    pub limit: Option<usize>,
    pub retain_covered_hits: bool,
    pub trace: bool,
    pub prefer_symbol: bool,
    pub filter: QueryFilter,
}

impl SearchPlan<'_> {
    fn group_selection(&self) -> super::ranking::GroupSelection {
        super::ranking::GroupSelection {
            limit: self.limit.unwrap_or(DEFAULT_LIMIT),
            retain_covered_hits: self.retain_covered_hits,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedSearchRoute {
    pub id: String,
    pub mode: SearchRouteMode,
    pub query: String,
    pub original_group_id: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct SearchEvidence {
    pub fragment: EntityFragment,
    pub path: SearchRouteMode,
    pub route_id: String,
    pub query: String,
    pub original_group_id: Option<String>,
}

impl SearchEvidence {
    #[cfg(test)]
    pub(crate) fn simple(fragment: EntityFragment) -> Self {
        Self {
            fragment,
            path: SearchRouteMode::Fts,
            route_id: "fts".to_owned(),
            query: String::new(),
            original_group_id: None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SearchHit {
    pub entity: IndexedEntity,
    pub file: FileRecord,
    pub evidence: Vec<SearchEvidence>,
    /// Source coordinates of a nested result represented by this hit.
    pub nested_excerpt: Option<ContentRange>,
    /// Shortlisted descendants to reconsider if another group displaces this hit.
    pub covered_hits: Vec<SearchHit>,
    pub rank: usize,
    pub score: f64,
    pub matched_by: MatchedBy,
    pub trace: Option<SearchHitTrace>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SearchPlanResult {
    pub routes: Vec<ResolvedSearchRoute>,
    pub hits: Vec<SearchHit>,
    pub timings: Vec<TimingEntry>,
    pub stage_trace: Option<StageTrace>,
}

#[async_trait]
pub(crate) trait SearchEmbeddingRuntime: Send + Sync {
    fn info(&self) -> &EmbeddingModelInfo;

    async fn embed_queries(&self, queries: &[Vec<Content>]) -> Result<Vec<Vec<f32>>, ModelError>;
}

#[async_trait]
impl SearchEmbeddingRuntime for ModelRuntimeLease {
    fn info(&self) -> &EmbeddingModelInfo {
        self.info()
    }

    async fn embed_queries(&self, queries: &[Vec<Content>]) -> Result<Vec<Vec<f32>>, ModelError> {
        self.embed(
            queries,
            EmbeddingOptions {
                purpose: EmbeddingPurpose::Query,
                ..EmbeddingOptions::default()
            },
            None,
        )
        .await
        .map(|result| result.vectors)
    }
}

pub(crate) struct RequestEmbeddingRuntime<'a> {
    pub model: &'a ModelRuntimeLease,
    pub signal: Option<tokio_util::sync::CancellationToken>,
}

#[async_trait]
impl SearchEmbeddingRuntime for RequestEmbeddingRuntime<'_> {
    fn info(&self) -> &EmbeddingModelInfo {
        self.model.info()
    }

    async fn embed_queries(&self, queries: &[Vec<Content>]) -> Result<Vec<Vec<f32>>, ModelError> {
        self.model
            .embed(
                queries,
                EmbeddingOptions {
                    purpose: EmbeddingPurpose::Query,
                    signal: self.signal.clone(),
                    ..EmbeddingOptions::default()
                },
                None,
            )
            .await
            .map(|result| result.vectors)
    }
}

#[derive(Clone)]
struct RecallRoute {
    route: ResolvedSearchRoute,
    filter: Option<StorageSearchFilter>,
    is_symbol_recall: bool,
}

struct Candidate {
    id: EntityId,
    file_id: FileId,
    sources: HashSet<SearchRouteMode>,
    matched_symbol_recall: bool,
    recall: Vec<SearchRecallTrace>,
    evidence: Vec<InternalEvidence>,
    score: f64,
    rank: usize,
}

struct InternalEvidence {
    hit: StorageSearchHit,
    path: SearchRouteMode,
    route_id: String,
    query: String,
    original_group_id: Option<String>,
    rank: usize,
}

pub(crate) async fn search_workspace_index(
    workspace_root: &Path,
    plan: SearchPlan<'_>,
    storage: &dyn SearchStorage,
    model: Option<&dyn SearchEmbeddingRuntime>,
) -> Result<SearchPlanResult, EngineError> {
    search_with_stage_trace(
        workspace_root,
        plan,
        storage,
        model,
        configured_paths().as_ref(),
    )
    .await
}

#[allow(clippy::too_many_lines)]
async fn search_with_stage_trace(
    workspace_root: &Path,
    plan: SearchPlan<'_>,
    storage: &dyn SearchStorage,
    model: Option<&dyn SearchEmbeddingRuntime>,
    watched: Option<&HashSet<PathBuf>>,
) -> Result<SearchPlanResult, EngineError> {
    let total_started = Instant::now();
    let plan_started = Instant::now();
    let routes = resolve_routes(&plan.routes, &plan.route_group_ids)?;
    validate_modified_range(&plan)?;
    let selection = plan.group_selection();
    let limit = selection.limit;
    let plan_duration = plan_started.elapsed();

    let filter_started = Instant::now();
    let filter = search_plan_to_storage_filter(workspace_root, &plan, storage)?;
    let filter_duration = filter_started.elapsed();
    let has_searchable_files = !plan.kinds.is_empty() && !filter_matches_no_files(filter.as_ref());

    let embedding_started = Instant::now();
    let vectors = if has_searchable_files
        && routes
            .iter()
            .any(|route| route.mode == SearchRouteMode::Vector)
    {
        let model = model.ok_or_else(|| {
            EngineError::unsupported("vector search requires a configured embedding model")
        })?;
        embed_vector_routes(&routes, model, plan.query_image).await?
    } else {
        HashMap::new()
    };
    let embedding_duration = embedding_started.elapsed();

    let mut observation =
        watched.map(|paths| StageTraceCollector::begin(&routes, limit, paths, storage));
    let recall_started = Instant::now();
    let mut candidates = HashMap::new();
    if has_searchable_files && limit > 0 {
        collect_adaptive_recall(
            &routes,
            filter.as_ref(),
            plan.prefer_symbol,
            &plan.kinds,
            &vectors,
            limit,
            storage,
            &mut candidates,
            observation.as_mut(),
        )?;
    }
    let recall_duration = recall_started.elapsed();
    if let Some(observation) = observation.as_mut() {
        observation.merged(
            candidates.len(),
            candidates.values().map(|c| (c.file_id, &c.id)),
        );
    }

    let fusion_started = Instant::now();
    let fused = fuse_candidates(candidates);
    let fusion_duration = fusion_started.elapsed();
    if let Some(observation) = observation.as_mut() {
        observation.fused(
            fused.len(),
            fused.iter().map(|c| (c.file_id, &c.id, c.rank)),
        );
    }

    let load_started = Instant::now();
    // Load past the cutoff so any recalled code definition can fill a visible code position.
    let hits = load_candidates(fused, limit, plan.trace, storage)?;
    // D22: Apply the EXACT same analyzer-aware shared-evidence aggregation used during adaptive
    // recall so spam formulas/proxies sharing a heading/caption cannot flood final top-K either!
    let fts_config = storage.fts_config();
    let hits = aggregate_word_shared_evidence_hits(hits, fts_config.as_ref());
    let load_duration = load_started.elapsed();
    if let Some(observation) = observation.as_mut() {
        observation.loaded(&hits);
    }
    let ranking_started = Instant::now();
    let maximum_rrf = build_recall_routes(&routes, filter.as_ref(), plan.prefer_symbol)
        .iter()
        .map(|_| 1.0 / (RRF_K + 1.0))
        .sum();
    let hits = super::ranking::rank(
        overlap::deduplicate(hits, &routes, plan.fts.as_ref()),
        if plan.query_image.is_some() {
            &[]
        } else {
            &routes
        },
        &plan.filter,
        maximum_rrf,
        selection,
        observation.as_mut(),
    );
    let ranking_duration = ranking_started.elapsed();
    let stage_trace = observation.map(|observation| observation.finish(&hits));

    Ok(SearchPlanResult {
        routes,
        hits,
        stage_trace,
        timings: vec![
            timing("search_plan", plan_duration),
            timing("search_filter", filter_duration),
            timing("query_embedding", embedding_duration),
            timing("recall", recall_duration),
            timing("fusion", fusion_duration),
            timing("load_results", load_duration),
            timing("ranking", ranking_duration),
            timing("search_total", total_started.elapsed()),
        ],
    })
}

fn resolve_routes(
    routes: &[SearchRoute],
    route_group_ids: &[String],
) -> Result<Vec<ResolvedSearchRoute>, EngineError> {
    if routes.is_empty() {
        return Err(EngineError::invalid_argument(
            "search plan requires at least one route",
        ));
    }
    let mut counts = HashMap::<SearchRouteMode, usize>::new();
    routes
        .iter()
        .enumerate()
        .map(|(index, route)| {
            let query = route.query.trim();
            if query.is_empty() {
                return Err(EngineError::invalid_argument(format!(
                    "search route {index} requires a non-empty query"
                )));
            }
            let count = counts.entry(route.mode).or_default();
            *count += 1;
            let base = match route.mode {
                SearchRouteMode::Fts => "fts",
                SearchRouteMode::Vector => "vector",
            };
            Ok(ResolvedSearchRoute {
                id: if *count == 1 {
                    base.to_owned()
                } else {
                    format!("{base}-{count}")
                },
                mode: route.mode,
                query: query.to_owned(),
                original_group_id: route_group_ids.get(index).cloned(),
            })
        })
        .collect()
}

fn validate_modified_range(plan: &SearchPlan<'_>) -> Result<(), EngineError> {
    if plan.filter.modified_after_epoch_ms.is_some_and(|after| {
        plan.filter
            .modified_before_epoch_ms
            .is_some_and(|before| after > before)
    }) {
        Err(EngineError::invalid_argument(
            "modified-after must not be later than modified-before",
        ))
    } else {
        Ok(())
    }
}

struct ModelQueryVector {
    metric: EmbeddingMetric,
    values: Vec<f32>,
}

async fn embed_vector_routes(
    routes: &[ResolvedSearchRoute],
    model: &dyn SearchEmbeddingRuntime,
    image: Option<&ImageContent>,
) -> Result<HashMap<String, ModelQueryVector>, EngineError> {
    let vector_routes = routes
        .iter()
        .filter(|route| route.mode == SearchRouteMode::Vector)
        .collect::<Vec<_>>();
    let maximum = model.info().model().max_batch_size();
    let mut vectors = HashMap::new();
    for batch in vector_routes.chunks(maximum) {
        let queries = batch
            .iter()
            .map(|route| {
                vec![image.map_or_else(
                    || Content::Text(route.query.clone()),
                    |image| Content::Image(image.clone()),
                )]
            })
            .collect::<Vec<_>>();
        let embedded = model
            .embed_queries(&queries)
            .await
            .map_err(ModelError::into_engine_error)?;
        if embedded.len() != batch.len() {
            return Err(EngineError::internal(
                "embedding model returned the wrong number of query vectors",
            ));
        }
        for (route, vector) in batch.iter().zip(embedded) {
            vectors.insert(
                route.id.clone(),
                ModelQueryVector {
                    metric: model.info().metric(),
                    values: vector,
                },
            );
        }
    }
    Ok(vectors)
}

#[allow(clippy::too_many_arguments)]
fn collect_adaptive_recall(
    routes: &[ResolvedSearchRoute],
    filter: Option<&StorageSearchFilter>,
    prefer_symbol: bool,
    kinds: &[CollectionKind],
    vectors: &HashMap<String, ModelQueryVector>,
    limit: usize,
    storage: &dyn SearchStorage,
    candidates: &mut HashMap<EntityId, Candidate>,
    mut observation: Option<&mut StageTraceCollector>,
) -> Result<(), EngineError> {
    let recall_routes = build_recall_routes(routes, filter, prefer_symbol);
    let target = (limit * RECALL_TARGET_FACTOR).max(RECALL_MIN_TARGET_CANDIDATES);
    let mut depth = RECALL_INITIAL_DEPTH;
    // D27: Cache per-FileId Word status across adaptive recall depths via primary-key lookup
    // (never scanning all workspace paths and never decoding non-Word entity payloads!).
    let mut cached_word_files: HashMap<FileId, bool> = HashMap::new();
    loop {
        let mut saturated = false;
        for route in &recall_routes {
            let hits = match route.route.mode {
                SearchRouteMode::Fts => {
                    storage.search_fts(&route.route.query, depth, route.filter.as_ref())?
                }
                SearchRouteMode::Vector => {
                    let vector = vectors
                        .get(&route.route.id)
                        .ok_or_else(|| EngineError::internal("missing vector for recall route"))?;
                    recall_vector(storage, kinds, vector, depth, route.filter.as_ref())?
                }
            };
            saturated |= hits.len() >= depth;
            if let Some(observation) = observation.as_deref_mut() {
                observation.recall(&route.route.id, depth, &hits);
            }
            add_recall_hits(candidates, &hits, route)?;
        }
        if !saturated || depth >= RECALL_MAX_DEPTH {
            return Ok(());
        }
        if candidates.len() >= target
            && effective_candidate_count(
                candidates,
                storage,
                &mut cached_word_files,
                storage.fts_config().as_ref(),
            )? >= target
        {
            return Ok(());
        }
        depth = (depth * RECALL_GROWTH_FACTOR).min(RECALL_MAX_DEPTH);
    }
}

/// Shared-evidence aggregation key for Word media/formula/proxy entities (D22 / T23).
///
/// Only collapses candidates whose ACTUAL active retrieval routes are ALL proven FTS matches on
/// shared section heading or shared caption text (never visual `MediaRef`, never `Vector` or
/// hybrid `Fts+Vector`, never unique `alt_text`/`title`/`formula_linear`/`formula_label`).
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct WordSharedEvidenceKey {
    file_id: FileId,
    section_key: String,
    shared_group: String,
}

#[derive(Clone, Copy, Debug)]
struct ActiveRouteEvidence<'a> {
    mode: SearchRouteMode,
    query: &'a str,
}

#[allow(clippy::too_many_lines)]
fn word_shared_evidence_key(
    entity: &IndexedEntity,
    file: &FileRecord,
    active_routes: &[ActiveRouteEvidence<'_>],
    fts_config: Option<&crate::domain::FtsConfig>,
) -> Option<WordSharedEvidenceKey> {
    use super::word_evidence::{QueryTextMatch, query_may_match_text_under_fts};

    let Some(crate::domain::EntityMetadata::Word(word)) = entity.metadata() else {
        return None;
    };
    if !matches!(
        word.unit_kind,
        crate::domain::WordUnitKind::Media
            | crate::domain::WordUnitKind::Formula
            | crate::domain::WordUnitKind::MediaProxy
    ) {
        return None;
    }
    // Never aggregate without explicit route evidence, or whenever ANY active route is Vector
    // (protects visual image hits, visual formula PNG hits, text vector hits, and hybrid Fts+Vector — D22)!
    if active_routes.is_empty()
        || active_routes
            .iter()
            .any(|route| route.mode != SearchRouteMode::Fts)
    {
        return None;
    }

    let occ = word.attached_media.first().and_then(|attached| {
        file.media_occurrences()
            .iter()
            .find(|o| o.occurrence_id == attached.occurrence_id)
    });
    let attached = word.attached_media.first();

    let shared_caption = occ
        .and_then(|o| o.caption.as_deref())
        .or_else(|| attached.and_then(|m| m.caption.as_deref()))
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Only consider heading/scope fields that `lexical_text()` ACTUALLY indexes into `fts_text`
    // (never treat non-indexed `owner_section_path` alone as a proven FTS match source — D22).
    let mut indexed_heading_parts = Vec::new();
    for val in [&word.heading, &word.scope].into_iter().flatten() {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            indexed_heading_parts.push(trimmed);
        }
    }
    let shared_heading_owned =
        (!indexed_heading_parts.is_empty()).then(|| indexed_heading_parts.join("\n"));
    let shared_heading = shared_heading_owned.as_deref();

    // Without a proven shared caption or indexed shared heading/scope, never fold (no `unit:` fallback!).
    if shared_caption.is_none() && shared_heading.is_none() {
        return None;
    }

    // Collect occurrence-owned unique texts verbatim (preserving exact Unicode case for real
    // analyzer-aware checking under `fts_config` — closes the `École` vs `école` counterexample!).
    let mut own_texts: Vec<String> = Vec::new();
    for unique in [
        occ.and_then(|o| o.alt_text.as_deref()),
        attached.and_then(|m| m.alt_text.as_deref()),
        occ.and_then(|o| o.title.as_deref()),
        attached.and_then(|m| m.title.as_deref()),
        occ.and_then(|o| o.formula_linear.as_deref()),
        attached.and_then(|m| m.formula_linear.as_deref()),
        occ.and_then(|o| o.formula_label.as_deref()),
        attached.and_then(|m| m.formula_label.as_deref()),
    ]
    .into_iter()
    .flatten()
    {
        let trimmed = unique.trim();
        if !trimmed.is_empty() {
            own_texts.push(trimmed.to_owned());
        }
    }
    // Also inspect persisted proxy text on `Content::Text` / `Content::MediaRef`: strip any shared
    // caption/heading text so remaining proxy text (e.g. inline formula linear text) acts as unique evidence.
    let raw_body_text = match entity.content() {
        Content::Text(t) | Content::Code(t) => Some(t.as_str()),
        Content::MediaRef(m) => m.proxy_text.as_deref(),
        Content::Image(_) => None,
    };
    if let Some(body) = raw_body_text {
        let residual = match shared_caption {
            Some(cap) => body.replace(cap, " "),
            None => body.to_owned(),
        };
        let residual = match shared_heading {
            Some(hd) => residual.replace(hd, " "),
            None => residual,
        };
        let trimmed = residual.trim();
        if !trimmed.is_empty() {
            own_texts.push(trimmed.to_owned());
        }
    }

    // Every single FTS route MUST be positively proven under the workspace's actual `FtsConfig`
    // to have ZERO possible match against occurrence-owned unique texts AND a verified full match
    // against the shared caption or indexed shared heading/scope!
    let mut all_matched_caption = shared_caption.is_some();
    let mut all_matched_heading = shared_heading.is_some();
    for route in active_routes {
        if own_texts.iter().any(|own| {
            query_may_match_text_under_fts(own, route.query, fts_config)
                != QueryTextMatch::ProvenNone
        }) {
            return None;
        }
        let matches_caption = shared_caption.is_some_and(|cap| {
            query_may_match_text_under_fts(cap, route.query, fts_config)
                == QueryTextMatch::VerifiedFull
        });
        let matches_heading = shared_heading.is_some_and(|hd| {
            query_may_match_text_under_fts(hd, route.query, fts_config)
                == QueryTextMatch::VerifiedFull
        });
        if !matches_caption && !matches_heading {
            return None;
        }
        all_matched_caption &= matches_caption;
        all_matched_heading &= matches_heading;
    }

    let section_key = occ
        .and_then(|o| o.section_entity_id.clone())
        .or_else(|| word.owner_section_path.clone())
        .or_else(|| shared_heading.map(str::to_owned))
        .unwrap_or_else(|| "file_root".to_owned());

    let shared_group = if all_matched_caption && let Some(cap) = shared_caption {
        format!("caption:{cap}")
    } else if all_matched_heading && let Some(hd) = shared_heading {
        format!("heading:{hd}")
    } else {
        // Mixed routes where one matched caption and another matched heading: scope by both!
        format!(
            "shared:{}|{}",
            shared_heading.unwrap_or(""),
            shared_caption.unwrap_or("")
        )
    };

    Some(WordSharedEvidenceKey {
        file_id: entity.file_id(),
        section_key,
        shared_group,
    })
}

/// Count effective candidates for adaptive recall stopping using proven shared-evidence aggregation (D22 / T23 / D27).
///
/// Only loads dense candidates belonging to `.docx` files (zero extra entity reads for code,
/// Markdown, or PDF workspaces), and collapses ONLY Word media/formula/proxy candidates whose
/// active routes are all proven FTS hits on shared section heading or caption text under the
/// workspace's actual `FtsConfig`.
fn effective_candidate_count(
    candidates: &HashMap<EntityId, Candidate>,
    storage: &dyn SearchStorage,
    cached_word_files: &mut HashMap<FileId, bool>,
    fts_config: Option<&crate::domain::FtsConfig>,
) -> Result<usize, EngineError> {
    let mut per_file_counts: HashMap<FileId, usize> = HashMap::new();
    for candidate in candidates.values() {
        *per_file_counts.entry(candidate.file_id).or_default() += 1;
    }
    // Fast path: when every file contributes at most 1 candidate, no shared-evidence collapse is possible.
    if per_file_counts.values().all(|&count| count <= 1) {
        return Ok(candidates.len());
    }

    // D27: Check only unknown dense `FileId`s via lightweight primary-key lookup (no full-path scan,
    // no entity blob decoding for code, Markdown, or PDF files!).
    let unknown_dense_files: Vec<FileId> = per_file_counts
        .iter()
        .filter(|(fid, count)| **count > 1 && !cached_word_files.contains_key(fid))
        .map(|(fid, _)| *fid)
        .collect();
    if !unknown_dense_files.is_empty() {
        let word_ids = storage.filter_word_file_ids(&unknown_dense_files)?;
        for fid in unknown_dense_files {
            cached_word_files.insert(fid, word_ids.contains(&fid));
        }
    }

    let mut dense_hits = Vec::new();
    let mut dense_ids = Vec::new();
    let mut non_dense_count = 0usize;
    for (id, candidate) in candidates {
        if cached_word_files
            .get(&candidate.file_id)
            .copied()
            .unwrap_or(false)
            && per_file_counts
                .get(&candidate.file_id)
                .copied()
                .unwrap_or(0)
                > 1
            && candidate
                .evidence
                .iter()
                .all(|ev| ev.path == SearchRouteMode::Fts)
        {
            if let Some(first_ev) = candidate.evidence.first() {
                dense_hits.push(first_ev.hit.clone());
                dense_ids.push(id);
            } else {
                non_dense_count += 1;
            }
        } else {
            non_dense_count += 1;
        }
    }
    if dense_hits.is_empty() {
        return Ok(non_dense_count);
    }

    let loaded = storage.load_search_hits(&dense_hits)?;
    let mut seen_shared_groups: HashSet<WordSharedEvidenceKey> = HashSet::new();
    let mut total = non_dense_count;
    for id in dense_ids {
        let Some(candidate) = candidates.get(id) else {
            continue;
        };
        let Some(stored) = loaded.entities.get(id) else {
            total += 1;
            continue;
        };
        let route_refs: Vec<ActiveRouteEvidence<'_>> = candidate
            .evidence
            .iter()
            .map(|ev| ActiveRouteEvidence {
                mode: ev.path,
                query: &ev.query,
            })
            .collect();
        match word_shared_evidence_key(&stored.entity, &stored.file, &route_refs, fts_config) {
            Some(key) => {
                if seen_shared_groups.insert(key) {
                    total += 1;
                }
            }
            None => total += 1,
        }
    }
    Ok(total)
}

/// Apply the exact same [`WordSharedEvidenceKey`] aggregation to loaded fused hits before ranking (D22).
fn aggregate_word_shared_evidence_hits(
    hits: Vec<SearchHit>,
    fts_config: Option<&crate::domain::FtsConfig>,
) -> Vec<SearchHit> {
    let mut out: Vec<SearchHit> = Vec::with_capacity(hits.len());
    let mut group_to_index: HashMap<WordSharedEvidenceKey, usize> = HashMap::new();
    for hit in hits {
        let route_refs: Vec<ActiveRouteEvidence<'_>> = hit
            .evidence
            .iter()
            .map(|ev| ActiveRouteEvidence {
                mode: ev.path,
                query: &ev.query,
            })
            .collect();
        if let Some(key) = word_shared_evidence_key(&hit.entity, &hit.file, &route_refs, fts_config)
        {
            if let Some(&rep_idx) = group_to_index.get(&key) {
                out[rep_idx].covered_hits.push(hit);
                continue;
            }
            group_to_index.insert(key, out.len());
        }
        out.push(hit);
    }
    for (idx, hit) in out.iter_mut().enumerate() {
        hit.rank = idx + 1;
    }
    out
}

/// Only collections sharing an embedding space reach the same vector route.
/// Rank their union before feeding this route into reciprocal rank fusion.
fn recall_vector(
    storage: &dyn SearchStorage,
    kinds: &[CollectionKind],
    query: &ModelQueryVector,
    limit: usize,
    filter: Option<&StorageSearchFilter>,
) -> Result<Vec<StorageSearchHit>, EngineError> {
    if let [kind] = kinds {
        return storage.search_vector(*kind, &query.values, limit, filter);
    }
    let mut hits = Vec::new();
    for &kind in kinds {
        hits.extend(storage.search_vector(kind, &query.values, limit, filter)?);
    }
    hits.sort_by(|left, right| {
        let order = match query.metric {
            EmbeddingMetric::DotProduct => right.score.total_cmp(&left.score),
            EmbeddingMetric::Cosine | EmbeddingMetric::Euclidean => {
                left.score.total_cmp(&right.score)
            }
        };
        order.then_with(|| left.document_id.cmp(&right.document_id))
    });
    hits.truncate(limit);
    Ok(hits)
}

fn build_recall_routes(
    routes: &[ResolvedSearchRoute],
    filter: Option<&StorageSearchFilter>,
    prefer_symbol: bool,
) -> Vec<RecallRoute> {
    let mut output = routes
        .iter()
        .cloned()
        .map(|route| RecallRoute {
            route,
            filter: filter.cloned(),
            is_symbol_recall: false,
        })
        .collect::<Vec<_>>();
    if prefer_symbol {
        for route in routes {
            let symbol_names = extract_symbol_names(&route.query);
            if symbol_names.is_empty() {
                continue;
            }
            let mut symbol_filter = filter.cloned().unwrap_or_default();
            symbol_filter.symbol_names = Some(symbol_names);
            output.push(RecallRoute {
                route: ResolvedSearchRoute {
                    id: format!("{}.prefer-symbol", route.id),
                    mode: SearchRouteMode::Fts,
                    query: route.query.clone(),
                    original_group_id: route.original_group_id.clone(),
                },
                filter: Some(symbol_filter),
                is_symbol_recall: true,
            });
        }
    }
    output
}

fn add_recall_hits(
    candidates: &mut HashMap<EntityId, Candidate>,
    hits: &[StorageSearchHit],
    recall_route: &RecallRoute,
) -> Result<(), EngineError> {
    let route = &recall_route.route;
    // Increasing top-k can change its prefix, including which fragments appear there.
    for (index, hit) in hits.iter().enumerate() {
        let rank = index + 1;
        let candidate = candidates
            .entry(hit.entity_id.clone())
            .or_insert_with(|| Candidate {
                id: hit.entity_id.clone(),
                file_id: hit.file_id,
                sources: HashSet::new(),
                matched_symbol_recall: false,
                recall: Vec::new(),
                evidence: Vec::new(),
                score: 0.0,
                rank: usize::MAX,
            });
        if candidate.file_id != hit.file_id {
            return Err(EngineError::storage_failure(
                "search hits disagree on entity file ownership",
            ));
        }
        candidate.sources.insert(route.mode);
        candidate.matched_symbol_recall |= recall_route.is_symbol_recall;
        if let Some(existing) = candidate.evidence.iter_mut().find(|evidence| {
            evidence.path == route.mode
                && evidence.route_id == route.id
                && evidence.hit.document_id == hit.document_id
        }) {
            if rank < existing.rank {
                existing.hit = hit.clone();
                existing.rank = rank;
            }
        } else {
            candidate.evidence.push(InternalEvidence {
                hit: hit.clone(),
                path: route.mode,
                route_id: route.id.clone(),
                query: route.query.clone(),
                original_group_id: route.original_group_id.clone(),
                rank,
            });
        }
        add_or_update_recall(
            &mut candidate.recall,
            SearchRecallTrace {
                path: route.mode,
                route_id: route.id.clone(),
                query: route.query.clone(),
                found: true,
                rank: Some(rank),
                score: Some(hit.score),
                forced: false,
                reason: None,
            },
        );
    }
    Ok(())
}

fn add_or_update_recall(recall: &mut Vec<SearchRecallTrace>, next: SearchRecallTrace) {
    if let Some(existing) = recall
        .iter_mut()
        .find(|item| item.path == next.path && item.route_id == next.route_id)
    {
        if existing
            .rank
            .is_none_or(|rank| next.rank.is_some_and(|next_rank| next_rank < rank))
        {
            *existing = next;
        }
    } else {
        recall.push(next);
    }
}

fn fuse_candidates(candidates: HashMap<EntityId, Candidate>) -> Vec<Candidate> {
    let mut fused = candidates
        .into_values()
        .map(|mut candidate| {
            candidate.score = candidate
                .recall
                .iter()
                .filter_map(|trace| trace.rank)
                .map(|rank| 1.0 / (RRF_K + rank_as_f64(rank)))
                .sum();
            candidate
        })
        .collect::<Vec<_>>();
    fused.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| right.matched_symbol_recall.cmp(&left.matched_symbol_recall))
            .then_with(|| left.id.as_str().cmp(right.id.as_str()))
    });
    for (index, candidate) in fused.iter_mut().enumerate() {
        candidate.rank = index + 1;
    }
    fused
}

fn load_candidates(
    mut candidates: Vec<Candidate>,
    limit: usize,
    trace: bool,
    storage: &dyn SearchStorage,
) -> Result<Vec<SearchHit>, EngineError> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    // Only code can move up during reranking. Keep the first limit images in fused
    // order so over-recall never fetches hundreds of full-size originals.
    let mut images_left = limit;
    candidates.retain(|candidate| {
        if candidate
            .evidence
            .first()
            .is_none_or(|evidence| evidence.hit.collection != CollectionKind::Image)
        {
            return true;
        }
        if images_left == 0 {
            return false;
        }
        images_left -= 1;
        true
    });
    let mut seen = HashSet::new();
    let hits = candidates
        .iter()
        .flat_map(|candidate| &candidate.evidence)
        .filter(|evidence| seen.insert(evidence.hit.document_id.clone()))
        .map(|evidence| evidence.hit.clone())
        .collect::<Vec<_>>();
    let mut data = storage.load_search_hits(&hits)?;
    let mut loaded = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if let Some(hit) = candidate_to_hit(candidate, limit, trace, &mut data)? {
            loaded.push(hit);
        }
    }
    Ok(loaded)
}

fn candidate_to_hit(
    candidate: Candidate,
    limit: usize,
    trace: bool,
    data: &mut StoredSearchData,
) -> Result<Option<SearchHit>, EngineError> {
    let Some(stored) = data.entities.remove(&candidate.id) else {
        // A file replacement may remove owners after recall has completed.
        return Ok(None);
    };
    if stored.entity.id() != &candidate.id
        || stored.entity.file_id() != candidate.file_id
        || stored.file.id() != candidate.file_id
    {
        return Err(EngineError::storage_failure(
            "loaded search entity has inconsistent ownership",
        ));
    }
    let matched_by = derive_matched_by(&candidate.sources);
    let mut evidence = candidate.evidence;
    evidence.sort_by(|left, right| {
        left.rank
            .cmp(&right.rank)
            .then_with(|| route_mode_order(left.path).cmp(&route_mode_order(right.path)))
            .then_with(|| left.route_id.cmp(&right.route_id))
            .then_with(|| left.hit.document_id.cmp(&right.hit.document_id))
    });
    let mut loaded_evidence = Vec::with_capacity(evidence.len());
    for evidence in evidence {
        let Some(fragment) = data.fragments.get(&evidence.hit.document_id) else {
            continue;
        };
        if fragment.id.as_str() != evidence.hit.document_id
            || !stored
                .entity
                .fragments()
                .iter()
                .any(|owned| owned == fragment)
        {
            return Err(EngineError::storage_failure(
                "loaded search fragment has inconsistent ownership",
            ));
        }
        loaded_evidence.push(SearchEvidence {
            fragment: fragment.clone(),
            path: evidence.path,
            route_id: evidence.route_id,
            query: evidence.query,
            original_group_id: evidence.original_group_id,
        });
    }
    if loaded_evidence.is_empty() {
        return Ok(None);
    }
    Ok(Some(SearchHit {
        entity: stored.entity,
        file: stored.file,
        evidence: loaded_evidence,
        nested_excerpt: None,
        covered_hits: Vec::new(),
        rank: candidate.rank,
        score: candidate.score,
        matched_by,
        trace: trace.then_some(SearchHitTrace {
            recall: candidate.recall,
            ranking: None,
            fusion: SearchFusionTrace {
                rank: candidate.rank,
                score: candidate.score,
                forced: false,
            },
            final_selection: SearchFinalTrace {
                returned_by_limit: candidate.rank <= limit,
                cutoff_rank: limit,
            },
        }),
    }))
}

fn derive_matched_by(sources: &HashSet<SearchRouteMode>) -> MatchedBy {
    match (
        sources.contains(&SearchRouteMode::Fts),
        sources.contains(&SearchRouteMode::Vector),
    ) {
        (true, true) => MatchedBy::FtsAndVector,
        (false, true) => MatchedBy::Vector,
        (true | false, false) => MatchedBy::Fts,
    }
}

fn route_mode_order(mode: SearchRouteMode) -> u8 {
    match mode {
        SearchRouteMode::Fts => 0,
        SearchRouteMode::Vector => 1,
    }
}

fn extract_symbol_names(query: &str) -> Vec<String> {
    const KEYWORDS: &[&str] = &[
        "class",
        "struct",
        "enum",
        "interface",
        "function",
        "method",
        "type",
        "const",
        "let",
        "var",
        "namespace",
        "where",
        "find",
        "explain",
    ];
    let mut names = HashSet::new();
    for token in query.split(|character: char| {
        !(character.is_ascii_alphanumeric() || matches!(character, '_' | ':' | '~'))
    }) {
        let token = token.trim_matches(':');
        if token.is_empty()
            || KEYWORDS.contains(&token.to_ascii_lowercase().as_str())
            || !token.chars().next().is_some_and(|character| {
                character.is_ascii_alphabetic() || matches!(character, '_' | '~')
            })
        {
            continue;
        }
        let parts = token
            .split("::")
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let Some(name) = parts.last() else {
            continue;
        };
        let resolved = if parts.len() >= 2
            && parts[parts.len() - 2]
                .chars()
                .next()
                .is_some_and(|character| {
                    character.is_ascii_uppercase() || matches!(character, '_' | '~')
                }) {
            format!("{}::{name}", parts[parts.len() - 2])
        } else {
            (*name).to_owned()
        };
        names.insert(resolved);
    }
    let mut names = names.into_iter().collect::<Vec<_>>();
    names.sort();
    names
}

fn search_plan_to_storage_filter(
    workspace_root: &Path,
    plan: &SearchPlan<'_>,
    storage: &dyn SearchStorage,
) -> Result<Option<StorageSearchFilter>, EngineError> {
    compile_search_filter(workspace_root, &plan.filter, storage)
}

pub(super) fn compile_search_filter(
    workspace_root: &Path,
    filter: &QueryFilter,
    storage: &dyn SearchStorage,
) -> Result<Option<StorageSearchFilter>, EngineError> {
    let types = crate::file_selection::file_types(&filter.file_types, &filter.excluded_file_types)?;
    let has_types = !filter.file_types.is_empty() || !filter.excluded_file_types.is_empty();
    let format_path = compile_format_filter(filter);
    let push_formats = format_path.is_some() && !storage.has_non_unicode_file_names()?;
    let residual_format = (!push_formats).then_some(format_path.as_ref()).flatten();
    let needs_attributes =
        filter.modified_after_epoch_ms.is_some() || filter.modified_before_epoch_ms.is_some();
    let glob_filter = resolve_glob_filter(
        workspace_root,
        &filter.globs,
        || storage.has_non_unicode_file_names(),
        needs_attributes || has_types || residual_format.is_some(),
        || {
            if needs_attributes {
                Ok(storage
                    .list_file_attributes()?
                    .into_iter()
                    .filter(|file| {
                        matches_file_filters(
                            filter,
                            &types,
                            residual_format,
                            &file.relative_path,
                            file.modified_epoch_ms,
                        )
                    })
                    .map(|file| (file.id, file.relative_path))
                    .collect())
            } else {
                Ok(storage
                    .list_file_paths()?
                    .into_iter()
                    .filter(|(_, path)| {
                        matches_file_filters(filter, &types, residual_format, path, None)
                    })
                    .collect())
            }
        },
    )?;
    let file_ids = glob_filter.file_ids;
    let path = match (glob_filter.path, format_path.filter(|_| push_formats)) {
        (Some(glob), Some(formats)) => Some(all(vec![glob, formats])),
        (glob, formats) => glob.or(formats),
    };
    let symbol_types = (!filter.symbol_types.is_empty()).then(|| filter.symbol_types.clone());
    if file_ids.is_none() && symbol_types.is_none() && path.is_none() {
        Ok(None)
    } else {
        Ok(Some(StorageSearchFilter {
            path,
            file_ids,
            symbol_types,
            ..StorageSearchFilter::default()
        }))
    }
}

pub(super) fn matches_file_filters(
    filter: &QueryFilter,
    types: &ripgrep::ignore::types::Types,
    format: Option<&StoragePathFilter>,
    relative: &Path,
    modified: Option<u64>,
) -> bool {
    !types.matched(relative, false).is_ignore()
        && filter
            .modified_after_epoch_ms
            .is_none_or(|after| modified.is_some_and(|modified| modified >= after))
        && filter
            .modified_before_epoch_ms
            .is_none_or(|before| modified.is_some_and(|modified| modified <= before))
        && format.is_none_or(|predicate| {
            relative
                .file_name()
                .is_some_and(|name| matches_file_name(predicate, name))
        })
}

#[cfg(test)]
fn resolve_filtered_file_ids(
    workspace_root: &Path,
    plan: &SearchPlan<'_>,
    files: &[FileRecord],
) -> Result<Vec<FileId>, EngineError> {
    let matcher = crate::file_selection::GlobMatcher::new(workspace_root, &plan.filter.globs)?;
    let format = compile_format_filter(&plan.filter);
    let types = crate::file_selection::file_types(
        &plan.filter.file_types,
        &plan.filter.excluded_file_types,
    )?;
    Ok(files
        .iter()
        .filter(|file| {
            matcher.matches_path(file.relative_path().as_path())
                && matches_file_filters(
                    &plan.filter,
                    &types,
                    format.as_ref(),
                    file.relative_path().as_path(),
                    file.snapshot().modified_epoch_ms,
                )
        })
        .map(FileRecord::id)
        .collect())
}

fn filter_matches_no_files(filter: Option<&StorageSearchFilter>) -> bool {
    filter.is_some_and(|filter| {
        filter.file_ids.as_ref().is_some_and(Vec::is_empty)
            || filter.path == Some(StoragePathFilter::None)
    })
}

fn rank_as_f64(rank: usize) -> f64 {
    f64::from(u32::try_from(rank).unwrap_or(u32::MAX))
}

fn timing(name: &str, duration: std::time::Duration) -> TimingEntry {
    TimingEntry {
        name: name.to_owned(),
        duration_micros: duration.as_micros().try_into().unwrap_or(u64::MAX),
        count: None,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };

    use async_trait::async_trait;

    use crate::{
        EngineResult,
        domain::{
            ByteRange, CodeMetadata, CollectionKind, Content, ContentKind, Entity, EntityFragment,
            EntityId, EntityMetadata, FileCategory, FileFormat, FileId, FileIndexStatus,
            FileRecord, FileSnapshot, FragmentId, GlobRule, Range, SymbolType, TextRange,
            model::{EmbeddingMetric, EmbeddingModelInfo},
        },
        file_selection::GlobMatcher,
        models::ModelError,
        pipelines::indexed_search::path_filter::compile_path_filter,
        storage::types::{
            StoragePathFilter, StorageSearchFilter, StorageSearchHit, StorageSearchPath,
            StoredEntity, StoredFileAttributes, StoredSearchData,
        },
    };

    use super::{
        MatchedBy, QueryFilter, SearchEmbeddingRuntime, SearchPlan, SearchRoute, SearchRouteMode,
        SearchStorage, search_workspace_index,
    };

    struct FixtureModel {
        info: EmbeddingModelInfo,
        calls: Mutex<Vec<Vec<Content>>>,
    }

    impl FixtureModel {
        fn new() -> Self {
            Self::with_kinds(
                "fixture",
                [ContentKind::Text, ContentKind::Code, ContentKind::Image],
            )
        }

        fn text_only() -> Self {
            Self::with_kinds("prose", [ContentKind::Text, ContentKind::Code])
        }

        fn with_kinds(name: &str, kinds: impl IntoIterator<Item = ContentKind>) -> Self {
            Self {
                info: EmbeddingModelInfo::new(
                    crate::domain::model::ModelInfo::new("local", name, kinds, 8)
                        .expect("valid model metadata"),
                    2,
                    EmbeddingMetric::Cosine,
                    None,
                    None,
                )
                .expect("valid embedding metadata"),
                calls: Mutex::default(),
            }
        }
    }

    #[async_trait]
    impl SearchEmbeddingRuntime for FixtureModel {
        fn info(&self) -> &EmbeddingModelInfo {
            &self.info
        }

        async fn embed_queries(
            &self,
            queries: &[Vec<Content>],
        ) -> Result<Vec<Vec<f32>>, ModelError> {
            self.calls
                .lock()
                .expect("query call mutex")
                .extend_from_slice(queries);
            Ok(queries.iter().map(|_| vec![0.25, 0.75]).collect())
        }
    }

    #[derive(Clone)]
    struct FixtureEntity {
        entity: Entity,
        file: FileRecord,
    }

    struct FixtureStorage {
        paths_only: bool,
        forbid_enumeration: bool,
        fts_config: Option<crate::domain::FtsConfig>,
        files: Vec<FileRecord>,
        entities: HashMap<String, FixtureEntity>,
        fts: HashMap<String, Vec<FixtureHit>>,
        vector: Vec<FixtureHit>,
        reorder_deeper_vector_results: bool,
        filters: Arc<Mutex<Vec<Option<StorageSearchFilter>>>>,
        load_batches: Mutex<Vec<Vec<StorageSearchHit>>>,
    }

    struct FixtureHit {
        hit: StorageSearchHit,
        fragment: EntityFragment,
    }

    impl FixtureStorage {
        fn hits_with_filter(
            &self,
            hits: &[FixtureHit],
            limit: usize,
            filter: Option<&StorageSearchFilter>,
        ) -> Vec<StorageSearchHit> {
            self.filters
                .lock()
                .expect("filter mutex")
                .push(filter.cloned());
            hits.iter()
                .filter(|hit| {
                    filter
                        .and_then(|filter| filter.file_ids.as_ref())
                        .is_none_or(|ids| ids.contains(&hit.hit.file_id))
                })
                .filter(|hit| {
                    filter
                        .and_then(|filter| filter.entity_ids.as_ref())
                        .is_none_or(|ids| ids.contains(&hit.hit.entity_id))
                })
                .filter(|hit| {
                    filter
                        .and_then(|filter| filter.path.as_ref())
                        .is_none_or(|predicate| {
                            self.files
                                .iter()
                                .find(|file| file.id() == hit.hit.file_id)
                                .is_some_and(|file| {
                                    predicate_matches(predicate, file.relative_path().as_path())
                                })
                        })
                })
                .take(limit)
                .map(|hit| hit.hit.clone())
                .collect()
        }
    }

    impl SearchStorage for FixtureStorage {
        fn fts_config(&self) -> Option<crate::domain::FtsConfig> {
            self.fts_config.clone()
        }

        fn indexed_sources(
            &self,
            paths: &HashSet<PathBuf>,
        ) -> EngineResult<Vec<crate::storage::IndexedSourceFile>> {
            Ok(self
                .files
                .iter()
                .filter(|file| paths.contains(file.relative_path().as_path()))
                .map(|file| crate::storage::IndexedSourceFile {
                    id: file.id(),
                    path: file.relative_path().to_path_buf(),
                    entities: self
                        .entities
                        .values()
                        .filter(|stored| stored.file.id() == file.id())
                        .map(|stored| crate::storage::IndexedSourceEntity {
                            id: stored.entity.id().clone(),
                            range: stored.entity.source_range(),
                            source_bytes: stored.entity.source_byte_offsets(),
                            searchable: true,
                        })
                        .collect(),
                })
                .collect())
        }

        fn list_file_attributes(&self) -> EngineResult<Vec<StoredFileAttributes>> {
            assert!(!self.paths_only, "name filters must only read paths");
            assert!(
                !self.forbid_enumeration,
                "pushdown must not enumerate attributes"
            );
            Ok(self.files.iter().map(StoredFileAttributes::from).collect())
        }

        fn list_file_paths(&self) -> EngineResult<Vec<(FileId, PathBuf)>> {
            assert!(!self.forbid_enumeration, "pushdown must not scan paths");
            Ok(self
                .files
                .iter()
                .map(|file| (file.id(), file.relative_path().to_path_buf()))
                .collect())
        }

        fn filter_word_file_ids(&self, file_ids: &[FileId]) -> EngineResult<HashSet<FileId>> {
            let wanted: HashSet<FileId> = file_ids.iter().copied().collect();
            Ok(self
                .files
                .iter()
                .filter(|file| {
                    wanted.contains(&file.id())
                        && crate::domain::is_phase1_supported_docx_path(
                            file.relative_path().as_path(),
                        )
                })
                .map(FileRecord::id)
                .collect())
        }

        fn has_non_unicode_file_names(&self) -> EngineResult<bool> {
            Ok(self.files.iter().any(|file| {
                file.relative_path()
                    .file_name()
                    .is_some_and(|name| name.to_str().is_none())
            }))
        }

        fn load_search_hits(&self, hits: &[StorageSearchHit]) -> EngineResult<StoredSearchData> {
            self.load_batches
                .lock()
                .expect("load batches")
                .push(hits.to_vec());
            let mut data = StoredSearchData::default();
            for hit in hits {
                if let Some(entity) = self.entities.get(hit.entity_id.as_str()) {
                    let mut stored = entity.clone();
                    let mut seen = std::collections::HashSet::new();
                    let fragments = self
                        .fts
                        .values()
                        .flatten()
                        .chain(&self.vector)
                        .filter(|found| found.hit.entity_id == hit.entity_id)
                        .filter(|found| seen.insert(found.hit.document_id.clone()))
                        .map(|found| {
                            EntityFragment::simple(
                                FragmentId::from_string(found.hit.document_id.clone()),
                                Range::Full,
                            )
                        })
                        .collect();
                    stored.entity = Entity::new(
                        stored.entity.id().clone(),
                        stored.entity.file_id(),
                        stored.entity.source_range(),
                        stored.entity.content().clone(),
                        stored.entity.metadata().cloned(),
                        fragments,
                    )?;
                    data.entities.insert(
                        hit.entity_id.clone(),
                        StoredEntity {
                            entity: stored.entity.search_projection(),
                            file: stored.file,
                        },
                    );
                }
                if let Some(found) = self
                    .fts
                    .values()
                    .flatten()
                    .chain(&self.vector)
                    .find(|found| found.hit.document_id == hit.document_id)
                {
                    data.fragments
                        .insert(hit.document_id.clone(), found.fragment.clone());
                }
            }
            Ok(data)
        }

        fn search_fts(
            &self,
            query: &str,
            limit: usize,
            filter: Option<&StorageSearchFilter>,
        ) -> EngineResult<Vec<StorageSearchHit>> {
            Ok(self.hits_with_filter(
                self.fts.get(query).map_or(&[], Vec::as_slice),
                limit,
                filter,
            ))
        }

        fn search_vector(
            &self,
            kind: CollectionKind,
            _vector: &[f32],
            limit: usize,
            filter: Option<&StorageSearchFilter>,
        ) -> EngineResult<Vec<StorageSearchHit>> {
            let mut hits = self.hits_with_filter(&self.vector, usize::MAX, filter);
            hits.retain(|hit| hit.collection == kind);
            hits.truncate(limit);
            if self.reorder_deeper_vector_results && limit > super::RECALL_INITIAL_DEPTH {
                hits.reverse();
            }
            Ok(hits)
        }
    }

    fn routed_workspace(
        root: &Path,
        text: &FixtureModel,
        image: Option<&FixtureModel>,
    ) -> crate::domain::Workspace {
        use crate::domain::{FtsConfig, IndexDescriptor, IndexState, Workspace, WorkspaceLayout};
        let routes = image
            .map(|model| (ContentKind::Image, model.info.clone()))
            .into_iter()
            .collect();
        let descriptor = IndexDescriptor::new(
            FtsConfig::default(),
            std::collections::BTreeMap::new(),
            routes,
            text.info.clone(),
            false,
            crate::domain::ImageIndexing::Auto,
        )
        .expect("routes");
        Workspace::new(
            root,
            WorkspaceLayout::new(root).expect("layout"),
            crate::domain::ScanRules::default(),
            crate::workspace::CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            0,
            0,
            None,
            IndexState::Enabled(Box::new(descriptor)),
        )
        .expect("workspace")
    }

    #[tokio::test]
    async fn invalid_query_image_is_rejected_before_a_waiting_refresh() {
        use crate::api::context::{
            ContextOptions,
            options::{QueryImage, RefreshPolicy},
        };
        let root = tempfile::tempdir().expect("workspace");
        let model = FixtureModel::new();
        let workspace = routed_workspace(root.path(), &model, None);
        crate::workspace::manifest::write_workspace_manifest(
            workspace.layout().manifest_path(),
            &workspace,
        )
        .expect("write manifest");
        let request = ContextOptions {
            root: Some(root.path().into()),
            query_image: Some(QueryImage::Bytes {
                format: FileFormat::Png,
                data: b"broken image".to_vec(),
            }),
            refresh: Some(RefreshPolicy::Wait),
            ..ContextOptions::default()
        };
        let preflight = request
            .clone()
            .prepare_for_refresh()
            .await
            .err()
            .expect("daemon preflight rejects corrupt image");
        let direct = crate::ZvecGrep::new()
            .context(request)
            .await
            .expect_err("direct search rejects corrupt image");
        assert_eq!(preflight.message(), direct.message());
        assert!(!workspace.layout().index_dir().exists());
    }

    fn stored_image(source: FileRecord, data: &[u8]) -> FixtureEntity {
        let content = Content::Image(
            crate::domain::ImageContent::new(data.to_vec(), FileFormat::Png).expect("image"),
        );
        let id = EntityId::new(source.id(), &content, &Range::Full).expect("image id");
        FixtureEntity {
            entity: Entity::new(
                id.clone(),
                source.id(),
                Range::Full,
                content,
                None,
                vec![EntityFragment::simple(FragmentId::new(&id, 0), Range::Full)],
            )
            .expect("image entity"),
            file: source,
        }
    }

    fn image_storage() -> (FixtureStorage, Vec<u8>) {
        let mut storage = pushdown_storage();
        let text = entity(&file(0, "guide.md", 1), "orchard", Content::Text);
        let code = symbol_entity(
            &file(1, "main.rs", 1),
            "fn orchard() {}",
            SymbolType::Function,
            "orchard",
        );
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .expect("encode PNG");
        let data = encoded.into_inner();
        let image = stored_image(file(2, "photo.png", 1), &data);
        storage.fts.insert(
            "orchard".to_owned(),
            vec![hit(&text, 0, StorageSearchPath::Fts, 4.0)],
        );
        for (entry, score) in [(text, 0.3), (code, 0.6), (image, 0.1)] {
            storage
                .vector
                .push(hit(&entry, 0, StorageSearchPath::Vector, score));
            storage.files.push(entry.file.clone());
            storage
                .entities
                .insert(entry.entity.id().as_str().to_owned(), entry);
        }
        (storage, data)
    }

    #[test]
    fn native_collection_coverage_obeys_filters_and_merges_by_metric() {
        use crate::storage::{
            IndexStore,
            types::{IndexedFragment, WorkspaceIndexStorageOptions},
        };
        let (fixture, _) = image_storage();
        for metric in [
            EmbeddingMetric::Cosine,
            EmbeddingMetric::Euclidean,
            EmbeddingMetric::DotProduct,
        ] {
            let dir = tempfile::tempdir().expect("workspace");
            let mut model = FixtureModel::new();
            model.info = EmbeddingModelInfo::new(model.info.model().clone(), 2, metric, None, None)
                .expect("metric");
            let workspace = routed_workspace(dir.path(), &model, Some(&model));
            let targets = workspace
                .index()
                .descriptor()
                .expect("descriptor")
                .content_indexes();
            let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
                fts: crate::domain::FtsConfig::default(),
                graph_enabled: false,
                storage_path: dir.path().join("index"),
                indexes: targets.clone(),
            })
            .expect("real index");
            for source in &fixture.files {
                let owner = &fixture
                    .entities
                    .values()
                    .find(|entry| entry.file.id() == source.id())
                    .expect("entity")
                    .entity;
                assert_eq!(
                    store
                        .resolve_file_ids(&[source.relative_path().to_path_buf()])
                        .expect("id"),
                    [source.id()]
                );
                let entry = IndexedFragment {
                    entity_id: owner.id().clone(),
                    fragment_id: owner.fragments()[0].id.clone(),
                    model: model.info.model().reference(),
                    vector: if matches!(owner.content(), Content::Image(_)) {
                        vec![0.0, 1.0]
                    } else {
                        vec![1.0, 0.0]
                    },
                    fts_text: "orchard".into(),
                };
                store
                    .replace_file(source, std::slice::from_ref(owner), &[entry])
                    .expect("insert");
            }
            let query = super::ModelQueryVector {
                metric,
                values: vec![0.0, 1.0],
            };
            let hits = super::recall_vector(
                &store,
                &[CollectionKind::Text, CollectionKind::Image],
                &query,
                1,
                None,
            )
            .expect("recall");
            assert_eq!(
                hits[0].file_id,
                FileId::new(2),
                "{metric:?} must select the image"
            );
            if metric == EmbeddingMetric::Cosine {
                assert_filtered_coverage(dir.path(), &store, &targets);
            }
            store.close().expect("close");
        }
    }

    fn assert_filtered_coverage(
        root: &Path,
        store: &crate::storage::IndexStore,
        targets: &[crate::domain::ContentIndex],
    ) {
        use crate::{
            api::context::ContextOptions, pipelines::indexed_search::service::populated_targets,
        };
        use std::collections::BTreeSet;
        let coverage = |filter| {
            populated_targets(
                root,
                store,
                &ContextOptions {
                    filter,
                    ..Default::default()
                },
                targets,
                &BTreeSet::new(),
            )
            .expect("coverage")
        };
        let text = BTreeSet::from([CollectionKind::Text]);
        let image = BTreeSet::from([CollectionKind::Image]);
        assert_eq!(
            populated_targets(
                root,
                store,
                &ContextOptions::default(),
                targets,
                &BTreeSet::from([FileId::new(2)]),
            )
            .expect("exclude replaced image"),
            text
        );
        for filter in [
            QueryFilter {
                categories: vec![FileCategory::Code],
                ..Default::default()
            },
            QueryFilter {
                categories: vec![FileCategory::Document],
                ..Default::default()
            },
            QueryFilter {
                symbol_types: vec![SymbolType::Function],
                ..Default::default()
            },
            QueryFilter {
                globs: glob_rules(&["guide.md"]),
                ..Default::default()
            },
        ] {
            assert_eq!(coverage(filter), text);
        }
        assert_eq!(
            coverage(QueryFilter {
                included_formats: vec![FileFormat::Png],
                ..Default::default()
            }),
            image
        );
        assert!(
            coverage(QueryFilter {
                globs: glob_rules(&["missing.txt"]),
                ..Default::default()
            })
            .is_empty()
        );
    }

    async fn search_collections(
        workspace: &crate::domain::Workspace,
        storage: &FixtureStorage,
        options: &crate::api::context::ContextOptions,
        models: &[&dyn SearchEmbeddingRuntime],
    ) -> crate::api::context::ContextResult {
        use crate::pipelines::indexed_search::{context, service};
        let request = context::normalize_context_request(options).expect("valid query");
        let targets = service::query_targets(
            workspace.index().descriptor().expect("index"),
            options,
            request.input(),
        )
        .expect("targets");
        context::context_from_index(
            workspace,
            storage,
            &targets,
            &targets.iter().map(|t| t.kind).collect(),
            models,
            options,
            &request,
        )
        .await
        .expect("indexed search")
    }

    #[tokio::test]
    async fn shared_model_embeds_once_and_pools_vectors_before_hybrid_ranking() {
        use crate::api::context::{ContextOptions, options::QueryImage};
        let dir = tempfile::tempdir().expect("workspace");
        let model = FixtureModel::new();
        let workspace = routed_workspace(dir.path(), &model, Some(&model));
        let (storage, data) = image_storage();
        let mut options = ContextOptions {
            routes: vec![SearchRoute {
                mode: SearchRouteMode::Vector,
                query: "orchard".into(),
            }],
            trace: true,
            limit: Some(1),
            ..Default::default()
        };
        let vector = search_collections(&workspace, &storage, &options, &[&model]).await;
        let groups = vector.diagnostics.index.expect("index").result_groups;
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0].kinds,
            [CollectionKind::Text, CollectionKind::Image]
        );
        assert_eq!(vector.items.len(), 1);
        assert_eq!(vector.items[0].relative_path, Path::new("photo.png"));
        assert_eq!(
            vector.items[0].content,
            format!("[image:png bytes={}]", data.len())
        );
        assert_eq!(model.calls.lock().expect("calls").len(), 1);

        options.query = Some(options.routes.remove(0).query);
        let hybrid = search_collections(&workspace, &storage, &options, &[&model]).await;
        assert_eq!(hybrid.items[0].relative_path, Path::new("guide.md"));
        assert_eq!(hybrid.items[0].matched_by, MatchedBy::FtsAndVector);
        let recall = &hybrid.items[0].trace.as_ref().expect("trace").recall;
        assert_eq!(
            recall
                .iter()
                .find(|e| e.path == SearchRouteMode::Vector)
                .expect("vector evidence")
                .rank,
            Some(2)
        );

        options.query = None;
        options.limit = Some(3);
        options.query_image = Some(QueryImage::Bytes {
            format: FileFormat::Png,
            data: data.clone(),
        });
        let example = search_collections(&workspace, &storage, &options, &[&model]).await;
        assert_eq!(example.items.len(), 3);
        assert!(
            example
                .items
                .iter()
                .all(|item| item.matched_by == MatchedBy::Vector)
        );
        let calls = model.calls.lock().expect("model calls");
        assert_eq!(calls.len(), 3);
        assert!(matches!(&calls[2][..], [Content::Image(image)] if image.data()==data));
    }

    #[tokio::test]
    async fn loads_only_the_requested_images_after_fusion() {
        let (mut storage, data) = image_storage();
        for index in 3..40 {
            let image = stored_image(file(index, &format!("photo{index}.png"), 1), &data);
            storage
                .vector
                .push(hit(&image, 0, StorageSearchPath::Vector, 0.9));
            storage
                .entities
                .insert(image.entity.id().as_str().to_owned(), image);
        }
        let mut plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Vector,
            query: "orchard".into(),
        }]);
        plan.kinds = vec![CollectionKind::Text, CollectionKind::Image];
        plan.limit = Some(1);
        let result = search_workspace_index(
            Path::new("/workspace"),
            plan,
            &storage,
            Some(&FixtureModel::new()),
        )
        .await
        .expect("search");
        assert_eq!(result.hits[0].file.id(), FileId::new(2));
        let batches = storage.load_batches.lock().expect("load batches");
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0].len(),
            3,
            "only one image and both text candidates"
        );
        assert_eq!(batches[0][0].file_id, FileId::new(2));
    }

    #[tokio::test]
    async fn different_models_get_independent_limits_and_compatible_inputs_only() {
        use crate::api::context::{ContextOptions, options::QueryImage};
        let dir = tempfile::tempdir().expect("workspace");
        let text = FixtureModel::text_only();
        let image = FixtureModel::new();
        let workspace = routed_workspace(dir.path(), &text, Some(&image));
        let (storage, data) = image_storage();
        let mut options = ContextOptions {
            query: Some("orchard".into()),
            limit: Some(1),
            ..Default::default()
        };
        let result = search_collections(&workspace, &storage, &options, &[&text, &image]).await;
        let groups = result.diagnostics.index.expect("index").result_groups;
        assert_eq!(groups.len(), 2);
        assert_eq!(result.group_results[0].result_groups, groups);
        assert_eq!(result.items.len(), 2);
        for (i, group) in groups.iter().enumerate() {
            assert_eq!((group.item_start, group.item_count), (i, 1));
            assert_eq!(result.items[i].rank, 1);
        }
        assert_eq!(result.items[0].matched_by, MatchedBy::FtsAndVector);
        assert_eq!(result.items[1].matched_by, MatchedBy::Vector);
        options.target_kinds = vec![CollectionKind::Image];
        let by_text = search_collections(&workspace, &storage, &options, &[&image]).await;
        assert_eq!(by_text.items[0].relative_path, Path::new("photo.png"));
        options.target_kinds.clear();
        options.query = None;
        options.query_image = Some(QueryImage::Bytes {
            format: FileFormat::Png,
            data,
        });
        let by_image = search_collections(&workspace, &storage, &options, &[&image]).await;
        assert_eq!(by_image.items[0].relative_path, Path::new("photo.png"));
        assert_eq!(text.calls.lock().expect("text calls").len(), 1);
        assert_eq!(image.calls.lock().expect("image calls").len(), 3);
    }

    #[test]
    fn image_search_rejects_missing_collections_and_incompatible_routes() {
        use crate::{
            api::context::ContextOptions,
            pipelines::indexed_search::{context::QueryInput, service::query_targets},
        };
        let dir = tempfile::tempdir().expect("workspace");
        let model = FixtureModel::new();
        let options = ContextOptions {
            target_kinds: vec![CollectionKind::Image],
            ..Default::default()
        };
        let workspace = routed_workspace(dir.path(), &FixtureModel::text_only(), None);
        assert!(
            query_targets(
                workspace.index().descriptor().expect("index"),
                &options,
                QueryInput::TextVector
            )
            .is_err()
        );
        let workspace = routed_workspace(dir.path(), &model, Some(&model));
        let index = workspace.index().descriptor().expect("index");
        assert!(!options.can_use_fts_only());
        for target_kinds in [
            vec![CollectionKind::Image],
            vec![CollectionKind::Text, CollectionKind::Image],
        ] {
            let request = ContextOptions {
                target_kinds,
                ..Default::default()
            };
            let error = query_targets(index, &request, QueryInput::Lexical)
                .expect_err("explicit image target requires vectors");
            assert_eq!(error.code(), crate::EngineError::UNSUPPORTED);
            assert!(error.message().contains("vector query"));
            let targets = query_targets(index, &request, QueryInput::TextVector)
                .expect("text vector can search both collections");
            assert_eq!(targets.len(), request.target_kinds.len());
        }
        for target_kinds in [vec![], vec![CollectionKind::Text]] {
            let request = ContextOptions {
                target_kinds,
                ..Default::default()
            };
            let fts = query_targets(index, &request, QueryInput::Lexical).expect("text search");
            assert_eq!(fts.len(), 1);
            assert_eq!(fts[0].kind, CollectionKind::Text);
        }
    }

    #[tokio::test]
    async fn promotes_symbol_definition_before_result_cutoff() {
        let reference_file = file(1, "src/plugin.ts", 100);
        let definition_file = file(2, "src/core.ts", 100);
        let reference = symbol_entity(
            &reference_file,
            "vitest: Vitest",
            SymbolType::Value,
            "vitest",
        );
        let definition = symbol_entity(
            &definition_file,
            "class Vitest {}",
            SymbolType::Class,
            "Vitest",
        );
        let definition_id = definition.entity.id().clone();
        let mut storage = pushdown_storage();
        storage.files = vec![reference_file, definition_file];
        storage.fts.insert(
            "Vitest".to_owned(),
            vec![
                hit(&reference, 0, StorageSearchPath::Fts, 1.0),
                hit(&definition, 0, StorageSearchPath::Fts, 0.9),
            ],
        );
        storage
            .entities
            .insert(reference.entity.id().as_str().to_owned(), reference);
        storage
            .entities
            .insert(definition.entity.id().as_str().to_owned(), definition);
        let mut request = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "Vitest".to_owned(),
        }]);
        request.limit = Some(1);
        let root = tempfile::tempdir().expect("workspace");
        let result = search_workspace_index(root.path(), request, &storage, None)
            .await
            .expect("search");
        assert_eq!(result.hits[0].entity.id(), &definition_id);
    }

    #[tokio::test]
    async fn prefer_symbol_breaks_only_rrf_ties_in_mixed_results() {
        let doc_file = file(1, "guide.md", 100);
        let code_file = file(2, "src/widget.ts", 100);
        let doc = entity(&doc_file, "Widget guide", Content::Text);
        let symbol = symbol_entity(
            &code_file,
            "function loadWidget() {}",
            SymbolType::Function,
            "loadWidget",
        );
        let doc_id = doc.entity.id().clone();
        let symbol_id = symbol.entity.id().clone();
        assert!(doc_id.as_str() < symbol_id.as_str());

        let mut storage = pushdown_storage();
        storage.files = vec![doc_file, code_file];
        storage.vector = vec![hit(&doc, 0, StorageSearchPath::Vector, 0.9)];
        storage.fts.insert(
            "loadWidget".to_owned(),
            vec![hit(&symbol, 0, StorageSearchPath::Fts, 5.0)],
        );
        storage.entities = HashMap::from([
            (doc_id.as_str().to_owned(), doc),
            (symbol_id.as_str().to_owned(), symbol),
        ]);
        let model = FixtureModel::new();
        let vector = SearchRoute {
            mode: SearchRouteMode::Vector,
            query: "loadWidget".to_owned(),
        };
        let fts = SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "loadWidget".to_owned(),
        };
        let guide = SearchRoute {
            mode: SearchRouteMode::Vector,
            query: "widget guide".to_owned(),
        };
        let first = 1.0 / (super::RRF_K + 1.0);
        for (case, routes, prefer_symbol, expected, doc_rrf) in [
            (
                "symbol wins tie",
                vec![vector.clone()],
                true,
                &symbol_id,
                first,
            ),
            (
                "ordinary routes keep ID order",
                vec![vector.clone(), fts],
                false,
                &doc_id,
                first,
            ),
            (
                "higher document RRF wins",
                vec![vector, guide],
                true,
                &doc_id,
                first + first,
            ),
        ] {
            let mut request = plan(routes);
            request.prefer_symbol = prefer_symbol;
            for (limit, trace) in [(1, false), (2, true)] {
                request.limit = Some(limit);
                request.trace = trace;
                let result = search_workspace_index(
                    Path::new("/workspace"),
                    request.clone(),
                    &storage,
                    Some(&model),
                )
                .await
                .expect("mixed search");
                assert_eq!(result.hits.len(), limit, "{case}");
                assert_eq!(result.hits[0].entity.id(), expected, "{case}");
                if trace {
                    for hit in &result.hits {
                        let fusion = &hit.trace.as_ref().expect("hit trace").fusion;
                        let expected_rrf = if hit.entity.id() == &doc_id {
                            doc_rrf
                        } else {
                            first
                        };
                        assert_eq!(fusion.rank, hit.rank, "{case}");
                        assert_eq!(fusion.score.to_bits(), expected_rrf.to_bits(), "{case}");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn fuses_fts_and_vector_routes_with_main_compatible_rrf() {
        let file = file(1, "src/lib.rs", 100);
        let entity_a = entity(&file, "alpha entity", Content::Code);
        let entity_b = entity(&file, "beta entity", Content::Code);
        let a_fts = hit(&entity_a, 0, StorageSearchPath::Fts, 9.0);
        let b_fts = hit(&entity_b, 0, StorageSearchPath::Fts, 8.0);
        let b_vector = hit(&entity_b, 1, StorageSearchPath::Vector, 0.9);
        let a_vector = hit(&entity_a, 1, StorageSearchPath::Vector, 0.8);
        let storage = FixtureStorage {
            paths_only: false,
            forbid_enumeration: false,
            fts_config: None,
            files: vec![file],
            entities: HashMap::from([
                (entity_a.entity.id().as_str().to_owned(), entity_a.clone()),
                (entity_b.entity.id().as_str().to_owned(), entity_b.clone()),
            ]),
            fts: HashMap::from([("alpha".to_owned(), vec![a_fts, b_fts])]),
            vector: vec![b_vector, a_vector],
            reorder_deeper_vector_results: false,
            filters: Arc::new(Mutex::new(Vec::new())),
            load_batches: Mutex::default(),
        };
        let model = FixtureModel::new();

        let result = search_workspace_index(
            Path::new("/workspace"),
            plan(vec![
                SearchRoute {
                    mode: SearchRouteMode::Fts,
                    query: "alpha".to_owned(),
                },
                SearchRoute {
                    mode: SearchRouteMode::Vector,
                    query: "alpha".to_owned(),
                },
            ]),
            &storage,
            Some(&model),
        )
        .await
        .expect("hybrid search");

        assert_eq!(result.hits.len(), 2);
        let mut expected_ids = [entity_a.entity.id(), entity_b.entity.id()];
        expected_ids.sort();
        assert_eq!(result.hits[0].entity.id(), expected_ids[0]);
        assert_eq!(result.hits[1].entity.id(), expected_ids[1]);
        assert!(
            result
                .hits
                .iter()
                .all(|hit| hit.matched_by == MatchedBy::FtsAndVector)
        );
        assert_eq!(result.hits[0].evidence.len(), 2);
        assert_eq!(
            result.hits[0]
                .trace
                .as_ref()
                .map(|trace| trace.recall.len()),
            Some(2)
        );
        assert_eq!(
            model.calls.lock().expect("query calls").as_slice(),
            &[vec![Content::Text("alpha".to_owned())]]
        );
    }

    #[tokio::test]
    async fn overlap_cannot_displace_the_top_result_at_the_cutoff() {
        let guide = file(1, "guide.md", 100);
        let other = file(2, "other.md", 100);
        let metadata = EntityMetadata::Markdown(crate::domain::MarkdownMetadata {
            heading: Some("Guide".into()),
            level: Some(1),
            scope: None,
        });
        let entries = [
            stored_entity(
                &guide,
                0,
                "one needle",
                Content::Text,
                Some(metadata.clone()),
            ),
            entity(&other, "needle", Content::Text),
            stored_entity(
                &guide,
                4,
                "needle and needle",
                Content::Text,
                Some(metadata),
            ),
        ];
        let first = entries[0].entity.id().clone();
        let mut storage = pushdown_storage();
        storage.files = vec![guide, other];
        storage.fts.insert(
            "needle".into(),
            entries
                .iter()
                .map(|e| hit(e, 0, StorageSearchPath::Fts, 1.0))
                .collect(),
        );
        storage.entities = entries
            .into_iter()
            .map(|e| (e.entity.id().as_str().to_owned(), e))
            .collect();
        for limit in [1, 3] {
            let mut request = plan(vec![SearchRoute {
                mode: SearchRouteMode::Fts,
                query: "needle".into(),
            }]);
            request.limit = Some(limit);
            let result = search_workspace_index(Path::new("/workspace"), request, &storage, None)
                .await
                .expect("ranked documents");
            assert_eq!(result.hits[0].entity.id(), &first);
            assert_eq!(result.hits.len(), limit);
        }
    }

    fn mixed_stage_fixture() -> (FixtureStorage, EntityId, EntityId) {
        let first = file(1, "src/a.rs", 100);
        let second = file(2, "src/needle.rs", 100);
        let guide = file(3, "guide.md", 100);
        let entries = [
            entity(&guide, "guide", Content::Text),
            entity(&first, "first", Content::Code),
            entity(&first, "second", Content::Code),
            entity(&second, "third", Content::Code),
        ];
        let doc_id = entries[0].entity.id().clone();
        let code_id = entries[3].entity.id().clone();
        let mut storage = pushdown_storage();
        storage.files = vec![first, second, guide];
        storage.fts.insert(
            "Needle".to_owned(),
            entries
                .iter()
                .map(|entry| hit(entry, 0, StorageSearchPath::Fts, 1.0))
                .collect(),
        );
        storage.vector = entries
            .iter()
            .rev()
            .map(|entry| hit(entry, 0, StorageSearchPath::Vector, 1.0))
            .collect();
        storage.entities = entries
            .into_iter()
            .map(|entry| (entry.entity.id().as_str().to_owned(), entry))
            .collect();
        (storage, doc_id, code_id)
    }

    #[tokio::test]
    async fn stage_observation_preserves_results_with_arbitrary_limits_and_routes() {
        let (storage, doc_id, code_id) = mixed_stage_fixture();
        let paths = ["guide.md", "missing.rs", "src/a.rs", "src/needle.rs"];
        let watched = paths.map(PathBuf::from).into();
        let model = FixtureModel::new();
        for modes in [
            vec![SearchRouteMode::Fts],
            vec![SearchRouteMode::Vector],
            vec![SearchRouteMode::Fts, SearchRouteMode::Vector],
            vec![SearchRouteMode::Fts, SearchRouteMode::Fts],
        ] {
            for (limit, prefer_symbol) in [(1, false), (2, false), (2, true)] {
                let mut request = plan(
                    modes
                        .iter()
                        .map(|mode| SearchRoute {
                            mode: *mode,
                            query: "Needle".to_owned(),
                        })
                        .collect(),
                );
                request.limit = Some(limit);
                request.prefer_symbol = prefer_symbol;
                let off = super::search_with_stage_trace(
                    Path::new("/workspace"),
                    request.clone(),
                    &storage,
                    Some(&model),
                    None,
                )
                .await
                .expect("ordinary search");
                let on = super::search_with_stage_trace(
                    Path::new("/workspace"),
                    request,
                    &storage,
                    Some(&model),
                    Some(&watched),
                )
                .await
                .expect("observed search");
                let results = |result: &super::SearchPlanResult| {
                    result.hits.iter().map(|hit| serde_json::json!({
                    "id": hit.entity.id().as_str(), "rank": hit.rank, "score": hit.score,
                    "matched_by": hit.matched_by, "trace": hit.trace,
                })).collect::<Vec<_>>()
                };
                assert_eq!(results(&off), results(&on));
                assert!(off.stage_trace.is_none());
                let trace = on.stage_trace.expect("capture");
                assert_eq!(trace.limit, limit);
                assert_eq!(trace.watched_paths, paths);
                assert!(trace.index_observed);
                assert_eq!(trace.sizes.selected, limit);
                assert_eq!(trace.sizes.loaded, 4);
                assert_eq!(trace.files.len(), 3);
                let mut static_ranks: Vec<_> = trace
                    .files
                    .values()
                    .flat_map(|file| file.values())
                    .filter_map(|entry| entry.stages.static_rank)
                    .collect();
                static_ranks.sort_unstable();
                assert_eq!(static_ranks, [1, 2, 3, 4]);
                let doc = &trace.files["guide.md"][doc_id.as_str()].stages;
                assert_eq!(doc.static_rank, doc.loaded_rrf_rank);
                assert_eq!(
                    doc.final_rank,
                    doc.loaded_rrf_rank.filter(|&rank| rank <= limit)
                );
                if modes == [SearchRouteMode::Fts] && !prefer_symbol {
                    let code = &trace.files["src/needle.rs"][code_id.as_str()].stages;
                    assert_eq!(code.loaded_rrf_rank, Some(4));
                    assert_eq!(code.static_rank, Some(if limit == 1 { 4 } else { 2 }));
                    assert_eq!(code.final_rank, (limit == 2).then_some(2));
                }
                assert!(
                    trace
                        .routes
                        .values()
                        .all(|route| !route.attempts.is_empty())
                );
                let encoded = serde_json::to_value(&trace).expect("encode trace");
                assert!(encoded.get("id").is_none());
                assert_eq!(
                    serde_json::from_value::<crate::api::context::stage_trace::StageTrace>(encoded)
                        .expect("roundtrip"),
                    trace
                );
            }
        }
    }

    #[test]
    fn keeps_best_recall_evidence_separate_for_each_route() {
        let owner = entity(&file(1, "src/lib.rs", 100), "source", Content::Code);
        let first = hit(&owner, 0, StorageSearchPath::Fts, 3.0).hit;
        let later = hit(&owner, 1, StorageSearchPath::Fts, 2.0).hit;
        let improved = hit(&owner, 1, StorageSearchPath::Fts, 4.0).hit;
        let route = |id: &str, query: &str| super::RecallRoute {
            route: super::ResolvedSearchRoute {
                id: id.to_owned(),
                mode: SearchRouteMode::Fts,
                query: query.to_owned(),
                original_group_id: None,
            },
            filter: None,
            is_symbol_recall: false,
        };
        let first_route = route("first", "first query");
        let mut candidates = HashMap::new();
        for hits in [
            [first.clone(), later.clone()],
            [improved.clone(), first.clone()],
            [first, later],
        ] {
            super::add_recall_hits(&mut candidates, &hits, &first_route).expect("recall round");
        }
        let other_route = route("second", "second query");
        super::add_recall_hits(
            &mut candidates,
            std::slice::from_ref(&improved),
            &other_route,
        )
        .expect("independent route");

        let candidate = &candidates[owner.entity.id()];
        assert_eq!(candidate.evidence.len(), 3);
        let evidence = candidate
            .evidence
            .iter()
            .filter(|evidence| evidence.hit.document_id == improved.document_id)
            .collect::<Vec<_>>();
        assert_eq!(evidence.len(), 2);
        assert_ne!(evidence[0].route_id, evidence[1].route_id);
        for evidence in evidence {
            assert_eq!(evidence.rank, 1);
            assert!((evidence.hit.score - improved.score).abs() < f64::EPSILON);
        }
        assert_eq!(candidate.recall.len(), 2);
    }

    #[tokio::test]
    async fn loads_reordered_recall_candidates_once_before_rule_ranking() {
        let source = file(1, "src/lib.rs", 100);
        let selected = entity(&source, "selected source", Content::Code);
        let discarded = entity(&source, "discarded source", Content::Code);
        let discarded_id = discarded.entity.id().clone();
        let mut vector = (0..205)
            .map(|index| hit(&selected, index, StorageSearchPath::Vector, 1.0))
            .collect::<Vec<_>>();
        vector.push(hit(&discarded, 0, StorageSearchPath::Vector, 1.0));
        let mut storage = pushdown_storage();
        storage.files.push(source.clone());
        storage
            .entities
            .insert(selected.entity.id().as_str().to_owned(), selected.clone());
        storage
            .entities
            .insert(discarded.entity.id().as_str().to_owned(), discarded);
        storage.fts.insert(
            "query".to_owned(),
            vec![hit(&selected, 0, StorageSearchPath::Fts, 1.0)],
        );
        storage.vector = vector;
        storage.reorder_deeper_vector_results = true;
        let mut plan = plan(vec![
            SearchRoute {
                mode: SearchRouteMode::Fts,
                query: "query".to_owned(),
            },
            SearchRoute {
                mode: SearchRouteMode::Vector,
                query: "query".to_owned(),
            },
        ]);
        plan.limit = Some(1);
        plan.filter.excluded_formats = vec![FileFormat::Jpeg];

        let result = search_workspace_index(
            Path::new("/workspace"),
            plan,
            &storage,
            Some(&FixtureModel::new()),
        )
        .await
        .expect("search");

        assert_eq!(result.hits.len(), 1);
        let selected_hit = &result.hits[0];
        assert_eq!(selected_hit.entity.id(), selected.entity.id());
        assert_eq!(
            selected_hit
                .evidence
                .iter()
                .map(|evidence| &evidence.fragment.id)
                .collect::<HashSet<_>>()
                .len(),
            205,
            "deeper top-k must retain fragments that enter the old prefix",
        );
        assert_eq!(selected_hit.evidence.len(), 206);
        assert_eq!(
            selected_hit.evidence[0].fragment.id,
            FragmentId::new(selected.entity.id(), 0)
        );
        assert_eq!(
            selected_hit
                .evidence
                .iter()
                .filter(|evidence| evidence.fragment.id == FragmentId::new(selected.entity.id(), 0))
                .count(),
            2,
            "the same fragment remains evidence for both routes",
        );
        let trace = selected_hit.trace.as_ref().expect("trace");
        assert_eq!(trace.recall.len(), 2);
        assert!(trace.recall.iter().all(|recall| recall.rank == Some(1)));
        let batches = storage.load_batches.lock().expect("load batches");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 206);
        assert_eq!(
            batches[0]
                .iter()
                .filter(|hit| &hit.entity_id == selected.entity.id())
                .count(),
            205
        );
        assert!(batches[0].iter().any(|hit| hit.entity_id == discarded_id));
        assert_eq!(storage.filters.lock().expect("filters").len(), 4);
    }

    #[tokio::test]
    async fn fills_missing_fusion_positions_with_loaded_documents() {
        let file = file(1, "tests/guide.md", 100);
        let removed = entity(&file, "removed section", Content::Text);
        let guide = entity(&file, "guide section", Content::Text);
        let mut storage = pushdown_storage();
        storage.fts.insert(
            "guide".into(),
            vec![
                hit(&removed, 0, StorageSearchPath::Fts, 2.0),
                hit(&guide, 0, StorageSearchPath::Fts, 1.0),
            ],
        );
        storage
            .entities
            .insert(guide.entity.id().as_str().into(), guide);
        let mut request = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "guide".into(),
        }]);
        request.limit = Some(1);
        let result = search_workspace_index(Path::new("/workspace"), request, &storage, None)
            .await
            .expect("search");
        let [hit] = result.hits.as_slice() else {
            panic!("expected the surviving document");
        };
        let trace = hit.trace.as_ref().expect("trace");
        assert_eq!((hit.rank, trace.fusion.rank), (1, 2));
        assert_eq!(hit.score.to_bits(), trace.fusion.score.to_bits());
        assert!(trace.ranking.is_none());
        assert!(trace.final_selection.returned_by_limit);
        assert_eq!(trace.final_selection.cutoff_rank, 1);
    }

    #[tokio::test]
    async fn skips_missing_entities_but_rejects_mismatched_fragment_ownership() {
        let source = file(1, "src/lib.rs", 100);
        let stored = entity(&source, "source", Content::Code);
        for missing in [true, false] {
            let mut storage = pushdown_storage();
            let mut recalled = hit(&stored, 0, StorageSearchPath::Fts, 1.0);
            if !missing {
                storage
                    .entities
                    .insert(stored.entity.id().as_str().to_owned(), stored.clone());
                recalled.fragment.range =
                    Range::Byte(ByteRange::new(1, 3).expect("ordered byte offsets"));
            }
            storage.fts.insert("query".to_owned(), vec![recalled]);
            let plan = plan(vec![SearchRoute {
                mode: SearchRouteMode::Fts,
                query: "query".to_owned(),
            }]);
            let result =
                search_workspace_index(Path::new("/workspace"), plan, &storage, None).await;
            if missing {
                assert!(result.expect("interrupted replacement").hits.is_empty());
            } else {
                assert!(
                    result
                        .expect_err("invalid ownership")
                        .to_string()
                        .contains("inconsistent ownership")
                );
            }
        }
    }

    #[test]
    fn skips_missing_fragments_without_discarding_other_evidence() {
        let source = file(1, "src/lib.rs", 100);
        let stored = entity(&source, "source", Content::Code);
        let retained = hit(&stored, 0, StorageSearchPath::Fts, 2.0);
        let removed = hit(&stored, 1, StorageSearchPath::Fts, 1.0);
        for keep_fragment in [false, true] {
            let mut data = StoredSearchData::default();
            data.entities.insert(
                stored.entity.id().clone(),
                StoredEntity {
                    entity: stored.entity.search_projection(),
                    file: stored.file.clone(),
                },
            );
            if keep_fragment {
                data.fragments
                    .insert(retained.hit.document_id.clone(), retained.fragment.clone());
            }
            let candidate = super::Candidate {
                id: stored.entity.id().clone(),
                file_id: source.id(),
                sources: std::collections::HashSet::from([SearchRouteMode::Fts]),
                matched_symbol_recall: false,
                recall: Vec::new(),
                evidence: [&retained, &removed]
                    .into_iter()
                    .enumerate()
                    .map(|(rank, hit)| super::InternalEvidence {
                        hit: hit.hit.clone(),
                        path: SearchRouteMode::Fts,
                        route_id: "fts".to_owned(),
                        query: String::new(),
                        original_group_id: None,
                        rank: rank + 1,
                    })
                    .collect(),
                score: 1.0,
                rank: 1,
            };
            let result =
                super::candidate_to_hit(candidate, 1, false, &mut data).expect("partial load");
            if keep_fragment {
                let result = result.expect("surviving evidence");
                assert_eq!(result.evidence.len(), 1);
                assert_eq!(result.evidence[0].fragment.id, retained.fragment.id);
            } else {
                assert!(result.is_none());
            }
        }
    }

    #[tokio::test]
    async fn pushes_file_and_symbol_filters_into_storage() {
        let source = file(1, "src/service.rs", 200);
        let docs = file(2, "docs/service.md", 200);
        let source_entity = entity(&source, "Service implementation", Content::Code);
        let docs_entity = entity(&docs, "Service documentation", Content::Text);
        let filters = Arc::new(Mutex::new(Vec::new()));
        let storage = FixtureStorage {
            paths_only: false,
            forbid_enumeration: false,
            fts_config: None,
            files: vec![source.clone(), docs.clone()],
            entities: HashMap::from([
                (
                    source_entity.entity.id().as_str().to_owned(),
                    source_entity.clone(),
                ),
                (
                    docs_entity.entity.id().as_str().to_owned(),
                    docs_entity.clone(),
                ),
            ]),
            fts: HashMap::from([(
                "Service".to_owned(),
                vec![
                    hit(&source_entity, 0, StorageSearchPath::Fts, 2.0),
                    hit(&docs_entity, 0, StorageSearchPath::Fts, 1.0),
                ],
            )]),
            vector: Vec::new(),
            reorder_deeper_vector_results: false,
            filters: Arc::clone(&filters),
            load_batches: Mutex::default(),
        };
        let mut plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "Service".to_owned(),
        }]);
        plan.filter.globs = glob_rules(&["src/**"]);
        plan.filter.included_formats = vec![FileFormat::Rust];
        plan.prefer_symbol = true;

        let result = search_workspace_index(Path::new("/workspace"), plan, &storage, None)
            .await
            .expect("filtered search");

        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].file.id(), source.id());
        let filters = filters.lock().expect("captured filters");
        assert!(
            filters
                .iter()
                .flatten()
                .all(|filter| selected_file_ids(&storage, filter) == [source.id()])
        );
        assert!(filters.iter().flatten().any(|filter| {
            filter
                .symbol_names
                .as_ref()
                .is_some_and(|names| names.contains(&"Service".to_owned()))
        }));
    }

    #[test]
    fn resolves_globs_relative_to_the_current_workspace_root() {
        let source = file(1, "src/service.rs", 200);
        let files = [source.clone()];
        let mut plan = plan(Vec::new());
        plan.filter.globs = glob_rules(&["/src/**/*.rs"]);
        for root in ["/original/workspace", "/moved/workspace"] {
            assert_eq!(
                super::resolve_filtered_file_ids(Path::new(root), &plan, &files)
                    .expect("relative glob"),
                [source.id()]
            );
        }
        plan.filter.globs.push(GlobRule {
            pattern: "!src/**".into(),
            case_insensitive: false,
        });
        assert!(
            super::resolve_filtered_file_ids(Path::new("/moved/workspace"), &plan, &files)
                .expect("excluded directory")
                .is_empty()
        );
    }

    fn selected_file_ids(storage: &FixtureStorage, filter: &StorageSearchFilter) -> Vec<FileId> {
        storage
            .files
            .iter()
            .filter(|file| {
                filter
                    .file_ids
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&file.id()))
                    && filter.path.as_ref().is_none_or(|predicate| {
                        predicate_matches(predicate, file.relative_path().as_path())
                    })
            })
            .map(FileRecord::id)
            .collect()
    }

    fn pushdown_storage() -> FixtureStorage {
        FixtureStorage {
            paths_only: false,
            forbid_enumeration: true,
            fts_config: None,
            files: Vec::new(),
            entities: HashMap::new(),
            fts: HashMap::new(),
            vector: Vec::new(),
            reorder_deeper_vector_results: false,
            filters: Arc::default(),
            load_batches: Mutex::default(),
        }
    }

    #[test]
    fn ripgrep_types_intersect_globs_and_use_the_path_projection() {
        let mut storage = pushdown_storage();
        storage.forbid_enumeration = false;
        storage.paths_only = true;
        storage.files = vec![
            file(1, "src/a.h", 1),
            file(2, "src/b.hpp", 1),
            file(3, "src/c.cpp", 1),
            file(4, "other.h", 1),
        ];
        let mut plan = plan(Vec::new());
        plan.filter.file_types = vec!["h".into()];
        plan.filter.globs = glob_rules(&["src/**"]);
        let filter = super::search_plan_to_storage_filter(Path::new("/workspace"), &plan, &storage)
            .expect("types")
            .expect("filter");
        assert_eq!(
            selected_file_ids(&storage, &filter),
            vec![storage.files[0].id(), storage.files[1].id()]
        );
        plan.filter.excluded_file_types = vec!["h".into()];
        let filter = super::search_plan_to_storage_filter(Path::new("/workspace"), &plan, &storage)
            .expect("types")
            .expect("filter");
        assert!(selected_file_ids(&storage, &filter).is_empty());
        plan.filter.file_types = vec!["nonexistent-type".into()];
        assert!(
            super::search_plan_to_storage_filter(Path::new("/workspace"), &plan, &storage).is_err()
        );
    }

    #[test]
    fn complex_globs_only_read_the_path_projection() {
        let mut storage = pushdown_storage();
        storage.forbid_enumeration = false;
        storage.paths_only = true;
        storage.files = vec![
            file(1, "src/engine/tests/a.rs", 10),
            file(2, "src/engine/internal/tests/b.rs", 10),
            file(3, "src/other/tests/a.md", 10),
        ];
        let mut plan = plan(Vec::new());
        plan.filter.globs = glob_rules(&["src/*/tests/*.rs"]);
        let filter = super::search_plan_to_storage_filter(Path::new("/workspace"), &plan, &storage)
            .expect("path filter")
            .expect("filter present");
        assert_eq!(filter.file_ids, Some(vec![storage.files[0].id()]));
    }

    #[test]
    fn format_filters_push_down_without_enumerating_files() {
        let storage = pushdown_storage();
        for query in [
            QueryFilter {
                included_formats: vec![FileFormat::Rust],
                ..Default::default()
            },
            QueryFilter {
                included_formats: vec![FileFormat::Jpeg],
                ..Default::default()
            },
            QueryFilter {
                excluded_formats: vec![FileFormat::Rust],
                ..Default::default()
            },
            QueryFilter {
                categories: vec![FileCategory::Code],
                excluded_categories: vec![FileCategory::Document],
                ..Default::default()
            },
            QueryFilter {
                included_formats: vec![FileFormat::Unknown],
                ..Default::default()
            },
        ] {
            let mut plan = plan(Vec::new());
            plan.filter = query;
            let filter =
                super::search_plan_to_storage_filter(Path::new("/missing"), &plan, &storage)
                    .expect("pushdown")
                    .expect("filter");
            assert!(filter.path.is_some());
            assert!(filter.file_ids.is_none());
        }
    }

    #[test]
    fn excluded_formats_are_pushed_with_directory_globs() {
        let storage = pushdown_storage();
        let mut plan = plan(Vec::new());
        plan.filter.globs = glob_rules(&["src/**"]);
        plan.filter.excluded_formats = vec![FileFormat::Rust];
        let filter = super::search_plan_to_storage_filter(Path::new("/missing"), &plan, &storage)
            .expect("format exclusion is passed to storage")
            .expect("filter");
        assert!(filter.file_ids.is_none());
        let predicate = filter.path.expect("combined path predicate");
        for (path, expected) in [
            ("src/main.rs", false),
            ("src/main.ts", true),
            ("docs/readme.md", false),
            ("src/.rs", true),
        ] {
            assert_eq!(
                predicate_matches(&predicate, Path::new(path)),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn format_pushdown_composes_with_glob_and_time_fallbacks() {
        let mut storage = pushdown_storage();
        let mut plan = plan(Vec::new());
        plan.filter.included_formats = vec![FileFormat::Rust];
        plan.filter.globs = glob_rules(&["src/**"]);
        let filter = super::search_plan_to_storage_filter(Path::new("/missing"), &plan, &storage)
            .expect("pushdown")
            .expect("filter");
        assert!(filter.file_ids.is_none());
        let predicate = filter.path.expect("combined path predicate");
        assert!(predicate_matches(&predicate, Path::new("src/main.rs")));
        assert!(!predicate_matches(&predicate, Path::new("src/main.RS")));
        assert!(!predicate_matches(&predicate, Path::new("tests/main.rs")));

        // Time filtering enumerates attributes while format filtering remains pushed down.
        storage.forbid_enumeration = false;
        storage.files = vec![
            file(1, "src/main.rs", 10),
            file(2, "src/other.rs", 20),
            file(3, "src/main.RS", 20),
        ];
        plan.filter.modified_after_epoch_ms = Some(20);
        let filter = super::search_plan_to_storage_filter(Path::new("/missing"), &plan, &storage)
            .expect("fallback")
            .expect("filter");
        assert_eq!(filter.file_ids, Some(vec![FileId::new(2), FileId::new(3)]));
        assert_eq!(selected_file_ids(&storage, &filter), vec![FileId::new(2)]);
    }

    #[test]
    fn formats_and_categories_use_stored_names_with_any_exclusion_taking_precedence() {
        let mut storage = pushdown_storage();
        storage.forbid_enumeration = false;
        storage.paths_only = true;
        storage.files = vec![
            file(1, "src/header.h", 10),
            file(2, "src/page.html", 20),
            file(3, "src/data.json", 30),
            file(4, "src/readme.md", 40),
            file(5, "src/source.RS", 50),
        ];
        let mut plan = plan(Vec::new());
        plan.filter.included_formats = vec![
            FileFormat::Cpp,
            FileFormat::Html,
            FileFormat::Json,
            FileFormat::Rust,
        ];
        plan.filter.categories = vec![FileCategory::Code, FileCategory::Data];
        plan.filter.excluded_categories = vec![FileCategory::Document];
        plan.filter.excluded_formats = vec![FileFormat::C];
        // Only catalog-registered spellings match, without source I/O.
        let filter = super::search_plan_to_storage_filter(
            Path::new("/nonexistent/workspace"),
            &plan,
            &storage,
        )
        .expect("stored names")
        .expect("filter");
        assert_eq!(selected_file_ids(&storage, &filter), vec![FileId::new(3)]);

        let categories = QueryFilter {
            categories: vec![FileCategory::Code],
            excluded_categories: vec![FileCategory::Document],
            ..Default::default()
        };
        let predicate = super::compile_format_filter(&categories).expect("category filter");
        assert!(predicate_matches(&predicate, Path::new("main.rs")));
        assert!(!predicate_matches(&predicate, Path::new("page.html")));
        assert!(!predicate_matches(&predicate, Path::new("readme.md")));
    }

    #[test]
    fn name_filters_preserve_special_names_and_multiple_formats_without_content_detection() {
        let root = tempfile::tempdir().expect("source root");
        std::fs::write(
            root.path().join("script"),
            "#!/usr/bin/env python3\nprint(1)\n",
        )
        .expect("extensionless Python source");
        let mut storage = pushdown_storage();
        storage.forbid_enumeration = false;
        storage.paths_only = true;
        storage.files = vec![
            file(1, "CMakeLists.txt", 0),
            file(2, "tsconfig.json", 0),
            file(3, "header.h", 0),
            file(4, "plain.txt", 0),
            file(5, "script", 0),
            file(6, "module.d.ts", 0),
        ];
        // Apart from script, these files need not exist. Format aliases, exact names,
        // longest extensions and exclusions are all evaluated against the stored name.
        for (format, expected) in [
            (FileFormat::Cmake, vec![1]),
            (FileFormat::Json, vec![2]),
            (FileFormat::TypeScript, vec![2, 6]),
            (FileFormat::C, vec![3]),
            (FileFormat::Cpp, vec![3]),
            (FileFormat::Text, vec![4]),
            (FileFormat::Unknown, vec![5]),
            (FileFormat::Python, vec![]),
        ] {
            let mut plan = plan(Vec::new());
            plan.filter.included_formats = vec![format];
            let selected = super::search_plan_to_storage_filter(root.path(), &plan, &storage)
                .expect("name filter")
                .expect("filter");
            assert_eq!(
                selected_file_ids(&storage, &selected),
                expected.into_iter().map(FileId::new).collect::<Vec<_>>(),
                "{format:?}"
            );
        }
        let mut plan = plan(Vec::new());
        plan.filter.included_formats = vec![FileFormat::Json];
        plan.filter.categories = vec![FileCategory::Code];
        let selected = super::search_plan_to_storage_filter(root.path(), &plan, &storage)
            .expect("overlapping formats")
            .expect("filter");
        assert_eq!(selected_file_ids(&storage, &selected), vec![FileId::new(2)]);
        plan.filter.excluded_formats = vec![FileFormat::TypeScript];
        let excluded = super::search_plan_to_storage_filter(root.path(), &plan, &storage)
            .expect("format exclusion")
            .expect("filter");
        assert!(selected_file_ids(&storage, &excluded).is_empty());
    }

    #[test]
    fn modification_time_filters_use_light_attributes_and_exclude_unknown_times() {
        let mut storage = pushdown_storage();
        storage.forbid_enumeration = false;
        storage.files = vec![
            file(1, "old.rs", 0),
            file(2, "new.rs", 20),
            file(3, "unknown.rs", 30),
        ];
        let snapshot = FileSnapshot {
            modified_epoch_ms: None,
            ..storage.files[2].snapshot().clone()
        };
        storage.files[2]
            .set_snapshot(snapshot)
            .expect("unknown modification time");
        let mut plan = plan(Vec::new());
        plan.filter.modified_after_epoch_ms = Some(0);
        plan.filter.modified_before_epoch_ms = Some(20);
        let filter = super::search_plan_to_storage_filter(
            Path::new("/nonexistent/workspace"),
            &plan,
            &storage,
        )
        .expect("light time projection")
        .expect("filter");
        assert_eq!(filter.file_ids, Some(vec![FileId::new(1), FileId::new(2)]));
        plan.filter.modified_after_epoch_ms = Some(20);
        let filter = super::search_plan_to_storage_filter(
            Path::new("/nonexistent/workspace"),
            &plan,
            &storage,
        )
        .expect("inclusive time range")
        .expect("filter");
        assert_eq!(filter.file_ids, Some(vec![FileId::new(2)]));
        plan.filter.modified_after_epoch_ms = None;
        plan.filter.modified_before_epoch_ms = None;
        plan.filter.categories = vec![FileCategory::Code];
        let filter = super::search_plan_to_storage_filter(
            Path::new("/nonexistent/workspace"),
            &plan,
            &storage,
        )
        .expect("unknown times need no exclusion without a time filter")
        .expect("filter");
        assert_eq!(
            selected_file_ids(&storage, &filter),
            vec![FileId::new(1), FileId::new(2), FileId::new(3)]
        );
    }

    #[test]
    fn common_globs_do_not_enumerate_file_ids() {
        let storage = pushdown_storage();
        let directory =
            StoragePathFilter::Directory(crate::domain::SourcePath::new("src").expect("directory"));
        let cases = [
            (vec!["src/**"], directory.clone()),
            (
                vec!["*.rs"],
                StoragePathFilter::FileNameSuffix(".rs".into()),
            ),
            (
                vec!["Cargo.toml"],
                StoragePathFilter::FileNameExact("Cargo.toml".into()),
            ),
            (
                vec!["test*"],
                StoragePathFilter::FileNamePrefix("test".into()),
            ),
            (
                vec!["under_score*"],
                StoragePathFilter::FileNamePrefix("under_score".into()),
            ),
            (
                vec!["*_name.rs"],
                StoragePathFilter::FileNameSuffix("_name.rs".into()),
            ),
            (
                vec!["src/**/*.rs"],
                StoragePathFilter::And(vec![
                    directory.clone(),
                    StoragePathFilter::FileNameSuffix(".rs".into()),
                ]),
            ),
            (
                vec!["src/**", "docs/**"],
                StoragePathFilter::Or(vec![
                    directory.clone(),
                    StoragePathFilter::Directory(
                        crate::domain::SourcePath::new("docs").expect("directory"),
                    ),
                ]),
            ),
            (
                vec!["src/**", "!src/generated/**"],
                StoragePathFilter::And(vec![
                    directory,
                    StoragePathFilter::Not(Box::new(StoragePathFilter::Directory(
                        crate::domain::SourcePath::new("src/generated").expect("directory"),
                    ))),
                ]),
            ),
            (
                vec!["missing/**"],
                StoragePathFilter::Directory(
                    crate::domain::SourcePath::new("missing").expect("directory"),
                ),
            ),
        ];
        for (patterns, expected) in cases {
            let mut plan = plan(Vec::new());
            plan.filter.globs = glob_rules(&patterns);
            let result =
                super::search_plan_to_storage_filter(Path::new("/workspace"), &plan, &storage)
                    .expect("planned filter")
                    .expect("filter");
            assert_eq!(result.path, Some(expected), "{patterns:?}");
            assert!(result.file_ids.is_none(), "{patterns:?}");
        }
    }

    #[test]
    fn pushed_globs_match_ripgrep_overrides_for_files_and_parent_directories() {
        let storage = pushdown_storage();
        let paths = [
            "lib.rs",
            "Cargo.toml",
            "test.txt",
            "src/main.rs",
            "src/main.ts",
            "src/deep/test.rs",
            "src/generated/a.rs",
            "src/generated/deep/a.rs",
            "docs/a.rs",
            "docs/readme.md",
            "nested/src/main.rs",
            "folder.rs/readme.md",
            "under_score.rs",
            "underXscore.rs",
            "src/under_score_test.rs",
            "src/underXscore_test.rs",
            "src/display_name.rs",
            "src/displayXname.rs",
            "src/folder_name.rs/README",
            "under_score_dir/README",
        ];
        let cases = [
            vec!["*"],
            vec!["**"],
            vec!["**/*"],
            vec!["*.rs"],
            vec!["**/*.rs"],
            vec!["Cargo.toml"],
            vec!["test*"],
            vec!["under_score*"],
            vec!["*_name.rs"],
            vec!["src/**"],
            vec!["/src/**"],
            vec!["src/**/*.rs"],
            vec!["*.rs", "*.ts"],
            vec!["src/**", "docs/**"],
            vec!["!src/generated/**"],
            vec!["*.rs", "!src/generated/**"],
            vec!["src/**", "!src/generated/**", "!docs/**"],
        ];
        for patterns in cases {
            let filter = QueryFilter {
                globs: glob_rules(&patterns),
                ..QueryFilter::default()
            };
            let matcher =
                GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("valid fixture");
            let predicate =
                compile_path_filter(&filter.globs, || storage.has_non_unicode_file_names())
                    .expect("valid fixture")
                    .expect("pushdown");
            for path in paths {
                assert_eq!(
                    predicate_matches(&predicate, Path::new(path)),
                    matcher.matches_path(Path::new(path)),
                    "patterns={patterns:?}, path={path}",
                );
            }
        }
    }

    #[test]
    fn optimized_globs_match_ripgrep_walk_across_rule_combinations() {
        use std::collections::BTreeSet;

        let root = tempfile::tempdir().expect("workspace fixture");
        let storage = pushdown_storage();
        let paths = [
            "lib.rs",
            "Cargo.toml",
            ".hidden.rs",
            "test.txt",
            "src/main.rs",
            "src/main.ts",
            "src/deep/test.rs",
            "src/generated/a.rs",
            "src/generated/deep/a.rs",
            "docs/a.rs",
            "docs/readme.md",
            "nested/src/main.rs",
            "folder.rs/readme.md",
            "docs/Cargo.toml",
            "src/folder.rs/README",
            "src/中文.rs",
        ];
        for path in paths {
            let absolute = root.path().join(path);
            std::fs::create_dir_all(absolute.parent().expect("parent")).expect("directory");
            std::fs::write(absolute, "fixture").expect("file");
        }
        let positives = [
            "*.rs",
            "*.ts",
            "Cargo.toml",
            "test*",
            "src/**",
            "docs/**",
            "src/**/*.rs",
        ];
        for first in positives {
            for second in positives {
                for exclusion in [None, Some("!src/generated/**"), Some("!docs/**")] {
                    let mut patterns = vec![first, second];
                    patterns.extend(exclusion);
                    let filter = QueryFilter {
                        globs: glob_rules(&patterns),
                        ..QueryFilter::default()
                    };
                    let matcher = GlobMatcher::new(root.path(), &filter.globs).expect("globs");
                    let predicate =
                        compile_path_filter(&filter.globs, || storage.has_non_unicode_file_names())
                            .expect("planner")
                            .expect("pushdown");
                    let mut overrides =
                        ripgrep::ignore::overrides::OverrideBuilder::new(root.path());
                    for pattern in &patterns {
                        overrides.add(pattern).expect("override");
                    }
                    let mut walker = ripgrep::ignore::WalkBuilder::new(root.path());
                    walker
                        .standard_filters(false)
                        .overrides(overrides.build().expect("overrides"));
                    let expected = walker
                        .build()
                        .map(|entry| entry.expect("walk entry"))
                        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
                        .map(|entry| {
                            entry
                                .path()
                                .strip_prefix(root.path())
                                .expect("relative path")
                                .to_path_buf()
                        })
                        .collect::<BTreeSet<_>>();
                    let selected = paths
                        .iter()
                        .filter(|path| predicate_matches(&predicate, Path::new(path)))
                        .map(PathBuf::from)
                        .collect::<BTreeSet<_>>();
                    assert_eq!(selected, expected, "{patterns:?}");
                    for path in paths {
                        assert_eq!(
                            matcher.matches_path(Path::new(path)),
                            expected.contains(Path::new(path)),
                            "{patterns:?}, {path}"
                        );
                    }
                }
            }
        }
    }

    fn predicate_matches(predicate: &StoragePathFilter, path: &Path) -> bool {
        let name = path
            .file_name()
            .expect("valid fixture")
            .to_str()
            .expect("valid fixture");
        match predicate {
            StoragePathFilter::All => true,
            StoragePathFilter::None => false,
            StoragePathFilter::Directory(directory) => path
                .parent()
                .is_some_and(|parent| parent.starts_with(directory.as_path())),
            StoragePathFilter::FileNameExact(value) => name == value,
            StoragePathFilter::FileNamePrefix(value) => name.starts_with(value),
            StoragePathFilter::FileNameSuffix(value) => name.ends_with(value),
            StoragePathFilter::And(predicates) => predicates
                .iter()
                .all(|predicate| predicate_matches(predicate, path)),
            StoragePathFilter::Or(predicates) => predicates
                .iter()
                .any(|predicate| predicate_matches(predicate, path)),
            StoragePathFilter::Not(predicate) => !predicate_matches(predicate, path),
        }
    }

    #[test]
    fn complex_globs_fall_back_with_ordered_reinclusion_and_directory_pruning() {
        let files = [
            file(1, "src/main.rs", 1),
            file(2, "src/generated/keep.rs", 1),
            file(3, "src/generated/nested/keep.rs", 1),
            file(4, "folder.rs/readme.md", 1),
            file(5, "notes/keep.md", 1),
        ];
        let cases = [
            (
                vec!["src/**/*.rs", "!src/generated/**", "src/generated/keep.rs"],
                vec![1, 2],
            ),
            (vec!["!src/generated", "src/generated/keep.rs"], vec![]),
            (
                vec!["!src/generated/**", "src/generated/nested/keep.rs"],
                vec![],
            ),
            (vec!["!*.rs"], vec![5]),
            (vec!["src/**/k?ep.[r]s"], vec![2, 3]),
        ];
        for (patterns, expected) in cases {
            let mut plan = plan(Vec::new());
            plan.filter.globs = glob_rules(&patterns);
            assert!(
                compile_path_filter(&plan.filter.globs, || pushdown_storage()
                    .has_non_unicode_file_names())
                .expect("valid fixture")
                .is_none(),
                "{patterns:?}"
            );
            let actual = super::resolve_filtered_file_ids(Path::new("/workspace"), &plan, &files)
                .expect("valid fixture");
            assert_eq!(
                actual.iter().map(|id| id.get()).collect::<Vec<_>>(),
                expected,
                "{patterns:?}"
            );
        }
    }

    #[test]
    fn fallback_preserves_glob_escaping_case_order_and_invalid_pattern_errors() {
        let mut filter = QueryFilter {
            globs: glob_rules(&[r"\!literal.rs"]),
            ..QueryFilter::default()
        };
        let matcher =
            GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("valid fixture");
        assert!(matcher.matches_path(Path::new("nested/!literal.rs")));
        assert!(!matcher.matches_path(Path::new("literal.rs")));

        filter.globs = glob_rules(&["*.RS"]);
        let sensitive =
            GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("valid fixture");
        assert!(!sensitive.matches_path(Path::new("src/main.rs")));
        filter.globs[0].case_insensitive = true;
        let insensitive =
            GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("valid fixture");
        assert!(insensitive.matches_path(Path::new("src/main.rs")));
        assert!(
            compile_path_filter(&filter.globs, || pushdown_storage()
                .has_non_unicode_file_names())
            .expect("planner")
            .is_none()
        );

        filter.globs.extend(glob_rules(&["!main.rs"]));
        let excluded =
            GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("mixed rules");
        assert!(!excluded.matches_path(Path::new("src/main.rs")));
        filter.globs.reverse();
        let included =
            GlobMatcher::new(Path::new("/workspace"), &filter.globs).expect("reversed rules");
        assert!(included.matches_path(Path::new("src/main.rs")));

        filter.globs = glob_rules(&["["]);
        assert!(GlobMatcher::new(Path::new("/workspace"), &filter.globs).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn fallback_matches_non_unicode_paths_without_lossy_conversion() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let source = file(1, "placeholder.rs", 1);
        let source = FileRecord::new(
            source.id(),
            crate::domain::SourcePath::new(OsString::from_vec(b"src/\xff.rs".to_vec()))
                .expect("source path"),
            source.snapshot().clone(),
            source.index_status().clone(),
        )
        .expect("file");
        let mut storage = pushdown_storage();
        storage.files = vec![source.clone()];
        let name_patterns = glob_rules(&["*.rs"]);
        assert!(
            compile_path_filter(&name_patterns, || storage.has_non_unicode_file_names())
                .expect("planner")
                .is_none()
        );
        let directory_patterns = glob_rules(&["src/**"]);
        assert_eq!(
            compile_path_filter(&directory_patterns, || storage.has_non_unicode_file_names())
                .expect("planner"),
            Some(StoragePathFilter::Directory(
                crate::domain::SourcePath::new("src").expect("directory")
            ))
        );
        let mut plan = plan(Vec::new());
        plan.filter.globs = glob_rules(&["*.rs"]);
        assert_eq!(
            super::resolve_filtered_file_ids(
                Path::new("/workspace"),
                &plan,
                std::slice::from_ref(&source),
            )
            .expect("valid fixture"),
            vec![source.id()]
        );
        plan.filter.globs = glob_rules(&["*\u{fffd}.rs"]);
        assert!(
            super::resolve_filtered_file_ids(Path::new("/workspace"), &plan, &[source])
                .expect("valid fixture")
                .is_empty()
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn t23_adaptive_recall_expands_past_single_file_formula_spam_to_reach_other_docs() {
        use crate::domain::{
            EntityMetadata, LocalPageLocation, MediaEntityRef, MediaOccurrence, MediaRenderStatus,
            PageLocateAggregate, WordAttachedMedia, WordFieldOrigin, WordMediaKind, WordMetadata,
            WordPageUnavailableReason, WordRange, WordUnitKind,
        };

        // D22 / T23 / Review §4.2: Four strict deterministic contract cases + D27 zero-load check!
        //
        // Case 1: 210 Word media entities in File 1 matching ONLY via their shared section heading
        //         `"Quarterly Architecture Review"` (their own alt_text/title/formula do NOT match
        //         `"Architecture"`). With normal `limit=7` (`target=50 < 200`), all 210 collapse to
        //         1 effective candidate -> adaptive recall expands past 200 -> `target.docx` enters top-7!
        let mut spam_file = file(1, "gallery.docx", 100);
        let mut spam_occs = Vec::new();
        for i in 0..210u32 {
            spam_occs.push(MediaOccurrence {
                occurrence_id: format!("img_shared:{i}"),
                kind: WordMediaKind::Image,
                blob_sha256: Some(format!("{i:064x}")),
                mime: Some("image/png".to_owned()),
                width: Some(128),
                height: Some(128),
                byte_size: Some(256),
                alt_text: Some(format!("Chart slide {i}")),
                title: None,
                caption: None,
                formula_linear: None,
                formula_label: None,
                section_entity_id: Some("sec-arch-review".to_owned()),
                context_span_refs: std::iter::once(0..40).collect(),
                location: crate::domain::MediaLocation::Word(LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::LayoutEngineUnavailable,
                }),
                render_status: MediaRenderStatus::Ready,
                projection_status: None,
                source_part: Some(format!("word/media/chart_{i}.png")),
            });
        }
        spam_file.set_media_occurrences(spam_occs);
        let other_file = file(2, "target.docx", 100);

        let mut storage = pushdown_storage();
        storage.files = vec![spam_file.clone(), other_file.clone()];
        let mut fts_hits = Vec::new();
        for i in 0..210u32 {
            let mref = MediaEntityRef {
                occurrence_id: format!("img_shared:{i}"),
                kind: WordMediaKind::Image,
                blob_sha256: format!("{i:064x}"),
                mime: "image/png".to_owned(),
                width: 128,
                height: 128,
                byte_size: 256,
                proxy_text: Some(format!("Chart slide {i}")),
            };
            let content = Content::MediaRef(mref);
            let range = Range::Word(Arc::new(WordRange {
                unit_ordinal: i,
                pages: PageLocateAggregate::unavailable(
                    WordPageUnavailableReason::LayoutEngineUnavailable,
                ),
            }));
            let id = EntityId::new(spam_file.id(), &content, &range).expect("id");
            let frag = EntityFragment::simple(FragmentId::new(&id, 0), Range::Full);
            let meta = EntityMetadata::Word(WordMetadata {
                heading: Some("Quarterly Architecture Review".to_owned()),
                owner_section_path: Some("Quarterly Architecture Review".to_owned()),
                unit_kind: WordUnitKind::Media,
                attached_media: vec![WordAttachedMedia {
                    occurrence_id: format!("img_shared:{i}"),
                    kind: WordMediaKind::Image,
                    blob_sha256: Some(format!("{i:064x}")),
                    mime: Some("image/png".to_owned()),
                    width: Some(128),
                    height: Some(128),
                    byte_size: Some(256),
                    alt_text: Some(format!("Chart slide {i}")),
                    title: None,
                    caption: None,
                    formula_linear: None,
                    formula_label: None,
                    location: LocalPageLocation::Unavailable {
                        reason: WordPageUnavailableReason::LayoutEngineUnavailable,
                    },
                    render_status: MediaRenderStatus::Ready,
                    projection_status: None,
                    anchor_byte_offset: None,
                }],
                ..WordMetadata::default()
            });
            let entity = Entity::new(id, spam_file.id(), range, content, Some(meta), vec![frag])
                .expect("entity");
            let stored = FixtureEntity {
                entity,
                file: spam_file.clone(),
            };
            fts_hits.push(hit(
                &stored,
                0,
                StorageSearchPath::Fts,
                1.0 - f64::from(i) * 0.001,
            ));
            storage
                .entities
                .insert(stored.entity.id().as_str().to_owned(), stored);
        }

        let target_content =
            Content::Text("distinct relevant Architecture document hit".to_owned());
        let target_range = Range::Full;
        let target_id = EntityId::new(other_file.id(), &target_content, &target_range).expect("id");
        let target_frag = EntityFragment::simple(FragmentId::new(&target_id, 0), Range::Full);
        let target_entity = Entity::new(
            target_id.clone(),
            other_file.id(),
            target_range,
            target_content,
            None,
            vec![target_frag],
        )
        .expect("entity");
        let target_stored = FixtureEntity {
            entity: target_entity,
            file: other_file,
        };
        fts_hits.push(hit(&target_stored, 0, StorageSearchPath::Fts, 0.5));
        storage
            .entities
            .insert(target_stored.entity.id().as_str().to_owned(), target_stored);
        storage.fts.insert("Architecture".to_owned(), fts_hits);

        let mut request = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "Architecture".to_owned(),
        }]);
        request.limit = Some(7);
        let res = search_workspace_index(Path::new("/workspace"), request, &storage, None)
            .await
            .expect("search");
        assert!(res.hits.len() <= 7);
        assert!(
            res.hits.iter().any(|h| h.entity.id() == &target_id),
            "T23-1: adaptive recall with limit=7 must expand past 210 shared-heading media hits and return target.docx in top-7"
        );
        let gallery_reps: Vec<_> = res
            .hits
            .iter()
            .filter(|h| h.file.id() == spam_file.id())
            .collect();
        assert_eq!(
            gallery_reps.len(),
            1,
            "T23-1: 210 shared-heading media hits collapse to 1 top-K representative"
        );
        assert_eq!(
            gallery_reps[0].covered_hits.len(),
            209,
            "T23-1: collapsed shared-heading siblings are preserved in covered_hits"
        );

        // Case 2: Independent formula linear-text hits in the SAME section MUST NOT be folded!
        let mut formula_file = file(3, "formulas.docx", 100);
        let mut formula_occs = Vec::new();
        let mut formula_linear_hits = Vec::new();
        for i in 0..3u32 {
            let linear = format!("formula_rate_{i} = alpha + {i}");
            formula_occs.push(MediaOccurrence {
                occurrence_id: format!("f_lin:{i}"),
                kind: WordMediaKind::Formula,
                blob_sha256: None,
                mime: None,
                width: None,
                height: None,
                byte_size: None,
                alt_text: None,
                title: None,
                caption: None,
                formula_linear: Some(linear.clone()),
                formula_label: Some(format!("({i})")),
                section_entity_id: Some("sec-formulas".to_owned()),
                context_span_refs: std::iter::once(0..40).collect(),
                location: crate::domain::MediaLocation::Word(LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::LayoutEngineUnavailable,
                }),
                render_status: MediaRenderStatus::Ready,
                projection_status: None,
                source_part: None,
            });
            let content = Content::Text(linear.clone());
            let range = Range::Word(Arc::new(WordRange {
                unit_ordinal: i,
                pages: PageLocateAggregate::unavailable(
                    WordPageUnavailableReason::LayoutEngineUnavailable,
                ),
            }));
            let id = EntityId::new(formula_file.id(), &content, &range).expect("id");
            let frag = EntityFragment {
                id: FragmentId::new(&id, 0),
                range: Range::Full,
                field_origin: Some(WordFieldOrigin::FormulaLinear),
                vector_prefix: None,
                embedding_truncated: false,
            };
            let meta = EntityMetadata::Word(WordMetadata {
                heading: Some("Alpha Section".to_owned()),
                owner_section_path: Some("Alpha Section".to_owned()),
                unit_kind: WordUnitKind::MediaProxy,
                retrieval_only: true,
                attached_media: vec![WordAttachedMedia {
                    occurrence_id: format!("f_lin:{i}"),
                    kind: WordMediaKind::Formula,
                    blob_sha256: None,
                    mime: None,
                    width: None,
                    height: None,
                    byte_size: None,
                    alt_text: None,
                    title: None,
                    caption: None,
                    formula_linear: Some(linear),
                    formula_label: Some(format!("({i})")),
                    location: LocalPageLocation::Unavailable {
                        reason: WordPageUnavailableReason::LayoutEngineUnavailable,
                    },
                    render_status: MediaRenderStatus::Ready,
                    projection_status: None,
                    anchor_byte_offset: None,
                }],
                ..WordMetadata::default()
            });
            let entity = Entity::new(
                id,
                formula_file.id(),
                range,
                content,
                Some(meta),
                vec![frag.clone()],
            )
            .expect("entity");
            formula_linear_hits.push(super::SearchHit {
                entity: entity.search_projection(),
                file: formula_file.clone(),
                evidence: vec![super::SearchEvidence {
                    fragment: frag,
                    path: SearchRouteMode::Fts,
                    route_id: "fts".to_owned(),
                    query: "alpha".to_owned(),
                    original_group_id: Some("Q1".to_owned()),
                }],
                nested_excerpt: None,
                covered_hits: Vec::new(),
                rank: (i + 1) as usize,
                score: 0.9 - f64::from(i) * 0.05,
                matched_by: MatchedBy::Fts,
                trace: None,
            });
        }
        formula_file.set_media_occurrences(formula_occs);
        for h in &mut formula_linear_hits {
            h.file = formula_file.clone();
        }
        let kept_linear = super::aggregate_word_shared_evidence_hits(formula_linear_hits, None);
        assert_eq!(
            kept_linear.len(),
            3,
            "T23-2/D22: independent formula linear-text hits in same section must NEVER be folded"
        );

        // Case 3: Distinct formula PNG visual Vector hits in the SAME section (including file_root
        //         with no body text!) MUST NOT be folded!
        let mut visual_formula_hits = Vec::new();
        for i in 0..3u32 {
            let mref = MediaEntityRef {
                occurrence_id: format!("f_png:{i}"),
                kind: WordMediaKind::Formula,
                blob_sha256: format!("{:064x}", 1000 + i),
                mime: "image/png".to_owned(),
                width: 240,
                height: 64,
                byte_size: 2048,
                proxy_text: Some(format!("y = {i}x")),
            };
            let content = Content::MediaRef(mref);
            let range = Range::Word(Arc::new(WordRange {
                unit_ordinal: 100 + i,
                pages: PageLocateAggregate::unavailable(
                    WordPageUnavailableReason::LayoutEngineUnavailable,
                ),
            }));
            let id = EntityId::new(formula_file.id(), &content, &range).expect("id");
            let frag = EntityFragment::simple(FragmentId::new(&id, 0), Range::Full);
            let meta = EntityMetadata::Word(WordMetadata {
                unit_kind: WordUnitKind::Formula,
                ..WordMetadata::default()
            });
            let entity = Entity::new(
                id,
                formula_file.id(),
                range,
                content,
                Some(meta),
                vec![frag.clone()],
            )
            .expect("entity");
            visual_formula_hits.push(super::SearchHit {
                entity: entity.search_projection(),
                file: formula_file.clone(),
                evidence: vec![super::SearchEvidence {
                    fragment: frag,
                    path: SearchRouteMode::Vector,
                    route_id: "vector".to_owned(),
                    query: "integral equation".to_owned(),
                    original_group_id: Some("Q1".to_owned()),
                }],
                nested_excerpt: None,
                covered_hits: Vec::new(),
                rank: (i + 1) as usize,
                score: 0.9 - f64::from(i) * 0.05,
                matched_by: MatchedBy::Vector,
                trace: None,
            });
        }
        let kept_visual_formulas =
            super::aggregate_word_shared_evidence_hits(visual_formula_hits, None);
        assert_eq!(
            kept_visual_formulas.len(),
            3,
            "T23-3/D22: distinct formula PNG visual vector hits must NEVER collapse (even in file_root)"
        );

        // Case 4: Hybrid shared-caption FTS + independent visual Vector hits MUST NOT collapse AND
        //         must preserve ALL routes!
        let mut hybrid_file = file(4, "hybrid.docx", 100);
        let mut hybrid_occs = Vec::new();
        let mut hybrid_hits = Vec::new();
        for i in 0..2u32 {
            hybrid_occs.push(MediaOccurrence {
                occurrence_id: format!("hyb_img:{i}"),
                kind: WordMediaKind::Image,
                blob_sha256: Some(format!("{:064x}", 2000 + i)),
                mime: Some("image/png".to_owned()),
                width: Some(256),
                height: Some(256),
                byte_size: Some(4096),
                alt_text: None,
                title: None,
                caption: Some("Figure 1: Cluster topology".to_owned()),
                formula_linear: None,
                formula_label: None,
                section_entity_id: Some("sec-topo".to_owned()),
                context_span_refs: Vec::new(),
                location: crate::domain::MediaLocation::Word(LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::LayoutEngineUnavailable,
                }),
                render_status: MediaRenderStatus::Ready,
                projection_status: None,
                source_part: Some(format!("word/media/topo_{i}.png")),
            });
            let mref = MediaEntityRef {
                occurrence_id: format!("hyb_img:{i}"),
                kind: WordMediaKind::Image,
                blob_sha256: format!("{:064x}", 2000 + i),
                mime: "image/png".to_owned(),
                width: 256,
                height: 256,
                byte_size: 4096,
                proxy_text: Some("Figure 1: Cluster topology".to_owned()),
            };
            let content = Content::MediaRef(mref);
            let range = Range::Word(Arc::new(WordRange {
                unit_ordinal: 200 + i,
                pages: PageLocateAggregate::unavailable(
                    WordPageUnavailableReason::LayoutEngineUnavailable,
                ),
            }));
            let id = EntityId::new(hybrid_file.id(), &content, &range).expect("id");
            let frag = EntityFragment::simple(FragmentId::new(&id, 0), Range::Full);
            let meta = EntityMetadata::Word(WordMetadata {
                owner_section_path: Some("Cluster Overview".to_owned()),
                unit_kind: WordUnitKind::Media,
                attached_media: vec![WordAttachedMedia {
                    occurrence_id: format!("hyb_img:{i}"),
                    kind: WordMediaKind::Image,
                    blob_sha256: Some(format!("{:064x}", 2000 + i)),
                    mime: Some("image/png".to_owned()),
                    width: Some(256),
                    height: Some(256),
                    byte_size: Some(4096),
                    alt_text: None,
                    title: None,
                    caption: Some("Figure 1: Cluster topology".to_owned()),
                    formula_linear: None,
                    formula_label: None,
                    location: LocalPageLocation::Unavailable {
                        reason: WordPageUnavailableReason::LayoutEngineUnavailable,
                    },
                    render_status: MediaRenderStatus::Ready,
                    projection_status: None,
                    anchor_byte_offset: None,
                }],
                ..WordMetadata::default()
            });
            let entity = Entity::new(
                id,
                hybrid_file.id(),
                range,
                content,
                Some(meta),
                vec![frag.clone()],
            )
            .expect("entity");
            hybrid_hits.push(super::SearchHit {
                entity: entity.search_projection(),
                file: hybrid_file.clone(),
                evidence: vec![
                    super::SearchEvidence {
                        fragment: frag.clone(),
                        path: SearchRouteMode::Fts,
                        route_id: "fts".to_owned(),
                        query: "topology".to_owned(),
                        original_group_id: Some("Q1".to_owned()),
                    },
                    super::SearchEvidence {
                        fragment: frag,
                        path: SearchRouteMode::Vector,
                        route_id: "vector".to_owned(),
                        query: "cluster topology diagram".to_owned(),
                        original_group_id: Some("Q1".to_owned()),
                    },
                ],
                nested_excerpt: None,
                covered_hits: Vec::new(),
                rank: (i + 1) as usize,
                score: 0.95 - f64::from(i) * 0.05,
                matched_by: MatchedBy::FtsAndVector,
                trace: None,
            });
        }
        hybrid_file.set_media_occurrences(hybrid_occs);
        for h in &mut hybrid_hits {
            h.file = hybrid_file.clone();
        }
        let kept_hybrid = super::aggregate_word_shared_evidence_hits(hybrid_hits, None);
        assert_eq!(
            kept_hybrid.len(),
            2,
            "T23-4/D22: hybrid shared-caption FTS + independent visual Vector hits must NOT collapse"
        );
        assert!(
            kept_hybrid
                .iter()
                .all(|h| h.evidence.len() == 2 && h.matched_by == MatchedBy::FtsAndVector),
            "T23-4/D22: all routes (FTS + Vector) must be preserved on every surviving hybrid hit"
        );

        // Case 5 (D27 item 3): A code-only file (`src/lib.rs`) with 200 dense FTS hits must NOT
        // trigger any extra `load_search_hits` call during adaptive recall!
        let code_file = file(5, "src/lib.rs", 5000);
        let mut code_storage = pushdown_storage();
        code_storage.files = vec![code_file.clone()];
        let mut code_hits = Vec::new();
        for i in 0..200u32 {
            let content = Content::Code(format!("fn helper_{i}() {{}}"));
            let range = Range::Byte(
                crate::domain::ByteRange::new(u64::from(i) * 20, u64::from(i) * 20 + 18)
                    .expect("br"),
            );
            let id = EntityId::new(code_file.id(), &content, &range).expect("id");
            let frag = EntityFragment::simple(FragmentId::new(&id, 0), Range::Full);
            let entity =
                Entity::new(id, code_file.id(), range, content, None, vec![frag]).expect("entity");
            let stored = FixtureEntity {
                entity,
                file: code_file.clone(),
            };
            code_hits.push(hit(
                &stored,
                0,
                StorageSearchPath::Fts,
                1.0 - f64::from(i) * 0.001,
            ));
            code_storage
                .entities
                .insert(stored.entity.id().as_str().to_owned(), stored);
        }
        code_storage.fts.insert("helper".to_owned(), code_hits);
        let mut code_plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "helper".to_owned(),
        }]);
        code_plan.limit = Some(7);
        let code_out =
            search_workspace_index(Path::new("/workspace"), code_plan, &code_storage, None)
                .await
                .expect("code search");
        assert!(!code_out.hits.is_empty());
        assert_eq!(
            code_storage.load_batches.lock().expect("batches").len(),
            1,
            "D27: non-Word dense search must make ONLY 1 load_search_hits call (zero extra loads in adaptive recall)"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn d22_t23_r3_analyzer_aware_folding_ecole_counterexample_and_real_docx_lossless_context_item()
     {
        use crate::domain::{
            ContentKind, EntityMetadata, FtsConfig, LocalPageLocation, MediaEntityRef,
            MediaLocation, MediaOccurrence, MediaRenderStatus, PageLocateAggregate,
            WordAttachedMedia, WordMediaKind, WordMetadata, WordPageUnavailableReason, WordRange,
            WordUnitKind, WorkspaceLayout,
            model::{EmbeddingMetric, EmbeddingModelInfo, ModelInfo},
        };
        use crate::extraction::{
            ChunkOptions, WordPreparedSource, align_document_with_page_texts, extract_word,
        };
        use crate::pipelines::indexing::pipeline::lexical_text;
        use crate::storage::{
            IndexStore,
            types::{IndexedFragment, WorkspaceIndexStorageOptions},
        };
        use std::fmt::Write as _;
        use std::io::Write;

        // 1. Exact R3 D22 counterexample (`École` vs `école` under case-sensitive whitespace):
        //    Two media share caption `图 1 école`, while each has unique title `École`.
        //    Querying `École` under case-sensitive `whitespace` MUST NOT fold them!
        let mut ecole_file = file(10, "ecole.docx", 100);
        let mut ecole_occs = Vec::new();
        let mut ecole_storage = pushdown_storage();
        ecole_storage.fts_config = Some(FtsConfig {
            tokenizer: "whitespace".into(),
            filters: Vec::new(),
            extra_params: serde_json::Map::new(),
        });
        let mut ecole_hits = Vec::new();
        for i in 0..2u32 {
            ecole_occs.push(MediaOccurrence {
                occurrence_id: format!("ecole_img:{i}"),
                kind: WordMediaKind::Image,
                blob_sha256: Some(format!("{i:064x}")),
                mime: Some("image/png".to_owned()),
                width: Some(64),
                height: Some(64),
                byte_size: Some(128),
                alt_text: None,
                title: Some("École".to_owned()),
                caption: Some("图 1 école".to_owned()),
                formula_linear: None,
                formula_label: None,
                section_entity_id: Some("sec-fr".to_owned()),
                context_span_refs: Vec::new(),
                location: MediaLocation::Word(LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::LayoutEngineUnavailable,
                }),
                render_status: MediaRenderStatus::Ready,
                projection_status: None,
                source_part: Some(format!("word/media/ecole_{i}.png")),
            });
        }
        ecole_file.set_media_occurrences(ecole_occs);
        ecole_storage.files = vec![ecole_file.clone()];
        for i in 0..2u32 {
            let content = Content::MediaRef(MediaEntityRef {
                occurrence_id: format!("ecole_img:{i}"),
                kind: WordMediaKind::Image,
                blob_sha256: format!("{i:064x}"),
                mime: "image/png".to_owned(),
                width: 64,
                height: 64,
                byte_size: 128,
                proxy_text: Some("École 图 1 école".to_owned()),
            });
            let range = Range::Word(Arc::new(WordRange {
                unit_ordinal: i,
                pages: PageLocateAggregate::unavailable(
                    WordPageUnavailableReason::LayoutEngineUnavailable,
                ),
            }));
            let id = EntityId::new(ecole_file.id(), &content, &range).expect("id");
            let frag = EntityFragment::simple(FragmentId::new(&id, 0), Range::Full);
            let meta = EntityMetadata::Word(WordMetadata {
                unit_kind: WordUnitKind::Media,
                attached_media: vec![WordAttachedMedia {
                    occurrence_id: format!("ecole_img:{i}"),
                    kind: WordMediaKind::Image,
                    blob_sha256: Some(format!("{i:064x}")),
                    mime: Some("image/png".to_owned()),
                    width: Some(64),
                    height: Some(64),
                    byte_size: Some(128),
                    alt_text: None,
                    title: Some("École".to_owned()),
                    caption: Some("图 1 école".to_owned()),
                    formula_linear: None,
                    formula_label: None,
                    location: LocalPageLocation::Unavailable {
                        reason: WordPageUnavailableReason::LayoutEngineUnavailable,
                    },
                    render_status: MediaRenderStatus::Ready,
                    projection_status: None,
                    anchor_byte_offset: None,
                }],
                ..WordMetadata::default()
            });
            let entity = Entity::new(id, ecole_file.id(), range, content, Some(meta), vec![frag])
                .expect("entity");
            let stored = FixtureEntity {
                entity,
                file: ecole_file.clone(),
            };
            ecole_hits.push(hit(
                &stored,
                0,
                StorageSearchPath::Fts,
                1.0 - f64::from(i) * 0.01,
            ));
            ecole_storage
                .entities
                .insert(stored.entity.id().as_str().to_owned(), stored);
        }
        ecole_storage.fts.insert("École".to_owned(), ecole_hits);
        let ecole_res = search_workspace_index(
            Path::new("/workspace"),
            plan(vec![SearchRoute {
                mode: SearchRouteMode::Fts,
                query: "École".to_owned(),
            }]),
            &ecole_storage,
            None,
        )
        .await
        .expect("ecole search");
        assert_eq!(
            ecole_res.hits.len(),
            2,
            "D22-R3: case-sensitive whitespace match on unique title 'École' MUST NOT fold onto shared caption '图 1 école'"
        );

        // Even with lowercase filter, non-ASCII cased query 'École' cannot be proven equivalent
        // across occurrence-owned text vs shared caption -> conservatively stays unfolded!
        ecole_storage.fts_config = Some(FtsConfig {
            tokenizer: "whitespace".into(),
            filters: vec!["lowercase".into()],
            extra_params: serde_json::Map::new(),
        });
        let ecole_lc_res = search_workspace_index(
            Path::new("/workspace"),
            plan(vec![SearchRoute {
                mode: SearchRouteMode::Fts,
                query: "École".to_owned(),
            }]),
            &ecole_storage,
            None,
        )
        .await
        .expect("ecole lc search");
        assert_eq!(
            ecole_lc_res.hits.len(),
            2,
            "D22-R3: non-ASCII cased 'École' under lowercase filter must conservatively avoid folding"
        );

        // 2. Real DOCX + Real `extract_word` + Real `lexical_text` + Real `IndexStore` + Real `ContextItem`:
        //    40 images in `shared_gallery.docx` sharing caption `"Figure: Shared Quarterly Architecture"`
        //    (testing > 32 retrieval_evidence AND > 16 media preservation!) + `target.docx`.
        let mut gallery_body = String::from(
            r#"<w:p><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:r><w:t>Gallery Section</w:t></w:r></w:p>"#,
        );
        let mut gallery_rels = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        );
        let mut extra_parts: Vec<(String, Vec<u8>)> = Vec::new();
        for i in 0..40usize {
            let rid = format!("rImg{i}");
            let target = format!("media/img{i}.png");
            let _ = write!(
                gallery_rels,
                r#"<Relationship Id="{rid}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="{target}"/>"#
            );
            // Give each image a distinct 1-pixel variation so each has its own blob_sha256 too.
            let mut im = image::RgbaImage::from_pixel(
                16,
                16,
                image::Rgba([u8::try_from(i * 5).unwrap_or(0), 120, 200, 255]),
            );
            im.put_pixel(
                0,
                0,
                image::Rgba([255, u8::try_from(i).unwrap_or(0), 0, 255]),
            );
            let mut pb = Vec::new();
            image::DynamicImage::ImageRgba8(im)
                .write_to(&mut std::io::Cursor::new(&mut pb), image::ImageFormat::Png)
                .expect("png");
            extra_parts.push((format!("word/{target}"), pb));
            let _ = write!(
                gallery_body,
                r#"<w:p><w:r><w:drawing><wp:inline><wp:docPr id="{id}" name="Pic{i}"/><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture"><pic:pic><pic:blipFill><a:blip r:embed="{rid}"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p><w:p><w:pPr><w:pStyle w:val="Caption"/></w:pPr><w:r><w:t>Figure 1: Shared Quarterly Architecture</w:t></w:r></w:p>"#,
                id = i + 1
            );
        }
        gallery_rels.push_str("</Relationships>");

        let build_docx_bytes = |body: &str, rels: Option<&str>, media: &[(String, Vec<u8>)]| {
            let doc_xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture">
  <w:body>{body}</w:body>
</w:document>"#
            );
            let ct = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;
            let root_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;
            let mut cur = std::io::Cursor::new(Vec::new());
            {
                let mut zip = zip::ZipWriter::new(&mut cur);
                let opts = zip::write::SimpleFileOptions::default();
                zip.start_file("[Content_Types].xml", opts).expect("ct");
                zip.write_all(ct.as_bytes()).expect("ct");
                zip.start_file("_rels/.rels", opts).expect("rels");
                zip.write_all(root_rels.as_bytes()).expect("rels");
                zip.start_file("word/document.xml", opts).expect("doc");
                zip.write_all(doc_xml.as_bytes()).expect("doc");
                if let Some(r) = rels {
                    zip.start_file("word/_rels/document.xml.rels", opts)
                        .expect("drels");
                    zip.write_all(r.as_bytes()).expect("drels");
                }
                for (name, data) in media {
                    zip.start_file(name, opts).expect("media");
                    zip.write_all(data).expect("media");
                }
                zip.finish().expect("finish");
            }
            cur.into_inner()
        };

        let gallery_docx = build_docx_bytes(&gallery_body, Some(&gallery_rels), &extra_parts);
        let gallery_parsed = zg_ooxml::parse_docx(&gallery_docx, &zg_ooxml::OoxmlLimits::default())
            .expect("gallery");
        let mut gallery_norm = HashMap::new();
        for (name, data) in &extra_parts {
            let n = zg_ooxml::normalize_embedded_image(data, name, 1024 * 1024).expect("n");
            gallery_norm.insert(name.clone(), Ok(n));
        }
        let gallery_prepared = WordPreparedSource {
            document: gallery_parsed.document,
            pagination: align_document_with_page_texts(
                &zg_ooxml::parse_docx(&gallery_docx, &zg_ooxml::OoxmlLimits::default())
                    .expect("g2")
                    .document,
                &[],
                "none",
                false,
            ),
            normalized_images: gallery_norm,
            rendered_formulas: HashMap::new(),
            derivation_fingerprint: "t23-real".to_owned(),
            derived_status: crate::domain::FileDerivedStatus::Complete,
            warnings: Vec::new(),
        };
        let gallery_extracted = extract_word(&gallery_prepared, ChunkOptions::default(), false)
            .expect("extract gallery");

        let target_docx = build_docx_bytes(
            r"<w:p><w:r><w:t>Target service Architecture rollout checklist</w:t></w:r></w:p>",
            None,
            &[],
        );
        let target_parsed =
            zg_ooxml::parse_docx(&target_docx, &zg_ooxml::OoxmlLimits::default()).expect("target");
        let target_prepared = WordPreparedSource {
            document: target_parsed.document,
            pagination: align_document_with_page_texts(
                &zg_ooxml::parse_docx(&target_docx, &zg_ooxml::OoxmlLimits::default())
                    .expect("t2")
                    .document,
                &[],
                "none",
                false,
            ),
            normalized_images: HashMap::new(),
            rendered_formulas: HashMap::new(),
            derivation_fingerprint: "t23-real".to_owned(),
            derived_status: crate::domain::FileDerivedStatus::Complete,
            warnings: Vec::new(),
        };
        let target_extracted =
            extract_word(&target_prepared, ChunkOptions::default(), false).expect("extract target");

        let temp = tempfile::tempdir().expect("temp");
        let layout = WorkspaceLayout::new(temp.path()).expect("layout");
        std::fs::create_dir_all(layout.index_dir()).expect("mkdir");
        let schema = EmbeddingModelInfo::new(
            ModelInfo::new("fixture", "t23", [ContentKind::Text], 32).expect("model"),
            4,
            EmbeddingMetric::Cosine,
            None,
            None,
        )
        .expect("schema");
        let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            graph_enabled: false,
            storage_path: layout.index_dir().into(),
            indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
            fts: FtsConfig::default(),
        })
        .expect("open store");

        let fids = store
            .resolve_file_ids(&[
                PathBuf::from("shared_gallery.docx"),
                PathBuf::from("target.docx"),
            ])
            .expect("fids");

        for (fid, rel, out) in [
            (fids[0], "shared_gallery.docx", gallery_extracted),
            (fids[1], "target.docx", target_extracted),
        ] {
            let mut entities = Vec::new();
            let mut indexed_frags = Vec::new();
            for ext in out.fragments {
                let eid = EntityId::new_with_entity_source_map(
                    fid,
                    &ext.content,
                    &ext.source_range,
                    ext.source_map.as_ref(),
                )
                .expect("eid");
                let mut efrags = Vec::new();
                for (i, f) in ext.fragments.iter().enumerate() {
                    let frag_id = FragmentId::new(&eid, u32::try_from(i).expect("idx"));
                    let frag_content = match (&ext.content, &f.range) {
                        (Content::Text(t), Range::Byte(br)) => Content::Text(
                            t[usize::try_from(br.start_offset()).expect("s")
                                ..usize::try_from(br.end_offset()).expect("e")]
                                .to_owned(),
                        ),
                        (c, _) => c.clone(),
                    };
                    indexed_frags.push(IndexedFragment {
                        entity_id: eid.clone(),
                        fragment_id: frag_id.clone(),
                        model: schema.model().reference(),
                        vector: vec![1.0, 0.0, 0.0, 0.0],
                        fts_text: lexical_text(&frag_content, ext.metadata.as_ref()),
                    });
                    efrags.push(EntityFragment {
                        id: frag_id,
                        range: f.range.clone(),
                        field_origin: f.field_origin,
                        vector_prefix: f.vector_prefix.clone(),
                        embedding_truncated: false,
                    });
                }
                entities.push(
                    Entity::new(
                        eid,
                        fid,
                        ext.source_range,
                        ext.content,
                        ext.metadata,
                        efrags,
                    )
                    .expect("entity")
                    .with_source_map(ext.source_map)
                    .expect("map"),
                );
            }
            let mut rec = FileRecord::new(
                fid,
                crate::domain::SourcePath::new(rel).expect("path"),
                FileSnapshot {
                    size_bytes: 100,
                    modified_epoch_ms: Some(1),
                    content_hash: Some(format!("sha-{rel}")),
                },
                FileIndexStatus::Indexed {
                    indexed_epoch_ms: 1,
                    entity_count: u64::try_from(entities.len()).expect("u64"),
                },
            )
            .expect("rec");
            rec.set_media_occurrences(out.media_occurrences);
            store
                .replace_file(&rec, &entities, &indexed_frags)
                .expect("replace");
        }

        let mut real_plan = plan(vec![SearchRoute {
            mode: SearchRouteMode::Fts,
            query: "Architecture".to_owned(),
        }]);
        real_plan.limit = Some(7);
        let real_res = search_workspace_index(temp.path(), real_plan, &store, None)
            .await
            .expect("real search");

        assert!(
            real_res
                .hits
                .iter()
                .any(|h| h.file.relative_path().as_os_str() == "target.docx"),
            "T23-R3: real DOCX target.docx MUST appear in top-7 alongside collapsed gallery"
        );
        let media_reps: Vec<_> = real_res
            .hits
            .iter()
            .filter(|h| {
                h.file.relative_path().as_os_str() == "shared_gallery.docx"
                    && matches!(
                        h.entity.metadata(),
                        Some(EntityMetadata::Word(w)) if w.unit_kind == WordUnitKind::MediaProxy
                    )
            })
            .collect();
        assert_eq!(
            media_reps.len(),
            1,
            "T23-R3: all 40 real shared-caption image proxies MUST collapse to 1 representative"
        );
        assert_eq!(
            media_reps[0].covered_hits.len(),
            39,
            "T23-R3: representative must retain all 39 collapsed siblings in covered_hits"
        );

        // Convert representative SearchHit through REAL `S/context.rs` and assert ZERO silent
        // truncation past the old 32-evidence / 16-media caps!
        let ctx_item = crate::pipelines::indexed_search::context::context_item_from_hit_for_test(
            media_reps[0],
            temp.path(),
            "Q1",
            "Architecture",
        )
        .expect("context item");
        assert_eq!(
            ctx_item.retrieval_evidence.len(),
            40,
            "D22/T23-R3: ContextItem MUST preserve ALL 40 retrieval_evidence entries (> 32, zero silent truncation)"
        );
        assert_eq!(
            ctx_item.media.len(),
            40,
            "D22/T23-R3: ContextItem MUST preserve ALL 40 unique media occurrences (> 16, zero silent truncation)"
        );
        let distinct_occ_ids: HashSet<_> = ctx_item
            .media
            .iter()
            .map(|m| m.occurrence_id.as_str())
            .collect();
        assert_eq!(distinct_occ_ids.len(), 40);
        let distinct_frag_ids: HashSet<_> = ctx_item
            .retrieval_evidence
            .iter()
            .map(|e| e.fragment_id.as_str())
            .collect();
        assert_eq!(distinct_frag_ids.len(), 40);
        store.close().expect("close");
    }

    fn glob_rules(patterns: &[&str]) -> Vec<GlobRule> {
        patterns
            .iter()
            .map(|pattern| GlobRule {
                pattern: (*pattern).to_owned(),
                case_insensitive: false,
            })
            .collect()
    }

    fn plan(routes: Vec<SearchRoute>) -> SearchPlan<'static> {
        SearchPlan {
            kinds: vec![crate::domain::CollectionKind::Text],
            query_image: None,
            routes,
            route_group_ids: Vec::new(),
            fts: Some(super::FtsConfig::default()),
            limit: Some(10),
            retain_covered_hits: false,
            trace: true,
            prefer_symbol: false,
            filter: QueryFilter::default(),
        }
    }

    fn file(id: u32, relative: &str, modified: u64) -> FileRecord {
        FileRecord::new(
            FileId::new(id),
            crate::domain::SourcePath::new(relative).expect("source path"),
            FileSnapshot {
                size_bytes: 100,
                modified_epoch_ms: Some(modified),
                content_hash: Some(crate::utils::sha256_hex(&id.to_le_bytes())),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: modified,
                entity_count: 1,
            },
        )
        .expect("file")
    }

    fn entity(file: &FileRecord, text: &str, content_kind: fn(String) -> Content) -> FixtureEntity {
        stored_entity(file, 0, text, content_kind, None)
    }

    fn symbol_entity(file: &FileRecord, text: &str, kind: SymbolType, name: &str) -> FixtureEntity {
        let metadata = EntityMetadata::Code(CodeMetadata {
            symbol_type: Some(kind),
            symbol_name: Some(name.to_owned()),
            ..CodeMetadata::default()
        });
        stored_entity(file, 0, text, Content::Code, Some(metadata))
    }

    fn stored_entity(
        file: &FileRecord,
        start: usize,
        text: &str,
        content_kind: fn(String) -> Content,
        metadata: Option<EntityMetadata>,
    ) -> FixtureEntity {
        let source_range = Range::Text(
            TextRange::from_coordinates(start, start + text.len(), 1, 1, start, start + text.len())
                .expect("source range"),
        );
        let content = content_kind(text.to_owned());
        let id = EntityId::new(file.id(), &content, &source_range).expect("entity id");
        let fragment = EntityFragment::simple(FragmentId::new(&id, 0), Range::Full);
        FixtureEntity {
            entity: Entity::new(
                id,
                file.id(),
                source_range,
                content,
                metadata,
                vec![fragment],
            )
            .expect("entity"),
            file: file.clone(),
        }
    }

    fn hit(
        stored: &FixtureEntity,
        ordinal: u32,
        path: StorageSearchPath,
        score: f64,
    ) -> FixtureHit {
        let fragment_id = FragmentId::new(stored.entity.id(), ordinal);
        FixtureHit {
            hit: StorageSearchHit {
                collection: stored.entity.content().collection(),
                document_id: fragment_id.as_str().to_owned(),
                entity_id: stored.entity.id().clone(),
                file_id: stored.file.id(),
                path,
                score,
            },
            fragment: EntityFragment::simple(fragment_id, Range::Full),
        }
    }
}
