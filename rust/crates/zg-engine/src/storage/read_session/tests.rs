use std::{fs, sync::Barrier};

use crate::{
    api::context::{
        ContextOptions,
        options::{ContextRoute, ContextRouteMode},
    },
    domain::{
        Content, Entity, EntityFragment, EntityId, FileIndexStatus, FileRecord, FileSnapshot,
        FragmentId, IndexDescriptor, IndexState, Range, SourcePath, Workspace,
        model::{EmbeddingMetric, EmbeddingModelInfo, ModelInfo},
    },
    models::ModelRuntimeManager,
    pipelines::{indexed_search::service::context, indexing::service::WorkspaceIndexService},
    storage::types::IndexedFragment,
    workspace::{
        CURRENT_INDEX_VERSION, lock::acquire_workspace_lock, manifest::write_workspace_manifest,
    },
};

use super::*;

mod idle_limit;
mod wal_recovery;

struct Fixture {
    _directory: tempfile::TempDir,
    layout: WorkspaceLayout,
    storage_home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path().canonicalize().expect("canonical root");
        let layout = WorkspaceLayout::new(&root).expect("layout");
        let storage_home = layout.index_dir().to_path_buf();
        fs::create_dir_all(&storage_home).expect("generation");
        let fixture = Self {
            _directory: directory,
            layout,
            storage_home,
        };
        write_text(&fixture.layout, &fixture.storage_home, "orchard");
        fixture
    }

    fn read(&self, cache: &ReadSessionCache) -> (LockGuard, ReadSessionLease) {
        let home_lock = acquire_workspace_lock(&self.layout, LockMode::Shared, "test.query")
            .expect("read lock");
        let lease = cache
            .acquire(&self.layout, &self.storage_home, "initial", false)
            .expect("read session");
        (home_lock, lease)
    }

    fn publish(&self) -> (Workspace, ContextOptions) {
        let root = self.layout.storage_dir().parent().expect("source root");
        let manifest = Workspace::new(
            root,
            self.layout.clone(),
            crate::domain::ScanRules::default(),
            CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            None,
            IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    crate::domain::FtsConfig::default(),
                    std::collections::BTreeMap::new(),
                    std::collections::BTreeMap::new(),
                    schema(),
                    false,
                    crate::domain::ImageIndexing::Auto,
                )
                .expect("index descriptor"),
            )),
        )
        .expect("manifest");
        write_workspace_manifest(self.layout.manifest_path(), &manifest).expect("publish manifest");
        let options = ContextOptions {
            root: Some(root.to_path_buf()),
            auto_update: false,
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Fts,
                query: "orchard".into(),
            }],
            ..ContextOptions::default()
        };
        (manifest, options)
    }
}

fn schema() -> EmbeddingModelInfo {
    EmbeddingModelInfo::new(
        ModelInfo::new(
            "fixture",
            "read-cache",
            [
                crate::domain::ContentKind::Text,
                crate::domain::ContentKind::Code,
                crate::domain::ContentKind::Image,
            ],
            32,
        )
        .expect("valid model metadata"),
        3,
        EmbeddingMetric::Cosine,
        None,
        None,
    )
    .expect("valid embedding metadata")
}

fn write_text(layout: &WorkspaceLayout, storage_home: &Path, text: &str) {
    let (_lock, storage) = write_unclosed_text(layout, storage_home, text);
    storage.close().expect("close storage");
}

