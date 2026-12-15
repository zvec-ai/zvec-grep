//! Content-addressed immutable blob store for normalized embedded Word images
//! and offline-rendered display formula PNGs (v2.2 §5.1, §6.3, T15, T27).
//!
//! Layout: `<index_dir>/blobs/<ab>/<sha256>` where `<ab>` is the first 2 hex chars.
//! - Writes are strictly Write-Before-Publish using atomic write + directory sync.
//! - Reads verify `sha256(bytes) == expected_sha256` and surface `Missing` vs `Corrupted`
//!   without interrupting text search.
//! - Deferred mark-and-sweep GC preserves every blob referenced by:
//!   1. Published files' `media_occurrences`,
//!   2. In-flight file replacements,
//!   3. Active read-session snapshots,
//!   4. Pending staged/backup index generations.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

type ActivePinMap = HashMap<PathBuf, HashMap<u64, String>>;

static ACTIVE_BLOB_PINS: LazyLock<Mutex<ActivePinMap>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_BLOB_PIN_ID: AtomicU64 = AtomicU64::new(1);

fn canonical_blob_root(blobs_dir: &Path) -> PathBuf {
    fs::canonicalize(blobs_dir).unwrap_or_else(|_| blobs_dir.to_path_buf())
}

/// RAII guard pinning a blob SHA-256 against deferred GC while an active read snapshot /
/// media read is in progress (S04 / T15 / T27).
pub(crate) struct BlobPinGuard {
    root: PathBuf,
    pin_id: u64,
}

impl Drop for BlobPinGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = ACTIVE_BLOB_PINS.lock()
            && let Some(entries) = guard.get_mut(&self.root)
        {
            entries.remove(&self.pin_id);
            if entries.is_empty() {
                guard.remove(&self.root);
            }
        }
    }
}

/// Pin `sha256` in the process-wide active-read-snapshot registry until the returned guard drops.
#[must_use]
pub(crate) fn pin_blob(blobs_dir: &Path, sha256: &str) -> BlobPinGuard {
    let root = canonical_blob_root(blobs_dir);
    let pin_id = NEXT_BLOB_PIN_ID.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut guard) = ACTIVE_BLOB_PINS.lock() {
        guard
            .entry(root.clone())
            .or_default()
            .insert(pin_id, sha256.to_owned());
    }
    BlobPinGuard { root, pin_id }
}

/// Snapshot all blob SHA-256 hashes currently pinned by active read sessions on `blobs_dir`.
#[must_use]
pub(crate) fn active_pinned_hashes(blobs_dir: &Path) -> Vec<String> {
    let root = canonical_blob_root(blobs_dir);
    ACTIVE_BLOB_PINS
        .lock()
        .ok()
        .and_then(|guard| guard.get(&root).map(|m| m.values().cloned().collect()))
        .unwrap_or_default()
}

use crate::{
    EngineError, EngineResult,
    domain::FileRecord,
    utils::{atomic_write, ensure_directory, reject_symlink, sha256_hex},
};

/// Result of reading a content-addressed blob.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BlobReadError {
    InvalidHash,
    Missing,
    Corrupted {
        expected: String,
        actual: String,
    },
    Io(String),
}

/// Statistics produced by one deferred mark-and-sweep blob GC pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct BlobGcStats {
    pub scanned: usize,
    pub retained: usize,
    pub removed: usize,
}

