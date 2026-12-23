//! Literal search over canonical extracted text, with original source coordinates.
use crate::{
    EngineError, EngineResult,
    api::context::result::{
        ContentRange, ContextContentRole, ContextItem, ContextItemKind, ContextItemStatus,
        MatchedBy,
    },
    domain::{Content, Entity, FileRecord, WorkspaceLayout},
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
    collections::BTreeMap,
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
    windows: Vec<Window>,
}

struct Window {
    entity: Entity,
    /// Byte coordinates in the text searched by grep.
    span: Range<usize>,
    selections: Vec<Selection>,
}

struct Selection {
    hit_index: usize,
    /// Byte coordinates in the original, bounded entity.
    span: Range<usize>,
    context: Range<usize>,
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
            "Cannot read extraction index for {}: {error}{}; searching raw files instead.",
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
        let run = |storage: &IndexStore| search_store(storage, &root, &paths, &plan, &request);
        let _lock = match source {
            ReadSource::Writer { lease, .. } => return run(&lease.session.storage),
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
        let result = run(lease.storage());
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
) -> EngineResult<Option<(FileRecord, Vec<Entity>)>> {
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
    entities.sort_by_key(|entity| entity.source_byte_offsets().map(|(start, _)| start));
    Ok(Some((file, entities)))
}

fn search_store(
    storage: &IndexStore,
    root: &Path,
    paths: &[PathBuf],
    plan: &ripgrep::Plan,
    request: &PatternSearchRequest,
) -> EngineResult<SearchResult> {
    let search_root = request.root.as_deref().unwrap_or(root);
    let mut matcher = ExtractedMatcher::new(plan, request)?;
    let mut result = SearchResult::default();
    for path in paths {
        let Some((file, entities)) = indexed_entities(storage, root, path)? else {
            result.unavailable.push(path.clone());
            continue;
        };
        let status = file_freshness_status(root, &file);
        let mut state = ExtractedFileState::default();
        let mut entities = entities.into_iter();
        while !state.stopped
            && let Some(entity) = entities.next()
        {
            if let Content::Text(text) | Content::Code(text) = entity.content() {
                let source_start = entity
                    .source_byte_offsets()
                    .ok_or_else(|| EngineError::internal("Extracted entity has no source offsets"))?
                    .0;
                let first = 0..text.len();
                let (text, spans) = crate::pipelines::document::overlapping_text(
                    &entity,
                    text,
                    entities.as_slice(),
                );
                let hits = matcher.search(&text, source_start, &mut state)?;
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
                let windows = matched_windows(
                    std::iter::once((first, entity)).chain(remaining),
                    &hits,
                    &lines,
                    request,
                );
                result.matches.push(EntityMatches {
                    relative_path: path.strip_prefix(search_root).unwrap_or(path).to_path_buf(),
                    hit_offsets: hits
                        .iter()
                        .map(|hit| {
                            source_start.saturating_add(hit.range.start_byte_offset() as u64)
                        })
                        .collect(),
                    path: path.clone(),
                    status,
                    windows,
                });
            }
        }
    }
    result.truncated = matcher.truncated.load(Ordering::Relaxed);
    Ok(result)
}

/// Consume the entire run, but keep only the entities needed to render hits.
fn matched_windows(
    group: impl Iterator<Item = (Range<usize>, Entity)>,
    hits: &[PatternMatch],
    lines: &[usize],
    request: &PatternSearchRequest,
) -> Vec<Window> {
    let mut windows = Vec::new();
    let mut covered = 0;
    for (span, entity) in group {
        // Discard fully contained copies. Starts and ends are then both sorted.
        if span.end > covered {
            covered = span.end;
            windows.push(Window {
                entity,
                span,
                selections: Vec::new(),
            });
        }
    }
    let options = &request.options.matching;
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
            let mut start = range.start_byte_offset();
            let end = range.end_byte_offset();
            let mut context_start = context.start;
            loop {
                let owner = context_window(&windows, start, end, &context, lines);
                let window = &mut windows[owner];
                let stop = end.min(window.span.end);
                window.selections.push(Selection {
                    hit_index,
                    span: start - window.span.start..stop - window.span.start,
                    context: context_start.saturating_sub(window.span.start)
                        ..context.end.min(window.span.end) - window.span.start,
                    highlight,
                });
                if stop == end {
                    break;
                }
                // Only the first piece of this match needs leading context.
                // The previous window already displayed everything up to stop.
                context_start = stop;
                start = stop;
            }
        }
    }
    windows.retain(|window| !window.selections.is_empty());
    windows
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
    let mut items = Vec::new();
    for mut matched in matches {
        // The coordinator applied the global line limit to the original hits.
        for window in &mut matched.windows {
            window
                .selections
                .retain(|hit| hit.hit_index < matched.hit_offsets.len());
        }
        for window in &matched.windows {
            if !window.selections.is_empty() {
                items.push(context_item(request, &matched, window)?);
            }
        }
    }
    Ok(items)
}

fn context_item(
    request: &PatternSearchRequest,
    matches: &EntityMatches,
    window: &Window,
) -> EngineResult<ContextItem> {
    let entity = &window.entity;
    let (Content::Text(text) | Content::Code(text)) = entity.content() else {
        return Err(EngineError::internal("Extracted match has no text"));
    };
    let project = |span| ContentRange::project_text(entity, span);
    let mut windows: Vec<Range<usize>> = Vec::new();
    for hit in &window.selections {
        if let Some(previous) = windows
            .last_mut()
            .filter(|previous| previous.end >= hit.context.start)
        {
            previous.end = previous.end.max(hit.context.end);
        } else {
            windows.push(hit.context.clone());
        }
    }
    let start = windows.first().expect("matched window").start;
    let end = windows.last().expect("matched window").end;
    let selection = ContentRange::project_selections(
        entity,
        window.selections.iter().map(|hit| hit.span.clone()),
    )?;
    let range = if request.paths_selected {
        // Path lookup still describes the complete owning entity.
        ContentRange::from_entity(entity)
    } else {
        selection.clone()
    };
    Ok(ContextItem {
        kind: ContextItemKind::LexicalMatch,
        rank: 0,
        absolute_path: matches.path.clone(),
        relative_path: matches.relative_path.clone(),
        range,
        excerpt_range: Some(selection),
        content_range: project(start..end)?,
        match_ranges: window
            .selections
            .iter()
            .filter(|hit| hit.highlight)
            .map(|hit| project(hit.span.clone()))
            .collect::<EngineResult<_>>()?,
        content_windows: windows
            .into_iter()
            .map(project)
            .collect::<EngineResult<_>>()?,
        pdf_boxes: crate::api::context::result::PdfBox::from_entity(entity),
        content: text[start..end].to_owned(),
        outline: None,
        content_role: Some(ContextContentRole::Source),
        status: matches.status,
        score: None,
        matched_by: MatchedBy::Lexical,
        metadata: None,
        entity_id: Some(entity.id().as_str().to_owned()),
        container: None,
        trace: None,
        query_groups: Vec::new(),
        selection_reason: None,
        coverage_group: None,
    })
}
