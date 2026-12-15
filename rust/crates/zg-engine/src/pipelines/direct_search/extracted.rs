//! Literal search over canonical extracted text, with original source coordinates.
use crate::{
    EngineError, EngineResult,
    api::context::result::{
        ContentRange, ContextContentRole, ContextItem, ContextItemKind, ContextItemStatus,
        MatchedBy,
    },
    domain::{Content, Entity, WorkspaceLayout},
    lexical::{
        extracted::{ExtractedFileState, ExtractedMatcher},
        types::{LexicalMatch, LexicalSearchRequest},
    },
    pipelines::{
        freshness::file_freshness_status,
        indexed_search::writer::WriterContexts,
        read_access::{ReadSource, acquire_read_source},
    },
    storage::{IndexStore, read_session::ReadSessionLease},
    workspace::{find_nearest_workspace, lock::LockWait, manifest::read_workspace_manifest},
};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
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
    highlight: bool,
}

fn index_warning(path: &Path, error: EngineError) -> EngineResult<String> {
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
    request: &LexicalSearchRequest,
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
        let mut found = match search_workspace(&root, layout, &paths, request, &wait, writers).await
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
    request: &LexicalSearchRequest,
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
        let run = |storage: &IndexStore| search_store(storage, &root, &paths, &request);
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

fn search_store(
    storage: &IndexStore,
    root: &Path,
    paths: &[PathBuf],
    request: &LexicalSearchRequest,
) -> EngineResult<SearchResult> {
    let files = storage
        .list_files()?
        .into_iter()
        .map(|file| (root.join(file.relative_path()), file))
        .collect::<BTreeMap<_, _>>();
    let search_root = request.root.as_deref().unwrap_or(root);
    let matcher = ExtractedMatcher::new(search_root, request)?;
    let mut result = SearchResult::default();
    for path in paths {
        let Some(file) = files
            .get(path)
            .filter(|file| file.index_status().is_indexed())
        else {
            result.unavailable.push(path.clone());
            continue;
        };
        let snapshot = storage.read_snapshot(|view| {
            let Some(file) = view
                .fetch_files(&[file.id()])?
                .remove(&file.id())
                .filter(|file| file.index_status().is_indexed())
            else {
                return Ok(None);
            };
            let entities = view.entities_for_file(file.id())?;
            Ok(Some((file, entities)))
        })?;
        let Some((file, mut entities)) = snapshot else {
            result.unavailable.push(path.clone());
            continue;
        };
        let status = file_freshness_status(root, &file);
        entities.sort_by_key(|entity| entity.source_byte_offsets().map(|(start, _)| start));
        let mut state = ExtractedFileState::default();
        let mut entities = entities.into_iter();
        while let Some(entity) = entities.next() {
            if let Content::Text(text) | Content::Code(text) = entity.content() {
                let source_start = entity
                    .source_byte_offsets()
                    .ok_or_else(|| EngineError::internal("Extracted entity has no source offsets"))?
                    .0;
                let first = 0..text.len();
                let (text, spans) = search_text(&entity, text, entities.as_slice());
                let hits = matcher.search(&text, source_start, &mut state)?;
                let remaining = spans.into_iter().zip(entities.by_ref());
                let windows =
                    matched_windows(std::iter::once((first, entity)).chain(remaining), &hits);
                if !hits.is_empty() {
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
            if state.stopped {
                break;
            }
        }
    }
    result.truncated = matcher.truncated.load(Ordering::Relaxed);
    Ok(result)
}

/// Only overlapping PDF windows share text. Adjacent headings remain separate
/// search scopes. Search each shared run once so a cut cannot create a false
/// word boundary, line anchor or inverted match.
fn search_text<'a>(
    first: &Entity,
    text: &'a str,
    following: &[Entity],
) -> (Cow<'a, str>, Vec<Range<usize>>) {
    let mut text = Cow::Borrowed(text);
    let mut spans = Vec::new();
    if let Some(origin) = first.source_map() {
        for next in following {
            let (Some(map), Content::Text(body)) = (next.source_map(), next.content()) else {
                break;
            };
            let start = map.markdown_start - origin.markdown_start;
            if start >= text.len() {
                break;
            }
            let shared = (text.len() - start).min(body.len());
            if text.as_bytes()[start..start + shared] != body.as_bytes()[..shared] {
                break;
            }
            if shared < body.len() {
                text.to_mut().push_str(&body[shared..]);
            }
            spans.push(start..start + body.len());
        }
    }
    (text, spans)
}

/// Consume the entire run, but keep only the entities needed to render hits.
fn matched_windows(
    group: impl Iterator<Item = (Range<usize>, Entity)>,
    hits: &[LexicalMatch],
) -> Vec<Window> {
    let mut windows = Vec::new();
    let mut covered = 0;
    for (span, entity) in group {
        // Discard fully contained copies. Starts and ends are then both sorted.
        if !hits.is_empty() && span.end > covered {
            covered = span.end;
            windows.push(Window {
                entity,
                span,
                selections: Vec::new(),
            });
        }
    }
    for (hit_index, hit) in hits.iter().enumerate() {
        let highlight = !hit.match_ranges.is_empty();
        let ranges = if highlight {
            hit.match_ranges.as_slice()
        } else {
            std::slice::from_ref(&hit.range)
        };
        for range in ranges {
            let mut start = range.start_byte_offset();
            let end = range.end_byte_offset();
            loop {
                // Prefer one containing window. If the match is longer, use
                // the farthest reachable end and continue without overlap.
                // A zero-width match at a cut belongs to the right side.
                let first_covering_end =
                    windows.partition_point(|w| w.span.end < end || w.span.end == start);
                let last_covering_start = windows.partition_point(|w| w.span.start <= start) - 1;
                let window = &mut windows[first_covering_end.min(last_covering_start)];
                let stop = end.min(window.span.end);
                window.selections.push(Selection {
                    hit_index,
                    span: start - window.span.start..stop - window.span.start,
                    highlight,
                });
                if stop == end {
                    break;
                }
                start = stop;
            }
        }
    }
    windows.retain(|window| !window.selections.is_empty());
    windows
}

pub(super) fn context_items(
    matches: Vec<EntityMatches>,
    request: &LexicalSearchRequest,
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
    request: &LexicalSearchRequest,
    matches: &EntityMatches,
    window: &Window,
) -> EngineResult<ContextItem> {
    let entity = &window.entity;
    let (Content::Text(text) | Content::Code(text)) = entity.content() else {
        return Err(EngineError::internal("Extracted match has no text"));
    };
    let project = |span| ContentRange::project_text(entity, span);
    let lines = crate::utils::line_byte_offsets(text);
    let mut windows: Vec<std::ops::Range<usize>> = Vec::new();
    for hit in &window.selections {
        let local =
            crate::utils::text_range_from_offsets(text, &lines, hit.span.start, hit.span.end)?;
        let first_line = local
            .start_line()
            .saturating_sub(request.options.matching.before_context.saturating_add(1));
        let last_line = ContentRange::from(local)
            .last_line()
            .unwrap_or(1)
            .saturating_add(request.options.matching.after_context);
        let window = lines.get(first_line).copied().unwrap_or(0)
            ..lines.get(last_line).copied().unwrap_or(text.len());
        if let Some(previous) = windows
            .last_mut()
            .filter(|previous| previous.end >= window.start)
        {
            previous.end = previous.end.max(window.end);
        } else {
            windows.push(window);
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
