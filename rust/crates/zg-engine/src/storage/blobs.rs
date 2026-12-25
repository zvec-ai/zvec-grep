//! Content-addressed immutable blob store for normalized embedded Word images
//! and offline-rendered display formula PNGs (v2.2 §5.1, §6.3, T15, T27).
//!
//! Layout: `<index_dir>/media.sqlite`, keyed by the 32-byte SHA-256 digest.
//! - Write-Before-Publish commits each document's blobs in one SQLite transaction.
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

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

use crate::{
    EngineError, EngineResult,
    domain::{FileRecord, IndexLayout},
    utils::{file_exists, sha256_parts},
};

type ActivePinMap = HashMap<PathBuf, HashMap<u64, String>>;

static ACTIVE_BLOB_PINS: LazyLock<Mutex<ActivePinMap>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_BLOB_PIN_ID: AtomicU64 = AtomicU64::new(1);

fn canonical_blob_root(db_path: &Path) -> PathBuf {
    fs::canonicalize(db_path).unwrap_or_else(|_| db_path.to_path_buf())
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
pub(crate) fn pin_blob(db_path: &Path, sha256: &str) -> BlobPinGuard {
    let root = canonical_blob_root(db_path);
    let pin_id = NEXT_BLOB_PIN_ID.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut guard) = ACTIVE_BLOB_PINS.lock() {
        guard
            .entry(root.clone())
            .or_default()
            .insert(pin_id, sha256.to_owned());
    }
    BlobPinGuard { root, pin_id }
}

/// Snapshot all blob SHA-256 hashes currently pinned by active read sessions on `db_path`.
#[must_use]
pub(crate) fn active_pinned_hashes(db_path: &Path) -> Vec<String> {
    let root = canonical_blob_root(db_path);
    ACTIVE_BLOB_PINS
        .lock()
        .ok()
        .and_then(|guard| guard.get(&root).map(|m| m.values().cloned().collect()))
        .unwrap_or_default()
}

/// Result of reading a content-addressed blob.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BlobReadError {
    InvalidHash,
    Missing,
    Corrupted { expected: String, actual: String },
    Io(String),
}

/// Statistics produced by one deferred mark-and-sweep blob GC pass.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct BlobGcStats {
    pub scanned: usize,
    pub retained: usize,
    pub removed: usize,
}

/// Content-addressed immutable blob store for one index generation.
#[derive(Clone, Debug)]
pub(crate) struct BlobStore {
    path: PathBuf,
}

// "ZGMD". Never adopt or sweep an unrelated SQLite database.
const MEDIA_APPLICATION_ID: i64 = 0x5a47_4d44;

type BlobDigest = [u8; 32];

fn parse_digest(value: &str) -> Option<BlobDigest> {
    let mut digest = [0; 32];
    if !is_valid_sha256_hex(value) {
        return None;
    }
    hex::decode_to_slice(value, &mut digest).ok()?;
    Some(digest)
}

fn sqlite_error(error: impl std::fmt::Display) -> EngineError {
    EngineError::storage_failure(format!("media.sqlite operation failed: {error}"))
}

fn check_schema(connection: &Connection, allow_create: bool) -> EngineResult<()> {
    let id: i64 = connection
        .query_row("PRAGMA application_id", [], |row| row.get(0))
        .map_err(sqlite_error)?;
    if id == MEDIA_APPLICATION_ID {
        return Ok(());
    }
    if allow_create && id == 0 {
        let empty: bool = connection
            .query_row(
                "SELECT NOT EXISTS (SELECT 1 FROM sqlite_schema)",
                [],
                |row| row.get(0),
            )
            .map_err(sqlite_error)?;
        if empty {
            connection
                .execute_batch(
                    "CREATE TABLE blobs (
                        sha256 BLOB PRIMARY KEY NOT NULL CHECK(length(sha256) = 32),
                        data BLOB NOT NULL
                    ) STRICT",
                )
                .map_err(sqlite_error)?;
            return connection
                .pragma_update(None, "application_id", MEDIA_APPLICATION_ID)
                .map_err(sqlite_error);
        }
    }
    Err(EngineError::storage_failure(
        "unexpected media.sqlite database owner",
    ))
}

impl BlobStore {
    #[must_use]
    pub(crate) fn new(index_dir: &Path) -> Self {
        Self {
            path: IndexLayout::new(index_dir).media_db_path(),
        }
    }

    #[must_use]
    pub(crate) fn db_path(&self) -> &Path {
        &self.path
    }

