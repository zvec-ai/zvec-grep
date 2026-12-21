//! Select a Git tree once, then stream its blobs to ripgrep or the structured match sink.
//! Path selection and context must never consult the current checkout.

use super::{CheckedPaths, PatternSearchReply, PatternSearchRequest, check_cancelled, diagnostics};
use crate::{EngineError, EngineResult};
use gix::bstr::ByteSlice;
use std::{
    ops::ControlFlow,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

mod git;
mod objects;

type File = (PathBuf, gix::ObjectId);

struct RevisionQuery<'a> {
    selection: ripgrep::Selection<'a>,
    request: Option<&'a PatternSearchRequest>,
    paths: Vec<(PathBuf, bool, AtomicBool)>,
    skipped_non_utf8_paths: AtomicUsize,
}

impl<'a> RevisionQuery<'a> {
    fn new(
        root: &Path,
        plan: &'a ripgrep::Plan,
        request: Option<&'a PatternSearchRequest>,
    ) -> EngineResult<Self> {
        let mut selection = plan.selection();
        // Keep the caller's paths for diagnostics, excluding rg's implicit ".".
        if let Some(request) = request {
            selection.paths = &request.paths;
        }
        Ok(Self {
            request,
            paths: selection
                .paths
                .iter()
                .map(|p| {
                    let raw = p.as_os_str().as_encoded_bytes();
                    let directory = raw
                        .strip_suffix(b".")
                        .unwrap_or(raw)
                        .last()
                        .is_some_and(|b| std::path::is_separator(char::from(*b)));
                    let path = relative(root, p)?;
                    // The resolved tree itself exists even when it has no entries.
                    let found = AtomicBool::new(path.as_os_str().is_empty());
                    Ok((path, directory, found))
                })
                .collect::<EngineResult<_>>()?,
            selection,
            skipped_non_utf8_paths: AtomicUsize::new(0),
        })
    }

    fn record_entry(&self, path: &Path, is_tree: bool) {
        for (prefix, directory, found) in &self.paths {
            if path == prefix && (!directory || is_tree) {
                found.store(true, Ordering::Relaxed);
            }
        }
    }

    fn roots(&self) -> impl Iterator<Item = &Path> {
        self.paths.iter().map(|(path, ..)| path.as_path())
    }

    fn into_checked_paths(self) -> CheckedPaths {
        let mut checked = CheckedPaths {
            existing: Vec::new(),
            missing: Vec::new(),
        };
        for (path, (_, _, found)) in self.selection.paths.iter().zip(self.paths) {
            if found.into_inner() {
                checked.existing.push(path.clone());
            } else {
                checked.missing.push(path.clone());
            }
        }
        checked
    }

    fn check_cancelled(&self) -> EngineResult<()> {
        self.request.map_or(Ok(()), check_cancelled)
    }

    fn max_bytes(&self, path: &Path) -> Option<u64> {
        let limit = self.selection.max_filesize?;
        // Like ripgrep's walker, the CLI bypasses the size filter for an explicit file.
        if self.request.is_none() && self.roots().any(|root| path == root) {
            return None;
        }
        Some(limit)
    }

    fn matching_root(&self, name: &[u8]) -> Option<&Path> {
        if self.paths.is_empty() {
            return Some(Path::new(""));
        }
        // The deepest root has the fewest ancestors to prune and the shortest relative depth.
        self.paths
            .iter()
            .filter(|(prefix, directory, _)| {
                // Git always separates components with '/'. Compare the original bytes
                // before a lossy conversion can alias an invalid byte to a literal U+FFFD.
                let mut parts = name.split(|&byte| byte == b'/');
                prefix
                    .iter()
                    .all(|part| parts.next() == Some(part.as_encoded_bytes()))
                    && (!directory || parts.next().is_some())
            })
            .map(|(prefix, ..)| prefix.as_path())
            .max_by_key(|prefix| prefix.as_os_str().len())
    }

