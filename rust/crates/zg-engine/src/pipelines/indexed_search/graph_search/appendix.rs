//! Retrieval-only comparison of three evidence sources against the same ordinary results.

mod fallback;
mod implementation;
mod stub;

use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    fs::File,
    io::Read,
    path::Path,
};

use sha2::{Digest, Sha256};

use crate::{
    EngineError, EngineResult,
    api::context::{
        options::{
            ContextSourcePreview, GraphSearchDirection, GraphSearchMode, GraphSearchOptions,
            QueryFilter,
        },
        preview::{compact_window, short_line_range, source_line_offset, text_excerpt_prefix},
        result::{
            AppendixCandidateTrace, ContentRange, GraphEvidence, SearchAppendix, SourceFocusKind,
        },
    },
    domain::{
        Content, Direction, EdgeProvenance, Entity, EntityId, EntityMetadata, FileId, GraphEdgeKind,
    },
    pipelines::indexed_search::{
        context::context_item_target,
        pipeline::{ResolvedSearchRoute, SearchHit},
        ranking::{QueryFeatures, Scored},
        storage::{SearchSnapshotVisitor, SearchStorage},
    },
    storage::{
        ReadView,
        types::{StorageSearchFilter, StoredEntity},
    },
    utils::{line_byte_offsets, sha256_hex},
};

use super::{
    ExpansionExperiment, blocked_by_test_barrier, collect_expansion, display_symbol_name, score,
    seeds,
};

const HEADING: &str = "\nadditional evidence:\n";
const MAX_BYTES: usize = 2048;
const MAX_ITEMS: usize = 3;
const MAX_ITEM_BYTES: usize = 1536;
const MAX_LINES: usize = 32;
const MAX_PER_FILE: usize = 2;
const MAX_TEXT_NAMES: usize = 24;
const MAX_CALLER_LINES: usize = 12;
const MAX_CALLER_FILE_BYTES: u64 = 1024 * 1024;
const MIN_GRAPH_SCORE: f64 = 0.38;
const SAME_FILE_HIGH_GRAPH_SCORE: f64 = 0.65;

struct GraphCandidate<'a> {
    entity: &'a Entity,
    path: &'a Path,
    in_pool: bool,
    priority: f64,
    provenance: Vec<String>,
    evidence: GraphEvidence,
    caller: Option<OverloadCaller<'a>>,
    hidden_stub: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::pipelines::indexed_search) enum AppendixMode {
    Baseline,
    Pool,
    Text,
    Graph,
}

impl AppendixMode {
    pub(in crate::pipelines::indexed_search) fn from_env() -> EngineResult<Option<Self>> {
        match std::env::var("ZG_SEARCH_APPENDIX").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("") => Ok(None),
            Ok("baseline") => Ok(Some(Self::Baseline)),
            Ok("pool") => Ok(Some(Self::Pool)),
            Ok("text") => Ok(Some(Self::Text)),
            Ok("graph") => Ok(Some(Self::Graph)),
            _ => Err(EngineError::invalid_argument(
                "ZG_SEARCH_APPENDIX must be baseline, pool, text or graph",
            )),
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Pool => "pool",
            Self::Text => "text",
            Self::Graph => "graph",
        }
    }
}