fn write_unclosed_text(
    layout: &WorkspaceLayout,
    storage_home: &Path,
    text: &str,
) -> (LockGuard, IndexStore) {
    let lock = acquire_workspace_lock(layout, LockMode::Exclusive, "test.write")
        .expect("writer drains cache");
    let storage = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        fts: crate::domain::FtsConfig::default(),
        graph_enabled: false,
        storage_path: storage_home.to_path_buf(),
        indexes: vec![crate::domain::ContentIndex::text(schema())],
    })
    .expect("writable storage");
    let relative_path = SourcePath::new("source.txt").expect("source path");
    let id = storage
        .resolve_file_ids(&[relative_path.to_path_buf()])
        .expect("file ID")[0];
    fs::write(
        layout
            .storage_dir()
            .parent()
            .expect("source root")
            .join("source.txt"),
        text,
    )
    .expect("source file");
    let file = FileRecord::new(
        id,
        relative_path,
        FileSnapshot {
            size_bytes: text.len() as u64,
            modified_epoch_ms: None,
            content_hash: Some(crate::utils::sha256_hex(text.as_bytes())),
        },
        FileIndexStatus::NotIndexed,
    )
    .expect("file record");
    let content = Content::Text(text.into());
    let entity_id = EntityId::new(id, &content, &Range::Full).expect("entity ID");
    let fragment_id = FragmentId::new(&entity_id, 0);
    let entity = Entity::new(
        entity_id.clone(),
        id,
        Range::Full,
        content,
        None,
        vec![EntityFragment {
            id: fragment_id.clone(),
            range: Range::Full,
        }],
    )
    .expect("valid entity");
    storage
        .replace_file(
            &file,
            &[entity],
            &[IndexedFragment {
                entity_id,
                fragment_id,
                model: schema().model().reference(),
                vector: vec![1.0, 0.0, 0.0],
                fts_text: text.into(),
            }],
        )
        .expect("replace indexed text");
    (lock, storage)
}

fn cache() -> ReadSessionCache {
    ReadSessionCache::new(Duration::from_secs(60)).expect("cache worker")
}

fn manually_reaped_cache() -> ReadSessionCache {
    // Tests that advance time or assert one reap's result must own maintenance.
    // A concurrent worker can hold the slot, making that pass skip it correctly.
    ReadSessionCache::spawn(Duration::from_secs(60), |_| {}).expect("manual cache")
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "counts workspace probes in a two-second strace window"]
fn measure_idle_cache_probe_frequency() {
    let fixtures = (0..4).map(|_| Fixture::new()).collect::<Vec<_>>();
    let cache = cache();
    for fixture in &fixtures {
        let (home_lock, lease) = fixture.read(&cache);
        drop(lease);
        drop(home_lock);
    }
    println!("probe_window_start");
    std::thread::sleep(Duration::from_secs(2));
    println!("probe_window_end");
    cache.close();
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "samples native cache residency and process I/O in an isolated lab"]
fn measure_idle_cache_residency() {
    fn metrics() -> (u64, usize, String) {
        let status = fs::read_to_string("/proc/self/status").expect("process status");
        let rss = status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .expect("RSS")
            .split_whitespace()
            .next()
            .expect("RSS value")
            .parse()
            .expect("RSS number");
        let fds = fs::read_dir("/proc/self/fd").expect("descriptors").count();
        (
            rss,
            fds,
            fs::read_to_string("/proc/self/io").expect("process I/O"),
        )
    }
    let fixtures = (0..8).map(|_| Fixture::new()).collect::<Vec<_>>();
    let cache = manually_reaped_cache();
    println!("residency baseline {:?}", metrics());
    for (index, fixture) in fixtures.iter().enumerate() {
        let (home_lock, lease) = fixture.read(&cache);
        assert_eq!(
            lease
                .storage()
                .search_fts("orchard", 1, None)
                .expect("search")
                .len(),
            1
        );
        drop(lease);
        drop(home_lock);
        cache.owner.inner.reap(Instant::now());
        println!(
            "residency opened={} cached={} metrics={:?}",
            index + 1,
            lock(&cache.owner.inner.state).entries.len(),
            metrics()
        );
    }
    std::thread::sleep(Duration::from_secs(3));
    println!("residency settled {:?}", metrics());
    cache.close();
    std::thread::sleep(Duration::from_secs(3));
    println!("residency closed {:?}", metrics());
}

