//! Literal search over canonical extracted text, with original source coordinates.
mod preview;

use crate::{
    EngineError, EngineResult,
    api::context::result::{
        ContentRange, ContextContentRole, ContextItem, ContextItemKind, ContextItemStatus,
        MatchedBy,
    },
    domain::{
        Content, ContentKind, FileRecord, IndexedEntity, PdfSourceMap, Workspace, WorkspaceLayout,
        is_phase1_supported_docx_path,
    },
    pipelines::{
        freshness::file_freshness_status,
        indexed_search::writer::WriterContexts,
        pattern_search::{
            extracted::{ExtractedFileState, ExtractedMatcher},
            types::{PatternMatch, PatternSearchRequest},
        },
        read_access::{ReadSource, acquire_read_source},
    },
    storage::{IndexStore, read_session::ReadSessionLease},
    workspace::{find_nearest_workspace, lock::LockWait, manifest::read_workspace_manifest},
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
};

#[derive(Default)]
pub(super) struct SearchResult {
    pub matches: Vec<EntityMatches>,
    pub truncated: bool,
    /// Files searched as raw bytes, including those outside indexed workspaces.
    pub raw_paths: Vec<PathBuf>,
    /// Files missing extraction within an enabled index, reported to the caller.
    pub unavailable: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

/// One offset per grep record, even when it touches multiple PDF windows.
pub(super) struct EntityMatches {
    pub relative_path: PathBuf,
    pub hit_offsets: Vec<u64>,
    path: PathBuf,
    status: ContextItemStatus,
    indexed: Option<Arc<IndexedSource>>,
    windows: Vec<Window>,
    selections: Vec<Selection>,
    source: Option<PdfSourceMap>,
}

struct IndexedSource {
    file: FileRecord,
    workspace: Arc<Workspace>,
}

struct Window {
    entity: IndexedEntity,
    /// Byte coordinates in the text searched by grep.
    span: Range<usize>,
}

struct Selection {
    hit_index: usize,
    /// Window indices covering the match, usually just one.
    owners: Range<usize>,
    /// Byte coordinates in the text searched by grep.
    span: Range<usize>,
    context: Range<usize>,
    line_start: usize,
    highlight: bool,
}

pub(super) fn index_warning(path: &Path, error: EngineError) -> EngineResult<String> {
    match error.code() {
        EngineError::STORAGE_FAILURE
        | EngineError::INDEX_INCOMPATIBLE
        | EngineError::NOT_FOUND
        | EngineError::PERMISSION_DENIED
        | EngineError::RESOURCE_BUSY
        | EngineError::RESOURCE_CLOSED => Ok(format!(
            "Cannot read extraction index for {}: {error}{}; reading raw files directly.",
            path.display(),
            error
                .help()
                .map(|help| format!(" ({help})"))
                .unwrap_or_default()
        )),
        _ => Err(error),
    }
}

pub(super) async fn search(
    paths: Vec<PathBuf>,
    plan: &Arc<ripgrep::Plan>,
    request: &PatternSearchRequest,
    timeout_ms: Option<u64>,
    writers: &WriterContexts,
) -> EngineResult<SearchResult> {
    let mut workspaces = BTreeMap::new();
    let mut result = SearchResult::default();
    for path in paths {
        let absolute = std::path::absolute(&path)
            .map_err(|e| EngineError::from_io("resolve extracted source path", &e))?;
        let (root, layout) = match find_nearest_workspace(absolute.parent().unwrap_or(&absolute)) {
            Ok(Some(workspace)) => workspace,
            Ok(None) => {
                result.raw_paths.push(absolute);
                continue;
            }
            Err(error) => {
                result.warnings.push(index_warning(&absolute, error)?);
                result.raw_paths.push(absolute);
                continue;
            }
        };
        workspaces
            .entry(root)
            .or_insert_with(|| (layout, Vec::new()))
            .1
            .push(absolute);
    }
    let wait = LockWait::new(request.signal.as_ref(), timeout_ms)?;
    for (root, (layout, paths)) in workspaces {
        let mut found = match search_workspace(
            &root,
            layout,
            &paths,
            Arc::clone(plan),
            request,
            &wait,
            writers,
        )
        .await
        {
            Ok(found) => found,
            Err(error) => {
                result.warnings.push(index_warning(&root, error)?);
                result.raw_paths.extend(paths);
                continue;
            }
        };
        result.matches.append(&mut found.matches);
        result.raw_paths.append(&mut found.raw_paths);
        result.raw_paths.extend_from_slice(&found.unavailable);
        result.unavailable.append(&mut found.unavailable);
        result.truncated |= found.truncated;
    }
    wait.check_cancelled()?;
    let words: Vec<_> = result
        .raw_paths
        .extract_if(.., |path| is_phase1_supported_docx_path(path))
        .collect();
    if request.options.matching.text {
        for path in words {
            result.warnings.push(format!(
                "Searched unindexed Word document {} as raw bytes (-a/--text): results carry no Word section or page coordinates.",
                path.display()
            ));
            result.unavailable.push(path.clone());
            result.raw_paths.push(path);
        }
    } else if !words.is_empty() {
        let plan = Arc::clone(plan);
        let request = request.clone();
        result =
            tokio::task::spawn_blocking(move || search_word_files(words, &plan, &request, result))
                .await
                .map_err(|e| EngineError::internal(format!("Word search worker failed: {e}")))??;
        wait.check_cancelled()?;
    }
    Ok(result)
}

// Parse outside the async runtime and after releasing workspace read locks.
fn search_word_files(
    paths: Vec<PathBuf>,
    plan: &ripgrep::Plan,
    request: &PatternSearchRequest,
    mut result: SearchResult,
) -> EngineResult<SearchResult> {
    let mut matcher = ExtractedMatcher::new(plan, request)?;
    for path in paths {
        crate::pipelines::pattern_search::check_cancelled(request)?;
        match super::word::read(&path, request.options.max_file_size_bytes) {
            Ok(entities) => search_document(
                &mut matcher,
                request,
                &path,
                None,
                entities,
                &mut result.matches,
            )?,
            Err(error) => result.warnings.push(super::word::warning(&path, &error)),
        }
    }
    result.truncated |= matcher.truncated.load(Ordering::Relaxed);
    Ok(result)
}

async fn search_workspace(
    root: &Path,
    layout: WorkspaceLayout,
    paths: &[PathBuf],
    plan: Arc<ripgrep::Plan>,
    request: &PatternSearchRequest,
    wait: &LockWait<'_>,
    writers: &WriterContexts,
) -> EngineResult<SearchResult> {
    if !read_workspace_manifest(root, &layout)?.is_some_and(|workspace| workspace.index_enabled()) {
        return Ok(SearchResult {
            raw_paths: paths.to_vec(),
            ..SearchResult::default()
        });
    }
    let source = acquire_read_source(root, &layout, wait, "extracted.rg", Some(writers), |_| {
        Ok(Some(()))
    })
    .await?;
    let (root, paths, request) = (root.to_path_buf(), paths.to_vec(), request.clone());
    tokio::task::spawn_blocking(move || {
        let run = |storage: &IndexStore, workspace: &Arc<Workspace>| {
            search_store(storage, &root, workspace, &paths, &plan, &request)
        };
        let _lock = match source {
            ReadSource::Writer { lease, .. } => {
                return run(&lease.session.storage, &lease.session.workspace);
            }
            ReadSource::Read(lock) => lock,
        };
        let Some(workspace) = read_workspace_manifest(&root, &layout)?
            .filter(crate::domain::Workspace::index_enabled)
        else {
            return Ok(SearchResult {
                raw_paths: paths,
                ..SearchResult::default()
            });
        };
        let lease = ReadSessionLease::for_workspace(&workspace, None)?;
        let ws_arc = std::sync::Arc::new(workspace);
        let result = run(lease.storage(), &ws_arc);
        let close = lease.close();
        let result = result?;
        close?;
        Ok(result)
    })
    .await
    .map_err(|e| EngineError::internal(format!("Extracted search worker failed: {e}")))?
}

/// Read the file status and canonical entities from the same published snapshot.
pub(super) fn indexed_entities(
    storage: &IndexStore,
    root: &Path,
    path: &Path,
) -> EngineResult<Option<(FileRecord, Vec<IndexedEntity>)>> {
    let Ok(relative) = path.strip_prefix(root) else {
        return Ok(None);
    };
    let Some((file, mut entities)) = storage.read_snapshot(|view| {
        let Some(id) = view.file_id_for_path(relative)? else {
            return Ok(None);
        };
        let Some(file) = view
            .fetch_files(&[id])?
            .remove(&id)
            .filter(|file| file.index_status().is_indexed())
        else {
            return Ok(None);
        };
        Ok(Some((file, view.entities_for_file(id)?)))
    })?
    else {
        return Ok(None);
    };
    // Word notes start at byte zero in their own part. Unit order puts them after the body.
    entities.sort_by_key(|entity| match entity.source_range() {
        crate::domain::Range::Word(range) => Some(u64::from(range.unit_ordinal)),
        _ => entity.source_byte_offsets().map(|(start, _)| start),
    });
    Ok(Some((file, entities)))
}

fn search_store(
    storage: &IndexStore,
    root: &Path,
    workspace: &Arc<Workspace>,
    paths: &[PathBuf],
    plan: &ripgrep::Plan,
    request: &PatternSearchRequest,
) -> EngineResult<SearchResult> {
    let mut matcher = ExtractedMatcher::new(plan, request)?;
    let mut result = SearchResult::default();
    for path in paths {
        let Some((file, entities)) = indexed_entities(storage, root, path)? else {
            if is_phase1_supported_docx_path(path) {
                result.raw_paths.push(path.clone());
            } else {
                result.unavailable.push(path.clone());
            }
            continue;
        };
        let indexed = Arc::new(IndexedSource {
            file,
            workspace: Arc::clone(workspace),
        });
        search_document(
            &mut matcher,
            request,
            path,
            Some(&indexed),
            entities,
            &mut result.matches,
        )?;
    }
    result.truncated = matcher.truncated.load(Ordering::Relaxed);
    Ok(result)
}

fn search_document(
    matcher: &mut ExtractedMatcher,
    request: &PatternSearchRequest,
    path: &Path,
    indexed: Option<&Arc<IndexedSource>>,
    entities: Vec<IndexedEntity>,
    output: &mut Vec<EntityMatches>,
) -> EngineResult<()> {
    let search_root = request.root.as_deref().unwrap_or_else(|| Path::new("."));
    let status = indexed.map_or(ContextItemStatus::Fresh, |source| {
        file_freshness_status(
            source.workspace.source_root(),
            &source.file,
            ContentKind::Text,
        )
    });
    let mut state = ExtractedFileState::default();
    let mut word_offsets = super::word::SearchOffsets::default();
    let mut entities = entities.into_iter();
    while !state.stopped
        && let Some(entity) = entities.next()
    {
        // Skip retrieval-only Word proxy entities (alt_text / OMML linear) during `--rg` (T13).
        if matches!(
            entity.metadata(),
            Some(crate::domain::EntityMetadata::Word(word)) if word.retrieval_only
        ) {
            continue;
        }
        if let Content::Text(text) | Content::Code(text) = entity.content() {
            let source_start = entity
                .word_source_map()
                .map(|map| word_offsets.next(map, entity.metadata()) as u64)
                .or_else(|| entity.source_byte_offsets().map(|(start, _)| start))
                .ok_or_else(|| EngineError::internal("Extracted entity has no source offsets"))?;
            // Exclude synthetic Word table framing separators (`| `, ` | `, ` |`) before matching
            // and limit accounting so `--rg -F '|'` / `'A | B'` never yield fake hits (D04).
            let excluded_ranges: Vec<std::ops::Range<usize>> = entity
                .word_source_map()
                .map(|map| {
                    map.parts
                        .iter()
                        .filter(|part| {
                            part.origin == crate::domain::WordFieldOrigin::SyntheticSeparator
                        })
                        .map(|part| part.range.clone())
                        .collect()
                })
                .unwrap_or_default();
            let first = 0..text.len();
            let (text, spans) =
                crate::pipelines::document::continuous_text(&entity, text, entities.as_slice());
            let hits = matcher.search(&text, source_start, &excluded_ranges, &mut state)?;
            if hits.is_empty() {
                entities.by_ref().take(spans.len()).for_each(drop);
                continue;
            }
            // Count complete lines in the searched text, including its
            // last line even if the source lacks a final newline.
            let mut lines = crate::utils::line_byte_offsets(&text);
            if !text.ends_with('\n') {
                lines.push(text.len());
            }
            let remaining = spans.into_iter().zip(entities.by_ref());
            let (windows, mut selections) = matched_windows(
                std::iter::once((first, entity)).chain(remaining),
                &hits,
                &lines,
                request,
            );
            output.push(EntityMatches {
                relative_path: path.strip_prefix(search_root).unwrap_or(path).to_path_buf(),
                hit_offsets: hits
                    .iter()
                    .map(|hit| source_start.saturating_add(hit.range.start_byte_offset() as u64))
                    .collect(),
                path: path.to_path_buf(),
                status,
                indexed: indexed.cloned(),
                source: joined_source(&windows),
                windows: keep_selected(windows, &mut selections),
                selections,
            });
        }
    }
    Ok(())
}

/// Rebase each new suffix once. A separator at the beginning of a window
/// can refer to a block that only exists in the preceding window.
fn joined_source(windows: &[Window]) -> Option<PdfSourceMap> {
    if windows.len() < 2 {
        return None;
    }
    let mut source = PdfSourceMap {
        markdown_start: windows[0].entity.source_map()?.markdown_start,
        text_len: 0,
        parts: Vec::new(),
    };
    for window in windows {
        let map = window.entity.source_map()?;
        let overlap = source.text_len - window.span.start;
        for part in map.parts_in(overlap..map.text_len) {
            let mut part = part.clone();
            part.range.start = window.span.start + part.range.start.max(overlap);
            part.range.end += window.span.start;
            source.parts.push(part);
        }
        source.text_len = window.span.end;
    }
    Some(source)
}

/// Only the source map needs the whole run. Release unmatched entity text
/// before scanning the next file, keeping each selected window just once.
fn keep_selected(windows: Vec<Window>, selections: &mut [Selection]) -> Vec<Window> {
    if windows.len() <= 1 {
        return windows;
    }
    let mut slots = vec![None; windows.len()];
    for selection in selections.iter() {
        slots[selection.owners.clone()].fill(Some(0));
    }
    let mut kept = Vec::new();
    for (slot, window) in slots.iter_mut().zip(windows) {
        if slot.is_some() {
            *slot = Some(kept.len());
            kept.push(window);
        }
    }
    for selection in selections {
        let start = slots[selection.owners.start].expect("selected window");
        selection.owners = start..start + selection.owners.len();
    }
    kept
}

fn matched_windows(
    group: impl Iterator<Item = (Range<usize>, IndexedEntity)>,
    hits: &[PatternMatch],
    lines: &[usize],
    request: &PatternSearchRequest,
) -> (Vec<Window>, Vec<Selection>) {
    let mut windows = Vec::new();
    let mut covered = 0;
    for (span, entity) in group {
        // Discard fully contained copies. Starts and ends are then both sorted.
        if span.end > covered {
            covered = span.end;
            windows.push(Window { entity, span });
        }
    }
    let options = &request.options.matching;
    let mut selections = Vec::new();
    for (hit_index, hit) in hits.iter().enumerate() {
        // Grep records already describe complete lines in the joined text.
        // Compute context there before choosing the owning entity.
        let first_line = hit
            .content_range
            .start_line()
            .saturating_sub(options.before_context.saturating_add(1));
        let last_line = hit
            .content_range
            .end_line()
            .saturating_add(options.after_context);
        let context = lines[first_line]..lines[last_line.min(lines.len() - 1)];
        let highlight = !hit.match_ranges.is_empty();
        let ranges = if highlight {
            hit.match_ranges.as_slice()
        } else {
            std::slice::from_ref(&hit.range)
        };
        for range in ranges {
            let start = range.start_byte_offset();
            let end = range.end_byte_offset();
            // Keep one source match even when no single entity can hold it.
            let first = context_window(&windows, start, end, &context, lines);
            let last = windows.partition_point(|w| w.span.end < end).max(first);
            selections.push(Selection {
                hit_index,
                owners: first..last + 1,
                span: start..end,
                line_start: lines[lines.partition_point(|&offset| offset <= start) - 1],
                context: context.start.max(windows[first].span.start)
                    ..context.end.min(windows[last].span.end),
                highlight,
            });
        }
    }
    (windows, selections)
}

fn context_window(
    windows: &[Window],
    start: usize,
    end: usize,
    context: &Range<usize>,
    lines: &[usize],
) -> usize {
    // A zero-width match at a cut belongs to the right side. If no window
    // contains the entire match, choose the farthest reachable end.
    let first = windows.partition_point(|w| w.span.end < end || w.span.end == start);
    let last = windows.partition_point(|w| w.span.start <= start) - 1;
    if first >= last {
        return last;
    }
    // Prefer the most complete requested lines, then bytes. Keep the first
    // source window on ties so duplicate matches have a stable owner.
    (first..=last)
        .rev()
        .max_by_key(|&index| {
            let span = &windows[index].span;
            let start = context.start.max(span.start);
            let end = context.end.min(span.end);
            let left = lines.partition_point(|&offset| offset < start);
            let right = lines.partition_point(|&offset| offset <= end);
            (right.saturating_sub(left + 1), end - start)
        })
        .expect("at least one containing window")
}

pub(super) fn context_items(
    matches: Vec<EntityMatches>,
    request: &PatternSearchRequest,
) -> EngineResult<Vec<ContextItem>> {
    // S05: Cache read-only media handle signers keyed by `(canonical_source_root, storage_generation)`
    // so cross-workspace `--rg` results sign each item strictly with its own owning workspace key
    // and identity rather than reusing the first matched workspace's signer.
    let mut signers: std::collections::HashMap<
        (PathBuf, Option<String>),
        Option<crate::api::media::MediaHandleSigner>,
    > = std::collections::HashMap::new();
    let mut items = Vec::new();
    for mut matched in matches {
        let signer_key = matched.indexed.as_ref().map(|source| {
            let ws = &source.workspace;
            let canon = std::fs::canonicalize(ws.source_root())
                .unwrap_or_else(|_| ws.source_root().to_path_buf());
            (canon, ws.storage_generation().map(str::to_owned))
        });
        let signer = signer_key.and_then(|key| {
            let ws_ref = matched
                .indexed
                .as_ref()
                .map(|source| source.workspace.as_ref());
            signers
                .entry(key)
                .or_insert_with(|| {
                    crate::api::media::MediaHandleSigner::from_workspace_read_only(ws_ref)
                })
                .as_ref()
        });

        // Apply the global line limit before assigning shared context. A
        // discarded match must never take context from a retained one.
        matched
            .selections
            .retain(|hit| hit.hit_index < matched.hit_offsets.len());
        // Share one preview when highlights straddle the same line. Assign
        // context once per group so a third hit cannot reclaim an earlier
        // highlight's trailing context and show those bytes twice.
        let mut groups = matched
            .selections
            .chunk_by(|a, b| {
                a.owners == b.owners
                    || (a.context.end >= b.context.start && a.span.end > b.line_start)
            })
            .peekable();
        let mut covered = 0;
        while let Some(group) = groups.next() {
            let start = group
                .iter()
                .map(|h| h.context.start)
                .min()
                .expect("hit")
                .max(covered);
            let mut end = group.iter().map(|h| h.context.end).max().expect("hit");
            if let Some(next) = groups.peek() {
                end = end.min(next[0].line_start.max(next[0].context.start));
            }
            covered = end;
            let content = window_text(owners(&matched, group), start..end)?;
            for view in preview::bounded(&content, start, group) {
                items.push(context_item(request, &matched, &view, signer)?);
            }
        }
    }
    Ok(items)
}

fn owners<'a>(matches: &'a EntityMatches, hits: &[Selection]) -> &'a [Window] {
    let first = hits.iter().map(|h| h.owners.start).min().expect("hit");
    let last = hits.iter().map(|h| h.owners.end).max().expect("hit");
    &matches.windows[first..last]
}

