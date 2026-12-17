//! Optional disk acceleration for managed grep on Git revisions.
//!
//! Git selects the target tree's files on every query. Only blob reads are
//! cached. A rename or a copy can reuse the same object without consulting
//! an old path, and removed files cannot appear in the selection.

mod store;

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use gix::ObjectId;
use rayon::prelude::*;

use super::{LexicalMatch, RevisionQuery, objects};
use crate::{EngineError, EngineResult, api::index::RgIndexResult};
use store::Snapshot;

const PACK_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Span {
    pack: usize,
    start: usize,
    len: usize,
}

fn storage_error(error: impl std::fmt::Display) -> EngineError {
    EngineError::storage_failure(format!("rg index: {error}"))
}

fn record(table: &mut Vec<u8>, id: ObjectId, span: Span) -> EngineResult<()> {
    table.extend_from_slice(id.as_slice());
    for field in [span.pack, span.start, span.len] {
        table.extend_from_slice(&u32::try_from(field).map_err(storage_error)?.to_le_bytes());
    }
    Ok(())
}

// Keep the first occurrence in tree traversal order for locality. No filename
// conversion is needed, even for paths that the local filesystem cannot store.
fn inventory(repo: &gix::Repository, tree: ObjectId) -> EngineResult<(usize, Vec<ObjectId>)> {
    let mut pending = vec![tree];
    let mut seen = HashSet::new();
    let mut blobs = Vec::new();
    let mut count = 0;
    while let Some(id) = pending.pop() {
        let tree = repo.find_tree(id).map_err(storage_error)?;
        for entry in tree.iter() {
            let entry = entry.map_err(storage_error)?;
            if entry.mode().is_tree() {
                pending.push(entry.object_id());
            } else if entry.mode().is_blob() {
                count += 1;
                if seen.insert(entry.object_id()) {
                    blobs.push(entry.object_id());
                }
            }
        }
    }
    Ok((count, blobs))
}

// Pack slots are local to a table. Keep only packs referenced by the target
// tree, so eviction of the base never invalidates a newer tree.
fn reuse(
    dir: &Path,
    base: &Snapshot,
    blobs: &[ObjectId],
    table: &mut Vec<u8>,
    packs: &mut Vec<String>,
) -> EngineResult<Vec<ObjectId>> {
    let available = base.open(dir)?;
    let mut slots = HashMap::new();
    let mut missing = Vec::new();
    for &id in blobs {
        let Some(mut span) = available.get(&id).copied() else {
            missing.push(id);
            continue;
        };
        let slot = slots.entry(span.pack).or_insert_with(|| {
            let pack = &base.packs[span.pack];
            store::read_pack(dir, pack).ok().map(|_| {
                packs.push(pack.clone());
                packs.len() - 1
            })
        });
        if let Some(pack) = *slot {
            span.pack = pack;
            record(table, id, span)?;
        } else {
            missing.push(id);
        }
    }
    Ok(missing)
}

fn append(
    dir: &Path,
    repo: &gix::Repository,
    missing: &[ObjectId],
    table: &mut Vec<u8>,
    packs: &mut Vec<String>,
) -> EngineResult<u64> {
    let mut data = Vec::new();
    let mut bytes = 0;
    let start = table.len();
    for &id in missing {
        // Oversized blobs stay in Git. Bound pack buffers even for binary assets.
        if repo.find_header(id).map_err(storage_error)?.size() > PACK_BYTES as u64 {
            continue;
        }
        let blob = repo.find_blob(id).map_err(storage_error)?;
        if data.len() + blob.data.len() > PACK_BYTES {
            packs.push(store::write_pack(dir, &data)?);
            data.clear();
        }
        record(
            table,
            id,
            Span {
                pack: packs.len(),
                start: data.len(),
                len: blob.data.len(),
            },
        )?;
        bytes += blob.data.len() as u64;
        data.extend_from_slice(&blob.data);
    }
    // A tree containing only the empty blob still needs an addressable pack.
    if table.len() > start {
        packs.push(store::write_pack(dir, &data)?);
    }
    Ok(bytes)
}