fn assert_shutdown_waits_for_maintenance(shutdown: fn(ReadSessionCache), callers: usize) {
    let (started, running) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let cache = ReadSessionCache::spawn(Duration::from_secs(60), move |weak| {
        // Native retirement can keep the inner state alive after the last
        // public cache handle is dropped. Shutdown must wait for that work.
        let _inner = weak.upgrade().expect("cache state");
        started.send(()).expect("worker started");
        released
            .recv_timeout(Duration::from_secs(5))
            .expect("release maintenance");
    })
    .expect("cache worker");
    running
        .recv_timeout(Duration::from_secs(5))
        .expect("maintenance running");
    let (closing, close_started) = std::sync::mpsc::channel();
    let (closed, close_finished) = std::sync::mpsc::channel();
    let mut caches = (1..callers).map(|_| cache.clone()).collect::<Vec<_>>();
    caches.push(cache);
    let closers = caches
        .into_iter()
        .map(|cache| {
            let closing = closing.clone();
            let closed = closed.clone();
            std::thread::spawn(move || {
                closing.send(()).expect("shutdown started");
                shutdown(cache);
                closed.send(()).expect("shutdown finished");
            })
        })
        .collect::<Vec<_>>();
    for _ in 0..callers {
        close_started
            .recv_timeout(Duration::from_secs(5))
            .expect("start shutdown");
    }
    let premature_close = close_finished.recv_timeout(Duration::from_millis(100));
    release.send(()).expect("release worker even on failure");
    for _ in usize::from(premature_close.is_ok())..callers {
        close_finished
            .recv_timeout(Duration::from_secs(5))
            .expect("shutdown completes after maintenance");
    }
    for closer in closers {
        closer.join().expect("shutdown thread");
    }
    assert!(
        matches!(
            premature_close,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ),
        "shutdown returned before maintenance finished"
    );
}

#[test]
fn explicit_close_waits_for_maintenance() {
    assert_shutdown_waits_for_maintenance(|cache| cache.close(), 1);
}

#[test]
fn last_cache_drop_waits_for_maintenance() {
    assert_shutdown_waits_for_maintenance(drop, 1);
}

#[test]
fn concurrent_close_calls_wait_for_maintenance() {
    assert_shutdown_waits_for_maintenance(|cache| cache.close(), 2);
}

#[test]
fn dropping_a_clone_preserves_the_cache_until_the_last_owner() {
    let fixture = Fixture::new();
    let cache = cache();
    let remaining = cache.clone();
    let (home_lock, lease) = fixture.read(&cache);
    let session = Arc::downgrade(&lease.session);
    drop(lease);
    drop(cache);
    let lease = remaining
        .acquire(&fixture.layout, &fixture.storage_home, "initial", false)
        .expect("remaining cache owner");
    assert!(Weak::ptr_eq(&session, &Arc::downgrade(&lease.session)));
    drop(lease);
    drop(remaining);
    assert_eq!(session.strong_count(), 0, "last owner closes idle storage");
    drop(home_lock);
}

#[test]
fn sequential_and_concurrent_queries_reuse_the_session() {
    let fixture = Fixture::new();
    let cache = cache();
    let (home_lock, first) = fixture.read(&cache);
    let original = Arc::downgrade(&first.session);
    first.close().expect("return session");
    drop(home_lock);
    let barrier = Barrier::new(4);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let (_home_lock, lease) = fixture.read(&cache);
                barrier.wait();
                assert!(Weak::ptr_eq(&original, &Arc::downgrade(&lease.session)));
                assert_eq!(
                    lease
                        .storage()
                        .search_fts("orchard", 10, None)
                        .expect("search")
                        .len(),
                    1
                );
            });
        }
    });
    assert_eq!(
        original.strong_count(),
        1,
        "only the idle cache retains the handle"
    );
    cache.close();
    assert_eq!(original.strong_count(), 0);
}

#[test]
fn expiry_starts_at_final_release_and_protects_active_queries() {
    let fixture = Fixture::new();
    let cache = manually_reaped_cache();
    let (home_lock, lease) = fixture.read(&cache);
    let session = Arc::downgrade(&lease.session);
    cache
        .owner
        .inner
        .reap(Instant::now() + Duration::from_secs(120));
    assert!(
        lease.storage().list_files().is_ok(),
        "active query remains usable"
    );
    drop(lease);
    drop(home_lock);
    let released = Instant::now();
    cache.owner.inner.reap(released + Duration::from_secs(59));
    assert_eq!(session.strong_count(), 1);
    cache.owner.inner.reap(released + Duration::from_secs(61));
    assert_eq!(session.strong_count(), 0);
}

