//! Supply canonical extracted PDF and Word text to rg's blocking file workers.
//! Matching, counting, context, and output all stay in ripgrep.

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use ripgrep::SourceText;

use super::extracted::{index_warning, indexed_entities};
use crate::{
    EngineError, EngineResult,
    api::context::result::ContextItemStatus,
    domain::{
        Content, ContentKind, EntityMetadata, FileFormat, IndexedEntity, LocalPageLocation,
        WordFieldOrigin, Workspace, WorkspaceLayout, formats_for_path, is_office_temp_lock_name,
        is_phase1_supported_docx_path,
    },
    pipelines::freshness::file_freshness_status,
    storage::read_session::ReadSessionLease,
    workspace::{
        find_nearest_workspace,
        lock::{LockGuard, try_acquire_workspace_read},
        manifest::read_workspace_manifest,
    },
};

/// Register indexed text lazily. Ordinary files never incur a workspace lookup.
pub(crate) fn register_document_source(plan: &mut ripgrep::Plan, args: &[std::ffi::OsString]) {
    let sources = DocumentSources::default();
    let max_filesize = plan.selection().max_filesize;
    let raw = raw_word_fallback(args);
    plan.set_source(move |path| {
        if path.file_name().is_some_and(is_office_temp_lock_name) {
            return Ok(Some(SourceText::default()));
        }
        if is_phase1_supported_docx_path(path) {
            return sources.read_word(path, raw, max_filesize);
        }
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
        {
            return sources.read(path);
        }
        Ok(None)
    });
}

/// Respect option values and the end of options when checking for explicit raw search.
pub(super) fn raw_word_fallback(args: &[std::ffi::OsString]) -> bool {
    let mut raw = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let Some(flag) = arg.to_str() else { continue };
        match flag {
            "--" => break,
            "--text" => raw = true,
            "--no-text" | "--binary" => raw = false,
            _ if flag.starts_with('-') && !flag.starts_with("--") => {
                for ch in flag[1..].chars() {
                    if zg_pattern::takes_separate_value(&format!("-{ch}")) {
                        break;
                    }
                    if ch == 'a' {
                        raw = true;
                    }
                }
            }
            _ => {}
        }
        if zg_pattern::takes_separate_value(flag) {
            args.next();
        }
    }
    raw
}

/// One cache per invocation. Resolve each directory separately so a nested
/// workspace takes precedence even when its parent index is already open.
#[derive(Default)]
pub(crate) struct DocumentSources {
    directories: Mutex<HashMap<PathBuf, Option<Arc<DocumentIndex>>>>,
    unavailable: AtomicUsize,
}

struct DocumentIndex {
    root: PathBuf,
    lease: ReadSessionLease,
    // Release the native storage handles before dropping the workspace lock.
    _lock: LockGuard,
}

impl DocumentSources {
    pub(super) fn read_word(
        &self,
        path: &Path,
        raw: bool,
        max_filesize: Option<u64>,
    ) -> io::Result<Option<SourceText>> {
        if let Some(source) = self.read(path)? {
            return Ok(Some(source));
        }
        if raw {
            ripgrep::message(format_args!(
                "Warning: {}: no indexed Word text, searching raw bytes (-a/--text).",
                path.display()
            ));
            return Ok(None);
        }
        Ok(Some(match super::word::read(path, max_filesize) {
            Ok(entities) => word_document(&entities),
            Err(error) => {
                ripgrep::message(format_args!(
                    "Warning: {}",
                    super::word::warning(path, &error)
                ));
                SourceText::default()
            }
        }))
    }

    /// None lets rg apply its usual binary detection and raw file handling.
    pub(crate) fn read(&self, path: &Path) -> io::Result<Option<SourceText>> {
        let path = path.canonicalize()?;
        // A .pdf alias can point to an indexed text file without PDF source maps.
        let word = is_phase1_supported_docx_path(&path);
        if !word && !formats_for_path(&path).contains(&FileFormat::Pdf) {
            return Ok(None);
        }
        let Some(index) = self.index(path.parent().unwrap_or(&path))? else {
            return Ok(None);
        };
        match indexed_entities(index.lease.storage(), &index.root, &path) {
            Ok(Some((file, entities))) => {
                if file_freshness_status(&index.root, &file, ContentKind::Text)
                    == ContextItemStatus::PossiblyStale
                {
                    ripgrep::message(format_args!(
                        "Warning: {}: searching possibly stale indexed {} text. Run `zg --index` to refresh it.",
                        path.display(),
                        if word { "Word" } else { "PDF" }
                    ));
                }
                Ok(Some(if word {
                    word_document(&entities)
                } else {
                    document(&entities)
                }))
            }
            Ok(None) => {
                if !word {
                    self.unavailable.fetch_add(1, Ordering::Relaxed);
                }
                Ok(None)
            }
            Err(error) => fallback(&path, error),
        }
    }