    fn open_reader(&self) -> EngineResult<Option<Connection>> {
        if !file_exists(&self.path)? {
            return Ok(None);
        }
        let connection = Connection::open_with_flags(&self.path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(sqlite_error)?;
        check_schema(&connection, false)?;
        Ok(Some(connection))
    }

    fn transaction<T>(
        &self,
        allow_create: bool,
        apply: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> EngineResult<T> {
        let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE;
        if allow_create {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
        // Reject symlinks and special files before opening a writable handle.
        file_exists(&self.path)?;
        let mut connection =
            Connection::open_with_flags(&self.path, flags).map_err(sqlite_error)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sqlite_error)?;
        check_schema(&tx, allow_create)?;
        let result = apply(&tx).map_err(sqlite_error)?;
        tx.commit().map_err(sqlite_error)?;
        Ok(result)
    }

    /// Atomically persist a document's blobs before publishing its file record.
    pub(crate) fn write_blobs<'a>(
        &self,
        blobs: impl IntoIterator<Item = (&'a str, &'a [u8])>,
    ) -> EngineResult<()> {
        let mut verified = Vec::new();
        for (sha256, bytes) in blobs {
            let digest = parse_digest(sha256).ok_or_else(|| {
                EngineError::invalid_argument(format!("invalid blob sha256 digest: {sha256:?}"))
            })?;
            let actual = sha256_parts([bytes]);
            if actual != digest {
                return Err(EngineError::internal(format!(
                    "blob sha256 mismatch before write: expected {sha256}, computed {}",
                    hex::encode(actual)
                )));
            }
            verified.push((digest, bytes));
        }
        if verified.is_empty() {
            return Ok(());
        }

        self.transaction(true, |tx| {
            // Equal bytes are a zero-write dedup hit. Repair a damaged row using
            // the verified incoming bytes instead of blindly ignoring conflicts.
            let mut insert = tx.prepare(
                "INSERT INTO blobs (sha256, data) VALUES (?1, ?2)
                 ON CONFLICT(sha256) DO UPDATE SET data = excluded.data
                 WHERE blobs.data IS NOT excluded.data",
            )?;
            for (digest, bytes) in verified {
                insert.execute(params![digest, bytes])?;
            }
            Ok(())
        })
    }

    #[cfg(test)]
    pub(crate) fn write_blob(&self, sha256: &str, bytes: &[u8]) -> EngineResult<()> {
        self.write_blobs([(sha256, bytes)])
    }

    /// Read and integrity-verify a blob by its expected SHA-256 digest.
    pub(crate) fn read_blob(&self, sha256: &str) -> Result<Vec<u8>, BlobReadError> {
        let digest = parse_digest(sha256).ok_or(BlobReadError::InvalidHash)?;
        let connection = self
            .open_reader()
            .map_err(|err| BlobReadError::Io(err.to_string()))?
            .ok_or(BlobReadError::Missing)?;
        let bytes: Vec<u8> = connection
            .query_row(
                "SELECT data FROM blobs WHERE sha256 = ?1",
                [digest],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| BlobReadError::Io(err.to_string()))?
            .ok_or(BlobReadError::Missing)?;
        let actual = sha256_parts([bytes.as_slice()]);
        if actual != digest {
            return Err(BlobReadError::Corrupted {
                expected: sha256.to_owned(),
                actual: hex::encode(actual),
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
    fn sweep_orphans(&self, live_hashes: &HashSet<BlobDigest>) -> EngineResult<BlobGcStats> {
        self.transaction(false, |tx| {
            let mut stats = BlobGcStats::default();
            let mut orphans = Vec::new();
            visit_digests(tx, |digest| {
                stats.scanned += 1;
                if live_hashes.contains(&digest) {
                    stats.retained += 1;
                } else {
                    orphans.push(digest);
                }
            })?;
            let mut delete = tx.prepare("DELETE FROM blobs WHERE sha256 = ?1")?;
            for digest in orphans {
                stats.removed += delete.execute([digest])?;
            }
            Ok(stats)
        })
    }
}

// Scan the covering primary-key index without fetching any image payloads.
fn visit_digests(
    connection: &Connection,
    mut visit: impl FnMut(BlobDigest),
) -> rusqlite::Result<()> {
    let mut statement = connection.prepare("SELECT sha256 FROM blobs")?;
    for digest in statement.query_map([], |row| row.get(0))? {
        visit(digest?);
    }
    Ok(())
}

/// Collect every live blob SHA-256 referenced by `files`, `in_flight_hashes`,
/// `active_snapshot_hashes`, and any blobs still residing in `pending_generation_dirs`.
fn collect_live_blob_hashes<'a>(
    published_files: impl IntoIterator<Item = &'a FileRecord>,
    in_flight_hashes: impl IntoIterator<Item = &'a str>,
    active_snapshot_hashes: impl IntoIterator<Item = &'a str>,
    pending_generation_dirs: &[&Path],
) -> EngineResult<HashSet<BlobDigest>> {
    let mut live = HashSet::new();
    let published = published_files
        .into_iter()
        .flat_map(FileRecord::media_occurrences)
        .filter_map(|occ| occ.blob_sha256.as_deref());
    for sha in published
        .chain(in_flight_hashes)
        .chain(active_snapshot_hashes)
    {
        let digest = parse_digest(sha)
            .ok_or_else(|| EngineError::storage_failure("invalid live media digest during GC"))?;
        live.insert(digest);
    }
    // Preserve hashes present in any staged or backup index generation until publication resolves.
    for gen_dir in pending_generation_dirs {
        let pending = BlobStore::new(gen_dir);
        if let Some(connection) = pending.open_reader()? {
            visit_digests(&connection, |digest| {
                live.insert(digest);
            })
            .map_err(sqlite_error)?;
        }
    }
    Ok(live)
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
    if !file_exists(blob_store.db_path())? {
        return Ok(BlobGcStats::default());
    }
    let pending_dirs: Vec<&Path> = [layout.staged_index_dir(), layout.backup_index_dir()]
        .into_iter()
        .filter(|dir| *dir != storage_dir)
        .collect();
    let active_pins = active_pinned_hashes(blob_store.db_path());
    let live = collect_live_blob_hashes(
        published_files,
        std::iter::empty(),
        active_pins.iter().map(String::as_str),
        &pending_dirs,
    )?;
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
    use crate::utils::sha256_hex;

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
    fn media_store_is_lazy_and_deduplicates_across_documents() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = BlobStore::new(dir.path());
        let image = b"shared-image";
        let sha = sha256_hex(image);
        let formula = b"formula";
        let formula_sha = sha256_hex(formula);

        assert_eq!(store.read_blob(&sha), Err(BlobReadError::Missing));
        assert_eq!(fs::read_dir(dir.path()).expect("empty index").count(), 0);
        store.write_blob(&sha, image).expect("first document");
        store
            .write_blobs([
                (sha.as_str(), image.as_slice()),
                (formula_sha.as_str(), formula.as_slice()),
            ])
            .expect("second document");
        assert!(dir.path().join("media.sqlite").is_file());
        assert_eq!(fs::read_dir(dir.path()).expect("index").count(), 1);

        let reopened = BlobStore::new(dir.path());
        let stats = reopened
            .sweep_orphans(&HashSet::from([
                sha256_parts([image.as_slice()]),
                sha256_parts([formula.as_slice()]),
            ]))
            .expect("gc");
        assert_eq!(stats.scanned, 2);
        assert_eq!(reopened.read_blob(&sha).expect("image"), image);
        assert_eq!(reopened.read_blob(&formula_sha).expect("formula"), formula);
    }

    #[test]
    fn failed_document_batch_leaves_no_partial_blobs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = BlobStore::new(dir.path());
        let shared = b"shared";
        let shared_sha = sha256_hex(shared);
        store.write_blob(&shared_sha, shared).expect("seed");

        let first = b"first";
        let first_sha = sha256_hex(first);
        let last = b"last";
        let last_sha = sha256_hex(last);
        assert!(store.write_blob(&first_sha, last).is_err());
        assert_eq!(store.read_blob("bad hash"), Err(BlobReadError::InvalidHash));
        assert_eq!(store.read_blob(&first_sha), Err(BlobReadError::Missing));

        // Fail the last insert after SQLite has accepted the first one.
        Connection::open(store.db_path())
            .expect("open media")
            .execute_batch(
                "CREATE TRIGGER reject_last BEFORE INSERT ON blobs
                 WHEN NEW.data = CAST('last' AS BLOB)
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
            )
            .expect("inject write failure");
        let result = store.write_blobs([
            (first_sha.as_str(), first.as_slice()),
            (last_sha.as_str(), last.as_slice()),
        ]);
        assert!(result.is_err());
        assert_eq!(store.read_blob(&first_sha), Err(BlobReadError::Missing));
        assert_eq!(store.read_blob(&last_sha), Err(BlobReadError::Missing));
        assert_eq!(store.read_blob(&shared_sha).expect("unaffected"), shared);
    }

    #[test]
    fn gc_preserves_pending_generations_and_skips_incomplete_live_sets() {
        let root = tempfile::tempdir().expect("tempdir");
        let layout = crate::domain::WorkspaceLayout::new(root.path()).expect("layout");
        let active = BlobStore::new(layout.index_dir());
        let gc = || run_workspace_blob_gc(&layout, layout.index_dir(), &[]);
        assert_eq!(gc().expect("no media"), BlobGcStats::default());
        assert!(!layout.index_dir().exists());
        fs::create_dir_all(layout.index_dir()).expect("index");
        for (path, data) in [
            (layout.staged_index_dir(), b"staged".as_slice()),
            (layout.backup_index_dir(), b"backup".as_slice()),
        ] {
            fs::create_dir_all(path).expect("pending generation");
            let sha = sha256_hex(data);
            active.write_blob(&sha, data).expect("active copy");
            BlobStore::new(path)
                .write_blob(&sha, data)
                .expect("pending copy");
        }
        assert_eq!(gc().expect("both pending").retained, 2);
        let staged = BlobStore::new(layout.staged_index_dir());
        fs::remove_file(staged.db_path()).expect("finish staging");
        let backup = BlobStore::new(layout.backup_index_dir());
        fs::write(backup.db_path(), b"unreadable database").expect("damage backup");
        assert!(gc().is_err());
        assert_eq!(
            active
                .read_blob(&sha256_hex(b"staged"))
                .expect("GC skipped"),
            b"staged"
        );
        fs::remove_file(backup.db_path()).expect("finish backup");
        assert_eq!(gc().expect("no pending generations").removed, 2);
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
        let live = collect_live_blob_hashes([&f1], [], [], &[]).expect("live hashes");
        let stats = store.sweep_orphans(&live).expect("gc");
        assert_eq!(stats.scanned, 2);
        assert_eq!(stats.retained, 1);
        assert_eq!(stats.removed, 1);
        assert_eq!(store.read_blob(&live_sha).expect("still live"), live_bytes);
        assert_eq!(store.read_blob(&orphan_sha), Err(BlobReadError::Missing));

        // Corrupt the live blob on disk -> read_blob MUST detect Corrupted instead of returning bad bytes!
        Connection::open(store.db_path())
            .expect("open media")
            .execute("UPDATE blobs SET data = ?1", [b"corrupted!"])
            .expect("corrupt");
        assert!(matches!(
            store.read_blob(&live_sha),
            Err(BlobReadError::Corrupted { .. })
        ));
        store.write_blob(&live_sha, live_bytes).expect("repair");
        assert_eq!(store.read_blob(&live_sha).expect("repaired"), live_bytes);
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
        let live = collect_live_blob_hashes([&file_b], [], [snap_sha.as_str()], &[])
            .expect("live snapshot");
        let stats = store.sweep_orphans(&live).expect("gc");
        assert_eq!(stats.retained, 2);
        assert_eq!(stats.removed, 0);

        // Once the active snapshot closes, snap_sha is cleanly reclaimed while shared_sha stays!
        let live2 = collect_live_blob_hashes([&file_b], [], [], &[]).expect("live hashes");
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
            let _pin = pin_blob(reader_store.db_path(), &reader_sha);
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
        let active_pins = active_pinned_hashes(store.db_path());
        let live = collect_live_blob_hashes(
            [&file_rev2],
            std::iter::empty(),
            active_pins.iter().map(String::as_str),
            &[],
        )
        .expect("pinned hashes");
        let gc_during_read = store.sweep_orphans(&live).expect("gc during read");
        assert_eq!(gc_during_read.retained, 2);
        assert_eq!(gc_during_read.removed, 0);
        b_gc_done.wait();

        reader.join().expect("reader thread");

        // After reader drops its pin, next GC sweeps orphaned rev1 blob cleanly!
        let active_after = active_pinned_hashes(store.db_path());
        assert!(active_after.is_empty());
        let live_after = collect_live_blob_hashes(
            [&file_rev2],
            std::iter::empty(),
            active_after.iter().map(String::as_str),
            &[],
        )
        .expect("live hashes");
        let gc_after = store.sweep_orphans(&live_after).expect("gc after read");
        assert_eq!(gc_after.retained, 1);
        assert_eq!(gc_after.removed, 1);
        assert_eq!(store.read_blob(&rev1_sha), Err(BlobReadError::Missing));
    }
}
