//! Read immutable Git objects without materializing a checkout or a file per blob.

use std::{
    collections::HashMap,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::Mutex,
};

use gix::{ObjectId, ThreadSafeRepository, bstr::ByteSlice};
use rayon::prelude::*;

use super::{File, RevisionError, RevisionQuery, RevisionResult};

/// Ordered files from one immutable Git tree, resolved once per request.
pub struct Snapshot<'a> {
    query: RevisionQuery<'a>,
    repo: ThreadSafeRepository,
    commit: ObjectId,
    tree: Option<ObjectId>,
    files: Vec<File>,
}

/// The commit and search subtree pinned by a scan, independent of its filters.
pub struct RevisionTree {
    repo: gix::Repository,
    commit: ObjectId,
    tree: Option<ObjectId>,
}

/// Result of a bounded read of a regular file from a Git tree.
pub enum BlobRead {
    Missing,
    TooLarge,
    Data(Vec<u8>),
}

impl RevisionTree {
    /// Full ID after peeling annotated tags.
    #[must_use]
    pub fn commit_id(&self) -> String {
        self.commit.to_string()
    }

    fn blob_id(&self, path: &Path) -> RevisionResult<Option<ObjectId>> {
        if !path
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            return Err(RevisionError::InvalidArgument(
                "expected a relative Git file path inside the search root".into(),
            ));
        }
        let Some(root) = self.tree else {
            return Ok(None);
        };
        let Some((parent, name)) = path.parent().zip(path.file_name()) else {
            return Ok(None);
        };
        let Some(parent) = subtree(&self.repo, root, parent)? else {
            return Ok(None);
        };
        let tree = self.repo.find_tree(parent).map_err(object_error)?;
        for entry in tree.iter() {
            let entry = entry.map_err(object_error)?;
            if entry.filename() == name.as_encoded_bytes() && entry.mode().is_blob() {
                return Ok(Some(entry.object_id()));
            }
        }
        Ok(None)
    }

    /// Check for a regular file without loading its contents.
    ///
    /// # Errors
    /// Rejects paths outside the subtree and propagates Git tree errors.
    pub fn is_file(&self, path: &Path) -> RevisionResult<bool> {
        Ok(self.blob_id(path)?.is_some())
    }

    /// Look up a path relative to the search root, even outside the scan globs.
    ///
    /// # Errors
    /// Rejects paths outside the subtree and propagates Git object failures.
    pub fn read_blob(&self, path: &Path, max_bytes: u64) -> RevisionResult<BlobRead> {
        let Some(id) = self.blob_id(path)? else {
            return Ok(BlobRead::Missing);
        };
        if self.repo.find_header(id).map_err(object_error)?.size() > max_bytes {
            return Ok(BlobRead::TooLarge);
        }
        Ok(BlobRead::Data(
            self.repo.find_blob(id).map_err(object_error)?.take_data(),
        ))
    }
}

/// Validate the syntax shared by Git searches before accessing a repository.
///
/// # Errors
/// Rejects empty, option-like or path-qualified revisions and control delimiters.
pub fn validate_revision(rev: &str) -> RevisionResult<()> {
    if rev.trim().is_empty() || rev.starts_with('-') || rev.contains([':', '\0', '\n', '\r']) {
        return Err(RevisionError::InvalidArgument(
            "expected a Git commit revision".into(),
        ));
    }
    Ok(())
}

