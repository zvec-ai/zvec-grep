//! Read immutable Git objects without materializing a checkout or a file per blob.

use std::{
    collections::BTreeSet,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::Mutex,
};

use gix::{ObjectId, ThreadSafeRepository, bstr::ByteSlice};
use rayon::prelude::*;

use super::{File, RevisionQuery, git};
use crate::{EngineError, EngineResult};

pub(super) struct Snapshot<'a> {
    root: &'a Path,
    query: &'a RevisionQuery<'a>,
    repo: Option<ThreadSafeRepository>,
    files: Vec<File>,
}

fn open(root: &Path) -> Option<ThreadSafeRepository> {
    // Match the Git CLI's GIT_NO_REPLACE_OBJECTS and never discover a parent repo.
    let options = gix::open::Options::isolated().config_overrides(["core.useReplaceRefs=false"]);
    let repo = ThreadSafeRepository::open_opts(root, options)
        .inspect_err(|error| tracing::debug!(%error, "cannot open repository with gix"))
        .ok()?;
    (repo.work_dir()?.canonicalize().ok()? == root.canonicalize().ok()?).then_some(repo)
}

fn commit_tree(repo: &ThreadSafeRepository, revision: &str) -> Option<String> {
    let id = ObjectId::from_hex(revision.as_bytes()).ok()?;
    let local = repo.to_thread_local();
    if id.kind() != local.object_hash() {
        return None;
    }
    let commit = local.find_commit(id).ok()?;
    Some(commit.tree_id().ok()?.to_string())
}

fn object_error(error: impl std::fmt::Display) -> EngineError {
    EngineError::storage_failure(format!("cannot read Git object: {error}"))
}

// A gitlink points at a commit in another repository. Check the mode of
// each intermediate component before opening it, even for explicit paths.
fn lookup(
    repo: &gix::Repository,
    mut tree: ObjectId,
    path: &Path,
) -> EngineResult<Option<(gix::objs::tree::EntryMode, ObjectId)>> {
    let mut parts = path.iter().peekable();
    while let Some(part) = parts.next() {
        let parent = repo.find_tree(tree).map_err(object_error)?;
        let Some(entry) = parent.find_entry(part.as_encoded_bytes()) else {
            return Ok(None);
        };
        if parts.peek().is_none() {
            return Ok(Some((entry.mode(), entry.object_id())));
        }
        if !entry.mode().is_tree() {
            return Ok(None);
        }
        tree = entry.object_id();
    }
    Ok(None)
}

fn select(
    repo: &gix::Repository,
    id: ObjectId,
    query: &RevisionQuery<'_>,
) -> EngineResult<Vec<File>> {
    let mut roots: BTreeSet<_> = query.roots().collect();
    if roots.is_empty() {
        roots.insert(Path::new(""));
    }
    let mut files = Vec::new();
    let mut pending = Vec::new();
    for &path in &roots {
        query.check_cancelled()?;
        if path.as_os_str().is_empty() {
            pending.push((Vec::new(), id, 0));
            continue;
        }
        let Some((mode, oid)) = lookup(repo, id, path)? else {
            continue;
        };
        if query.needs_path_diagnostics() {
            query.record_entry(path, mode.is_tree());
        }
        let name =
            gix::path::to_unix_separators_on_windows(path.as_os_str().as_encoded_bytes().as_bstr());
        if mode.is_tree() {
            let mut prefix = name.to_vec();
            prefix.push(b'/');
            pending.push((prefix, oid, 0));
        } else if mode.is_blob()
            && let Some(selected) = query.selected_path(&name)
        {
            files.push((selected.to_owned(), oid));
        }
    }

    // Traverse each explicit root separately, so pruning a directory cannot
    // hide another root and depth is always relative to the nearest root.
    while let Some((mut path, oid, depth)) = pending.pop() {
        query.check_cancelled()?;
        let subtree = repo.find_tree(oid).map_err(object_error)?;
        let prefix_len = path.len();
        for entry in subtree.iter() {
            let entry = entry.map_err(object_error)?;
            let dir = entry.mode().is_tree();
            let name = entry.filename();
            if !dir && !entry.mode().is_blob() {
                continue;
            }
            path.truncate(prefix_len);
            path.extend_from_slice(name);
            if let Ok(relative) = path.to_path() {
                if (roots.len() > 1 && roots.contains(relative))
                    || !query.selection.accepts(relative, dir, depth + 1)
                {
                    continue;
                }
                if !dir {
                    files.push((relative.to_owned(), entry.object_id()));
                }
            } else if !dir {
                // Only warn about selected but unrepresentable Git paths on non-Unix.
                let _ = query.selected_path(&path);
            }
            if dir {
                path.push(b'/');
                pending.push((path.clone(), entry.object_id(), depth + 1));
            }
        }
    }
    Ok(files)
}