    fn selected_path<'b>(&self, name: &'b [u8]) -> Option<&'b Path> {
        let root = self.matching_root(name)?;
        // Unix can borrow arbitrary Git path bytes. Elsewhere, only use a
        // lossy view to decide whether an unrepresentable path merits a warning.
        if let Ok(path) = name.to_path() {
            return self.accepts(path, root).then_some(path);
        }
        if self.accepts(&name.to_path_lossy(), root) {
            self.skipped_non_utf8_paths.fetch_add(1, Ordering::Relaxed);
        }
        None
    }

    fn accepts(&self, path: &Path, root: &Path) -> bool {
        // Like the filesystem walker, apply glob and type filters only below
        // the search root. An explicitly named file is itself a root.
        if path == root {
            return true;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        let depth = relative.components().count();
        path.ancestors()
            .take(depth)
            .enumerate()
            .all(|(i, entry)| self.selection.accepts(entry, i != 0, depth - i))
    }
}

fn relative(root: &Path, path: &Path) -> EngineResult<PathBuf> {
    let input = path.strip_prefix(root).unwrap_or(path);
    if input
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(EngineError::invalid_argument(
            "Git search paths must stay inside the repository",
        ));
    }
    Ok(input
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect())
}

/// Native --rev uses the same printer and worker as the filesystem CLI. Only
/// selection and blob reads happen here. Never search a checkout for missing paths.
pub(super) fn print(plan: &ripgrep::Plan, root: &Path) -> anyhow::Result<bool> {
    let revision = plan.revision().expect("revision plan");
    let query = RevisionQuery::new(root, plan, None)?;
    let snapshot = objects::Snapshot::open(root, revision, &query)?;
    for (path, (_, _, found)) in query.selection.paths.iter().zip(&query.paths) {
        anyhow::ensure!(
            found.load(Ordering::Relaxed),
            "path not found in {revision}: {}",
            path.display()
        );
    }
    let skipped = query.skipped_non_utf8_paths.load(Ordering::Relaxed);
    if skipped != 0 {
        ripgrep::message(format_args!(
            "Warning: skipped {skipped} Git paths not representable on this platform"
        ));
    }
    if plan.is_listing() {
        return plan.print_paths(&snapshot.into_paths());
    }
    plan.print_blobs(|worker, emit| {
        snapshot.scan(
            plan.first_blob_only(),
            worker,
            ripgrep::Worker::search,
            emit,
        )
    })
}

pub(super) fn search(
    root: &Path,
    request: &PatternSearchRequest,
    plan: &ripgrep::Plan,
) -> EngineResult<PatternSearchReply> {
    let revision = request.revision.as_deref().expect("revision request");
    let query = RevisionQuery::new(root, plan, Some(request))?;
    let snapshot = objects::Snapshot::open(root, revision, &query)?;
    let source = snapshot.backend();
    let truncated = std::sync::Arc::new(AtomicBool::new(false));
    let mut matches = Vec::new();
    snapshot.scan(
        false,
        super::worker(plan, request, &truncated)?,
        |worker, path, data| {
            super::search_blob(worker, root, path, data, request)
                .map(|hits| (!hits.is_empty()).then_some(hits))
        },
        |mut hits| {
            // Delivery is in Git path order. Bound retained hits but still
            // propagate cancellation and errors from later objects.
            if let Some(limit) = request.limit {
                let remaining = limit - matches.len();
                if hits.len() > remaining {
                    hits.truncate(remaining);
                    truncated.store(true, Ordering::Relaxed);
                }
            }
            matches.append(&mut hits);
            Ok(ControlFlow::Continue(()))
        },
    )?;
    check_cancelled(request)?;
    let truncated = truncated.load(Ordering::Relaxed)
        || (request.options.matching.stop_on_nonmatch && !matches.is_empty());
    let skipped = query.skipped_non_utf8_paths.load(Ordering::Relaxed);
    let checked = query.into_checked_paths();
    let mut diagnostics = diagnostics(request, &checked, truncated);
    diagnostics.skipped_non_utf8_paths = std::num::NonZeroUsize::new(skipped);
    diagnostics.backend = format!("grep-{source}");
    diagnostics.ignored_directories.clear();
    Ok(PatternSearchReply {
        root: root.to_path_buf(),
        matches,
        deferred: None,
        diagnostics,
    })
}