pub(in crate::pipelines::indexed_search) fn empty(mode: AppendixMode) -> SearchAppendix {
    let diagnostics =
        std::env::var_os("ZG_SEARCH_APPENDIX_DIAGNOSTICS").is_none_or(|value| value != "off");
    SearchAppendix {
        mode: mode.name().into(),
        // An empty fingerprint tells MCP to omit the diagnostic metadata.
        loaded_pool_sha256: if diagnostics {
            crate::utils::sha256_hex(b"")
        } else {
            String::new()
        },
        seed_ids: Vec::new(),
        expansion_truncated: false,
        candidates: Vec::new(),
        text: String::new(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::pipelines::indexed_search) fn evaluate(
    mode: AppendixMode,
    preview: ContextSourcePreview,
    scored: &[Scored],
    primary: &[SearchHit],
    continuation: &[(&Scored, f64)],
    routes: &[ResolvedSearchRoute],
    query: &QueryFeatures,
    filter: &QueryFilter,
    storage_filter: Option<&StorageSearchFilter>,
    root: &Path,
    storage: &dyn SearchStorage,
    graph_options: &GraphSearchOptions,
) -> EngineResult<SearchAppendix> {
    let mut output = empty(mode);
    let diagnostics = !output.loaded_pool_sha256.is_empty();
    if diagnostics {
        let mut hasher = Sha256::new();
        for item in scored {
            hasher.update(item.hit.entity.id().as_str().as_bytes());
            hasher.update([0]);
            hasher.update(item.hit.rank.to_le_bytes());
            hasher.update(item.hit.score.to_bits().to_le_bytes());
            hasher.update(item.static_score.to_bits().to_le_bytes());
            if let Some((start, end)) = item.hit.entity.source_range().byte_offsets() {
                hasher.update(start.to_le_bytes());
                hasher.update(end.to_le_bytes());
            }
        }
        output.loaded_pool_sha256 = hex::encode(hasher.finalize());
    }

    if mode == AppendixMode::Baseline
        || (mode == AppendixMode::Graph && graph_options.mode == GraphSearchMode::Off)
    {
        return Ok(output);
    }
    let mut selection = Selection {
        ids: primary.iter().map(|hit| hit.entity.id()).collect(),
        spans: primary_source_spans(primary, preview)?,
        files: HashMap::new(),
        count: 0,
        use_call_site: mode == AppendixMode::Graph
            && std::env::var_os("ZG_SEARCH_APPENDIX_FOCUS")
                .is_some_and(|value| value == "callsite"),
    };
    if mode == AppendixMode::Pool {
        for &(item, score) in continuation {
            selection.add(
                &item.hit.entity,
                item.hit.file.relative_path().as_path(),
                true,
                score,
                Vec::new(),
                None,
                None,
                &mut output,
            );
        }
        return Ok(output);
    }

    let in_pool: HashMap<_, _> = scored
        .iter()
        .map(|item| (item.hit.entity.id(), item))
        .collect();

    let diagnostic_seed = std::env::var("ZG_SEARCH_APPENDIX_SEED")
        .ok()
        .filter(|seed| !seed.is_empty())
        .map(|seed| -> EngineResult<Option<_>> {
            if seed == "static-tail" {
                Ok(seeds::strong_tail_candidate(scored, &selection.ids, query))
            } else if let Some(rank) = seed.strip_prefix("rank:") {
                let selected = rank
                    .parse::<usize>()
                    .ok()
                    .and_then(|rank| rank.checked_sub(1))
                    .and_then(|index| primary.get(index))
                    .ok_or_else(|| {
                        EngineError::invalid_argument(
                            "diagnostic seed rank is outside the ordinary code results",
                        )
                    })?;
                Ok(Some(seeds::DiagnosticSeed::Id(
                    selected.entity.id().clone(),
                )))
            } else {
                Ok(Some(seeds::DiagnosticSeed::Symbol(seed)))
            }
        })
        .transpose()?
        .flatten();

    if mode == AppendixMode::Text {
        let mut lookup = TextLookup {
            scored,
            primary,
            query,
            filter,
            storage_filter,
            root,
            diagnostic_seed: diagnostic_seed.as_ref(),
            seed_ids: Vec::new(),
            candidates: Vec::new(),
        };
        if !storage.visit_snapshot(false, &mut lookup)? {
            return Err(EngineError::unsupported(
                "indexed symbol lookup unavailable",
            ));
        }
        if diagnostics {
            output.seed_ids = lookup.seed_ids;
        }
        for (stored, priority) in lookup.candidates {
            selection.add(
                &stored.entity,
                stored.file.relative_path().as_path(),
                in_pool.contains_key(stored.entity.id()),
                priority,
                Vec::new(),
                None,
                None,
                &mut output,
            );
        }
        return Ok(output);
    }

    let same_scope_overload =
        std::env::var_os("ZG_SEARCH_APPENDIX_OVERLOAD").is_some_and(|value| value == "1");
    let show_overload_caller = same_scope_overload
        && std::env::var_os("ZG_SEARCH_APPENDIX_OVERLOAD_CONTEXT")
            .is_some_and(|value| value == "1");
    let Some(expansion) = collect_expansion(
        scored,
        query,
        filter,
        storage_filter,
        root,
        storage,
        graph_options,
        ExpansionExperiment {
            anchor_request: None,
            seed: diagnostic_seed.as_ref(),
            same_scope_overload,
        },
    )?
    else {
        return Ok(output);
    };
    if diagnostics {
        output.expansion_truncated = expansion.truncated_by_budget;
        output.seed_ids = expansion
            .seeds
            .iter()
            .map(|seed| seed.id.as_str().into())
            .collect();
    }
    let selected_files: HashSet<_> = primary.iter().map(|hit| hit.file.id()).collect();
    let (graph_scores, paths) = score::aggregate_path_scores(&expansion.paths_by_target);
    let mut candidates = Vec::new();
    let mut implementations = Vec::new();
    let allow_completion = diagnostic_seed.is_none()
        && !expansion.truncated_by_budget
        && !query.usages
        && graph_options.direction != GraphSearchDirection::Incoming;
    for (id, g) in graph_scores {
        let path = &paths[&id];
        let in_pool_hit = in_pool.get(&id).map(|item| &item.hit);
        let stored = if let Some(hit) = in_pool_hit {
            Some((&hit.entity, &hit.file))
        } else {
            expansion
                .out_of_pool_entities
                .get(&id)
                .map(|stored| (&stored.entity, &stored.file))
        };
        let provenance = || {
            path.hops
                .iter()
                .map(|hop| hop.provenance.as_str().to_owned())
                .collect()
        };
        let evidence = || score::build_graph_evidence(path, g, false, &expansion.node_labels);
        let Some((entity, file)) = stored else {
            if diagnostics {
                output.candidates.push(AppendixCandidateTrace {
                    entity_id: id.as_str().into(),
                    path: expansion.node_labels.get(&id).map(|(_, path)| path.clone()),
                    range: None,
                    in_pool: false,
                    score: g,
                    decision: "not_hydrated".into(),
                    provenance: provenance(),
                    graph_evidence: Some(evidence()),
                });
            }
            continue;
        };
        let rel = query.entity_relevance(entity, file);
        let same_file = selected_files.contains(&file.id());
        let same_file_strong = path.hops.len() == 1 && g >= SAME_FILE_HIGH_GRAPH_SCORE && same_file;
        let decision = if g < MIN_GRAPH_SCORE {
            Some("graph_score")
        } else if rel < score::OUT_OF_POOL_RELEVANCE_GATE
            && !(path.seed_is_anchor || path.pattern == "P3" || same_file_strong)
        {
            Some("relevance")
        } else {
            None
        };
        let priority = g
            + score::OUT_OF_POOL_RELEVANCE_WEIGHT * rel
            + if same_file { 0.05 } else { 0.0 }
            + if path.seed_is_anchor && path.hops.len() == 1 {
                0.05
            } else {
                0.0
            }
            + if path.pattern == "P3" { 0.04 } else { 0.0 };
        let relative_path = file.relative_path().as_path();
        if let Some(decision) = decision {
            if allow_completion
                && decision == "graph_score"
                && let [_, hop] = path.hops.as_slice()
                && hop.kind == GraphEdgeKind::Calls
                && hop.direction == Direction::Out
                && hop.provenance == EdgeProvenance::FileLocal
                && hop.branching == 1
                && hop.call_line.is_some()
            {
                implementations.push(implementation::Candidate {
                    entity,
                    path: relative_path,
                    hop,
                    in_pool: in_pool_hit.is_some(),
                    evidence: evidence(),
                });
            }
            if diagnostics {
                output.candidates.push(candidate_trace(
                    entity,
                    relative_path,
                    in_pool_hit.is_some(),
                    priority,
                    decision,
                    provenance(),
                    Some(evidence()),
                ));
            }
        } else {
            let caller = match path.hops.as_slice() {
                [hop]
                    if show_overload_caller
                        && hop.kind == GraphEdgeKind::Calls
                        && hop.direction == Direction::Out
                        && hop.provenance == EdgeProvenance::ArityBound =>
                {
                    hop.call_line.and_then(|line| {
                        let hit = &in_pool.get(&hop.from_id)?.hit;
                        (selection.ids.contains(hit.entity.id()) && hit.file == *file)
                            .then_some(OverloadCaller { root, hit, line })
                    })
                }
                _ => None,
            };
            // A newly uncovered declaration can still be useful as a link,
            // but should not displace implementation source already eligible.
            let hidden_stub = preview != ContextSourcePreview::Full
                && relative_path.extension().is_some_and(|ext| ext == "py")
                && entity
                    .source_range()
                    .byte_offsets()
                    .is_some_and(|(start, end)| {
                        primary.iter().any(|hit| {
                            hit.file.id() == file.id()
                                && hit
                                    .entity
                                    .source_range()
                                    .byte_offsets()
                                    .is_some_and(|(lo, hi)| lo <= start && end <= hi)
                        })
                    })
                && stub::is_stub(entity);
            candidates.push(GraphCandidate {
                entity,
                path: relative_path,
                in_pool: in_pool_hit.is_some(),
                priority,
                provenance: if diagnostics {
                    provenance()
                } else {
                    Vec::new()
                },
                evidence: evidence(),
                caller,
                hidden_stub,
            });
        }
    }
    // Rejected entries come from hash-map iteration, so make their trace order reproducible.
    output
        .candidates
        .sort_by(|a, b| a.entity_id.cmp(&b.entity_id));
    candidates.sort_by(|a, b| {
        a.hidden_stub
            .cmp(&b.hidden_stub)
            .then_with(|| b.priority.total_cmp(&a.priority))
            .then_with(|| b.evidence.graph_score.total_cmp(&a.evidence.graph_score))
            .then_with(|| a.entity.id().as_str().cmp(b.entity.id().as_str()))
    });
    let mut shown = Vec::new();
    let mut stubs = Vec::new();
    for GraphCandidate {
        entity,
        path,
        in_pool,
        priority,
        provenance,
        evidence,
        caller,
        ..
    } in candidates
    {
        let count = selection.count;
        let start = output.text.len().max(HEADING.len());
        let origin = evidence.hops.last().map(|hop| hop.from_symbol.clone());
        selection.add(
            entity,
            path,
            in_pool,
            priority,
            provenance,
            Some(evidence),
            caller,
            &mut output,
        );
        if !implementations.is_empty() && selection.count > count {
            let &(_, start, end) = selection.spans.last().expect("selected source span");
            shown.push(implementation::Shown { entity, start, end });
        }
        if selection.count == count + 1
            && diagnostic_seed.is_none()
            && graph_options.direction != GraphSearchDirection::Incoming
            && path.extension().is_some_and(|ext| ext == "py")
            && stub::is_stub(entity)
        {
            stubs.push(stub::Slot {
                entity,
                origin,
                range: start..output.text.len(),
            });
        }
    }
    if allow_completion && output.text.is_empty() {
        let terms = fallback::initialisms(routes.iter().map(|route| route.query.as_str()));
        let mut lookup = fallback::Lookup::new(
            query,
            primary,
            scored[0].overrides,
            storage_filter,
            &selection,
            &terms,
        );
        if !terms.is_empty()
            && storage.visit_snapshot(true, &mut lookup)?
            && let Some(found) = lookup.found
        {
            if diagnostics {
                for id in found.seed_ids {
                    if !output.seed_ids.contains(&id) {
                        output.seed_ids.push(id);
                    }
                }
                output.candidates.push(candidate_trace(
                    &found.entity,
                    found.path.as_path(),
                    in_pool.contains_key(found.entity.id()),
                    found.evidence.graph_score,
                    "shown",
                    vec![EdgeProvenance::FileLocal.as_str().into()],
                    Some(found.evidence),
                ));
            }
            selection.push(found.entity.file_id(), found.projection, &mut output);
        }
    } else if !shown.is_empty() {
        implementation::append(
            &shown,
            &implementations,
            query,
            storage,
            &mut selection,
            &mut output,
        );
    }
    if !stubs.is_empty() {
        let mut lookup = stub::Lookup {
            slots: &stubs,
            primary,
            overrides: scored[0].overrides,
            selection: &selection,
            routes,
            filter,
            storage_filter,
            root,
            replacement: None,
        };
        if matches!(storage.visit_snapshot(true, &mut lookup), Ok(true))
            && let Some((slot, target, projection)) = lookup.replacement
        {
            output
                .text
                .replace_range(slot.range.clone(), &projection.text);
            if diagnostics {
                if let Some(old) = output
                    .candidates
                    .iter_mut()
                    .find(|c| c.entity_id == slot.entity.id().as_str() && c.decision == "shown")
                {
                    old.decision = "replaced_stub".into();
                }
                output.candidates.push(candidate_trace(
                    &target.entity,
                    target.file.relative_path().as_path(),
                    in_pool.contains_key(target.entity.id()),
                    0.0,
                    "shown",
                    vec!["stub_replacement".into()],
                    None,
                ));
            }
        }
    }
    Ok(output)
}

struct TextLookup<'a> {
    scored: &'a [Scored],
    primary: &'a [SearchHit],
    query: &'a QueryFeatures,
    filter: &'a QueryFilter,
    storage_filter: Option<&'a StorageSearchFilter>,
    root: &'a Path,
    diagnostic_seed: Option<&'a seeds::DiagnosticSeed>,
    seed_ids: Vec<String>,
    candidates: Vec<(StoredEntity, f64)>,
}

impl SearchSnapshotVisitor for TextLookup<'_> {
    fn visit(&mut self, view: &ReadView<'_>) -> EngineResult<()> {
        let (mut anchors, mut seeds) =
            seeds::select_seeds(view, self.scored, self.query, self.storage_filter)?;
        let mut diagnostic_source = None;
        if let Some(seed) = self.diagnostic_seed {
            seed.apply(view, self.storage_filter, &mut anchors, &mut seeds)?;
            let id = &seeds[0].id;
            diagnostic_source = view.fetch_entities(std::slice::from_ref(id))?.remove(id);
        }
        self.seed_ids = seeds.iter().map(|seed| seed.id.as_str().into()).collect();
        let mut seen = HashSet::new();
        let mut names = Vec::new();
        for name in self.query.explicit_names() {
            let bare = name.rsplit(['.', ':']).next().unwrap_or(name);
            if bare.len() >= 3 && seen.insert(bare) {
                names.push((bare, 1.0));
            }
        }
        for seed in &seeds {
            let source = self
                .primary
                .iter()
                .find(|hit| hit.entity.id() == &seed.id)
                .map(|hit| &hit.entity)
                .or_else(|| {
                    diagnostic_source
                        .as_ref()
                        .filter(|entity| entity.id() == &seed.id)
                });
            let Some(source) = source else {
                continue;
            };
            let Content::Code(body) = source.content() else {
                continue;
            };
            for name in call_names(body).filter(|name| seen.insert(*name)).take(6) {
                names.push((name, seed.score));
            }
        }
        let mut candidates = HashMap::<EntityId, f64>::new();
        for (name, boost) in names.into_iter().take(MAX_TEXT_NAMES) {
            let ids = view.find_symbol_entity_ids(name, self.storage_filter)?;
            if ids.is_empty() || ids.len() > 8 {
                continue;
            }
            let confidence =
                boost / f64::from(u32::try_from(ids.len()).expect("at most eight IDs")).sqrt();
            for id in ids {
                candidates
                    .entry(id)
                    .and_modify(|score| *score = score.max(confidence))
                    .or_insert(confidence);
            }
        }
        let matcher = crate::file_selection::GlobMatcher::new(self.root, &self.filter.globs)?;
        let types = crate::file_selection::file_types(
            &self.filter.file_types,
            &self.filter.excluded_file_types,
        )?;
        let format =
            crate::pipelines::indexed_search::format_filter::compile_format_filter(self.filter);
        let ids: Vec<_> = candidates.keys().cloned().collect();
        for (id, stored) in view.fetch_stored_entities(&ids)? {
            if !super::expand::file_matches_query_filter(
                self.filter,
                &matcher,
                &types,
                format.as_ref(),
                &stored.file,
            ) || blocked_by_test_barrier(
                stored.file.relative_path().as_path(),
                self.scored[0].overrides,
                false,
            ) || (!self.filter.symbol_types.is_empty()
                && !matches!(stored.entity.metadata(), Some(EntityMetadata::Code(meta))
                        if meta.symbol_type.is_some_and(|kind| self.filter.symbol_types.contains(&kind))))
            {
                continue;
            }
            let priority = candidates[&id] + 0.45 * self.query.graph_candidate_relevance(&stored);
            self.candidates.push((stored, priority));
        }
        self.candidates.sort_by(|(a, score_a), (b, score_b)| {
            score_b
                .total_cmp(score_a)
                .then_with(|| a.entity.id().as_str().cmp(b.entity.id().as_str()))
        });
        Ok(())
    }
}