    fn index(&self, directory: &Path) -> io::Result<Option<Arc<DocumentIndex>>> {
        let mut directories = self
            .directories
            .lock()
            .map_err(|_| io::Error::other("document index cache lock poisoned"))?;
        if let Some(index) = directories.get(directory) {
            return Ok(index.clone());
        }
        let index = match find_nearest_workspace(directory) {
            Ok(Some((root, layout))) => {
                if let Some(index) = directories.get(&root) {
                    index.clone()
                } else {
                    let index = match DocumentIndex::open(&root, &layout) {
                        Ok(index) => index.map(Arc::new),
                        Err(error) => fallback(&root, error)?,
                    };
                    directories.insert(root, index.clone());
                    index
                }
            }
            Ok(None) => None,
            Err(error) => fallback(directory, error)?,
        };
        directories.insert(directory.to_owned(), index.clone());
        Ok(index)
    }
}

impl Drop for DocumentSources {
    fn drop(&mut self) {
        let count = *self.unavailable.get_mut();
        if count > 0 {
            ripgrep::message(format_args!(
                "Warning: searching {count} files as raw content because no usable extraction index is available; run `zg --index` in their workspace to search extracted text."
            ));
        }
    }
}

impl DocumentIndex {
    fn open(root: &Path, layout: &WorkspaceLayout) -> EngineResult<Option<Self>> {
        // Avoid creating lock files for uninitialized or disabled workspaces.
        // Recheck the published generation after acquiring the read lock.
        if !read_workspace_manifest(root, layout)?
            .is_some_and(|workspace| workspace.index_enabled())
        {
            return Ok(None);
        }
        // A parallel scan may visit workspaces in any order. Never wait on a
        // writer while retaining read locks for other roots.
        let lock = try_acquire_workspace_read(root, layout, "extracted.rg")?
            .ok_or_else(|| EngineError::resource_busy("workspace index is busy"))?;
        let Some(workspace) =
            read_workspace_manifest(root, layout)?.filter(Workspace::index_enabled)
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            root: root.to_path_buf(),
            lease: ReadSessionLease::for_workspace(&workspace, None)?,
            _lock: lock,
        }))
    }
}

fn fallback<T>(path: &Path, error: EngineError) -> io::Result<Option<T>> {
    let warning = index_warning(path, error).map_err(io::Error::other)?;
    ripgrep::message(format_args!("Warning: {warning}"));
    Ok(None)
}

/// Word source maps can contain synthetic table framing and retrieval-only proxies.
/// Break cells on separate lines and only label text with a verified single page.
fn word_document(entities: &[IndexedEntity]) -> SourceText {
    let mut source = SourceText::default();
    let mut offsets = super::word::SearchOffsets::default();
    let mut end = 0usize;
    for entity in entities {
        let (Content::Text(text), Some(map)) = (entity.content(), entity.word_source_map()) else {
            continue;
        };
        if matches!(entity.metadata(), Some(EntityMetadata::Word(word)) if word.retrieval_only) {
            continue;
        }
        let start = offsets.next(map, entity.metadata());
        let mut cursor = end.saturating_sub(start);
        if cursor >= text.len() {
            continue;
        }
        if start > end && !source.bytes.is_empty() && !source.bytes.ends_with(b"\n") {
            source.bytes.push(b'\n');
        }
        for part in &map.parts {
            if part.range.end <= cursor {
                continue;
            }
            let start = part.range.start.max(cursor);
            source
                .bytes
                .extend_from_slice(&text.as_bytes()[cursor..start]);
            if part.origin == WordFieldOrigin::SyntheticSeparator {
                if !source.bytes.ends_with(b"\n") {
                    source.bytes.push(b'\n');
                }
            } else {
                let offset = source.bytes.len();
                source
                    .bytes
                    .extend_from_slice(&text.as_bytes()[start..part.range.end]);
                if let LocalPageLocation::VerifiedSpan { pages, .. } = &part.location
                    && let [page] = pages.as_slice()
                {
                    source.pages.push(offset..source.bytes.len(), *page);
                }
            }
            cursor = part.range.end;
        }
        source.bytes.extend_from_slice(&text.as_bytes()[cursor..]);
        end = start + text.len();
    }
    source
}

/// Overlapping entities share bytes in the original Markdown. Keep each byte
/// once, and bound omitted whitespace to the PDF serializer's page separator.
fn document(entities: &[IndexedEntity]) -> SourceText {
    let mut source = SourceText::default();
    let bytes = &mut source.bytes;
    let mut end = 0;
    for entity in entities {
        let (Content::Text(text), Some(map)) = (entity.content(), entity.source_map()) else {
            continue;
        };
        let start = map.markdown_start;
        if start > end && !bytes.is_empty() {
            bytes.extend_from_slice(&b"\n\n"[..(start - end).min(2)]);
        }
        let overlap = end.saturating_sub(start);
        if let Some(suffix) = text.get(overlap..) {
            // Clip blocks to the new suffix and account for shortened separators.
            let project = |offset: usize| bytes.len() + offset.saturating_sub(overlap);
            for part in &map.parts {
                let range = project(part.range.start)..project(part.range.end);
                if !range.is_empty() {
                    source.pages.push(range, part.block.page);
                }
            }
            bytes.extend_from_slice(suffix.as_bytes());
            end = start + text.len();
        }
    }
    source
}
