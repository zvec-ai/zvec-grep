use super::storage::SearchStorage;
use crate::pipelines::freshness::file_freshness_status;

use std::{collections::BTreeSet, path::Path};

use crate::{
    EngineError,
    api::context::{
        ContextOptions, ContextResult,
        options::{ContextRoute, ContextRouteMode, QueryImage},
        result::{
            ContentRange, ContextContentRole, ContextCoverage, ContextDiagnostics,
            ContextGroupResult, ContextItem, ContextItemKind, ContextQueryGroupMatch,
            ContextQueryGroupRole, ContextSelectionReason, ContextSource, ContextWorkspaceIndex,
            EmptyReason, IndexDiagnostics, IndexQueryGroupDiagnostics, IndexResultGroup,
            IndexRouteDiagnostics, MatchedBy,
        },
    },
    domain::{
        CollectionKind, Content, ContentIndex, ContentKind, EntityMetadata, ImageContent,
        IndexDescriptor, Range, Workspace,
    },
};

use super::pipeline::{
    SearchEmbeddingRuntime, SearchHit, SearchPlan, SearchPlanResult, search_workspace_index,
};

const DEFAULT_CONTEXT_LIMIT: usize = 10;
const DEFAULT_CONTEXT_TOTAL_LIMIT: usize = 30;
const DEFAULT_CONTEXT_PRIORITY_LIMIT: usize = 6;
const CONTEXT_GROUP_RRF_K: f64 = 60.0;

/// Information needed to select models and request consent, without reading image pixels.
#[derive(Clone, Copy)]
pub(crate) enum QueryInput {
    Lexical,
    TextVector,
    ImageVector(u64),
}

impl QueryInput {
    pub(crate) fn inspect(options: &ContextOptions) -> Result<Self, EngineError> {
        if let Some(image) = &options.query_image {
            options.validate_file_selection()?;
            let size = match image {
                QueryImage::Path { path } => crate::extraction::image::image_file_size(path)?,
                QueryImage::Bytes { data, .. } => data.len() as u64,
            };
            if size == 0 || size > QueryImage::MAX_BYTES {
                return Err(EngineError::invalid_argument(
                    "query image must contain between 1 byte and 10 MiB",
                ));
            }
            Ok(Self::ImageVector(size))
        } else {
            Ok(normalize_context_request(options)?.input())
        }
    }

    pub(crate) fn uses_vectors(self) -> bool {
        !matches!(self, Self::Lexical)
    }
}

#[derive(Debug)]
pub(crate) struct NormalizedContextRequest {
    image: Option<ImageContent>,
    display_query: String,
    groups: Vec<NormalizedContextGroup>,
}

impl NormalizedContextRequest {
    pub(crate) fn input(&self) -> QueryInput {
        if let Some(image) = &self.image {
            QueryInput::ImageVector(image.data().len() as u64)
        } else if self.uses_vectors() {
            QueryInput::TextVector
        } else {
            QueryInput::Lexical
        }
    }

    pub(super) fn uses_vectors(&self) -> bool {
        self.groups.iter().any(NormalizedContextGroup::uses_vectors)
    }
}

#[derive(Debug)]
struct NormalizedContextGroup {
    id: String,
    query: String,
    role: ContextQueryGroupRole,
    routes: Vec<ContextRoute>,
    route_group_ids: Vec<String>,
}