impl<'a> Snapshot<'a> {
    pub(super) fn open(
        root: &'a Path,
        plan: &ripgrep::Plan,
        query: &'a RevisionQuery<'a>,
    ) -> EngineResult<Option<Self>> {
        let revision = plan.revision().expect("revision plan");
        let repo = open(root);
        // Full commit IDs need no subprocess. Leave ref syntax, tags and abbreviations to Git.
        let tree = match repo.as_ref().and_then(|r| commit_tree(r, revision)) {
            Some(tree) => tree,
            None => git::resolve(root, revision)?,
        };
        // Validate paths and resolve the revision even when no match is possible.
        // Leave the paths unchecked for diagnostics when skipping tree traversal.
        if !plan.is_listing() && !plan.matches_possible() {
            return Ok(None);
        }
        let files = if let Some(repo) = &repo {
            let id = ObjectId::from_hex(tree.as_bytes()).map_err(object_error)?;
            let mut files = select(&repo.to_thread_local(), id, query)?;
            // Git compares path bytes, not platform path components.
            files.sort_unstable_by(|a, b| a.0.as_os_str().cmp(b.0.as_os_str()));
            files
        } else {
            git::files(root, &tree, query)?
        };
        let snapshot = Self {
            root,
            query,
            repo,
            files,
        };
        tracing::debug!(source = snapshot.backend(), %tree, "rg revision source");
        Ok(Some(snapshot))
    }

    pub(super) fn backend(&self) -> &'static str {
        if self.repo.is_some() { "gix" } else { "git" }
    }

    pub(super) fn into_paths(self) -> Vec<PathBuf> {
        self.files.into_iter().map(|(path, _)| path).collect()
    }

    // Both sinks consume results on the caller thread, in Git byte order.
    // Bound outstanding output and stop reading as soon as the sink is done.
    pub(super) fn scan<W: Clone + Send, T: Send, E: From<EngineError> + Send>(
        &self,
        first_only: bool,
        mut worker: W,
        visit: impl Fn(&mut W, &Path, &[u8]) -> Result<Option<T>, E> + Sync,
        mut emit: impl FnMut(T) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        const BATCH: usize = 256;
        if self.files.is_empty()
            || (self.query.request.is_some() && self.query.selection.max_filesize == Some(0))
        {
            return Ok(());
        }
        let Some(repo) = &self.repo else {
            return git::blobs(
                self.root,
                &self.files,
                |path| self.query.max_bytes(path),
                |path, data| {
                    self.query.check_cancelled()?;
                    match visit(&mut worker, path, data)? {
                        Some(output) => emit(output),
                        None => Ok(ControlFlow::Continue(())),
                    }
                },
            );
        };
        let search = |(repo, state): &mut (gix::Repository, W), (path, id): &File| {
            self.query.check_cancelled()?;
            if let Some(limit) = self.query.max_bytes(path)
                && repo.find_header(*id).map_err(object_error)?.size() > limit
            {
                return Ok(None);
            }
            let blob = repo.find_blob(*id).map_err(object_error)?;
            visit(state, path, &blob.data)
        };
        let parallelism = self
            .query
            .selection
            .threads
            .min(self.files.len().div_ceil(8))
            .clamp(1, 64);
        if parallelism == 1 {
            let mut state = (repo.to_thread_local(), worker);
            for file in &self.files {
                if let Some(output) = search(&mut state, file)?
                    && emit(output)?.is_break()
                {
                    break;
                }
            }
            return Ok(());
        }
        // Only cloning the compiled worker needs synchronization.
        let template = Mutex::new(worker);
        let init = || {
            let local = template.lock().expect("ripgrep worker template").clone();
            (repo.to_thread_local(), local)
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(parallelism)
            .build()
            .map_err(object_error)?;
        for batch in self.files.chunks(BATCH) {
            let results = pool.install(|| {
                let results = batch.par_iter().with_min_len(8).map_init(init, search);
                if first_only {
                    results
                        .find_first(|result| !matches!(result, Ok(None)))
                        .into_iter()
                        .collect::<Vec<_>>()
                } else {
                    results.collect()
                }
            });
            for result in results {
                if let Some(output) = result?
                    && emit(output)?.is_break()
                {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}