pub(crate) fn build(
    root: &Path,
    revision: &str,
    home: Option<&Path>,
) -> EngineResult<RgIndexResult> {
    let resolved = objects::resolve(root, revision)?;
    let repo = resolved
        .repo
        .ok_or_else(|| storage_error("cannot open Git object store"))?
        .to_thread_local();
    let tree = resolved.tree;
    let id = ObjectId::from_hex(tree.as_bytes()).map_err(storage_error)?;
    let dir = store::directory(root, home)?;
    let _lock = store::writer(&dir)?;
    let (files, blobs) = inventory(&repo, id)?;
    let mut entries = store::catalog(&dir)?;
    let mut table = Vec::new();
    let mut packs = Vec::new();
    let base = entries
        .iter()
        .find(|s| s.tree == tree)
        .or_else(|| entries.first());
    let total = blobs.len();
    let missing = base
        .and_then(|s| reuse(&dir, s, &blobs, &mut table, &mut packs).ok())
        .unwrap_or_else(|| {
            table.clear();
            packs.clear();
            blobs
        });
    let reused = total - missing.len();
    let new_blob_bytes = append(&dir, &repo, &missing, &mut table, &mut packs)?;
    let snapshot = Snapshot::save(&dir, tree.clone(), packs, &table)?;
    entries.retain(|s| s.tree != tree);
    entries.insert(0, snapshot);
    let retained_trees = store::publish(&dir, entries)?;
    Ok(RgIndexResult {
        tree,
        files,
        reused,
        new_blob_bytes,
        retained_trees,
    })
}

pub(crate) fn drop_index(root: &Path, home: Option<&Path>) -> EngineResult<()> {
    let dir = store::directory(root, home)?;
    if dir.try_exists().map_err(storage_error)? {
        let _lock = store::writer(&dir)?;
        store::publish(&dir, Vec::new())?;
    }
    Ok(())
}

pub(super) fn search(
    repo: &gix::ThreadSafeRepository,
    tree: &str,
    threads: usize,
    query: &RevisionQuery<'_>,
    files: &[objects::File],
) -> EngineResult<Option<(&'static str, Vec<LexicalMatch>)>> {
    let dir = store::directory(query.root, query.request.revision_home.as_deref())?;
    let Some(_lock) = store::reader(&dir)? else {
        return Ok(None);
    };
    let entries = store::catalog(&dir)?;
    let Some(base) = entries
        .iter()
        .find(|s| s.tree == tree)
        .or_else(|| entries.first())
    else {
        return Ok(None);
    };
    query.check_cancelled()?;
    let table = base.open(&dir)?;
    let mut jobs = vec![Vec::new(); base.packs.len()];
    let mut missing = Vec::new();
    let limit = query.request.options.max_file_size_bytes;
    for file in files {
        let Some(&span) = table.get(&file.1) else {
            missing.push(file.clone());
            continue;
        };
        if limit.is_none_or(|max| max > 0 && span.len as u64 <= max) {
            jobs[span.pack].push((&file.0, span));
        }
    }
    if missing.len() == files.len() {
        return Ok(None);
    }
    // A handful of oversized blobs can take longer to inflate than the whole
    // cached tree. Schedule misses alongside pack reads under the same -j cap.
    let workers = threads.min(jobs.len() + missing.len()).clamp(1, 64);
    let batch = missing.len().div_ceil(workers * 4).clamp(1, 64);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(storage_error)?;
    let chunks: EngineResult<Vec<_>> = pool.install(|| {
        let uncached = missing.par_chunks(batch).map_init(
            || (repo.to_thread_local(), query.worker()),
            |(local, worker), files| objects::scan(local, query, worker, files),
        );
        jobs.par_iter()
            .zip(&base.packs)
            .filter(|(paths, _)| !paths.is_empty())
            .map_init(
                || query.worker(),
                |worker, (paths, id)| {
                    query.check_cancelled()?;
                    let data = store::read_pack(&dir, id)?;
                    let mut hits = Vec::new();
                    for &(path, span) in paths {
                        let bytes = data
                            .get(span.start..span.start.saturating_add(span.len))
                            .ok_or_else(|| storage_error("bad blob range"))?;
                        query.scan(worker, path, bytes, &mut hits)?;
                    }
                    Ok(hits)
                },
            )
            .chain(uncached)
            .collect()
    });
    let source = if base.tree == tree { "index" } else { "delta" };
    Ok(Some((source, chunks?.into_iter().flatten().collect())))
}
