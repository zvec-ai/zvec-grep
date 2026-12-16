//! Read immutable Git objects without materializing a checkout or a file per blob.

use std::{collections::BTreeSet, path::Path};

use gix::{ObjectId, ThreadSafeRepository};
use rayon::prelude::*;

use super::{LexicalMatch, RevisionQuery, Worker, git};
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

fn path_error() -> EngineError {
    EngineError::unsupported("Git revision search requires UTF-8 paths")
}

type File = (String, ObjectId);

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
            pending.push((String::new(), id));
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
            pending.push((format!("{name}/"), oid));
        } else if query.accepts(name) {
            files.push((name.to_owned(), oid));
        }
    }

    // Use a work list instead of recursive calls for deeply nested repositories.
    let suffix = query.suffix;
    while let Some((prefix, oid)) = pending.pop() {
        query.check_cancelled()?;
        let subtree = repo.find_tree(oid).map_err(object_error)?;
        for entry in subtree.iter() {
            let entry = entry.map_err(object_error)?;
            let mode = entry.mode();
            if !mode.is_tree() && !mode.is_blob() {
                continue;
            }
            let name = std::str::from_utf8(entry.filename()).map_err(|_| path_error())?;
            if mode.is_tree() {
                pending.push((format!("{prefix}{name}/"), entry.object_id()));
            } else {
                if suffix.is_some_and(|s| !name.ends_with(s)) {
                    continue;
                }
                let path = format!("{prefix}{name}");
                if query.accepts(&path) {
                    files.push((path, entry.object_id()));
                }
            }
        }
    }
    Ok(files)
}

fn scan(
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
) -> EngineResult<Vec<LexicalMatch>> {
    const BATCH: usize = 64;
    let id = ObjectId::from_hex(tree.as_bytes()).map_err(object_error)?;
    let local = repo.to_thread_local();
    let files = select(&local, id, query)?;
    let workers = threads.min(files.len().div_ceil(BATCH)).clamp(1, 64);
    if workers == 1 {
        return scan(&local, query, &mut query.worker(), &files);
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