// Resolve the revision once. Use the supplied root, not the process working
// directory, to scope both CLI and library searches to the same subtree.
fn resolve(root: &Path, rev: &str) -> RevisionResult<RevisionTree> {
    validate_revision(rev)?;
    let canonical = |path: &Path| {
        path.canonicalize()
            .map_err(|e| RevisionError::Io("cannot resolve Git worktree path", e))
    };
    let root = canonical(root)?;
    let repo = gix::open::Options::isolated()
        .config_overrides(["core.useReplaceRefs=false"])
        .discover(&root)
        .map_err(|e| RevisionError::InvalidArgument(format!("cannot open Git repository: {e}")))?;
    let workdir = repo
        .workdir()
        .ok_or_else(|| RevisionError::InvalidArgument("expected a Git worktree".into()))?;
    if root.starts_with(canonical(repo.git_dir())?) {
        return Err(RevisionError::InvalidArgument(
            "Git revision search cannot run inside the Git directory".into(),
        ));
    }
    let prefix = root.strip_prefix(canonical(workdir)?).map_err(|_| {
        RevisionError::InvalidArgument("search root is outside the Git worktree".into())
    })?;
    let invalid =
        |e| RevisionError::InvalidArgument(format!("cannot resolve Git commit {rev}: {e}"));
    // gix can silently treat a commit-message regex as literal text.
    // Git also resolves named references that gix cannot read from reftable.
    let id = if rev.contains("^{/") {
        resolve_with_git(workdir, rev)?
    } else {
        match repo.rev_parse(rev).map(gix::revision::Spec::detach) {
            Ok(gix::revision::plumbing::Spec::Include(id)) => id,
            // rev_parse_single also accepts revision sets such as HEAD^!.
            Ok(_) => {
                return Err(RevisionError::InvalidArgument(
                    "expected a single Git commit".into(),
                ));
            }
            Err(_)
                if repo
                    .config_snapshot()
                    .string("extensions.refStorage")
                    .is_some_and(|store| store.eq_ignore_ascii_case(b"reftable")) =>
            {
                resolve_with_git(workdir, rev)?
            }
            Err(e) => return Err(invalid(e)),
        }
    };
    let (commit, tree) = {
        let commit = repo
            .find_object(id)
            .and_then(gix::Object::peel_to_commit)
            .map_err(invalid)?;
        (commit.id, commit.tree_id().map_err(object_error)?.detach())
    };
    // The current directory may not have existed at this commit.
    let scoped = subtree(&repo, tree, prefix)?;
    Ok(RevisionTree {
        repo,
        commit,
        tree: scoped,
    })
}