/// Only literal call-like names in the same seed's returned source can enrich a text query.
fn call_names(body: &str) -> impl Iterator<Item = &str> {
    let prefix = &body[..body.floor_char_boundary(body.len().min(4096))];
    prefix.match_indices('(').filter_map(|(end, _)| {
        let left = prefix[..end].trim_end();
        let start = left
            .char_indices()
            .rev()
            .find(|(_, c)| !c.is_ascii_alphanumeric() && *c != '_')
            .map_or(0, |(offset, c)| offset + c.len_utf8());
        let name = &left[start..];
        (name.len() >= 5 && !name.as_bytes()[0].is_ascii_digit()).then_some(name)
    })
}

fn primary_source_spans(
    primary: &[SearchHit],
    preview: ContextSourcePreview,
) -> EngineResult<Vec<(FileId, u64, u64)>> {
    let mut spans = Vec::new();
    for hit in primary {
        let file = hit.file.id();
        if preview == ContextSourcePreview::Full {
            if let Some((start, end)) = hit.entity.source_range().byte_offsets() {
                spans.push((file, start, end));
            }
            continue;
        }
        let source = context_item_target(hit)?;
        let Some(mut offset) = source.content_range.start_byte_offset() else {
            continue;
        };
        let excerpt = source.excerpt_range.as_ref();
        let anchor = source_line_offset(
            &source.content_range,
            excerpt.and_then(ContentRange::start_line),
        );
        let total = source.content.lines().count();
        let window = if preview == ContextSourcePreview::Short {
            let focus = hit
                .graph_evidence
                .as_ref()
                .and_then(|ev| ev.source_focus.as_ref());
            let anchor = focus.map_or(anchor, |focus| {
                source_line_offset(&source.content_range, Some(focus.line))
            });
            compact_window(
                total,
                anchor,
                excerpt.and_then(ContentRange::line_count).unwrap_or(1),
            )
        } else {
            let first = if anchor < total { anchor } else { 0 };
            first..(first + 1).min(total)
        };
        for (line_no, raw) in source
            .content
            .split_inclusive('\n')
            .take(window.end)
            .enumerate()
        {
            let row_start = offset;
            offset += raw.len();
            if line_no < window.start {
                continue;
            }
            let line = raw.lines().next().unwrap_or("");
            let visible = if preview == ContextSourcePreview::Short {
                short_line_range(
                    line,
                    text_excerpt_prefix(&source.content_range, excerpt, line_no),
                )
            } else if line.encode_utf16().count() <= 160 {
                0..line.len()
            } else {
                // The minimal renderer may clip this line further.
                continue;
            };
            let start = (row_start + visible.start) as u64;
            let end = if visible.end == line.len() {
                offset
            } else {
                row_start + visible.end
            } as u64;
            if let Some((_, _, previous_end)) = spans
                .last_mut()
                .filter(|(id, _, end)| *id == file && *end == start)
            {
                *previous_end = end;
            } else {
                spans.push((file, start, end));
            }
        }
    }
    Ok(spans)
}