#[test]
fn concurrent_cache_misses_open_one_session() {
    let fixture = Fixture::new();
    let cache = cache();
    let barrier = Barrier::new(4);
    let sessions = std::thread::scope(|scope| {
        let readers = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    let (_home_lock, lease) = fixture.read(&cache);
                    let session = Arc::downgrade(&lease.session);
                    barrier.wait();
                    assert_eq!(lease.storage().list_files().expect("query files").len(), 1);
                    session
                })
            })
            .collect::<Vec<_>>();
        readers
            .into_iter()
            .map(|reader| reader.join().expect("reader"))
            .collect::<Vec<_>>()
    });
    assert!(
        sessions
            .iter()
            .all(|session| Weak::ptr_eq(session, &sessions[0]))
    );
}

#[test]
fn maintenance_expires_idle_handles_without_another_request() {
    let fixture = Fixture::new();
    let cache = ReadSessionCache::new(Duration::from_millis(20)).expect("cache worker");
    let (home_lock, lease) = fixture.read(&cache);
    let session = Arc::downgrade(&lease.session);
    drop(lease);
    drop(home_lock);
    let deadline = Instant::now() + Duration::from_secs(5);
    while session.strong_count() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        session.strong_count(),
        0,
        "idle worker releases native storage"
    );
}

#[test]
fn maintenance_does_not_recreate_removed_lock_files() {
    let fixture = Fixture::new();
    let cache = manually_reaped_cache();
    let (home_lock, lease) = fixture.read(&cache);
    let session = Arc::downgrade(&lease.session);
    drop(lease);
    drop(home_lock);
    let lock_file = fixture.layout.workspace_lock_path();
    fs::remove_file(lock_file).expect("remove workspace lock");
    cache.owner.inner.reap(Instant::now());
    assert!(
        !lock_file.exists(),
        "maintenance must not recreate deleted workspace paths"
    );
    assert_eq!(session.strong_count(), 0);
}

#[test]
fn maintenance_retries_busy_slots_on_the_next_pass() {
    let fixture = Fixture::new();
    let cache = manually_reaped_cache();
    let (home_lock, lease) = fixture.read(&cache);
    let session = Arc::downgrade(&lease.session);
    drop(lease);
    drop(home_lock);
    let slot = Arc::clone(&lock(&cache.owner.inner.state).entries[fixture.layout.storage_dir()]);
    let busy = lock(&slot.entry);
    let expired = Instant::now() + Duration::from_secs(120);
    cache.owner.inner.reap(expired);
    assert_eq!(session.strong_count(), 1, "busy slot is skipped");
    drop(busy);
    cache.owner.inner.reap(expired);
    assert_eq!(session.strong_count(), 0, "next pass retires idle storage");
}

#[test]
fn generation_replacement_and_shutdown_preserve_inflight_readers() {
    let fixture = Fixture::new();
    let replacement = fixture.layout.staged_index_dir().to_path_buf();
    fs::create_dir_all(&replacement).expect("replacement generation");
    write_text(&fixture.layout, &replacement, "vineyard");
    let cache = cache();
    let (home_lock, first) = fixture.read(&cache);
    let previous = Arc::downgrade(&first.session);
    let second = cache
        .acquire(&fixture.layout, &replacement, "replacement", false)
        .expect("new generation");
    assert!(!Weak::ptr_eq(&previous, &Arc::downgrade(&second.session)));
    assert_eq!(
        first
            .storage()
            .search_fts("orchard", 10, None)
            .expect("old reader")
            .len(),
        1
    );
    assert_eq!(
        second
            .storage()
            .search_fts("vineyard", 10, None)
            .expect("new reader")
            .len(),
        1
    );
    cache.close();
    assert!(
        cache
            .acquire(&fixture.layout, &replacement, "replacement", false)
            .is_err()
    );
    assert!(second.storage().list_files().is_ok());
    assert!(acquire_workspace_lock(&fixture.layout, LockMode::Exclusive, "test.write").is_err());
    drop(first);
    drop(second);
    drop(home_lock);
    assert_eq!(previous.strong_count(), 0);
    let _writer = acquire_workspace_lock(&fixture.layout, LockMode::Exclusive, "test.write")
        .expect("readers drained");
    IndexStore::delete(&fixture.storage_home).expect("drop old storage");
    IndexStore::delete(&replacement).expect("drop new storage");
}