// Ask Git only for the commit ID and keep tree traversal and blob reads shared.
fn resolve_with_git(workdir: &Path, rev: &str) -> RevisionResult<ObjectId> {
    let output = std::process::Command::new("git")
        .current_dir(workdir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ])
        .output()
        .map_err(|e| RevisionError::Io("cannot run Git to resolve the revision", e))?;
    if !output.status.success() {
        return Err(RevisionError::InvalidArgument(format!(
            "cannot resolve Git commit {rev}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    ObjectId::from_hex(output.stdout.trim_ascii()).map_err(object_error)
}

fn object_error(error: impl std::fmt::Display) -> RevisionError {
    RevisionError::Storage(format!("cannot read Git object: {error}"))
}

// Only enter real trees, never symlinks or gitlinks into another repository.
fn subtree(
    repo: &gix::Repository,
    mut id: ObjectId,
    path: &Path,
) -> RevisionResult<Option<ObjectId>> {
    for part in path {
        let tree = repo.find_tree(id).map_err(object_error)?;
        let Some(entry) = tree.find_entry(part.as_encoded_bytes()) else {
            return Ok(None);
        };
        if !entry.mode().is_tree() {
            return Ok(None);
        }
        id = entry.object_id();
    }
    Ok(Some(id))
}

fn select(
    repo: &gix::Repository,
    id: ObjectId,
    query: &mut RevisionQuery<'_>,
) -> RevisionResult<Vec<File>> {
    let mut files = Vec::new();
    let mut pending = Vec::new();
    if query.roots.is_empty() {
        pending.push((Vec::new(), id, 0));
    }

    // Resolve siblings in one pass over their parent tree. Looking up each
    // file separately would rescan the directory for every --in0 entry.
    let mut parents = HashMap::new();
    for (path, indices) in &query.roots {
        if let Some((parent, name)) = path.parent().zip(path.file_name()) {
            parents
                .entry(parent)
                .or_insert_with(HashMap::new)
                .insert(name.as_encoded_bytes(), (path, indices));
        } else {
            pending.push((Vec::new(), id, 0));
            for &i in indices {
                query.found[i] = true;
            }
        }
    }
    for (parent, mut names) in parents {
        query.check_cancelled()?;
        let Some(tree) = subtree(repo, id, parent)? else {
            continue;
        };
        let tree = repo.find_tree(tree).map_err(object_error)?;
        for entry in tree.iter() {
            let entry = entry.map_err(object_error)?;
            let name: &[u8] = entry.filename().as_ref();
            let Some((path, indices)) = names.remove(name) else {
                continue;
            };
            let dir = entry.mode().is_tree();
            for &i in indices {
                query.found[i] = dir || !super::directory_only(&query.selection.paths[i]);
            }
            // Git labels and their sort order always use forward slashes.
            let name = gix::path::to_unix_separators_on_windows(
                path.as_os_str().as_encoded_bytes().as_bstr(),
            );
            if dir {
                let mut prefix = name.to_vec();
                prefix.push(b'/');
                pending.push((prefix, entry.object_id(), 0));
            } else if entry.mode().is_blob()
                && indices.iter().any(|&i| query.found[i])
                && let Ok(file) = name.to_path()
            {
                files.push((file.to_owned(), entry.object_id()));
            }
            if names.is_empty() {
                break;
            }
        }
    }

    // A missing argument such as "file/" must not hide "file" under ".".
    query
        .roots
        .retain(|_, indices| indices.iter().any(|&i| query.found[i]));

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
            let relative = path.to_path_lossy();
            if (query.roots.len() > 1 && query.roots.contains_key(relative.as_ref()))
                || !query.selection.accepts(&relative, dir, depth + 1)
            {
                continue;
            }
            if !dir {
                // Never pass a lossy path to the printer or structured results.
                if let Ok(name) = path.to_path() {
                    files.push((name.to_owned(), entry.object_id()));
                } else {
                    query.skipped_non_utf8_paths += 1;
                }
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
    /// Open a structured query. Supply the original paths for diagnostics.
    /// Returns `None` if rg can prove that the pattern cannot match.
    ///
    /// # Errors
    /// Returns invalid revision, path, cancellation or Git object errors.
    pub fn open(
        root: &Path,
        plan: &'a ripgrep::Plan,
        paths: &'a [PathBuf],
        cancelled: &'a (dyn Fn() -> bool + Sync),
    ) -> RevisionResult<Option<Self>> {
        let query = RevisionQuery::new(root, plan, Some(paths), cancelled)?;
        Self::from_query(root, plan, query)
    }

    pub(super) fn from_query(
        root: &Path,
        plan: &ripgrep::Plan,
        mut query: RevisionQuery<'a>,
    ) -> RevisionResult<Option<Self>> {
        let revision = plan.revision().ok_or_else(|| {
            RevisionError::InvalidArgument("expected a Git commit revision".into())
        })?;
        query.check_cancelled()?;
        let RevisionTree { repo, commit, tree } = resolve(root, revision)?;
        // Validate paths and resolve the revision even when no match is possible.
        // Leave the paths unchecked for diagnostics when skipping tree traversal.
        if !plan.is_listing() && !plan.matches_possible() {
            return Ok(None);
        }
        let mut files = match tree {
            Some(id) => select(&repo, id, &mut query)?,
            None => Vec::new(),
        };
        // Git compares path bytes, not platform path components.
        files.sort_unstable_by(|a, b| a.0.as_os_str().cmp(b.0.as_os_str()));
        Ok(Some(Self {
            query,
            repo: repo.into_sync(),
            commit,
            tree,
            files,
        }))
    }

    /// Keep reading from this exact subtree after dropping the scan and its plan.
    #[must_use]
    pub fn revision_tree(&self) -> RevisionTree {
        RevisionTree {
            repo: self.repo.to_thread_local(),
            commit: self.commit,
            tree: self.tree,
        }
    }

    /// Count selected Git paths that this platform could not represent.
    #[must_use]
    pub fn skipped_non_utf8_paths(&self) -> usize {
        self.query.skipped_non_utf8_paths
    }

    /// Return the existing and missing input paths, in caller order.
    #[must_use]
    pub fn into_checked_paths(self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        self.query.into_checked_paths()
    }

    /// Narrow the scan before loading or grouping blobs, preserving Git order.
    pub fn retain_files(&mut self, mut keep: impl FnMut(&Path) -> bool) {
        self.files.retain(|(path, _)| keep(path));
    }

    /// Return the selected paths in Git byte order without loading blobs.
    #[must_use]
    pub fn into_paths(self) -> Vec<PathBuf> {
        self.files.into_iter().map(|(path, _)| path).collect()
    }

    fn read<'repo>(
        &self,
        repo: &'repo gix::Repository,
        (path, id): &File,
    ) -> RevisionResult<Option<gix::Blob<'repo>>> {
        self.query.check_cancelled()?;
        if let Some(limit) = self.query.max_bytes(path)
            && repo.find_header(*id).map_err(object_error)?.size() > limit
        {
            return Ok(None);
        }
        repo.find_blob(*id).map(Some).map_err(object_error)
    }

    /// Visit selected blobs in bounded batches and emit results on the caller
    /// thread in Git byte order. A break stops delivery and further batches.
    ///
    /// Returning `None` means that identical bytes at other paths also produce
    /// no output. Hits, counts and statistics are always rendered per path.
    ///
    /// # Errors
    /// Propagates cancellation, object reads and errors from either callback.
    pub fn scan<W: Clone + Send, T: Send, E: From<RevisionError> + Send>(
        &self,
        first_only: bool,
        mut worker: W,
        visit: impl Fn(&mut W, &Path, &[u8]) -> Result<Option<T>, E> + Sync,
        mut emit: impl FnMut(T) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        const BATCH: usize = 512;
        if self.files.is_empty()
            || (self.query.structured && self.query.selection.max_filesize == Some(0))
        {
            return Ok(());
        }
        let parallelism = self
            .query
            .selection
            .threads
            .min(self.files.len().div_ceil(4))
            .clamp(1, 64);
        if parallelism == 1 {
            let repo = self.repo.to_thread_local();
            for file in &self.files {
                if let Some(blob) = self.read(&repo, file)?
                    && let Some(output) = visit(&mut worker, &file.0, &blob.data)?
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
            let local = template
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            (self.repo.to_thread_local(), local)
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(parallelism)
            .build()
            .map_err(object_error)?;
        for batch in self.files.chunks(BATCH) {
            // Explicit files bypass --max-filesize, even when the same blob
            // is also reached through a directory.
            let mut groups = HashMap::with_capacity(batch.len());
            for (i, (path, id)) in batch.iter().enumerate() {
                groups
                    .entry((*id, self.query.max_bytes(path)))
                    .or_insert_with(Vec::new)
                    .push(i);
            }
            let mut groups: Vec<_> = groups.into_values().collect();
            if first_only {
                groups.sort_unstable_by_key(|indices| indices[0]);
            }
            let search = |(repo, worker): &mut (gix::Repository, W), indices: Vec<usize>| {
                let first = indices[0];
                let blob = match self.read(repo, &batch[first]) {
                    Ok(Some(blob)) => blob,
                    Ok(None) => return Vec::new(),
                    Err(e) => return vec![(first, Err(E::from(e)))],
                };
                let mut hits = Vec::new();
                for i in indices {
                    let result = self
                        .query
                        .check_cancelled()
                        .map_err(E::from)
                        .and_then(|()| visit(worker, &batch[i].0, &blob.data));
                    let Some(hit) = result.transpose() else { break };
                    let stop = first_only || hit.is_err();
                    hits.push((i, hit));
                    if stop {
                        break;
                    }
                }
                hits
            };
            let mut results = pool.install(|| {
                let results = groups
                    .into_par_iter()
                    .with_min_len(4)
                    .map_init(init, search);
                if first_only {
                    results
                        .find_first(|hits| !hits.is_empty())
                        .unwrap_or_default()
                } else {
                    results.flatten_iter().collect()
                }
            });
            // Defer errors as well as output until the corresponding Git path.
            results.sort_unstable_by_key(|(i, _)| *i);
            for (_, result) in results {
                if emit(result?)?.is_break() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}