impl NormalizedContextGroup {
    fn uses_vectors(&self) -> bool {
        self.routes
            .iter()
            .any(|route| route.mode == ContextRouteMode::Vector)
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) fn normalize_context_request(
    options: &ContextOptions,
) -> Result<NormalizedContextRequest, EngineError> {
    options.validate_file_selection()?;
    if let Some(input) = &options.query_image {
        return normalize_image_request(input.clone());
    }
    let primary_queries = options
        .query
        .iter()
        .chain(&options.queries)
        .filter_map(|query| {
            let query = query.trim();
            (!query.is_empty()).then(|| query.to_owned())
        })
        .collect::<Vec<_>>();
    let routes = options
        .routes
        .iter()
        .enumerate()
        .map(|(index, route)| {
            let query = route.query.trim();
            if query.is_empty() {
                return Err(EngineError::invalid_argument(format!(
                    "context route {index} requires a non-empty query"
                )));
            }
            Ok(ContextRoute {
                mode: route.mode,
                query: query.to_owned(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if primary_queries.is_empty() && routes.is_empty() {
        return Err(EngineError::invalid_argument(
            "context requires a non-empty query or route",
        ));
    }

    let mut groups = primary_queries
        .iter()
        .enumerate()
        .map(|(index, query)| {
            let id = format!("Q{}", index + 1);
            NormalizedContextGroup {
                route_group_ids: vec![id.clone(), id.clone()],
                id,
                query: query.clone(),
                role: ContextQueryGroupRole::Primary,
                routes: vec![
                    ContextRoute {
                        mode: ContextRouteMode::Fts,
                        query: query.clone(),
                    },
                    ContextRoute {
                        mode: ContextRouteMode::Vector,
                        query: query.clone(),
                    },
                ],
            }
        })
        .collect::<Vec<_>>();
    groups.extend(routes.into_iter().enumerate().map(|(index, route)| {
        let id = format!("Q{}", primary_queries.len() + index + 1);
        NormalizedContextGroup {
            route_group_ids: vec![id.clone()],
            id,
            query: route.query.clone(),
            role: ContextQueryGroupRole::Supplemental,
            routes: vec![route],
        }
    }));
    let display_query = if primary_queries.is_empty() {
        groups
            .iter()
            .map(|group| group.query.as_str())
            .collect::<Vec<_>>()
            .join(" | ")
    } else {
        primary_queries.join(" | ")
    };

    if options.fuse {
        let mut fused_routes = Vec::new();
        let mut fused_group_ids = Vec::new();
        for group in groups {
            for (route, group_id) in group.routes.into_iter().zip(group.route_group_ids) {
                fused_routes.push(route);
                fused_group_ids.push(group_id);
            }
        }
        groups = vec![NormalizedContextGroup {
            id: "Q1".to_owned(),
            query: display_query.clone(),
            role: if primary_queries.is_empty() {
                ContextQueryGroupRole::Supplemental
            } else {
                ContextQueryGroupRole::Primary
            },
            routes: fused_routes,
            route_group_ids: fused_group_ids,
        }];
    }

    Ok(NormalizedContextRequest {
        image: None,
        display_query,
        groups,
    })
}

pub(crate) async fn prepare_search(
    options: &ContextOptions,
    prepared: Option<NormalizedContextRequest>,
) -> Result<NormalizedContextRequest, EngineError> {
    if let Some(request) = prepared {
        return Ok(request);
    }
    let Some(image) = &options.query_image else {
        return normalize_context_request(options);
    };
    options.validate_file_selection()?;
    let image = image.clone();
    crate::extraction::image::run_image_task(options.signal.clone(), move || {
        normalize_image_request(image)
    })
    .await
}

fn normalize_image_request(input: QueryImage) -> Result<NormalizedContextRequest, EngineError> {
    let (image, label) = match input {
        QueryImage::Path { path } => (
            crate::extraction::image::read_image(&path)?,
            format!("image:{}", path.display()),
        ),
        QueryImage::Bytes { format, data } => (
            crate::extraction::image::prepare_image(data, format)?,
            format!("image:{}", format.as_str()),
        ),
    };
    Ok(NormalizedContextRequest {
        image: Some(image),
        display_query: label.clone(),
        groups: vec![NormalizedContextGroup {
            route_group_ids: vec!["Q1".into()],
            id: "Q1".to_owned(),
            query: label.clone(),
            role: ContextQueryGroupRole::Primary,
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Vector,
                query: label,
            }],
        }],
    })
}

pub(crate) async fn context_from_index(
    workspace: &Workspace,
    storage: &dyn SearchStorage,
    targets: &[ContentIndex],
    populated_kinds: &BTreeSet<CollectionKind>,
    embedding_models: &[&dyn SearchEmbeddingRuntime],
    options: &ContextOptions,
    request: &NormalizedContextRequest,
) -> Result<ContextResult, EngineError> {
    let limit = context_group_limit(options.limit, request.groups.len());
    let mut bundles = Vec::new();
    for pool in ranking_groups(targets) {
        let kinds: Vec<_> = pool
            .kinds
            .iter()
            .copied()
            .filter(|kind| populated_kinds.contains(kind))
            .collect();
        let text = pool.kinds.contains(&CollectionKind::Text);
        let model = embedding_models
            .iter()
            .copied()
            .find(|model| model.info().model().reference() == pool.models[0]);
        let mut searches = Vec::with_capacity(request.groups.len());
        for group in &request.groups {
            // FTS and symbol recall always run on the shared text/code collection.
            let routes: Vec<_> = group
                .routes
                .iter()
                .filter(|route| text || route.mode == ContextRouteMode::Vector)
                .cloned()
                .collect();
            if routes.is_empty() {
                searches.push(SearchPlanResult::default());
                continue;
            }
            searches.push(
                search_workspace_index(
                    workspace.source_root(),
                    SearchPlan {
                        kinds: kinds.clone(),
                        query_image: request.image.as_ref(),
                        route_group_ids: group
                            .routes
                            .iter()
                            .zip(&group.route_group_ids)
                            .filter(|(route, _)| text || route.mode == ContextRouteMode::Vector)
                            .map(|(_, id)| id.clone())
                            .collect(),
                        routes,
                        fts: workspace.index().descriptor().map(IndexDescriptor::fts),
                        limit: Some(limit),
                        trace: options.trace,
                        prefer_symbol: text && options.prefer_symbol,
                        retain_covered_hits: request.groups.len() > 1,
                        filter: options.filter.clone(),
                    },
                    storage,
                    model,
                )
                .await?,
            );
        }
        bundles.push((pool, searches));
    }
    build_context_result(workspace.source_root(), workspace, request, bundles, limit)
}

/// The index descriptor guarantees a single embedding space per model reference.
/// Unrelated spaces get independent ranks and limits, even for fused input queries.
fn ranking_groups(targets: &[ContentIndex]) -> Vec<IndexResultGroup> {
    let mut groups: Vec<IndexResultGroup> = Vec::new();
    for target in targets {
        let model = target.embedding.model().reference();
        if let Some(group) = groups
            .iter_mut()
            .find(|group| group.models.contains(&model))
        {
            group.kinds.push(target.kind);
        } else {
            groups.push(IndexResultGroup {
                kinds: vec![target.kind],
                models: vec![model],
                item_start: 0,
                item_count: 0,
            });
        }
    }
    groups
}

fn context_group_results(groups: &[NormalizedContextGroup]) -> Vec<ContextGroupResult> {
    groups
        .iter()
        .map(|group| ContextGroupResult {
            id: group.id.clone(),
            query: group.query.clone(),
            role: group.role,
            result_groups: Vec::new(),
            items: Vec::new(),
        })
        .collect()
}

fn search_group_items(
    searches: &[SearchPlanResult],
    groups: &[NormalizedContextGroup],
    workspace: &Workspace,
    media_signer: Option<&crate::api::media::MediaHandleSigner>,
) -> Result<Vec<Vec<ContextItem>>, EngineError> {
    searches
        .iter()
        .zip(groups)
        .map(|(search, group)| {
            search
                .hits
                .iter()
                .map(|hit| {
                    context_item_from_hit(
                        hit,
                        workspace.source_root(),
                        Some(workspace),
                        media_signer,
                        group,
                    )
                })
                .collect()
        })
        .collect()
}

fn build_context_result(
    root: &Path,
    workspace: &Workspace,
    request: &NormalizedContextRequest,
    bundles: Vec<(IndexResultGroup, Vec<SearchPlanResult>)>,
    group_limit: usize,
) -> Result<ContextResult, EngineError> {
    let groups = &request.groups;
    let mut group_results = context_group_results(groups);
    let mut items = Vec::new();
    let mut timings = Vec::new();
    let mut routes = Vec::new();
    let mut stage_traces = Vec::new();
    // Load the read-only media signer once per search response.
    let media_signer =
        crate::api::media::MediaHandleSigner::from_workspace_read_only(Some(workspace));
    let mut result_groups = Vec::with_capacity(bundles.len());
    for (mut pool, searches) in bundles {
        let group_items = search_group_items(&searches, groups, workspace, media_signer.as_ref())?;
        let merged = merge_group_items(
            &group_items,
            &searches,
            groups,
            workspace,
            media_signer.as_ref(),
            group_limit,
        )?;
        pool.item_start = items.len();
        pool.item_count = merged.len();
        items.extend(merged);
        for ((result, local), search) in group_results.iter_mut().zip(group_items).zip(searches) {
            timings.extend(search.timings);
            if let Some(mut trace) = search.stage_trace {
                trace.group_id.clone_from(&result.id);
                stage_traces.push(trace);
            }
            if !search.routes.is_empty() {
                result.result_groups.push(IndexResultGroup {
                    kinds: if search
                        .routes
                        .iter()
                        .any(|r| r.mode == ContextRouteMode::Vector)
                    {
                        pool.kinds.clone()
                    } else {
                        vec![CollectionKind::Text]
                    },
                    item_start: result.items.len(),
                    item_count: local.len(),
                    ..pool.clone()
                });
                result.items.extend(local);
                if result_groups.is_empty() {
                    routes.extend(
                        search
                            .routes
                            .into_iter()
                            .map(|route| IndexRouteDiagnostics {
                                id: route.id,
                                mode: route.mode,
                                query: route.query,
                            }),
                    );
                }
            }
        }
        result_groups.push(pool);
    }
    let hits_returned = items.len();
    Ok(ContextResult {
        freshness: None,
        background_refresh: None,
        indexing: None,
        query: request.display_query.clone(),
        root: root.to_path_buf(),
        source: ContextSource::Index,
        coverage: ContextCoverage::RankedSample,
        workspace_index: Some(ContextWorkspaceIndex {
            root: workspace.source_root().to_path_buf(),
            path: workspace.layout().storage_dir().to_path_buf(),
            scan: Some(workspace.shared_scan()),
            images_enabled: workspace.index().descriptor().is_some_and(|descriptor| {
                descriptor.embedding_model_for(ContentKind::Image).is_some()
            }),
        }),
        items,
        stage_traces,
        group_results,
        diagnostics: ContextDiagnostics {
            empty_reason: (hits_returned == 0).then_some(EmptyReason::NoMatches),
            index: Some(IndexDiagnostics {
                hits_returned,
                result_groups,
                query_groups: groups
                    .iter()
                    .map(|group| IndexQueryGroupDiagnostics {
                        id: group.id.clone(),
                        query: group.query.clone(),
                        role: group.role,
                    })
                    .collect(),
                routes,
            }),
            rg: None,
            structure: None,
            timings,
        },
    })
}

fn context_group_limit(limit: Option<usize>, group_count: usize) -> usize {
    limit.unwrap_or_else(|| {
        let group_count = group_count.max(1);
        if group_count <= 3 {
            DEFAULT_CONTEXT_LIMIT
        } else {
            DEFAULT_CONTEXT_TOTAL_LIMIT.div_ceil(group_count).max(1)
        }
    })
}

#[cfg(test)]
pub(super) fn context_item_from_hit_for_test(
    hit: &SearchHit,
    workspace_root: &Path,
    group_id: &str,
    query: &str,
) -> Result<ContextItem, EngineError> {
    let group = NormalizedContextGroup {
        id: group_id.to_owned(),
        query: query.to_owned(),
        role: ContextQueryGroupRole::Primary,
        routes: Vec::new(),
        route_group_ids: Vec::new(),
    };
    context_item_from_hit(hit, workspace_root, None, None, &group)
}

#[allow(clippy::too_many_lines)]
fn context_item_from_hit(
    hit: &SearchHit,
    workspace_root: &Path,
    workspace: Option<&Workspace>,
    media_signer: Option<&crate::api::media::MediaHandleSigner>,
    group: &NormalizedContextGroup,
) -> Result<ContextItem, EngineError> {
    let target = context_item_target(hit)?;
    let is_word = matches!(hit.entity.source_range(), Range::Word(_))
        || matches!(hit.entity.metadata(), Some(EntityMetadata::Word(_)));
    let (excerpt_range, match_ranges, retrieval_evidence) = if is_word {
        let fts_config = workspace
            .and_then(|w| w.index().descriptor())
            .map(crate::domain::IndexDescriptor::fts);
        let mut word_ev =
            super::word_evidence::build_word_hit_evidence(hit, &group.id, fts_config.as_ref())?;
        // D22: Merge retrieval evidence, match_ranges, and excerpt_range from genuinely aggregated
        // shared-evidence Word hits (each evaluated safely against its own Entity!).
        for covered in &hit.covered_hits {
            let covered_is_word = matches!(covered.entity.source_range(), Range::Word(_))
                || matches!(covered.entity.metadata(), Some(EntityMetadata::Word(_)));
            if !covered_is_word {
                continue;
            }
            let cov_ev = super::word_evidence::build_word_hit_evidence(
                covered,
                &group.id,
                fts_config.as_ref(),
            )?;
            super::word_evidence::merge_excerpt_ranges(
                &mut word_ev.excerpt_range,
                cov_ev.excerpt_range.as_ref(),
            );
            for mr in cov_ev.match_ranges {
                if !word_ev.match_ranges.contains(&mr) {
                    word_ev.match_ranges.push(mr);
                }
            }
            for ev in cov_ev.retrieval_evidence {
                let duplicate = word_ev.retrieval_evidence.iter().any(|existing| {
                    existing.original_query_group_id == ev.original_query_group_id
                        && existing.route_id == ev.route_id
                        && existing.fragment_id == ev.fragment_id
                        && existing.query == ev.query
                });
                if !duplicate {
                    word_ev.retrieval_evidence.push(ev);
                }
            }
        }
        (
            hit.nested_excerpt
                .clone()
                .or(word_ev.excerpt_range)
                .or(target.excerpt_range),
            word_ev.match_ranges,
            word_ev.retrieval_evidence,
        )
    } else {
        (target.excerpt_range, Vec::new(), Vec::new())
    };
    let media_focus_spans =
        entity_local_focus_spans(&target.content_range, &match_ranges, excerpt_range.as_ref());
    let mut media = crate::api::media::context_media_for_entity(
        media_signer,
        &hit.file,
        &hit.entity,
        &media_focus_spans,
    );
    if is_word {
        // D22 / T23: Losslessly preserve ALL unique media references from genuinely aggregated Word
        // siblings on `ContextItem`; delivery-layer attachment and serialized byte budgets handle
        // explicit omission reporting and recoverable handle issuance!
        for covered in &hit.covered_hits {
            let covered_media = crate::api::media::context_media_for_entity(
                media_signer,
                &covered.file,
                &covered.entity,
                &[],
            );
            for mut item in covered_media {
                // A sibling's byte offset belongs to its own text, never the displayed entity.
                item.anchor_byte_offset = None;
                if !media
                    .iter()
                    .any(|existing| existing.occurrence_id == item.occurrence_id)
                {
                    media.push(item);
                }
            }
        }
    }
    Ok(ContextItem {
        kind: ContextItemKind::IndexedEntity,
        rank: hit.rank,
        absolute_path: workspace_root.join(hit.file.relative_path()),
        relative_path: hit.file.relative_path().to_path_buf(),
        range: ContentRange::from_entity(&hit.entity),
        excerpt_range,
        content_range: target.content_range,
        match_ranges,
        content: target.content,
        outline: crate::extraction::code_outline(
            hit.file.relative_path().as_ref(),
            hit.entity.content(),
            hit.entity.metadata(),
        ),
        content_windows: Vec::new(),
        pdf_boxes: crate::api::context::result::PdfBox::from_entity(&hit.entity),
        source_page_spans: crate::api::context::result::ContextPageSpan::from_entity(&hit.entity),
        media,
        retrieval_evidence,
        embedding_truncated: hit
            .evidence
            .iter()
            .any(|ev| ev.fragment.embedding_truncated),
        content_role: Some(target.content_role),
        status: file_freshness_status(workspace_root, &hit.file, hit.entity.content().kind()),
        score: Some(hit.score),
        matched_by: hit.matched_by,
        metadata: hit.entity.metadata().cloned(),
        entity_id: Some(hit.entity.id().as_str().to_owned()),
        container: None,
        trace: hit.trace.clone(),
        query_groups: vec![ContextQueryGroupMatch {
            id: group.id.clone(),
            query: group.query.clone(),
            role: group.role,
            rank: hit.rank,
            matched_by: hit.matched_by,
        }],
        selection_reason: None,
        coverage_group: None,
    })
}

/// A group can omit a shortlisted method because its class contains it. If
/// another group displaces that class, reconsider the group's original methods.
fn merge_group_items(
    group_items: &[Vec<ContextItem>],
    searches: &[SearchPlanResult],
    groups: &[NormalizedContextGroup],
    workspace: &Workspace,
    media_signer: Option<&crate::api::media::MediaHandleSigner>,
    group_limit: usize,
) -> Result<Vec<ContextItem>, EngineError> {
    let workspace_root = workspace.source_root();
    let coverage_groups = groups
        .iter()
        .filter(|group| group.role == ContextQueryGroupRole::Primary)
        .map(|group| group.id.clone())
        .collect::<Vec<_>>();
    let mut selected = select_and_rank_context_items(
        group_items.iter().flatten().cloned().collect(),
        &coverage_groups,
    );
    if groups.len() <= 1
        || !searches
            .iter()
            .flat_map(|search| &search.hits)
            .any(|hit| !hit.covered_hits.is_empty())
    {
        return Ok(selected);
    }
    let mut selected_ids: std::collections::HashSet<_> = selected
        .iter()
        .filter_map(|item| item.entity_id.as_deref())
        .collect();
    let mut recovered = Vec::new();
    for (search, group) in searches.iter().zip(groups) {
        let mut candidates: Vec<_> = search
            .hits
            .iter()
            .filter(|hit| {
                !hit.covered_hits.is_empty() && !selected_ids.contains(hit.entity.id().as_str())
            })
            .flat_map(|hit| &hit.covered_hits)
            .collect();
        if candidates.is_empty() {
            continue;
        }
        // Fill a vacancy with new source before adding another group's evidence
        // to an entity already in the merged list.
        candidates.sort_by_key(|hit| (selected_ids.contains(hit.entity.id().as_str()), hit.rank));
        let kept = search
            .hits
            .iter()
            .filter(|hit| selected_ids.contains(hit.entity.id().as_str()))
            .count();
        let mut available = group_limit.saturating_sub(kept);
        for hit in candidates {
            if available == 0 {
                break;
            }
            let path = workspace_root.join(hit.file.relative_path());
            let range = ContentRange::from_entity(&hit.entity);
            let id = hit.entity.id().as_str();
            if !selected_ids.contains(id)
                && (nested_code_range(&path, &range, &selected)
                    || nested_code_range(&path, &range, &recovered))
            {
                continue;
            }
            recovered.push(context_item_from_hit(
                hit,
                workspace_root,
                Some(workspace),
                media_signer,
                group,
            )?);
            selected_ids.insert(id);
            available -= 1;
        }
    }
    if recovered.is_empty() {
        return Ok(selected);
    }
    selected.extend(recovered);
    Ok(select_and_rank_context_items(selected, &coverage_groups))
}

fn select_and_rank_context_items(
    items: Vec<ContextItem>,
    coverage_group_ids: &[String],
) -> Vec<ContextItem> {
    let mut deduped: Vec<ContextItem> = Vec::new();
    for item in items {
        let key = context_item_dedupe_key(&item);
        if let Some(existing) = deduped
            .iter_mut()
            .find(|candidate| context_item_dedupe_key(candidate) == key)
        {
            merge_query_group_matches(&mut existing.query_groups, &item.query_groups);
            existing.matched_by = merged_matched_by(&existing.query_groups);
            super::word_evidence::merge_retrieval_evidence(
                &mut existing.retrieval_evidence,
                &item.retrieval_evidence,
            );
            super::word_evidence::merge_match_ranges(
                &mut existing.match_ranges,
                &item.match_ranges,
            );
            super::word_evidence::merge_excerpt_ranges(
                &mut existing.excerpt_range,
                item.excerpt_range.as_ref(),
            );
            for media in &item.media {
                if !existing
                    .media
                    .iter()
                    .any(|m| m.occurrence_id == media.occurrence_id)
                {
                    existing.media.push(media.clone());
                }
            }
            existing.embedding_truncated |= item.embedding_truncated;
        } else {
            deduped.push(item);
        }
    }
    deduped.sort_by(compare_global_rank);
    let mut prioritized = Vec::new();

    for group_id in coverage_group_ids {
        if prioritized.len() >= DEFAULT_CONTEXT_PRIORITY_LIMIT {
            break;
        }
        let best = deduped
            .iter()
            .enumerate()
            .filter(|(_, item)| query_group_match(item, group_id).is_some())
            .filter(|(_, item)| !nested_in_selection(item, &prioritized))
            .min_by(|(_, left), (_, right)| compare_group_rank(left, right, group_id));
        if let Some((index, _)) = best {
            let mut candidate = deduped.remove(index);
            candidate.selection_reason = Some(ContextSelectionReason::Coverage);
            candidate.coverage_group = Some(group_id.clone());
            prioritized.push(candidate);
        }
    }
    for mut candidate in deduped {
        if nested_in_selection(&candidate, &prioritized) {
            continue;
        }
        candidate.selection_reason = (prioritized.len() < DEFAULT_CONTEXT_PRIORITY_LIMIT)
            .then_some(ContextSelectionReason::GlobalFill);
        candidate.coverage_group = None;
        prioritized.push(candidate);
    }
    for (index, item) in prioritized.iter_mut().enumerate() {
        item.rank = index + 1;
    }
    prioritized
}

fn nested_in_selection(item: &ContextItem, selected: &[ContextItem]) -> bool {
    matches!(item.metadata, Some(EntityMetadata::Code(_)))
        && nested_code_range(&item.absolute_path, &item.range, selected)
}

fn nested_code_range(path: &Path, range: &ContentRange, selected: &[ContextItem]) -> bool {
    selected.iter().any(|other| {
        other.absolute_path == path
            && matches!(other.metadata, Some(EntityMetadata::Code(_)))
            && range.is_nested_with(&other.range)
    })
}

fn merge_query_group_matches(
    target: &mut Vec<ContextQueryGroupMatch>,
    additional: &[ContextQueryGroupMatch],
) {
    for item in additional {
        if let Some(existing) = target.iter_mut().find(|candidate| candidate.id == item.id) {
            if item.rank < existing.rank {
                *existing = item.clone();
            }
        } else {
            target.push(item.clone());
        }
    }
    target.sort_by_key(|item| context_group_number(&item.id));
}

fn merged_matched_by(matches: &[ContextQueryGroupMatch]) -> MatchedBy {
    let has_fts = matches
        .iter()
        .any(|item| matches!(item.matched_by, MatchedBy::Fts | MatchedBy::FtsAndVector));
    let has_vector = matches
        .iter()
        .any(|item| matches!(item.matched_by, MatchedBy::Vector | MatchedBy::FtsAndVector));
    match (has_fts, has_vector) {
        (true, true) => MatchedBy::FtsAndVector,
        (false, true) => MatchedBy::Vector,
        (true | false, false) => MatchedBy::Fts,
    }
}

fn compare_global_rank(left: &ContextItem, right: &ContextItem) -> std::cmp::Ordering {
    global_rrf_score(right)
        .total_cmp(&global_rrf_score(left))
        .then_with(|| best_group_rank(left).cmp(&best_group_rank(right)))
        .then_with(|| first_group_number(left).cmp(&first_group_number(right)))
        .then_with(|| context_item_dedupe_key(left).cmp(&context_item_dedupe_key(right)))
}

fn global_rrf_score(item: &ContextItem) -> f64 {
    item.query_groups
        .iter()
        .map(|group| 1.0 / (CONTEXT_GROUP_RRF_K + rank_as_f64(group.rank)))
        .sum()
}

fn compare_group_rank(
    left: &ContextItem,
    right: &ContextItem,
    group_id: &str,
) -> std::cmp::Ordering {
    let left_rank = query_group_match(left, group_id).map_or(usize::MAX, |group| group.rank);
    let right_rank = query_group_match(right, group_id).map_or(usize::MAX, |group| group.rank);
    left_rank
        .cmp(&right_rank)
        .then_with(|| compare_global_rank(left, right))
}

fn query_group_match<'item>(
    item: &'item ContextItem,
    group_id: &str,
) -> Option<&'item ContextQueryGroupMatch> {
    item.query_groups.iter().find(|group| group.id == group_id)
}

fn best_group_rank(item: &ContextItem) -> usize {
    item.query_groups
        .iter()
        .map(|group| group.rank)
        .min()
        .unwrap_or(usize::MAX)
}

fn first_group_number(item: &ContextItem) -> usize {
    item.query_groups
        .iter()
        .map(|group| context_group_number(&group.id))
        .min()
        .unwrap_or(usize::MAX)
}

fn context_group_number(id: &str) -> usize {
    id.strip_prefix('Q')
        .and_then(|value| value.parse().ok())
        .unwrap_or(usize::MAX)
}

fn context_item_dedupe_key(item: &ContextItem) -> String {
    item.entity_id.as_ref().map_or_else(
        || format!("range:{}:{:?}", item.absolute_path.display(), item.range),
        |id| format!("entity:{id}"),
    )
}

struct ContextItemTarget {
    content: String,
    content_range: ContentRange,
    content_role: ContextContentRole,
    excerpt_range: Option<ContentRange>,
}

fn context_item_target(hit: &SearchHit) -> Result<ContextItemTarget, EngineError> {
    let (content_range, excerpt) = hit_source_ranges(hit)?;
    Ok(ContextItemTarget {
        content: content_to_text(hit.entity.content()),
        content_range,
        content_role: ContextContentRole::Source,
        excerpt_range: hit.nested_excerpt.clone().or(excerpt),
    })
}

pub(super) fn hit_source_ranges(
    hit: &SearchHit,
) -> Result<(ContentRange, Option<ContentRange>), EngineError> {
    let Some(evidence) = hit.evidence.first() else {
        return Ok((ContentRange::from_entity(&hit.entity), None));
    };
    let fragment = &evidence.fragment;
    let invalid_fragment = |error| {
        EngineError::storage_failure(format!(
            "invalid search fragment {}: {error}",
            fragment.id.as_str()
        ))
    };
    match (&fragment.range, hit.entity.content()) {
        (Range::Full, _) => Ok((ContentRange::from_entity(&hit.entity), None)),
        (Range::Byte(range), Content::Text(text) | Content::Code(text)) => {
            let start = usize::try_from(range.start_offset()).map_err(|_| {
                invalid_fragment(EngineError::invalid_argument(
                    "fragment start offset exceeds platform limits",
                ))
            })?;
            let end = usize::try_from(range.end_offset()).map_err(|_| {
                invalid_fragment(EngineError::invalid_argument(
                    "fragment end offset exceeds platform limits",
                ))
            })?;
            let excerpt =
                ContentRange::project_text(&hit.entity, start..end).map_err(invalid_fragment)?;
            // Fragments locate evidence; full previews retain the complete entity.
            let whole =
                ContentRange::project_text(&hit.entity, 0..text.len()).map_err(invalid_fragment)?;
            Ok((whole, Some(excerpt)))
        }
        _ => Err(invalid_fragment(EngineError::invalid_argument(
            "fragments use Full or entity-relative byte ranges for text and code; images require Full",
        ))),
    }
}

fn entity_local_focus_spans(
    content_range: &ContentRange,
    match_ranges: &[ContentRange],
    excerpt_range: Option<&ContentRange>,
) -> Vec<std::ops::Range<usize>> {
    let origin = content_range.byte_interval().map_or(0, |(s, _)| s);
    let to_local = |range: &ContentRange| -> Option<std::ops::Range<usize>> {
        let (s, e) = range.byte_interval()?;
        let ls = usize::try_from(s.saturating_sub(origin)).ok()?;
        let le = usize::try_from(e.saturating_sub(origin)).ok()?;
        Some(ls..le.max(ls))
    };
    let spans: Vec<std::ops::Range<usize>> = match_ranges.iter().filter_map(to_local).collect();
    if !spans.is_empty() {
        return spans;
    }
    excerpt_range.and_then(to_local).into_iter().collect()
}

fn rank_as_f64(rank: usize) -> f64 {
    f64::from(u32::try_from(rank).unwrap_or(u32::MAX))
}

fn content_to_text(content: &Content<crate::domain::ImageSummary>) -> String {
    match content {
        Content::Text(text) | Content::Code(text) => text.clone(),
        Content::Image(image) => {
            format!("[image:{} bytes={}]", image.format.as_str(), image.byte_len)
        }
        Content::MediaRef(media) => media.proxy_text.clone().unwrap_or_else(|| {
            format!(
                "[media:{} {}x{} bytes={}]",
                media.mime, media.width, media.height, media.byte_size
            )
        }),
    }
}

#[cfg(test)]
mod fragment_tests;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::api::context::{
        ContextOptions,
        options::{ContextRoute, ContextRouteMode},
        result::{
            ContentRange, ContextContentRole, ContextItem, ContextItemKind, ContextItemStatus,
            ContextQueryGroupMatch, ContextQueryGroupRole, ContextSelectionReason, MatchedBy,
        },
    };

    use super::{ContentKind, normalize_context_request, select_and_rank_context_items};

    #[test]
    fn pdf_context_returns_full_entity_and_maps_fragment_to_its_physical_page() {
        use crate::{
            domain::{
                ByteRange, Content, Entity, EntityFragment, EntityId, FileId, FileIndexStatus,
                FileRecord, FileSnapshot, FragmentId, PdfBlock, PdfSourceMap, PdfSourcePart, Range,
                SourcePath,
            },
            pipelines::indexed_search::pipeline::{SearchEvidence, SearchHit},
        };
        let text = "# Recovery\n\n等待 starts here\ncontinuation on the next physical page";
        let split = text.find("continuation").expect("split");
        let content = Content::Text(text.into());
        let part = |range, page, id| PdfSourcePart {
            range,
            block: PdfBlock {
                page,
                id,
                page_width: 612.0,
                page_height: 792.0,
                bbox: None,
            },
        };
        let map = PdfSourceMap {
            markdown_start: 100,
            text_len: text.len(),
            parts: vec![part(0..split, 2, 1), part(split..text.len(), 4, 2)],
        };
        let source_range = Range::Pdf(map.locate(0..map.text_len).expect("location").into());
        let file_id = FileId::new(1);
        let id = EntityId::new(file_id, &content, &source_range).expect("ID");
        let fragment = EntityFragment::simple(
            FragmentId::new(&id, 0),
            Range::Byte(
                ByteRange::new(
                    u64::try_from(split).expect("start"),
                    u64::try_from(text.len()).expect("end"),
                )
                .expect("range"),
            ),
        );
        let hit = SearchHit {
            entity: Entity::new(
                id,
                file_id,
                source_range,
                content,
                None,
                vec![fragment.clone()],
            )
            .expect("entity")
            .with_source_map(Some(std::sync::Arc::new(map)))
            .expect("source map")
            .search_projection(),
            file: FileRecord::new(
                file_id,
                SourcePath::new("manual.pdf").expect("path"),
                FileSnapshot {
                    size_bytes: 42,
                    modified_epoch_ms: None,
                    content_hash: None,
                },
                FileIndexStatus::NotIndexed,
            )
            .expect("file"),
            evidence: vec![SearchEvidence::simple(fragment)],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
        };
        let target = super::context_item_target(&hit).expect("context");
        assert_eq!(target.content, text);
        assert_eq!(
            target.content_range,
            ContentRange::Pdf {
                pages: vec![2, 4],
                start_byte_offset: 100,
                end_byte_offset: 100 + text.len(),
            }
        );
        assert_eq!(
            target.excerpt_range,
            Some(ContentRange::Pdf {
                pages: vec![4],
                start_byte_offset: 100 + split,
                end_byte_offset: 100 + text.len(),
            })
        );
        assert_eq!(target.content_range.start_line(), None);
    }

    #[test]
    fn best_fragment_preserves_evidence_and_returns_the_complete_entity() {
        use crate::{
            domain::{
                ByteRange, Content, Entity, EntityFragment, EntityId, FileId, FileIndexStatus,
                FileRecord, FileSnapshot, FragmentId, Range, TextRange,
            },
            pipelines::indexed_search::pipeline::{SearchEvidence, SearchHit},
        };
        let file_id = FileId::new(1);
        let source = "A中😀\r\nβeta\n尾";
        let source_range = Range::Text(
            TextRange::from_coordinates(9, 9 + source.len(), 2, 4, 2, 3).expect("range"),
        );
        let fragment_range = Range::Byte(ByteRange::new(1, 12).expect("ordered byte offsets"));
        let fragment_source_range = Range::Text(
            TextRange::from_coordinates(10, 21, 2, 3, 3, 2).expect("fragment source range"),
        );
        let content = Content::Text(source.into());
        let entity_id = EntityId::new(file_id, &content, &source_range).expect("entity id");
        let fragment = EntityFragment::simple(FragmentId::new(&entity_id, 0), fragment_range);
        let full = EntityFragment::simple(FragmentId::new(&entity_id, 1), Range::Full);
        let mut hit = SearchHit {
            entity: Entity::new(
                entity_id,
                file_id,
                source_range.clone(),
                content,
                None,
                vec![fragment.clone(), full.clone()],
            )
            .expect("entity")
            .search_projection(),
            file: FileRecord::new(
                file_id,
                crate::domain::SourcePath::new("file.txt").expect("source path"),
                FileSnapshot {
                    size_bytes: (9 + source.len()) as u64,
                    modified_epoch_ms: None,
                    content_hash: None,
                },
                FileIndexStatus::NotIndexed,
            )
            .expect("file"),
            evidence: vec![
                SearchEvidence::simple(fragment),
                SearchEvidence::simple(full),
            ],
            nested_excerpt: None,
            covered_hits: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
        };
        let target = super::context_item_target(&hit).expect("fragment content");
        assert_eq!(target.content_role, ContextContentRole::Source);
        assert_eq!(target.content, source);
        assert_eq!(
            target.excerpt_range,
            Some(fragment_source_range.clone().into())
        );
        assert_eq!(target.content_range, source_range.clone().into());
        assert_eq!(hit.entity.content(), &Content::Text(source.into()));
        let request = normalize_context_request(&ContextOptions {
            query: Some("source".into()),
            ..ContextOptions::default()
        })
        .expect("request");
        let item = super::context_item_from_hit(
            &hit,
            std::path::Path::new("."),
            None,
            None,
            &request.groups[0],
        )
        .expect("context item");
        assert_eq!(item.range, source_range.clone().into());
        assert_eq!(
            item.excerpt_range,
            Some(fragment_source_range.clone().into())
        );
        assert_eq!(item.content_range, source_range.clone().into());
        assert_eq!(item.content, source);
        hit.evidence.reverse();
        let target = super::context_item_target(&hit).expect("full content");
        assert_eq!(target.content, source);
        assert_eq!(target.content_range, source_range.clone().into());
        assert_eq!(
            target.excerpt_range, None,
            "full fragments do not create an excerpt range"
        );
        hit.evidence[0].fragment.range =
            Range::Byte(ByteRange::new(0, 999).expect("ordered byte offsets"));
        let error = super::context_item_target(&hit)
            .err()
            .expect("invalid fragment must fail");
        assert_eq!(error.code(), crate::EngineError::STORAGE_FAILURE);
    }

    #[test]
    fn markdown_eof_fragments_keep_their_own_source_coordinates() {
        use crate::{
            domain::{
                Content, Entity, EntityFragment, EntityId, FileFormat, FileId, FileIndexStatus,
                FileRecord, FileSnapshot, FragmentId, Range, SourcePath,
            },
            extraction::{ChunkOptions, TextSource, extract_for_indexing},
            pipelines::indexed_search::pipeline::{SearchEvidence, SearchHit},
        };
        for newline in ["", "\n", "\r\n"] {
            let source = format!("# Heading\nprefix {} needle{newline}", "x".repeat(5_000));
            let relative_path = SourcePath::new("sample.md").expect("source path");
            let input = TextSource {
                relative_path: relative_path.as_path(),
                formats: &[FileFormat::Markdown],
                text: &source,
            };
            let extracted = extract_for_indexing(input, ChunkOptions::default())
                .expect("default Markdown extraction")
                .fragments
                .remove(0);
            let file_id = FileId::new(1);
            let id = EntityId::new(file_id, &extracted.content, &extracted.source_range)
                .expect("entity ID");
            let fragment = EntityFragment::simple(
                FragmentId::new(&id, 0),
                extracted
                    .fragments
                    .last()
                    .expect("EOF fragment")
                    .range
                    .clone(),
            );
            let Range::Byte(bytes) = fragment.range else {
                panic!("chunked source")
            };
            let hit = SearchHit {
                entity: Entity::new(
                    id,
                    file_id,
                    extracted.source_range,
                    extracted.content,
                    extracted.metadata,
                    vec![fragment.clone()],
                )
                .expect("entity")
                .search_projection(),
                file: FileRecord::new(
                    file_id,
                    relative_path,
                    FileSnapshot {
                        size_bytes: source.len() as u64,
                        modified_epoch_ms: None,
                        content_hash: None,
                    },
                    FileIndexStatus::NotIndexed,
                )
                .expect("file"),
                evidence: vec![SearchEvidence::simple(fragment)],
                nested_excerpt: None,
                covered_hits: Vec::new(),
                rank: 1,
                score: 1.0,
                matched_by: MatchedBy::Fts,
                trace: None,
            };
            let target = super::context_item_target(&hit).expect("source fragment");
            let start = usize::try_from(bytes.start_offset()).expect("start");
            let end = usize::try_from(bytes.end_offset()).expect("end");
            assert!(start > "# Heading\nprefix ".len());
            assert_eq!(target.content, source);
            assert_eq!(target.content_range.start_line(), Some(1));
            assert_eq!(target.content_range.last_line(), Some(2));
            let matched = crate::utils::text_range_from_offsets(
                &source,
                &crate::utils::line_byte_offsets(&source),
                start,
                end,
            )
            .expect("original fragment range");
            assert_eq!(target.excerpt_range, Some(Range::Text(matched).into()));
            assert_eq!(target.content.ends_with('\n'), !newline.is_empty());
            assert!(matches!(hit.entity.content(), Content::Text(_)));
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "The complete fixture keeps relocation, subdirectory lookup, and freshness checks in one scenario"
    )]
    fn resolves_context_paths_and_freshness_after_workspace_relocation() {
        use crate::{
            domain::{
                Content, Entity, EntityFragment, EntityId, FileId, FileIndexStatus, FileRecord,
                FileSnapshot, FragmentId, IndexDescriptor, IndexState, Range, TextRange, Workspace,
                WorkspaceLayout,
                model::{EmbeddingMetric, EmbeddingModelInfo},
            },
            pipelines::indexed_search::pipeline::{SearchHit, SearchPlanResult},
            utils::sha256_hex,
        };

        let directory = tempfile::tempdir().expect("temporary directory");
        let base = directory.path().canonicalize().expect("source parent");
        let original_root = base.join("original");
        let moved_root = base.join("moved");
        std::fs::create_dir_all(original_root.join("src")).expect("source directory");
        let content = "source contents";
        std::fs::write(original_root.join("src/file.txt"), content).expect("source file");
        let source = FileRecord::new(
            FileId::new(1),
            crate::domain::SourcePath::new("src/file.txt").expect("source path"),
            FileSnapshot {
                size_bytes: content.len() as u64,
                modified_epoch_ms: None,
                content_hash: Some(sha256_hex(content.as_bytes())),
            },
            FileIndexStatus::NotIndexed,
        )
        .expect("file");
        let mut file = source.clone();
        file.set_index_status(FileIndexStatus::Indexed {
            indexed_epoch_ms: 0,
            entity_count: 1,
        })
        .expect("indexed file");
        let source_range = Range::Text(
            TextRange::from_coordinates(0, content.len(), 1, 1, 0, content.len()).expect("range"),
        );
        let content = Content::Text(content.to_owned());
        let id = EntityId::new(source.id(), &content, &source_range).expect("entity id");
        let fragment = EntityFragment::simple(FragmentId::new(&id, 0), Range::Full);
        let search = SearchPlanResult {
            routes: Vec::new(),
            stage_trace: None,
            hits: vec![SearchHit {
                entity: Entity::new(id, source.id(), source_range, content, None, vec![fragment])
                    .expect("entity")
                    .search_projection(),
                file: file.clone(),
                evidence: Vec::new(),
                nested_excerpt: None,
                covered_hits: Vec::new(),
                rank: 1,
                score: 1.0,
                matched_by: MatchedBy::Fts,
                trace: None,
            }],
            timings: Vec::new(),
        };
        let request = normalize_context_request(&ContextOptions {
            query: Some("source".to_owned()),
            ..ContextOptions::default()
        })
        .expect("request");
        let index = IndexState::Enabled(Box::new(
            IndexDescriptor::new(
                crate::domain::FtsConfig::default(),
                std::collections::BTreeMap::new(),
                std::collections::BTreeMap::new(),
                EmbeddingModelInfo::new(
                    crate::domain::model::ModelInfo::new(
                        "local".to_owned(),
                        "fixture".to_owned(),
                        [
                            crate::domain::ContentKind::Text,
                            crate::domain::ContentKind::Code,
                            crate::domain::ContentKind::Image,
                        ],
                        32,
                    )
                    .expect("valid model metadata"),
                    2,
                    EmbeddingMetric::Cosine,
                    None,
                    None,
                )
                .expect("valid embedding metadata"),
                false,
                crate::domain::ImageIndexing::Auto,
            )
            .expect("index descriptor"),
        ));

        let generation = uuid::Uuid::new_v4().to_string();
        for root in [&original_root, &moved_root] {
            if root == &moved_root {
                std::fs::rename(&original_root, &moved_root).expect("move workspace");
            }
            let workspace = Workspace::new(
                root,
                WorkspaceLayout::new(root).expect("layout"),
                crate::domain::ScanRules::default(),
                crate::workspace::CURRENT_INDEX_VERSION,
                Some(generation.clone()),
                0,
                0,
                None,
                index.clone(),
            )
            .expect("workspace");
            // The request may start in a subdirectory; source paths retain the workspace base.
            let requested_root = root.join("src");
            let result = super::build_context_result(
                &requested_root,
                &workspace,
                &request,
                vec![(
                    super::ranking_groups(
                        &workspace
                            .index()
                            .descriptor()
                            .expect("index")
                            .content_indexes(),
                    )
                    .remove(0),
                    vec![search.clone()],
                )],
                10,
            )
            .expect("context result");
            assert_eq!(result.root, requested_root);
            let workspace_index = result.workspace_index.as_ref().expect("workspace index");
            assert_eq!(workspace_index.root, *root);
            assert_eq!(workspace_index.path, root.join(".zvec-grep"));
            assert_eq!(result.items[0].absolute_path, root.join("src/file.txt"));
            assert_eq!(result.items[0].relative_path, PathBuf::from("src/file.txt"));
            assert_eq!(result.items[0].status, ContextItemStatus::Fresh);
        }
        assert_eq!(
            super::file_freshness_status(&original_root, &file, ContentKind::Text),
            ContextItemStatus::PossiblyStale
        );
        std::fs::write(moved_root.join("src/file.txt"), "changed contents")
            .expect("change moved source");
        assert_eq!(
            super::file_freshness_status(&moved_root, &file, ContentKind::Text),
            ContextItemStatus::PossiblyStale
        );
        let mut future_indexed = file;
        future_indexed
            .set_index_status(FileIndexStatus::Indexed {
                indexed_epoch_ms: u64::MAX,
                entity_count: 1,
            })
            .expect("future indexed file");
        assert_eq!(
            super::file_freshness_status(&moved_root, &future_indexed, ContentKind::Text),
            ContextItemStatus::PossiblyStale,
            "an index clock ahead of file mtime does not prove the source is unchanged"
        );
    }

    #[test]
    fn image_freshness_uses_metadata_even_when_the_original_hash_still_matches() {
        use crate::domain::{FileId, FileIndexStatus, FileRecord, FileSnapshot, SourcePath};
        let root = tempfile::tempdir().expect("root");
        let bytes = b"unchanged";
        std::fs::write(root.path().join("picture.png"), bytes).expect("source");
        let file = FileRecord::new(
            FileId::new(1),
            SourcePath::new("picture.png").expect("path"),
            FileSnapshot {
                size_bytes: bytes.len() as u64,
                modified_epoch_ms: Some(1),
                content_hash: Some(crate::utils::sha256_hex(bytes)),
            },
            FileIndexStatus::NotIndexed,
        )
        .expect("file");
        assert_eq!(
            super::file_freshness_status(root.path(), &file, ContentKind::Image),
            ContextItemStatus::PossiblyStale
        );
    }

    #[test]
    fn source_freshness_requires_a_snapshot_mismatch_or_missing_file() {
        use crate::domain::{FileId, FileIndexStatus, FileRecord, FileSnapshot, SourcePath};

        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("source.txt");
        std::fs::write(&path, "source contents").expect("source");
        let mut file = FileRecord::new(
            FileId::new(1),
            SourcePath::new("source.txt").expect("source path"),
            FileSnapshot {
                size_bytes: 15,
                modified_epoch_ms: None,
                content_hash: None,
            },
            FileIndexStatus::NotIndexed,
        )
        .expect("file");
        assert_eq!(
            super::file_freshness_status(directory.path(), &file, ContentKind::Text),
            ContextItemStatus::Fresh,
            "missing index/mtime/hash proof is not evidence of an updated file"
        );
        file.set_snapshot(FileSnapshot {
            content_hash: Some(crate::utils::sha256_hex(b"source contents")),
            ..file.snapshot().clone()
        })
        .expect("file snapshot");
        assert_eq!(
            super::file_freshness_status(directory.path(), &file, ContentKind::Text),
            ContextItemStatus::Fresh
        );
        std::fs::write(&path, "edited contents").expect("same-size update");
        assert_eq!(
            super::file_freshness_status(directory.path(), &file, ContentKind::Text),
            ContextItemStatus::PossiblyStale
        );
        std::fs::remove_file(&path).expect("remove source");
        assert_eq!(
            super::file_freshness_status(directory.path(), &file, ContentKind::Text),
            ContextItemStatus::PossiblyStale
        );
    }

    #[test]
    fn normalizes_primary_and_supplemental_query_groups() {
        let mut options = ContextOptions {
            query: Some(" alpha ".to_owned()),
            queries: vec![" beta ".to_owned()],
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Fts,
                query: " gamma ".to_owned(),
            }],
            ..ContextOptions::default()
        };
        let request = normalize_context_request(&options).expect("normalized context request");