/// Content-addressed immutable blob store rooted at `<index_dir>/blobs`.
#[derive(Clone, Debug)]
pub(crate) struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    #[must_use]
    pub(crate) fn new(index_dir: &Path) -> Self {
        Self {
            root: index_dir.join("blobs"),
        }
    }

    #[must_use]
    pub(crate) fn blobs_dir(&self) -> &Path {
        &self.root
    }

    /// Return the shard path `<blobs>/<ab>/<sha256>` after validating `sha256`.
    pub(crate) fn blob_path(&self, sha256: &str) -> Result<PathBuf, BlobReadError> {
        if !is_valid_sha256_hex(sha256) {
            return Err(BlobReadError::InvalidHash);
        }
        Ok(self.root.join(&sha256[..2]).join(sha256))
    }

    /// Atomically persist `bytes` at `<blobs>/<ab>/<sha256>` (Write-Before-Publish).
    ///
    /// If an identical intact blob already exists at that address, this is a zero-write no-op.
    pub(crate) fn write_blob(&self, sha256: &str, bytes: &[u8]) -> EngineResult<()> {
        if !is_valid_sha256_hex(sha256) {
            return Err(EngineError::invalid_argument(format!(
                "invalid blob sha256 digest: {sha256:?}"
            )));
        }
        let actual = sha256_hex(bytes);
        if actual != sha256 {
            return Err(EngineError::internal(format!(
                "blob sha256 mismatch before write: expected {sha256}, computed {actual}"
            )));
        }
        let shard = self.root.join(&sha256[..2]);
        let path = shard.join(sha256);
        if path.is_file() {
            // Fast path: verify existing file length before trusting dedup hit; if intact, skip.
            if let Ok(existing) = fs::read(&path)
                && sha256_hex(&existing) == sha256
            {
                return Ok(());
            }
        }
        ensure_directory(&self.root)?;
        ensure_directory(&shard)?;
        atomic_write(&path, bytes)
    }

    /// Read and integrity-verify a blob by its expected SHA-256 digest.
    pub(crate) fn read_blob(&self, sha256: &str) -> Result<Vec<u8>, BlobReadError> {
        let path = self.blob_path(sha256)?;
        if let Err(err) = reject_symlink(&path) {
            return Err(BlobReadError::Io(err.to_string()));
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(BlobReadError::Missing);
            }
            Err(err) => return Err(BlobReadError::Io(err.to_string())),
        };
        let actual = sha256_hex(&bytes);
        if actual != sha256 {
            return Err(BlobReadError::Corrupted {
                expected: sha256.to_owned(),
                actual,
            });
        }
        Ok(bytes)
    }

    /// Sweep orphaned blobs not present in `live_hashes`.
    ///
    /// Callers MUST ensure `live_hashes` is the union of all 4 live-set sources:
    /// 1. Published files' `media_occurrences`,
    /// 2. In-flight file replacements,
    /// 3. Active read-session snapshots,
    /// 4. Pending staged/backup index generations.
    pub(crate) fn sweep_orphans(&self, live_hashes: &HashSet<String>) -> EngineResult<BlobGcStats> {
        let mut stats = BlobGcStats::default();
        if !self.root.exists() {
            return Ok(stats);
        }
        let shards = fs::read_dir(&self.root).map_err(|err| {
            EngineError::from_io(
                format!("read blob directory {}", self.root.display()),
                &err,
            )
        })?;
        for shard_entry in shards {
            let shard_entry = shard_entry.map_err(|err| {
                EngineError::from_io("iterate blob shard directory", &err)
            })?;
            let shard_path = shard_entry.path();
            if !shard_path.is_dir() {
                continue;
            }
            let files = fs::read_dir(&shard_path).map_err(|err| {
                EngineError::from_io(
                    format!("read blob shard {}", shard_path.display()),
                    &err,
                )
            })?;
            for entry in files {
                let entry = entry.map_err(|err| {
                    EngineError::from_io("iterate blob shard entry", &err)
                })?;
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !is_valid_sha256_hex(name) {
                    // Never delete unrelated or temporary files.
                    continue;
                }
                stats.scanned += 1;
                if live_hashes.contains(name) {
                    stats.retained += 1;
                } else {
                    match fs::remove_file(&path) {
                        Ok(()) => stats.removed += 1,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => {
                            return Err(EngineError::from_io(
                                format!("remove orphan blob {}", path.display()),
                                &err,
                            ));
                        }
                    }
                }
            }
        }
        Ok(stats)
    }
}

/// Collect every live blob SHA-256 referenced by `files`, `in_flight_hashes`,
/// `active_snapshot_hashes`, and any blobs still residing in `pending_generation_dirs`.
pub(crate) fn collect_live_blob_hashes<'a>(
    published_files: impl IntoIterator<Item = &'a FileRecord>,
    in_flight_hashes: impl IntoIterator<Item = &'a str>,
    active_snapshot_hashes: impl IntoIterator<Item = &'a str>,
    pending_generation_dirs: &[&Path],
) -> HashSet<String> {
    let mut live = HashSet::new();
    for file in published_files {
        for occ in file.media_occurrences() {
            if let Some(ref sha) = occ.blob_sha256 {
                live.insert(sha.clone());
            }
        }
    }
    for sha in in_flight_hashes {
        live.insert(sha.to_owned());
    }
    for sha in active_snapshot_hashes {
        live.insert(sha.to_owned());
    }
    // Preserve hashes present in any staged or backup index generation until publication resolves.
    for gen_dir in pending_generation_dirs {
        let blobs = gen_dir.join("blobs");
        if let Ok(shards) = fs::read_dir(&blobs) {
            for shard in shards.flatten() {
                if let Ok(entries) = fs::read_dir(shard.path()) {
                    for entry in entries.flatten() {
                        if let Some(name) = entry.file_name().to_str()
                            && is_valid_sha256_hex(name)
                        {
                            live.insert(name.to_owned());
                        }
                    }
                }
            }
        }
    }
    live
}