struct Selection<'a> {
    ids: HashSet<&'a EntityId>,
    spans: Vec<(FileId, u64, u64)>,
    files: HashMap<FileId, usize>,
    count: usize,
    use_call_site: bool,
}

impl Selection<'_> {
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        entity: &Entity,
        path: &Path,
        in_pool: bool,
        score: f64,
        provenance: Vec<String>,
        evidence: Option<GraphEvidence>,
        caller: Option<OverloadCaller<'_>>,
        output: &mut SearchAppendix,
    ) {
        let file = entity.file_id();
        let focus = self
            .use_call_site
            .then(|| evidence.as_ref()?.source_focus.as_ref())
            .flatten()
            .filter(|focus| focus.kind == SourceFocusKind::CallSite)
            .map(|focus| focus.line);
        let decision = if self.count >= MAX_ITEMS {
            "item_limit"
        } else if self.files.get(&file).copied().unwrap_or(0) >= MAX_PER_FILE {
            "file_limit"
        } else {
            let caller = caller
                .and_then(OverloadCaller::project)
                .filter(|caller| !self.covers(file, caller));
            let remaining = MAX_BYTES - output.text.len().max(HEADING.len());
            // Reserve the verified caller before rendering its implementation.
            let target_budget = if let Some(caller) = &caller {
                let file_count = self.files.get(&file).copied().unwrap_or(0);
                if self.count + 2 > MAX_ITEMS || file_count + 2 > MAX_PER_FILE {
                    None
                } else {
                    remaining.checked_sub(caller.text.len())
                }
            } else {
                Some(remaining)
            };
            let projection = target_budget.and_then(|bytes| {
                project(
                    entity,
                    path,
                    evidence.as_ref(),
                    bytes.min(MAX_ITEM_BYTES),
                    focus,
                )
            });
            match projection {
                Some(projection) if self.covers(file, &projection) => {
                    if self.ids.contains(entity.id()) {
                        "already_ranked"
                    } else {
                        "covered"
                    }
                }
                Some(projection) => {
                    if let Some(caller) = caller {
                        self.push(file, caller, output);
                    }
                    self.push(file, projection, output);
                    "shown"
                }
                None if caller.is_some() => "overload_pair_budget",
                None => "no_source_within_budget",
            }
        };
        if !output.loaded_pool_sha256.is_empty() {
            output.candidates.push(candidate_trace(
                entity, path, in_pool, score, decision, provenance, evidence,
            ));
        }
    }

    fn covers(&self, file: FileId, projection: &Projection) -> bool {
        self.spans.iter().any(|&(file_id, start, end)| {
            file_id == file && start <= projection.start && projection.end <= end
        })
    }

    fn push(&mut self, file: FileId, projection: Projection, output: &mut SearchAppendix) {
        if output.text.is_empty() {
            output.text.push_str(HEADING);
        }
        output.text.push_str(&projection.text);
        self.spans.push((file, projection.start, projection.end));
        self.count += 1;
        *self.files.entry(file).or_default() += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn candidate_trace(
    entity: &Entity,
    path: &Path,
    in_pool: bool,
    score: f64,
    decision: &str,
    provenance: Vec<String>,
    graph_evidence: Option<GraphEvidence>,
) -> AppendixCandidateTrace {
    AppendixCandidateTrace {
        entity_id: entity.id().as_str().into(),
        path: Some(path.to_path_buf()),
        range: Some(ContentRange::from_entity(entity)),
        in_pool,
        score,
        decision: decision.into(),
        provenance,
        graph_evidence,
    }
}

fn projection_label(text: &str) -> Option<&str> {
    (!text
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')))
    .then_some(text)
}

struct Projection {
    text: String,
    start: u64,
    end: u64,
    last_line: usize,
}

struct OverloadCaller<'a> {
    root: &'a Path,
    hit: &'a SearchHit,
    line: usize,
}

impl OverloadCaller<'_> {
    fn project(self) -> Option<Projection> {
        let range = ContentRange::from_entity(&self.hit.entity);
        let first = range.start_line()?;
        let last = range.last_line()?;
        if !(first..=last).contains(&self.line) || last - first >= MAX_CALLER_LINES {
            return None;
        }

        let snapshot = self.hit.file.snapshot();
        let hash = snapshot.content_hash.as_deref()?;
        if snapshot.size_bytes > MAX_CALLER_FILE_BYTES {
            return None;
        }
        let relative = self.hit.file.relative_path();
        let root = self.root.canonicalize().ok()?;
        let path = root.join(relative).canonicalize().ok()?;
        let metadata = path.metadata().ok()?;
        if !path.starts_with(&root) || !metadata.is_file() || metadata.len() != snapshot.size_bytes
        {
            return None;
        }
        let mut bytes = Vec::new();
        File::open(path)
            .ok()?
            .take(snapshot.size_bytes + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if Some(bytes.len()) != usize::try_from(snapshot.size_bytes).ok()
            || sha256_hex(&bytes) != hash
        {
            return None;
        }

        let source = std::str::from_utf8(&bytes).ok()?;
        let Content::Code(body) = self.hit.entity.content() else {
            return None;
        };
        if source.get(range.start_byte_offset()?..range.end_byte_offset()?)? != body {
            return None;
        }
        let offsets = line_byte_offsets(source);
        let start = *offsets.get(first - 1)?;
        let context_end = last + 1;
        let path = projection_label(relative.as_path().to_str()?)?;
        let symbol = display_symbol_name(&self.hit.entity);
        let symbol = projection_label(&symbol)?;
        let mut text = format!("  {path}:{first}-{context_end} {symbol} (caller)\n");
        let mut end = start;
        // A real following row makes the caller's final newline verifiable by the public parser.
        for number in first..=context_end {
            let line_start = *offsets.get(number - 1)?;
            end = offsets.get(number).copied().unwrap_or(source.len());
            let row = source[line_start..end].trim_end_matches(['\r', '\n']);
            if row
                .chars()
                .any(|c| (c.is_control() && c != '\t') || matches!(c, '\u{2028}' | '\u{2029}'))
            {
                return None;
            }
            writeln!(text, "    {number}: {row}").ok()?;
            if text.len() > MAX_ITEM_BYTES {
                return None;
            }
        }
        Some(Projection {
            text,
            start: start.try_into().ok()?,
            end: end.try_into().ok()?,
            last_line: context_end,
        })
    }
}

fn project(
    entity: &Entity,
    path: &Path,
    evidence: Option<&GraphEvidence>,
    budget: usize,
    focus: Option<usize>,
) -> Option<Projection> {
    let prefix = project_rows(entity, path, evidence, budget, None);
    let Some(line) = focus else {
        return prefix;
    };
    let range = ContentRange::from_entity(entity);
    if !(range.start_line()?..=range.last_line()?).contains(&line) {
        return None;
    }
    if prefix
        .as_ref()
        .is_some_and(|prefix| prefix.last_line >= line)
    {
        return prefix;
    }
    // Under a tight budget the preceding context can be larger than the call itself.
    project_rows(entity, path, evidence, budget, Some((line, 4)))
        .or_else(|| project_rows(entity, path, evidence, budget, Some((line, 0))))
}

/// Emit contiguous complete source rows and measure the exact rendered bytes.
fn project_rows(
    entity: &Entity,
    path: &Path,
    evidence: Option<&GraphEvidence>,
    budget: usize,
    focus: Option<(usize, usize)>,
) -> Option<Projection> {
    project_limited_rows(entity, path, evidence, budget, focus, MAX_LINES)
}

fn project_limited_rows(
    entity: &Entity,
    path: &Path,
    evidence: Option<&GraphEvidence>,
    budget: usize,
    focus: Option<(usize, usize)>,
    row_limit: usize,
) -> Option<Projection> {
    let Content::Code(body) = entity.content() else {
        return None;
    };
    let range = ContentRange::from_entity(entity);
    let mut start = range.start_byte_offset()?;
    let start_line = range.start_line()?;
    let skip = focus.map_or(0, |(line, context)| {
        line.saturating_sub(start_line + context)
    });
    let mut rows = body.split_inclusive('\n');
    start += rows.by_ref().take(skip).map(str::len).sum::<usize>();
    let first = start_line + skip;
    let path = projection_label(path.to_str()?)?;
    let symbol = display_symbol_name(entity);
    let symbol = projection_label(&symbol)?;
    let mut via = String::new();
    if let Some(evidence) = evidence {
        for hop in &evidence.hops {
            let (connector, caller_path) = match hop.direction {
                Direction::In => ("<-", &hop.to_path),
                Direction::Out => ("->", &hop.from_path),
                Direction::Both => return None,
            };
            let from = projection_label(&hop.from_symbol)?;
            let to = projection_label(&hop.to_symbol)?;
            let location = projection_label(caller_path.to_str()?)?;
            write!(via, "    via: {from} {connector} {to}").ok()?;
            if let Some(line) = hop.from_line {
                write!(via, " ({location}:{line})").ok()?;
            }
            via.push('\n');
        }
    }
    let mut code = String::new();
    let mut end = start;
    let mut last = first;
    for (offset, raw) in rows.take(row_limit.min(MAX_LINES)).enumerate() {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line
            .chars()
            .any(|c| (c.is_control() && c != '\t') || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            break;
        }
        let number = first + offset;
        let row = format!("    {number}: {line}\n");
        let header = format!("  {path}:{first}-{number} {symbol}\n");
        if header.len() + via.len() + code.len() + row.len() > budget {
            break;
        }
        last = number;
        end += raw.len();
        code.push_str(&row);
    }
    if code.is_empty()
        || end > range.end_byte_offset()?
        || focus.is_some_and(|(line, _)| last < line)
    {
        return None;
    }
    Some(Projection {
        text: format!("  {path}:{first}-{last} {symbol}\n{via}{code}"),
        start: u64::try_from(start).ok()?,
        end: u64::try_from(end).ok()?,
        last_line: last,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::context::result::{GraphHop, MatchedBy},
        domain::{
            ByteRange, EntityFragment, FileIndexStatus, FileRecord, FileSnapshot, FragmentId,
            Range, SourcePath, TextRange,
        },
        pipelines::indexed_search::pipeline::SearchEvidence,
        utils::text_range_from_offsets,
    };

    fn code(file: u32, content: &str) -> Entity {
        let file_id = FileId::new(file);
        let last = content.rsplit('\n').next().unwrap();
        let range = Range::Text(
            TextRange::from_coordinates(
                0,
                content.len(),
                1,
                content.lines().count(),
                0,
                last.len(),
            )
            .unwrap(),
        );
        let content = Content::Code(content.into());
        let id = EntityId::new(file_id, &content, &range).unwrap();
        let fragment = EntityFragment {
            id: FragmentId::new(&id, 0),
            range: Range::Full,
        };
        Entity::new(id, file_id, range, content, None, vec![fragment]).unwrap()
    }

    #[test]
    fn deduplication_uses_rendered_source_even_for_the_same_entity() {
        let rows = (1..=18)
            .map(|n| {
                if n == 14 {
                    "界".repeat(180)
                } else {
                    format!("line_{n:02}")
                }
            })
            .collect::<Vec<_>>();
        let body = rows.join("\n");
        let offsets = line_byte_offsets(&body);
        let entity = code(1, &body);
        let file_id = entity.file_id();
        let path = Path::new("source.py");
        let hit = SearchHit {
            evidence: vec![SearchEvidence {
                fragment: EntityFragment {
                    id: FragmentId::new(entity.id(), 1),
                    range: Range::Byte(
                        ByteRange::new(offsets[11] as u64, (offsets[12] - 1) as u64).unwrap(),
                    ),
                },
            }],
            entity,
            file: FileRecord::new(
                file_id,
                SourcePath::new(path).unwrap(),
                FileSnapshot {
                    size_bytes: body.len().try_into().unwrap(),
                    modified_epoch_ms: None,
                    content_hash: Some(sha256_hex(body.as_bytes())),
                },
                FileIndexStatus::Indexed {
                    indexed_epoch_ms: 0,
                    entity_count: 1,
                },
            )
            .unwrap(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
            graph_evidence: None,
            nested_excerpt: None,
        };
        let primary = std::slice::from_ref(&hit);
        let short = primary_source_spans(primary, ContextSourcePreview::Short).unwrap();
        assert_eq!(
            short,
            vec![
                (
                    file_id,
                    offsets[8] as u64,
                    (offsets[13] + 160 * '界'.len_utf8()) as u64
                ),
                (file_id, offsets[14] as u64, body.len() as u64),
            ]
        );
        let project_line = |line| {
            project_limited_rows(&hit.entity, path, None, MAX_ITEM_BYTES, Some((line, 0)), 1)
                .unwrap()
        };
        for (preview, covered) in [
            (ContextSourcePreview::Short, [false, true, false]),
            (ContextSourcePreview::Full, [true, true, true]),
        ] {
            let mut selection = Selection {
                ids: HashSet::from([hit.entity.id()]),
                spans: primary_source_spans(primary, preview).unwrap(),
                files: HashMap::new(),
                count: 0,
                use_call_site: false,
            };
            for (line, expected) in [3, 12, 14].into_iter().zip(covered) {
                assert_eq!(selection.covers(file_id, &project_line(line)), expected);
            }
            let mut appendix = empty(AppendixMode::Graph);
            selection.add(
                &hit.entity,
                path,
                true,
                1.0,
                Vec::new(),
                None,
                None,
                &mut appendix,
            );
            assert_eq!(
                appendix.text.is_empty(),
                preview == ContextSourcePreview::Full
            );
        }
    }

    #[test]
    fn overload_caller_uses_verified_lines_and_counts_both_entries() {
        let root = tempfile::tempdir().unwrap();
        let relative = "api.java";
        let body = "void wrap() {\n        wrap(42);\n    }";
        let source = format!("    {body}\n\n    void wrap(int n) {{}}\n");
        std::fs::write(root.path().join(relative), &source).unwrap();
        let range = Range::Text(
            text_range_from_offsets(&source, &line_byte_offsets(&source), 4, 4 + body.len())
                .unwrap(),
        );
        let file_id = FileId::new(1);
        let content = Content::Code(body.into());
        let id = EntityId::new(file_id, &content, &range).unwrap();
        let fragment = EntityFragment {
            id: FragmentId::new(&id, 0),
            range: Range::Full,
        };
        let hit = SearchHit {
            entity: Entity::new(id, file_id, range, content, None, vec![fragment]).unwrap(),
            file: FileRecord::new(
                file_id,
                SourcePath::new(relative).unwrap(),
                FileSnapshot {
                    size_bytes: source.len().try_into().unwrap(),
                    modified_epoch_ms: None,
                    content_hash: Some(sha256_hex(source.as_bytes())),
                },
                FileIndexStatus::Indexed {
                    indexed_epoch_ms: 0,
                    entity_count: 2,
                },
            )
            .unwrap(),
            evidence: Vec::new(),
            rank: 1,
            score: 1.0,
            matched_by: MatchedBy::Fts,
            trace: None,
            graph_evidence: None,
            nested_excerpt: None,
        };
        let caller = || OverloadCaller {
            root: root.path(),
            hit: &hit,
            line: 2,
        };
        let projected = caller().project().unwrap();
        assert_eq!(projected.start, 0);
        assert!(projected.text.contains("    1:     void wrap() {"));
        assert!(projected.text.ends_with("    3:     }\n    4: \n"));

        let mut selection = Selection {
            ids: HashSet::from([hit.entity.id()]),
            spans: Vec::new(),
            files: HashMap::new(),
            count: 0,
            use_call_site: false,
        };
        let mut output = empty(AppendixMode::Graph);
        selection.add(
            &code(1, "void target() {}"),
            Path::new(relative),
            true,
            1.0,
            Vec::new(),
            None,
            Some(caller()),
            &mut output,
        );
        assert_eq!(selection.count, 2);
        assert_eq!(output.candidates[0].decision, "shown");

        let mut selection = Selection {
            ids: HashSet::from([hit.entity.id()]),
            spans: Vec::new(),
            files: HashMap::new(),
            count: 0,
            use_call_site: false,
        };
        let mut output = empty(AppendixMode::Graph);
        let earlier = code(2, &"x".repeat(1300));
        selection.add(
            &earlier,
            Path::new("earlier.java"),
            true,
            1.0,
            Vec::new(),
            None,
            None,
            &mut output,
        );
        assert_eq!(selection.count, 1);
        let budget = MAX_BYTES - output.text.len();
        let target = code(1, &vec!["y".repeat(100); 8].join("\n"));
        let path = Path::new(relative);
        let unreserved = project(&target, path, None, budget, None).unwrap();
        assert!(unreserved.text.len() + projected.text.len() > budget);
        selection.add(
            &target,
            path,
            true,
            1.0,
            Vec::new(),
            None,
            Some(caller()),
            &mut output,
        );
        assert_eq!(selection.count, 3);
        assert_eq!(output.candidates[1].decision, "shown");
        assert!(output.text.contains(&projected.text));
        assert!(output.text.contains(&"y".repeat(100)));
        assert!(output.text.len() <= MAX_BYTES);

        let mut selection = Selection {
            ids: HashSet::from([hit.entity.id()]),
            spans: Vec::new(),
            files: HashMap::from([(file_id, 1)]),
            count: 1,
            use_call_site: false,
        };
        let mut output = empty(AppendixMode::Graph);
        selection.add(
            &code(1, "void target() {}"),
            Path::new(relative),
            true,
            1.0,
            Vec::new(),
            None,
            Some(caller()),
            &mut output,
        );
        assert_eq!(selection.count, 1);
        assert!(output.text.is_empty());
        assert_eq!(output.candidates[0].decision, "overload_pair_budget");

        std::fs::write(
            root.path().join(relative),
            source.replacen("wrap(42)", "wrap(43)", 1),
        )
        .unwrap();
        assert!(caller().project().is_none());
    }

    #[test]
    fn graph_projection_charges_actual_utf8_and_locates_incoming_call_in_caller() {
        let entity = code(1, "fn render() {\n    let glyph = \"字\";\n}");
        let evidence = GraphEvidence {
            hops: vec![GraphHop {
                kind: GraphEdgeKind::Calls,
                direction: Direction::In,
                from_symbol: "callee".into(),
                from_path: "src/callee.rs".into(),
                from_line: Some(2),
                to_symbol: "caller".into(),
                to_path: "src/caller.rs".into(),
            }],
            graph_score: 1.0,
            pattern: "P1".into(),
            backfilled: false,
            source_focus: None,
        };
        let path = Path::new("src/caller.rs");
        let full = project(&entity, path, Some(&evidence), MAX_BYTES, None).unwrap();
        assert!(full.text.contains("callee <- caller (src/caller.rs:2)"));
        assert!(full.text.contains("字"));
        assert_eq!(
            project(&entity, path, Some(&evidence), full.text.len(), Some(2))
                .unwrap()
                .text,
            full.text
        );
        assert!(
            project(&entity, path, Some(&evidence), full.text.len() - 1, None)
                .unwrap()
                .end
                < full.end
        );
    }

    #[test]
    fn focused_projection_starts_at_the_real_source_offset() {
        let body = (1..=28)
            .map(|line| format!("call_{line}();"))
            .collect::<Vec<_>>()
            .join("\n");
        let entity = code(1, &body);
        let projected = project(&entity, Path::new("src/lib.rs"), None, 400, Some(22)).unwrap();
        assert_eq!(
            usize::try_from(projected.start).unwrap(),
            body.find("call_18();").unwrap()
        );
        assert!(projected.text.contains("src/lib.rs:18-"));
        assert!(projected.text.contains("    22: call_22();\n"));
    }

    #[test]
    fn focused_projection_keeps_the_call_even_when_preceding_context_does_not_fit() {
        let path = Path::new("src/lib.rs");
        let body = format!("prefix();\n{}\ncall_target();", "x".repeat(120));
        let caller = code(1, &body);
        let projected = project(&caller, path, None, 100, Some(3)).unwrap();
        assert_eq!(projected.start, body.find("call_target").unwrap() as u64);
        assert!(projected.text.contains("    3: call_target();\n"));
        assert!(!projected.text.contains("prefix"));

        let long_call = code(1, &format!("prefix();\ncall_target({});", "x".repeat(120)));
        assert!(project(&long_call, path, None, 100, Some(2)).is_none());
        assert!(project(&caller, path, None, 100, Some(4)).is_none());
    }

    #[test]
    fn evidence_never_exceeds_shared_budget_or_adds_covered_source() {
        let long = vec!["字".repeat(110); 6].join("\n");
        let entities: Vec<_> = (1..=4).map(|file| code(file, &long)).collect();
        let mut selection = Selection {
            ids: HashSet::new(),
            spans: vec![(FileId::new(1), 0, 10_000)],
            files: HashMap::new(),
            count: 0,
            use_call_site: false,
        };
        let mut appendix = empty(AppendixMode::Pool);
        for entity in &entities {
            selection.add(
                entity,
                Path::new("src/lib.rs"),
                true,
                1.0,
                Vec::new(),
                None,
                None,
                &mut appendix,
            );
        }
        assert_eq!(appendix.candidates[0].decision, "covered");
        assert_eq!(selection.count, 2);
        assert!(appendix.text.len() <= MAX_BYTES);
        assert!(
            appendix
                .text
                .lines()
                .last()
                .unwrap()
                .ends_with(&"字".repeat(110))
        );
    }

    #[test]
    fn text_control_only_extracts_bounded_call_identifiers() {
        let input = "scope.draw_mathtext(a); over_long  (b); main(c); 12345(x); 中文(y)";
        assert_eq!(
            call_names(input).collect::<Vec<_>>(),
            ["draw_mathtext", "over_long"]
        );
        assert_eq!(
            call_names(&format!("{} hidden_call()", "a".repeat(4096))).count(),
            0
        );
    }
}