        assert_eq!(request.display_query, "alpha | beta");
        assert_eq!(request.groups.len(), 3);
        assert_eq!(request.groups[0].id, "Q1");
        assert_eq!(request.groups[0].role, ContextQueryGroupRole::Primary);
        assert_eq!(request.groups[0].routes.len(), 2);
        assert_eq!(request.groups[2].id, "Q3");
        assert_eq!(request.groups[2].role, ContextQueryGroupRole::Supplemental);
        assert!(request.uses_vectors());

        options.fuse = true;
        let fused = normalize_context_request(&options).expect("fused context request");
        let [group] = fused.groups.as_slice() else {
            panic!("expected one fused group");
        };
        assert_eq!(group.id, "Q1");
        assert_eq!(group.query, "alpha | beta");
        assert_eq!(group.role, ContextQueryGroupRole::Primary);
        let routes: Vec<_> = request
            .groups
            .into_iter()
            .flat_map(|group| group.routes)
            .collect();
        assert_eq!(group.routes, routes);
        assert!(fused.uses_vectors());
    }

    #[test]
    fn explicit_routes_preserve_their_modes_and_supplemental_role() {
        let mut options = ContextOptions {
            routes: ["alpha", "beta"]
                .into_iter()
                .map(|query| ContextRoute {
                    mode: ContextRouteMode::Fts,
                    query: query.into(),
                })
                .collect(),
            fuse: true,
            ..ContextOptions::default()
        };
        let request = normalize_context_request(&options).expect("fused FTS routes");
        let [group] = request.groups.as_slice() else {
            panic!("expected one fused group");
        };
        assert_eq!(group.role, ContextQueryGroupRole::Supplemental);
        assert_eq!(group.query, "alpha | beta");
        assert_eq!(group.routes, options.routes);
        assert!(!request.uses_vectors());

        options.routes[1].mode = ContextRouteMode::Vector;
        options.fuse = false;
        let request = normalize_context_request(&options).expect("separate FTS and vector routes");
        assert_eq!(request.groups.len(), 2);
        assert!(request.uses_vectors());
    }

    #[test]
    fn deduplicates_cross_group_hits_and_preserves_primary_coverage() {
        let items = vec![
            item("shared", group("Q1", 1, MatchedBy::Fts)),
            item("q1-only", group("Q1", 2, MatchedBy::Fts)),
            item("shared", group("Q2", 1, MatchedBy::Vector)),
            item("q2-only", group("Q2", 2, MatchedBy::Vector)),
        ];

        let selected = select_and_rank_context_items(items, &["Q1".to_owned(), "Q2".to_owned()]);

        assert_eq!(selected.len(), 3);
        assert_eq!(selected[0].entity_id.as_deref(), Some("shared"));
        assert_eq!(selected[0].query_groups.len(), 2);
        assert_eq!(selected[0].matched_by, MatchedBy::FtsAndVector);
        assert_eq!(
            selected[0].selection_reason,
            Some(ContextSelectionReason::Coverage)
        );
        assert_eq!(selected[0].coverage_group.as_deref(), Some("Q1"));
        assert_eq!(selected[1].entity_id.as_deref(), Some("q2-only"));
        assert_eq!(selected[1].coverage_group.as_deref(), Some("Q2"));
        assert_eq!(
            selected.iter().map(|item| item.rank).collect::<Vec<_>>(),
            [1, 2, 3]
        );
    }

    #[test]
    fn coverage_skips_a_nested_parent_and_selects_the_next_group_hit() {
        let items = vec![
            code_item("first_method", "Q1", 1, 10, 20),
            code_item("class", "Q2", 1, 0, 100),
            code_item("other_function", "Q2", 2, 100, 120),
        ];
        let selected = select_and_rank_context_items(items, &["Q1".into(), "Q2".into()]);

        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].entity_id.as_deref(), Some("first_method"));
        assert_eq!(selected[0].query_groups.len(), 1);
        assert_eq!(selected[0].query_groups[0].id, "Q1");
        assert_eq!(selected[1].entity_id.as_deref(), Some("other_function"));
        assert_eq!(selected[1].coverage_group.as_deref(), Some("Q2"));
        assert_eq!(selected[1].query_groups[0].rank, 2);
    }

    #[test]
    fn global_fill_and_tail_skip_nested_code_only_in_the_same_file() {
        let mut other_file = code_item("other_file", "Q2", 3, 10, 20);
        other_file.absolute_path = "/workspace/other.rs".into();
        other_file.relative_path = "other.rs".into();
        let mut items = vec![
            code_item("class", "Q1", 1, 0, 100),
            code_item("early_method", "Q2", 1, 10, 20),
            item("document", group("Q2", 2, MatchedBy::Fts)),
            other_file,
            code_item("late_method", "Q2", 10, 80, 90),
        ];
        for rank in 2..=8 {
            items.push(item(
                &format!("hit-{rank}"),
                group("Q1", rank, MatchedBy::Fts),
            ));
        }
        let selected = select_and_rank_context_items(items, &[]);
        let ids: Vec<_> = selected
            .iter()
            .filter_map(|item| item.entity_id.as_deref())
            .collect();

        assert_eq!(ids.len(), 10);
        assert_eq!(ids[0], "class");
        assert!(!ids.contains(&"early_method") && !ids.contains(&"late_method"));
        assert!(ids.contains(&"document") && ids.contains(&"other_file"));
        assert_eq!(
            selected[5].selection_reason,
            Some(ContextSelectionReason::GlobalFill)
        );
        assert_eq!(selected[6].selection_reason, None);
    }

    fn code_item(id: &str, query_group: &str, rank: usize, start: u64, end: u64) -> ContextItem {
        let mut result = item(id, group(query_group, rank, MatchedBy::Fts));
        result.range = ContentRange::Byte {
            start_offset: start,
            end_offset: end,
        };
        result.metadata = Some(crate::domain::EntityMetadata::Code(
            crate::domain::CodeMetadata::default(),
        ));
        result
    }

    fn group(id: &str, rank: usize, matched_by: MatchedBy) -> ContextQueryGroupMatch {
        ContextQueryGroupMatch {
            id: id.to_owned(),
            query: id.to_owned(),
            role: ContextQueryGroupRole::Primary,
            rank,
            matched_by,
        }
    }

    fn item(id: &str, query_group: ContextQueryGroupMatch) -> ContextItem {
        ContextItem {
            kind: ContextItemKind::IndexedEntity,
            rank: query_group.rank,
            absolute_path: PathBuf::from("/workspace/source.rs"),
            relative_path: PathBuf::from("source.rs"),
            range: ContentRange::Text {
                start_line: 1,
                end_line: 1,
                start_byte_offset: 0,
                end_byte_offset: 1,
                start_byte_column: 0,
                end_byte_column: 1,
            },
            content_range: ContentRange::Text {
                start_line: 1,
                end_line: 1,
                start_byte_offset: 0,
                end_byte_offset: 1,
                start_byte_column: 0,
                end_byte_column: 1,
            },
            excerpt_range: None,
            match_ranges: Vec::new(),
            content: id.to_owned(),
            outline: None,
            content_windows: Vec::new(),
            pdf_boxes: Vec::new(),
            source_page_spans: Vec::new(),
            media: Vec::new(),
            retrieval_evidence: Vec::new(),
            embedding_truncated: false,
            content_role: Some(ContextContentRole::Source),
            status: ContextItemStatus::Fresh,
            score: Some(1.0),
            matched_by: query_group.matched_by,
            metadata: None,
            entity_id: Some(id.to_owned()),
            container: None,
            trace: None,
            query_groups: vec![query_group],
            selection_reason: None,
            coverage_group: None,
        }
    }
}