#[test]
fn writes_invalidate_every_local_cache_and_next_query_sees_changes() {
    let fixture = Fixture::new();
    let first = manually_reaped_cache();
    let second = manually_reaped_cache();
    for cache in [&first, &second] {
        let (home_lock, lease) = fixture.read(cache);
        drop(lease);
        drop(home_lock);
    }
    write_text(&fixture.layout, &fixture.storage_home, "vineyard");
    for cache in [&first, &second] {
        let (_home_lock, lease) = fixture.read(cache);
        assert!(
            lease
                .storage()
                .search_fts("orchard", 10, None)
                .expect("old text removed")
                .is_empty()
        );
        assert_eq!(
            lease
                .storage()
                .search_fts("vineyard", 10, None)
                .expect("new text visible")
                .len(),
            1
        );
    }
}

#[test]
fn maintenance_drains_a_remote_writer_within_one_interval() {
    const CHILD_ROOT: &str = "ZG_TEST_READ_CACHE_WRITER_ROOT";
    const TEST: &str =
        "storage::read_session::tests::maintenance_drains_a_remote_writer_within_one_interval";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let layout = WorkspaceLayout::new(Path::new(&root)).expect("layout");
        let _writer = acquire_workspace_lock(&layout, LockMode::Exclusive, "remote writer")
            .expect("remote cache drains");
        return;
    }
    let fixture = Fixture::new();
    let cache = cache();
    let (home_lock, lease) = fixture.read(&cache);
    let session = Arc::downgrade(&lease.session);
    drop(lease);
    drop(home_lock);
    let started = Instant::now();
    let child = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", TEST, "--nocapture"])
        .env(
            CHILD_ROOT,
            fixture.layout.storage_dir().parent().expect("root"),
        )
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("remote writer");
    let (send, received) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let _ = send.send(child.wait_with_output());
    });
    let result = received.recv_timeout(REAP_INTERVAL + Duration::from_secs(1));
    cache.close();
    waiter.join().expect("writer wait");
    let output = result
        .expect("writer drains within interval plus scheduling allowance")
        .expect("writer result");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(session.strong_count(), 0);
    println!("remote writer drained after {:?}", started.elapsed());
}

#[test]
fn failed_open_can_be_retried_without_leaking_a_residency_lock() {
    let fixture = Fixture::new();
    let cache = cache();
    let missing = fixture.layout.staged_index_dir().to_path_buf();
    let reader =
        acquire_workspace_lock(&fixture.layout, LockMode::Shared, "test.query").expect("reader");
    assert!(
        cache
            .acquire(&fixture.layout, &missing, "missing", false)
            .is_err()
    );
    drop(reader);
    fs::create_dir_all(&missing).expect("new generation");
    write_text(&fixture.layout, &missing, "vineyard");
    let _reader =
        acquire_workspace_lock(&fixture.layout, LockMode::Shared, "test.query").expect("reader");
    let lease = cache
        .acquire(&fixture.layout, &missing, "missing", false)
        .expect("retry opens published storage");
    assert_eq!(
        lease
            .storage()
            .search_fts("vineyard", 10, None)
            .expect("query")
            .len(),
        1
    );
}

