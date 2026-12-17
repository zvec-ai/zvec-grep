//! A per-invocation source of extracted text for ripgrep's file reader.
use std::{
    collections::{HashMap, hash_map::Entry},
    path::{Path, PathBuf},
};

use crate::{
    EngineError, EngineResult,
    api::context::result::ContextItemStatus,
    domain::{Content, Entity, WorkspaceLayout},
    pipelines::freshness::file_freshness_status,
    storage::ExtractedTextStore,
    workspace::{
        find_nearest_workspace,
        lock::{LockGuard, try_acquire_workspace_read},
        manifest::read_workspace_manifest,
    },
};

/// Scoped to a single CLI search. Only PDF candidates trigger workspace discovery.
#[derive(Default)]
pub struct IndexedPdfReader {
    directories: HashMap<PathBuf, Option<PathBuf>>,
    workspaces: HashMap<PathBuf, Option<Session>>,
}

struct Session {
    // Drop the native handles before releasing the workspace read lock.
    store: ExtractedTextStore,
    _lock: LockGuard,
}

impl IndexedPdfReader {
    /// Return current extracted text, or None outside an indexed workspace.
    /// # Errors
    /// On an inaccessible or outdated index, the caller can search the raw file.
    pub fn read(&mut self, path: &Path) -> EngineResult<Option<String>> {
        let absolute = std::path::absolute(path)
            .map_err(|err| EngineError::from_io("resolve PDF path", &err))?;
        let Some(parent) = absolute.parent() else {
            return Ok(None);
        };
        if !self.directories.contains_key(parent) {
            let mut root = None;
            if let Some((source, layout)) = find_nearest_workspace(parent)? {
                if let Entry::Vacant(entry) = self.workspaces.entry(source.clone()) {
                    let session = Session::open(&source, &layout);
                    // Don't retry an unavailable workspace for every PDF in it.
                    let slot = entry.insert(None);
                    *slot = session?;
                }
                root = Some(source);
            }
            self.directories.insert(parent.to_owned(), root);
        }
        let Some(root) = &self.directories[parent] else {
            return Ok(None);
        };
        let Some(session) = &self.workspaces[root] else {
            return Ok(None);
        };
        let relative = absolute
            .strip_prefix(root)
            .map_err(|_| EngineError::invalid_argument("PDF outside the indexed workspace"))?;
        // Let the regular reader handle streams and explicitly supplied special files.
        if !absolute.is_file() {
            return Ok(None);
        }
        let view = &session.store;
        let Some(file) = view
            .file_by_path(relative)?
            .filter(|f| f.index_status().is_indexed())
        else {
            return Err(EngineError::not_found(
                "missing extracted text. Run zg --index",
            ));
        };
        // Never substitute indexed text for a file the caller cannot open.
        std::fs::File::open(&absolute).map_err(|err| EngineError::from_io("open PDF", &err))?;
        if file_freshness_status(root, &file) == ContextItemStatus::PossiblyStale {
            return Err(EngineError::not_found("PDF has changed. Run zg --index"));
        }
        document_text(view.entities_for_file(file.id())?).map(Some)
    }
}

impl Session {
    fn open(root: &Path, layout: &WorkspaceLayout) -> EngineResult<Option<Self>> {
        let lock = try_acquire_workspace_read(root, layout, "rg.pdf")?
            .ok_or_else(|| EngineError::resource_busy("workspace index is busy"))?;
        let Some(workspace) =
            read_workspace_manifest(root, layout)?.filter(crate::domain::Workspace::index_enabled)
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            store: ExtractedTextStore::open(workspace.layout().index_dir())?,
            _lock: lock,
        }))
    }
}

// Reassemble the original extraction in byte order, skipping repeated spans.
// The Markdown splitter can omit blank lines between sections.
fn document_text(mut entities: Vec<Entity>) -> EngineResult<String> {
    entities.sort_unstable_by_key(|e| e.source_map().map(|map| map.markdown_start));
    let mut text = String::new();
    let mut end = 0usize;
    for entity in &entities {
        let (Some(map), Content::Text(section)) = (entity.source_map(), entity.content()) else {
            return Err(EngineError::storage_failure(
                "invalid extracted PDF section",
            ));
        };
        let overlap = end.saturating_sub(map.markdown_start);
        if overlap >= section.len() {
            continue;
        }
        if map.markdown_start > end {
            // Bound padding even for invalid offsets in a damaged index.
            let gap = (map.markdown_start - end).min(2);
            text.extend(std::iter::repeat_n('\n', gap));
        }
        end = map
            .markdown_start
            .checked_add(section.len())
            .ok_or_else(|| EngineError::storage_failure("invalid PDF section length"))?;
        text.push_str(
            section
                .get(overlap..)
                .ok_or_else(|| EngineError::storage_failure("invalid PDF text offset"))?,
        );
    }
    Ok(text)
}