/// Production deferred blob GC: collects the complete live set (published files, active
/// read-session pins via `active_pinned_hashes`, and pending staged/backup generations)
/// and sweeps unreferenced orphan blobs (S04 / T15 / T27).
pub(crate) fn run_workspace_blob_gc(
    layout: &crate::domain::WorkspaceLayout,
    storage_dir: &Path,
    published_files: &[FileRecord],
) -> EngineResult<BlobGcStats> {
    let blob_store = BlobStore::new(storage_dir);
    if !blob_store.blobs_dir().exists() {
        return Ok(BlobGcStats::default());
    }
    let pending_dirs: Vec<&Path> = [layout.staged_index_dir(), layout.backup_index_dir()]
        .into_iter()
        .filter(|dir| *dir != storage_dir && dir.exists())
        .collect();
    let active_pins = active_pinned_hashes(blob_store.blobs_dir());
    let live = collect_live_blob_hashes(
        published_files,
        std::iter::empty(),
        active_pins.iter().map(String::as_str),
        &pending_dirs,
    );
    blob_store.sweep_orphans(&live)
}

#[must_use]
pub(crate) fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        FileId, FileIndexStatus, FileSnapshot, LocalPageLocation, MediaOccurrence,
        MediaRenderStatus, SourcePath, WordMediaKind, WordPageUnavailableReason,
    };

    fn file_with_blob(id: u32, name: &str, sha: &str) -> FileRecord {
        let mut record = FileRecord::new(
            FileId::new(id),
            SourcePath::new(name).expect("path"),
            FileSnapshot {
                size_bytes: 100,
                modified_epoch_ms: Some(0),
                content_hash: Some(sha256_hex(name.as_bytes())),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 0,
                entity_count: 0,
            },
        )
        .expect("file");
        record.set_media_occurrences(vec![MediaOccurrence {
            occurrence_id: "doc_occ:0".to_owned(),
            kind: WordMediaKind::Image,
            blob_sha256: Some(sha.to_owned()),
            mime: Some("image/png".to_owned()),
            width: Some(16),
            height: Some(16),
            byte_size: Some(10),
            alt_text: None,
            title: None,
            caption: None,
            formula_linear: None,
            formula_label: None,
            section_entity_id: None,
            context_span_refs: Vec::new(),
            location: crate::domain::MediaLocation::Word(LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::PaginationDisabled,
            }),
            render_status: MediaRenderStatus::Ready,
            projection_status: None,
            source_part: None,
        }]);
        record
    }

    #[test]
    fn t27_write_before_publish_detects_corruption_and_sweeps_crash_orphans() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = BlobStore::new(dir.path());

        let live_bytes = b"png-bytes-live";
        let live_sha = sha256_hex(live_bytes);
        let orphan_bytes = b"png-bytes-crashed-before-commit";
        let orphan_sha = sha256_hex(orphan_bytes);

        store.write_blob(&live_sha, live_bytes).expect("write live");
        store
            .write_blob(&orphan_sha, orphan_bytes)
            .expect("write orphan");
        assert_eq!(store.read_blob(&live_sha).expect("read"), live_bytes);

        // Published files reference only live_sha (simulating process crash before orphan committed).
        let f1 = file_with_blob(1, "a.docx", &live_sha);
        let live = collect_live_blob_hashes([&f1], [], [], &[]);
        let stats = store.sweep_orphans(&live).expect("gc");
        assert_eq!(stats.scanned, 2);
        assert_eq!(stats.retained, 1);
        assert_eq!(stats.removed, 1);
        assert_eq!(store.read_blob(&live_sha).expect("still live"), live_bytes);
        assert_eq!(store.read_blob(&orphan_sha), Err(BlobReadError::Missing));

        // Corrupt the live blob on disk -> read_blob MUST detect Corrupted instead of returning bad bytes!
        let path = store.blob_path(&live_sha).expect("path");
        fs::write(&path, b"corrupted!").expect("corrupt");
        assert!(matches!(
            store.read_blob(&live_sha),
            Err(BlobReadError::Corrupted { .. })
        ));
    }

    #[test]
    fn t15_shared_blob_and_active_snapshot_survive_gc_until_all_refs_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = BlobStore::new(dir.path());

        let shared_bytes = b"shared-diagram-png";
        let shared_sha = sha256_hex(shared_bytes);
        let snap_bytes = b"snapshot-held-formula";
        let snap_sha = sha256_hex(snap_bytes);

        store.write_blob(&shared_sha, shared_bytes).expect("shared");
        store.write_blob(&snap_sha, snap_bytes).expect("snap");

        // File A deleted; File B still references shared_sha; an active read snapshot still holds snap_sha.
        let file_b = file_with_blob(2, "b.docx", &shared_sha);
        let live = collect_live_blob_hashes([&file_b], [], [snap_sha.as_str()], &[]);
        let stats = store.sweep_orphans(&live).expect("gc");
        assert_eq!(stats.retained, 2);
        assert_eq!(stats.removed, 0);

        // Once the active snapshot closes, snap_sha is cleanly reclaimed while shared_sha stays!
        let live2 = collect_live_blob_hashes([&file_b], [], [], &[]);
        let stats2 = store.sweep_orphans(&live2).expect("gc2");
        assert_eq!(stats2.retained, 1);
        assert_eq!(stats2.removed, 1);
        assert_eq!(
            store.read_blob(&shared_sha).expect("shared intact"),
            shared_bytes
        );
        assert_eq!(store.read_blob(&snap_sha), Err(BlobReadError::Missing));
    }

    #[test]
    fn s04_t15_concurrent_media_read_pins_blob_against_interleaved_gc() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().expect("tempdir");
        let store = BlobStore::new(dir.path());
        let rev1_bytes = b"rev1-diagram-bytes";
        let rev1_sha = sha256_hex(rev1_bytes);
        let rev2_bytes = b"rev2-replacement-bytes";
        let rev2_sha = sha256_hex(rev2_bytes);
        store.write_blob(&rev1_sha, rev1_bytes).expect("write rev1");
        store.write_blob(&rev2_sha, rev2_bytes).expect("write rev2");

        let b_pinned = Arc::new(Barrier::new(2));
        let b_gc_done = Arc::new(Barrier::new(2));

        let reader_store = store.clone();
        let reader_sha = rev1_sha.clone();
        let r_b1 = Arc::clone(&b_pinned);
        let r_b2 = Arc::clone(&b_gc_done);
        let reader = std::thread::spawn(move || {
            // 1. Reader acquires snapshot pin for rev1 BEFORE reading from disk.
            let _pin = pin_blob(reader_store.blobs_dir(), &reader_sha);
            r_b1.wait();
            // 2. Wait for interleaved writer+GC to finish sweeping orphans!
            r_b2.wait();
            // 3. Reader reads rev1 blob cleanly without Missing error!
            let bytes = reader_store
                .read_blob(&reader_sha)
                .expect("S04: pinned blob must survive interleaved GC");
            assert_eq!(bytes, rev1_bytes);
        });

        // Writer replaces rev1 with rev2 and runs GC while reader holds pin!
        b_pinned.wait();
        let file_rev2 = file_with_blob(1, "doc.docx", &rev2_sha);
        let active_pins = active_pinned_hashes(store.blobs_dir());
        let live = collect_live_blob_hashes(
            [&file_rev2],
            std::iter::empty(),
            active_pins.iter().map(String::as_str),
            &[],
        );
        let gc_during_read = store.sweep_orphans(&live).expect("gc during read");
        assert_eq!(gc_during_read.retained, 2);
        assert_eq!(gc_during_read.removed, 0);
        b_gc_done.wait();

        reader.join().expect("reader thread");

        // After reader drops its pin, next GC sweeps orphaned rev1 blob cleanly!
        let active_after = active_pinned_hashes(store.blobs_dir());
        assert!(active_after.is_empty());
        let live_after = collect_live_blob_hashes(
            [&file_rev2],
            std::iter::empty(),
            active_after.iter().map(String::as_str),
            &[],
        );
        let gc_after = store.sweep_orphans(&live_after).expect("gc after read");
        assert_eq!(gc_after.retained, 1);
        assert_eq!(gc_after.removed, 1);
        assert_eq!(store.read_blob(&rev1_sha), Err(BlobReadError::Missing));
    }
}