#[tokio::test]
async fn indexed_queries_reuse_storage_but_resolve_the_current_manifest() {
    let fixture = Fixture::new();
    let indexing = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let cache = cache();
    let (mut manifest, options) = fixture.publish();
    let first = context(&indexing, &models, &options, Some(&cache), None)
        .await
        .expect("first query");
    assert_eq!(first.items.len(), 1);
    let session = Arc::downgrade(
        &lock(&lock(&cache.owner.inner.state).entries[fixture.layout.storage_dir()].entry)
            .as_ref()
            .expect("session")
            .session,
    );
    let second = context(&indexing, &models, &options, Some(&cache), None)
        .await
        .expect("warm query");
    assert_eq!(first.items, second.items);
    assert!(Weak::ptr_eq(
        &session,
        &Arc::downgrade(
            &lock(&lock(&cache.owner.inner.state).entries[fixture.layout.storage_dir()].entry)
                .as_ref()
                .expect("session")
                .session
        )
    ));
    assert_eq!(
        models.snapshot().cached_runtimes,
        0,
        "FTS does not acquire a model"
    );
    manifest = {
        let index = IndexState::Disabled;
        crate::domain::Workspace::new(
            manifest.source_root(),
            manifest.layout().clone(),
            manifest.scan().clone(),
            manifest.index_version(),
            if matches!(index, crate::domain::IndexState::Enabled(_)) {
                manifest.storage_generation().map(str::to_owned)
            } else {
                None
            },
            manifest.created_epoch_ms(),
            manifest.updated_epoch_ms(),
            manifest.model_cache_dir().map(ToOwned::to_owned),
            index,
        )
        .expect("workspace")
    };

    manifest = crate::domain::Workspace::new(
        manifest.source_root(),
        manifest.layout().clone(),
        manifest.scan().clone(),
        manifest.index_version(),
        None,
        manifest.created_epoch_ms(),
        manifest.updated_epoch_ms(),
        manifest.model_cache_dir().map(ToOwned::to_owned),
        manifest.index().clone(),
    )
    .expect("workspace");
    {
        let _writer = acquire_workspace_lock(&fixture.layout, LockMode::Exclusive, "test.disable")
            .expect("writer");
        write_workspace_manifest(fixture.layout.manifest_path(), &manifest).expect("disable index");
    }
    assert!(
        context(&indexing, &models, &options, Some(&cache), None)
            .await
            .is_err()
    );
    assert_eq!(session.strong_count(), 0);
}

#[tokio::test]
#[ignore = "manual comparison of uncached and resident query latency"]
async fn benchmark_warm_queries() {
    let fixture = Fixture::new();
    let (_, options) = fixture.publish();
    let indexing = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let cache = cache();
    for (name, selected_cache) in [("uncached", None), ("resident", Some(&cache))] {
        for _ in 0..3 {
            context(&indexing, &models, &options, selected_cache, None)
                .await
                .expect("warmup");
        }
        let mut durations = Vec::new();
        for _ in 0..50 {
            let started = Instant::now();
            let result = context(&indexing, &models, &options, selected_cache, None)
                .await
                .expect("query");
            durations.push(started.elapsed());
            assert_eq!(result.items.len(), 1);
        }
        durations.sort_unstable();
        eprintln!(
            "{name}: 50 FTS queries, median={:?}, p95={:?}",
            durations[25], durations[47]
        );
    }
}

#[test]
fn cold_open_does_not_block_another_workspaces_cache_hit() {
    let cold = Fixture::new();
    let warm = Fixture::new();
    let cache = cache();
    let (home_lock, lease) = warm.read(&cache);
    drop(lease);
    drop(home_lock);
    let (started, opening) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let cache = &cache;
        scope.spawn(move || {
            let _home =
                acquire_workspace_lock(&cold.layout, LockMode::Shared, "cold").expect("reader");
            cache
                .acquire_with(&cold.layout, &cold.storage_home, "initial", || {
                    started.send(()).expect("opening");
                    released.recv().expect("allow native open");
                    IndexStore::open(WorkspaceIndexStorageOptions::ReadOnly {
                        graph_enabled: false,
                        storage_path: cold.storage_home.clone(),
                    })
                })
                .expect("cold query");
        });
        opening.recv().expect("cold open in progress");
        let (completed, completion) = std::sync::mpsc::channel();
        scope.spawn(move || {
            let (_home, lease) = warm.read(cache);
            completed
                .send(
                    lease
                        .storage()
                        .search_fts("orchard", 10, None)
                        .expect("warm search")
                        .len(),
                )
                .expect("result");
        });
        let result = completion.recv_timeout(Duration::from_secs(2));
        release.send(()).expect("release cold open even on failure");
        assert_eq!(
            result.expect("warm cache hit must not wait for another workspace"),
            1
        );
    });
}

#[test]
fn changing_generation_retires_a_session_even_at_the_same_index_path() {
    let fixture = Fixture::new();
    let cache = cache();
    let (home_lock, first) = fixture.read(&cache);
    let original = Arc::downgrade(&first.session);
    drop(first);
    let replacement = cache
        .acquire(&fixture.layout, &fixture.storage_home, "replacement", false)
        .expect("new generation");
    assert_eq!(original.strong_count(), 0);
    assert_ne!(replacement.session.generation, "initial");
    drop(replacement);
    drop(home_lock);
    cache.close();
}