fn window_text(owners: &[Window], span: Range<usize>) -> EngineResult<Cow<'_, str>> {
    let Range { start, end } = span;
    if let [owner] = owners
        && let Content::Text(text) | Content::Code(text) = owner.entity.content()
    {
        return Ok(Cow::Borrowed(
            &text[start - owner.span.start..end - owner.span.start],
        ));
    }
    let mut content = String::with_capacity(end - start);
    for window in owners {
        let (Content::Text(text) | Content::Code(text)) = window.entity.content() else {
            return Err(EngineError::internal("Extracted match has no text"));
        };
        let from = start + content.len();
        let to = end.min(window.span.end);
        if from < to {
            content.push_str(&text[from - window.span.start..to - window.span.start]);
        }
    }
    Ok(Cow::Owned(content))
}

#[allow(clippy::too_many_lines)]
fn context_item(
    request: &PatternSearchRequest,
    matches: &EntityMatches,
    view: &preview::Preview<'_>,
    media_signer: Option<&crate::api::media::MediaHandleSigner>,
) -> EngineResult<ContextItem> {
    let selections = view.hits;
    let owners = owners(matches, selections);
    let first = owners
        .partition_point(|w| w.span.end <= view.span.start)
        .min(owners.len() - 1);
    let last = owners
        .partition_point(|w| w.span.start < view.span.end)
        .max(first + 1);
    let owners = &owners[first..last];
    let entity = &owners[0].entity;
    let project = |span| match &matches.source {
        Some(map) => ContentRange::project_pdf(map, span),
        None => ContentRange::project_match_text(entity, span),
    };
    let mut windows: Vec<Range<usize>> = Vec::new();
    for hit in selections {
        let context = view.clip(&hit.context);
        if let Some(previous) = windows
            .last_mut()
            .filter(|previous| previous.end >= context.start)
        {
            previous.end = previous.end.max(context.end);
            previous.start = previous.start.min(context.start);
        } else {
            windows.push(context);
        }
    }
    let selection = ContentRange::project_selections(
        project,
        selections.iter().map(|hit| view.clip(&hit.span)),
    )?;
    let range = if request.paths_selected {
        // A path lookup describes all the windows touched by this match.
        project(owners[0].span.start..owners.last().expect("owner").span.end)?
    } else {
        selection.clone()
    };
    let word_metadata = match entity.metadata() {
        Some(meta @ crate::domain::EntityMetadata::Word(_)) => Some(meta.clone()),
        _ => None,
    };
    let focus_spans: Vec<_> = selections
        .iter()
        .filter(|hit| hit.highlight)
        .map(|hit| view.clip(&hit.span))
        .collect();
    let word_media = matches.indexed.as_ref().map_or_else(Vec::new, |source| {
        crate::api::media::context_media_for_entity(
            media_signer,
            &source.file,
            entity,
            &focus_spans,
        )
    });
    let mut seen = BTreeSet::new();
    Ok(ContextItem {
        kind: ContextItemKind::LexicalMatch,
        rank: 0,
        absolute_path: matches.path.clone(),
        relative_path: matches.relative_path.clone(),
        range,
        excerpt_range: Some(selection),
        content_range: project(view.span.clone())?,
        match_ranges: selections
            .iter()
            .filter(|hit| hit.highlight)
            .map(|hit| project(view.clip(&hit.span)))
            .collect::<EngineResult<_>>()?,
        content_windows: windows
            .into_iter()
            .map(project)
            .collect::<EngineResult<_>>()?,
        pdf_boxes: owners
            .iter()
            .flat_map(|w| crate::api::context::result::PdfBox::from_entity(&w.entity))
            .filter(|b| seen.insert((b.page, b.block)))
            .collect(),
        content: view.content.to_owned(),
        source_page_spans: crate::api::context::result::ContextPageSpan::from_entity_slice(
            entity,
            view.span.clone(),
        ),
        media: word_media,
        retrieval_evidence: Vec::new(),
        embedding_truncated: false,
        outline: None,
        content_role: Some(ContextContentRole::Source),
        status: matches.status,
        score: None,
        matched_by: MatchedBy::Lexical,
        metadata: word_metadata,
        entity_id: (matches.indexed.is_some() && owners.len() == 1)
            .then(|| entity.id().as_str().to_owned()),
        container: None,
        trace: None,
        query_groups: Vec::new(),
        selection_reason: None,
        coverage_group: None,
    })
}
