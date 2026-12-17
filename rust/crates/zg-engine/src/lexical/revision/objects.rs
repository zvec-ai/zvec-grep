//! Read immutable Git objects without materializing a checkout or a file per blob.

use std::{collections::BTreeSet, path::Path};

use gix::{ObjectId, ThreadSafeRepository};
use rayon::prelude::*;

use super::{LexicalMatch, RevisionQuery, Worker, git, index, path_error};
use crate::{EngineError, EngineResult};

pub(super) struct Revision {
    pub(super) tree: String,
    pub(super) repo: Option<ThreadSafeRepository>,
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

pub(super) fn resolve(root: &Path, revision: &str) -> EngineResult<Revision> {
    let repo = open(root);
    // Full commit IDs need no subprocess. Leave ref syntax, tags and abbreviations to Git.
    let tree = match repo.as_ref().and_then(|r| commit_tree(r, revision)) {
        Some(tree) => tree,
        None => git::resolve(root, revision)?,
    };
    Ok(Revision { tree, repo })
}

fn object_error(error: impl std::fmt::Display) -> EngineError {
    EngineError::storage_failure(format!("cannot read Git object: {error}"))
}

pub(super) type File = (String, ObjectId);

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
    // Component order groups descendants after their parent, so overlapping
    // paths (including '.') need just one traversal and never duplicate a hit.
    let mut roots: BTreeSet<_> = query.roots().collect();
    if roots.is_empty() {
        roots.insert(Path::new(""));
    }
    let mut files = Vec::new();
    let mut pending = Vec::new();
    let mut previous: Option<&Path> = None;
    for path in roots {
        query.check_cancelled()?;
        if path.as_os_str().is_empty() {
            pending.push((Vec::new(), id));
            previous = Some(path);
            continue;
        }
        let Some((mode, oid)) = lookup(repo, id, path)? else {
            continue;
        };
        // Even a root covered by another traversal has its own diagnostic.
        query.record_entry(path, mode.is_tree());
        if previous.is_some_and(|parent| path.starts_with(parent))
            || (!mode.is_tree() && !mode.is_blob())
        {
            continue;
        }
        previous = Some(path);
        let name = path.to_str().ok_or_else(path_error)?;
        #[cfg(windows)]
        let name = &name.replace('\\', "/");
        if mode.is_tree() {
            pending.push((format!("{name}/").into_bytes(), oid));
        } else if query.accepts(Path::new(name)) {
            files.push((name.to_owned(), oid));
        }
    }

    // Use a work list instead of recursive calls for deeply nested repositories.
    let suffix = query.suffix;
    while let Some((mut path, oid)) = pending.pop() {
        query.check_cancelled()?;
        let subtree = repo.find_tree(oid).map_err(object_error)?;
        let prefix_len = path.len();
        for entry in subtree.iter() {
            let entry = entry.map_err(object_error)?;
            let mode = entry.mode();
            let name = entry.filename();
            if !mode.is_tree()
                && (!mode.is_blob() || suffix.is_some_and(|s| !name.ends_with(s.as_bytes())))
            {
                continue;
            }
            path.truncate(prefix_len);
            path.extend_from_slice(name);
            if mode.is_tree() {
                path.push(b'/');
                pending.push((path.clone(), entry.object_id()));
            } else if let Some(selected) = query.selected_path(&path)? {
                files.push((selected.to_owned(), entry.object_id()));
            }
        }
    }
    Ok(files)
}

pub(super) fn scan(
    repo: &gix::Repository,
    query: &RevisionQuery<'_>,
    worker: &mut Worker,
    files: &[File],
) -> EngineResult<Vec<LexicalMatch>> {
    let mut hits = Vec::new();
    for (path, id) in files {
        query.check_cancelled()?;
        // A size limit must skip oversized blobs before decompressing their contents.
        if let Some(limit) = query.request.options.max_file_size_bytes
            && (limit == 0 || repo.find_header(*id).map_err(object_error)?.size() > limit)
        {
            continue;
        }
        let blob = repo.find_blob(*id).map_err(object_error)?;
        query.scan(worker, path, &blob.data, &mut hits)?;
    }
    Ok(hits)
}

pub(super) fn search(
    repo: &ThreadSafeRepository,
    tree: &str,
    threads: usize,
    query: &RevisionQuery<'_>,
) -> EngineResult<(&'static str, Vec<LexicalMatch>)> {
    let id = ObjectId::from_hex(tree.as_bytes()).map_err(object_error)?;
    let local = repo.to_thread_local();
    let files = select(&local, id, query)?;
    // Keep Git authoritative for names, modes, filters and path diagnostics.
    // A narrow lookup already avoids almost all object reads.
    let whole_tree = query.paths.is_empty() || query.roots().any(|p| p.as_os_str().is_empty());
    if whole_tree && query.globs.is_none() && query.types.is_none() {
        match index::search(repo, tree, threads, query, &files) {
            Ok(Some(result)) => return Ok(result),
            Ok(None) => {}
            Err(error) if error.code() == EngineError::CANCELLED => return Err(error),
            Err(error) => {
                tracing::debug!(%error, "rg index unavailable, scanning Git blobs");
                query
                    .truncated
                    .store(false, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    Ok(("gix", scan_files(repo, query, threads, &files)?))
}

fn scan_files(
    repo: &ThreadSafeRepository,
    query: &RevisionQuery<'_>,
    threads: usize,
    files: &[File],
) -> EngineResult<Vec<LexicalMatch>> {
    const BATCH: usize = 64;
    let workers = threads.min(files.len().div_ceil(BATCH)).clamp(1, 64);
    if workers == 1 {
        return scan(&repo.to_thread_local(), query, &mut query.worker(), files);
    }

    // Share the object store. Each worker owns its decoder and rg searcher.
    // The lexical layer sorts hits into Git order after merging worker output.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(object_error)?;
    let chunks: EngineResult<Vec<_>> = pool.install(|| {
        files
            .par_chunks(BATCH)
            .map_init(
                || (repo.to_thread_local(), query.worker()),
                |(local, worker), batch| scan(local, query, worker, batch),
            )
            .collect()
    });
    Ok(chunks?.into_iter().flatten().collect())
}
