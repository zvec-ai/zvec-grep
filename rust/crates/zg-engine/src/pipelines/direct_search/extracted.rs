//! Literal search over canonical extracted text, with original source coordinates.
use crate::{
    EngineError, EngineResult,
    api::context::result::{
        ContentRange, ContextContentRole, ContextItem, ContextItemKind, ContextItemStatus,
        MatchedBy,
    },
    domain::{Content, ContentKind, FileRecord, IndexedEntity, WorkspaceLayout},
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

/// Keep individual matches until the coordinator applies the shared output bound.
pub(super) struct EntityMatches {
    pub relative_path: PathBuf,
    pub source_start: u64,
    pub hits: Vec<PatternMatch>,
    path: PathBuf,
    status: ContextItemStatus,
    entity: IndexedEntity,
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
        let status = file_freshness_status(root, &file, ContentKind::Text);
        let mut state = ExtractedFileState::default();
        for entity in entities {
            if let Content::Text(text) | Content::Code(text) = entity.content() {
                let source_start = entity
                    .source_byte_offsets()
                    .ok_or_else(|| EngineError::internal("Extracted entity has no source offsets"))?
                    .0;
                let hits = matcher.search(text, source_start, &mut state)?;
                if !hits.is_empty() {
                    result.matches.push(EntityMatches {
                        relative_path: path.strip_prefix(search_root).unwrap_or(path).to_path_buf(),
                        source_start,
                        hits,
                        path: path.clone(),
                        status,
                        entity,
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

pub(super) fn context_items(
    matches: Vec<EntityMatches>,
    request: &PatternSearchRequest,
) -> EngineResult<Vec<ContextItem>> {
    matches
        .into_iter()
        .map(|matched| context_item(request, matched))
        .collect()
}

fn context_item(
    request: &PatternSearchRequest,
    matches: EntityMatches,
) -> EngineResult<ContextItem> {
    let EntityMatches {
        entity,
        hits,
        path,
        relative_path,
        status,
        ..
    } = matches;
    let (Content::Text(text) | Content::Code(text)) = entity.content() else {
        return Err(EngineError::internal("Extracted match has no text"));
    };
    let project = |span| ContentRange::project_text(&entity, span);
    let lines = crate::utils::line_byte_offsets(text);
    let mut windows: Vec<std::ops::Range<usize>> = Vec::new();
    for matched in &hits {
        let first_line = matched
            .content_range
            .start_line()
            .saturating_sub(request.options.matching.before_context.saturating_add(1));
        let last_line = ContentRange::from(matched.content_range)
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
        &entity,
        hits.iter().flat_map(|hit| {
            // Inverted searches select lines; zero-width matches have no highlight.
            let ranges = if hit.match_ranges.is_empty() {
                std::slice::from_ref(&hit.range)
            } else {
                &hit.match_ranges
            };
            ranges
                .iter()
                .map(|range| range.start_byte_offset()..range.end_byte_offset())
        }),
    )?;
    let range = if request.paths_selected {
        // Path lookup still describes the complete owning entity.
        ContentRange::from_entity(&entity)
    } else {
        selection.clone()
    };
    Ok(ContextItem {
        kind: ContextItemKind::LexicalMatch,
        rank: 0,
        absolute_path: path,
        relative_path,
        range,
        excerpt_range: Some(selection),
        content_range: project(start..end)?,
        match_ranges: hits
            .iter()
            .flat_map(|item| item.match_ranges.iter())
            .map(|r| project(r.start_byte_offset()..r.end_byte_offset()))
            .collect::<EngineResult<_>>()?,
        content_windows: windows
            .into_iter()
            .map(project)
            .collect::<EngineResult<_>>()?,
        pdf_boxes: crate::api::context::result::PdfBox::from_entity(&entity),
        content: text[start..end].to_owned(),
        outline: None,
        content_role: Some(ContextContentRole::Source),
        status,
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
