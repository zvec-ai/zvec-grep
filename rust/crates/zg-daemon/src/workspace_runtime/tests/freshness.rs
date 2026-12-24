use std::path::Path;

use zg_engine::{
    ZvecGrep,
    api::{
        context::{
            ContextOptions,
            options::{ContextRoute, ContextRouteMode, RefreshPolicy},
        },
        index::options::{Device, EmbeddingModelSpec},
        info::result::IndexStats,
    },
};
use zg_transport_mcp::IndexOperationProvider;

use super::super::WatchSelection;
use super::*;
use crate::job_scheduler::JobReason;

fn fixture(
    executor: Arc<dyn IndexExecutor>,
) -> (WorkspaceRuntimeManager, mpsc::Sender<WorkspaceChangeBatch>) {
    let (sender, receiver) = mpsc::channel(8);
    (
        WorkspaceRuntimeManager::new(
            executor,
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        ),
        sender,
    )
}

async fn deliver(
    manager: &WorkspaceRuntimeManager,
    sender: &mpsc::Sender<WorkspaceChangeBatch>,
    root: &std::path::Path,
    change: WorkspaceChange,
) {
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![change],
        })
        .await
        .expect("event");
    let runtime = manager
        .runtime(root.to_path_buf(), &IndexOptions::default())
        .expect("runtime");
    manager.flush_watcher(&runtime).await.expect("flush");
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
}

async fn empty_search_engine(root: &Path) -> Arc<ZvecGrep> {
    let engine = Arc::new(ZvecGrep::new());
    engine
        .index(IndexOptions {
            root: Some(root.to_path_buf()),
            embedding: Some(EmbeddingModelSpec {
                reference: "local/potion-retrieval-32m".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Cpu,
            }),
            ..IndexOptions::default()
        })
        .await
        .expect("empty index requires no embedding request");
    engine
}

async fn start_mock_embedding_server() -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock embedding server");
    let addr = listener.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_536];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
                let count = serde_json::from_str::<serde_json::Value>(body_str)
                    .ok()
                    .and_then(|v| v.get("input").and_then(|i| i.as_array().map(Vec::len)))
                    .unwrap_or(1)
                    .max(1);
                let mut vec = vec![0.0_f32; 1024];
                vec[0] = 1.0;
                let data: Vec<serde_json::Value> = (0..count)
                    .map(|idx| serde_json::json!({"index": idx, "embedding": vec}))
                    .collect();
                let resp_body = serde_json::json!({"data": data}).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}/embeddings"), handle)
}

async fn mock_remote_search_engine(root: &Path, endpoint: &str) -> zg_engine::ZvecGrep {
    use zg_engine::api::index::options::{Device, EmbeddingModelSpec};
    let engine = zg_engine::ZvecGrep::new();
    engine
        .index(IndexOptions {
            root: Some(root.to_path_buf()),
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Cpu,
            }),
            endpoint: Some(endpoint.to_owned()),
            api_key: Some("mock-test-key".into()),
            allow_remote: true,
            ..IndexOptions::default()
        })
        .await
        .expect("empty mock index");
    engine
}

fn hybrid_search(root: &Path, policy: RefreshPolicy) -> ContextOptions {
    ContextOptions {
        root: Some(root.to_path_buf()),
        query: Some("needle".into()),
        refresh: Some(policy),
        allow_remote: true,
        api_key: Some("mock-test-key".into()),
        ..Default::default()
    }
}

fn lexical_search(root: &Path, policy: RefreshPolicy) -> ContextOptions {
    ContextOptions {
        root: Some(root.to_path_buf()),
        routes: vec![ContextRoute {
            mode: ContextRouteMode::Fts,
            query: "needle".into(),
        }],
        refresh: Some(policy),
        ..Default::default()
    }
}

#[tokio::test]
async fn explicit_counts_are_forwarded_without_entering_runtime_status_cache() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = empty_search_engine(&root).await;
    let (manager, _sender) = fixture(Arc::new(RecordingExecutor::default()));
    for include_counts in [false, true, false] {
        let info = manager
            .info(
                &engine,
                InfoOptions {
                    root: Some(root.clone()),
                    include_status: true,
                    include_counts,
                },
            )
            .await
            .expect("inspection");
        assert_eq!(
            info.status.expect("status").fragments_indexed,
            include_counts.then_some(0)
        );
        assert_eq!(
            info.workspace_index
                .expect("workspace")
                .embedding
                .expect("embedding")
                .input_budget
                .is_some(),
            include_counts
        );
        let snapshot = IndexOperationProvider::runtime_snapshot(&manager, &root)
            .expect("runtime")
            .index_status
            .expect("inspection");
        assert_eq!(
            snapshot.stats.expect("cached status").fragments_indexed,
            None
        );
    }
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

#[test]
fn overlapping_status_requests_both_return_ready() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let engine = empty_search_engine(&root).await;
        let (manager, _sender) = fixture(Arc::new(RecordingExecutor::default()));
        let options = InfoOptions {
            root: Some(root),
            include_status: true,
            include_counts: false,
        };

        let (release, wait) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || wait.recv());
        let mut first = std::pin::pin!(manager.info(&engine, options.clone()));
        let mut second = std::pin::pin!(manager.info(&engine, options));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        release.send(()).expect("release blocking thread");
        blocker.await.expect("blocking task").expect("released");

        let (first, second) = tokio::join!(first, second);
        for result in [first, second] {
            assert_eq!(
                result.expect("status inspection").index_status(),
                zg_engine::api::info::result::IndexStatus::Ready,
            );
        }
        manager.shutdown_all().await.expect("shutdown");
        engine.close();
    });
}

#[tokio::test]
async fn watcher_does_not_recreate_a_deleted_workspace_index() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = Arc::new(ZvecGrep::new());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    engine.index(options.clone()).await.expect("empty index");
    let (manager, sender) = fixture(Arc::new(super::super::ZvecGrepIndexExecutor {
        engine: Arc::clone(&engine),
    }));
    manager
        .refresh_index(options, true)
        .await
        .expect("activate watcher");
    let home = root.join(".zvec-grep");
    std::fs::remove_dir_all(&home).expect("delete workspace index");

    deliver(&manager, &sender, &root, WorkspaceChange::Rescan).await;

    assert!(
        !home.exists(),
        "watcher refresh must not recreate an index without model selection"
    );
    let job = manager.job_for_root(&root).expect("watch refresh job");
    assert_eq!(job.state, crate::job_scheduler::JobState::Failed);
    assert_eq!(
        job.error.expect("missing index error").report.code,
        EngineError::NOT_FOUND
    );
    manager
        .submit_index(
            IndexOptions {
                root: Some(root.clone()),
                embedding: Some(EmbeddingModelSpec {
                    reference: "local/potion-retrieval-32m".into(),
                    revision: None,
                    cache_dir: None,
                    endpoint: None,
                    device: Device::Cpu,
                }),
                ..IndexOptions::default()
            },
            true,
        )
        .await
        .expect("explicit model selection can create an index again");
    let info = engine
        .info(InfoOptions {
            root: Some(root.clone()),
            ..InfoOptions::default()
        })
        .await
        .expect("new index");
    assert!(info.indexed);
    assert_eq!(
        info.workspace_index
            .expect("workspace index")
            .embedding
            .expect("selected embedding")
            .model,
        "potion-retrieval-32m"
    );
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

#[tokio::test]
async fn clean_searches_remain_fresh_during_initial_reconciliation_and_idle() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (endpoint, server) = start_mock_embedding_server().await;
    let engine = mock_remote_search_engine(&root, &endpoint).await;
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture(executor.clone());
    let off = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("off search");
    assert_eq!(off.freshness.as_deref(), Some("fresh"));
    let first = manager
        .search(&engine, hybrid_search(&root, RefreshPolicy::Background))
        .await
        .expect("initial search");
    assert_eq!(first.freshness.as_deref(), Some("fresh"));
    assert_eq!(first.background_refresh.as_deref(), Some("scheduled"));
    jobs.recv().await.expect("initial reconciliation started");
    executor.release.add_permits(1);
    manager
        .refresh_index(
            IndexOptions {
                root: Some(root.clone()),
                allow_remote: true,
                ..Default::default()
            },
            true,
        )
        .await
        .expect("finish reconciliation");
    let idle = manager
        .search(&engine, hybrid_search(&root, RefreshPolicy::Background))
        .await
        .expect("idle search");
    assert_eq!(idle.freshness.as_deref(), Some("fresh"));
    assert_eq!(idle.background_refresh.as_deref(), Some("idle"));
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
    server.abort();
}

#[tokio::test]
async fn only_unindexed_file_notifications_make_unmatched_searches_stale() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = empty_search_engine(&root).await;
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(1),
    });
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..Default::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial reconciliation");
    jobs.recv().await.expect("initial job");
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    for (change, expected_freshness, expected_state) in [
        (WorkspaceChange::Rescan, "fresh", None),
        (
            WorkspaceChange::RescanDirectory("src".into()),
            "fresh",
            None,
        ),
        (
            WorkspaceChange::Upsert("unmatched.txt".into()),
            "possibly_stale",
            Some("running"),
        ),
        (
            WorkspaceChange::Delete("unmatched.txt".into()),
            "possibly_stale",
            Some("running"),
        ),
        (
            WorkspaceChange::DeletePrefix("src".into()),
            "possibly_stale",
            Some("running"),
        ),
    ] {
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![change],
            })
            .await
            .expect("notification");
        manager
            .flush_watcher(&runtime)
            .await
            .expect("deliver notification");
        jobs.recv().await.expect("watcher job started");
        let result = manager
            .search(&engine, lexical_search(&root, RefreshPolicy::Off))
            .await
            .expect("search during update");
        assert!(result.items.is_empty());
        assert_eq!(result.freshness.as_deref(), Some(expected_freshness));
        assert_eq!(
            result
                .indexing
                .as_ref()
                .map(|indexing| indexing.state.as_str()),
            expected_state
        );
        executor.release.add_permits(1);
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("drain update");
        let indexed = manager
            .search(&engine, lexical_search(&root, RefreshPolicy::Off))
            .await
            .expect("search after update");
        assert_eq!(indexed.freshness.as_deref(), Some("fresh"));
    }
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

#[tokio::test]
async fn repeated_clean_refreshes_and_narrow_changes_do_not_rescan() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    assert!(
        manager
            .refresh_index(options.clone(), true)
            .await
            .expect("first reconcile")
    );
    for wait in [true, false, true, false] {
        assert!(
            !manager
                .refresh_index(options.clone(), wait)
                .await
                .expect("clean")
        );
    }
    assert_eq!(executor.calls.lock().expect("calls").len(), 1);
    deliver(
        &manager,
        &sender,
        &root,
        WorkspaceChange::Upsert("changed.rs".into()),
    )
    .await;
    assert!(
        !manager
            .refresh_index(options.clone(), true)
            .await
            .expect("narrow change indexed")
    );
    assert_eq!(
        executor.calls.lock().expect("calls")[1].changes,
        [IndexChange::Upsert("changed.rs".into())]
    );
    deliver(&manager, &sender, &root, WorkspaceChange::Rescan).await;
    assert!(
        !manager
            .refresh_index(options, true)
            .await
            .expect("watcher rescan is sufficient")
    );
    assert_eq!(executor.calls.lock().expect("calls").len(), 3);
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn concurrent_waits_share_a_refresh_and_background_does_not_wait_for_it() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root),
        ..IndexOptions::default()
    };
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("first refresh");
    let second = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    assert!(
        tokio::time::timeout(
            Duration::from_secs(1),
            manager.refresh_index(options, false)
        )
        .await
        .expect("background returns")
        .expect("scheduled")
    );
    executor.release.add_permits(1);
    assert!(first.await.expect("task").expect("refreshed"));
    assert!(!second.await.expect("task").expect("reused proof"));
    assert!(jobs.try_recv().is_err());
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn a_new_recovery_epoch_cannot_be_cleared_by_an_older_full_refresh() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    let waiting = tokio::spawn({
        let manager = manager.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("first refresh");
    manager
        .runtime(root, &IndexOptions::default())
        .expect("runtime")
        .require_reconciliation();
    executor.release.add_permits(1);
    let second = jobs
        .recv()
        .await
        .expect("new recovery needs another refresh");
    assert_eq!(second.changes, [IndexChange::Rescan]);
    assert!(!waiting.is_finished());
    executor.release.add_permits(1);
    waiting.await.expect("task").expect("fresh");
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn a_successful_narrow_job_does_not_cover_an_earlier_failed_batch() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = empty_search_engine(&root).await;
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial refresh");
    executor.fail.store(true, Ordering::Release);
    deliver(&manager, &sender, &root, WorkspaceChange::Rescan).await;
    let recovery = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("failed recovery search");
    assert_eq!(
        recovery.freshness.as_deref(),
        Some("fresh"),
        "recovery failure alone is not file-change evidence"
    );
    deliver(
        &manager,
        &sender,
        &root,
        WorkspaceChange::Upsert("failed.rs".into()),
    )
    .await;
    let failed = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("failed update search");
    assert_eq!(failed.freshness.as_deref(), Some("possibly_stale"));
    executor.fail.store(false, Ordering::Release);
    deliver(
        &manager,
        &sender,
        &root,
        WorkspaceChange::Upsert("later.rs".into()),
    )
    .await;
    let later = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("later update search");
    assert_eq!(
        later.freshness.as_deref(),
        Some("possibly_stale"),
        "a different successful batch cannot clear the failed file"
    );
    assert!(
        !manager
            .runtime(root.clone(), &options)
            .expect("runtime")
            .is_reconciled()
    );
    assert!(
        manager
            .refresh_index(options, true)
            .await
            .expect("repair lost batch")
    );
    assert_eq!(executor.calls.lock().expect("calls").len(), 5);
    assert_eq!(
        executor.calls.lock().expect("calls")[4].changes,
        [IndexChange::Rescan]
    );
    let repaired = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("repaired search");
    assert_eq!(repaired.freshness.as_deref(), Some("fresh"));
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

struct DriftExecutor;

#[async_trait]
impl IndexExecutor for DriftExecutor {
    async fn index(&self, _options: IndexOptions) -> Result<IndexResult, EngineError> {
        Ok(IndexResult {
            files_modified: 1,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn a_read_retains_changes_discovered_and_indexed_during_reconciliation() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = empty_search_engine(&root).await;
    let (manager, _sender) = fixture(Arc::new(DriftExecutor));
    let options = IndexOptions {
        root: Some(root.clone()),
        ..Default::default()
    };
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    let before = runtime.search_freshness();
    let mut read = engine
        .context(lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("current index read");
    assert!(read.items.is_empty());
    manager
        .refresh_index(options, true)
        .await
        .expect("reconciliation discovers and indexes a change");
    super::super::set_search_freshness(&mut read, before, runtime.search_freshness());
    assert_eq!(
        read.freshness.as_deref(),
        Some("possibly_stale"),
        "completion cannot change the freshness of an earlier read"
    );
    let current = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("read after completion");
    assert_eq!(current.freshness.as_deref(), Some("fresh"));
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

#[tokio::test]
async fn inspected_drift_is_evidence_but_pending_or_failed_counts_alone_are_not() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = empty_search_engine(&root).await;
    let (manager, _sender) = fixture(Arc::new(RecordingExecutor::default()));
    let options = IndexOptions {
        root: Some(root.clone()),
        ..Default::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial reconciliation");
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    let mut info = engine
        .info(InfoOptions {
            root: Some(root.clone()),
            include_status: true,
            include_counts: false,
        })
        .await
        .expect("status");
    for (stats, expected_freshness, not_ready) in [
        (IndexStats::default(), "fresh", false),
        (
            IndexStats {
                files_pending: 1,
                files_failed: 1,
                ..Default::default()
            },
            "fresh",
            true,
        ),
        (
            IndexStats {
                files_added: 1,
                ..Default::default()
            },
            "possibly_stale",
            true,
        ),
        (
            IndexStats {
                files_modified: 1,
                ..Default::default()
            },
            "possibly_stale",
            true,
        ),
        (
            IndexStats {
                files_deleted: 1,
                ..Default::default()
            },
            "possibly_stale",
            true,
        ),
    ] {
        info.status = Some(stats);
        let epoch = super::super::lock(&runtime.index_status).invalidate();
        let job = manager.job_for_root(&root).map(|job| (job.id, job.state));
        assert!(runtime.record_status(epoch, &info, job));
        let result = manager
            .search(&engine, lexical_search(&root, RefreshPolicy::Off))
            .await
            .expect("search after inspection");
        assert_eq!(result.freshness.as_deref(), Some(expected_freshness));
        assert_eq!(result.indexing.is_some(), not_ready);
        let refreshed = manager
            .refresh_index(options.clone(), true)
            .await
            .expect("repair inspected drift");
        assert_eq!(refreshed, not_ready);
    }
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

fn simulate_previous_scan_rules(runtime: &super::super::WorkspaceRuntime) {
    // Model a watcher still registered under the previous manifest's rules.
    let previous_scan = super::super::ScanRulesUpdate {
        include_hidden: Some(true),
        ..Default::default()
    }
    .apply(&ScanRules::default())
    .expect("previous rules");
    super::super::lock(&runtime.freshness)
        .watch
        .as_mut()
        .expect("warm watcher")
        .scan = previous_scan;
}

#[tokio::test]
async fn background_queries_share_a_scan_rule_repair_after_registration_failure() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (endpoint, server) = start_mock_embedding_server().await;
    let engine = mock_remote_search_engine(&root, &endpoint).await;
    let (_sender, receiver) = mpsc::channel(8);
    let watchers = Arc::new(BusyWatcherFactory {
        inner: ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        },
        busy: AtomicBool::new(false),
        blocked: tokio::sync::Notify::new(),
    });
    let executor = Arc::new(RecordingExecutor::default());
    let manager = WorkspaceRuntimeManager::new(
        executor.clone(),
        watchers.clone(),
        SchedulerConfig::default(),
    );
    let search = |policy| manager.search_with_watcher(&engine, hybrid_search(&root, policy));
    search(RefreshPolicy::Wait).await.expect("warm watcher");
    let runtime = manager
        .existing_activity(Some(&root))
        .expect("lookup")
        .expect("warm runtime");
    simulate_previous_scan_rules(&runtime);
    watchers.busy.store(true, Ordering::Release);
    assert!(search(RefreshPolicy::Wait).await.is_err());
    assert_eq!(watchers.inner.closes.load(Ordering::Acquire), 0);
    assert_eq!(
        search(RefreshPolicy::Off)
            .await
            .expect("checked read")
            .checked_workspace_status(),
        "possibly_stale"
    );

    watchers.busy.store(false, Ordering::Release);
    // Hold admission so all observations arrive before the replacement can start.
    let admission = runtime.refresh.lock().await;
    for _ in 0..3 {
        let result =
            tokio::time::timeout(Duration::from_secs(2), search(RefreshPolicy::Background))
                .await
                .expect("background does not wait for registration")
                .expect("background search");
        assert_eq!(
            result.result.background_refresh.as_deref(),
            Some("scheduled")
        );
    }
    drop(admission);
    assert_eq!(
        search(RefreshPolicy::Wait)
            .await
            .expect("repaired search")
            .checked_workspace_status(),
        "fresh"
    );
    assert_eq!(watchers.inner.closes.load(Ordering::Acquire), 1);
    assert_eq!(
        executor.calls.lock().expect("index jobs").len(),
        2,
        "one initial scan and one repair"
    );
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
    server.abort();
}

#[tokio::test]
async fn background_scan_repair_limits_remote_consent_to_one_job() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(1),
    });
    let (manager, _sender) = fixture(executor.clone());
    let mut options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("warm watcher");
    jobs.recv().await.expect("initial scan");
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    simulate_previous_scan_rules(&runtime);
    options.allow_remote = true;
    options
        .authorized_remote
        .push(zg_engine::authorization::IndexAuthorization {
            data_scopes: vec![zg_engine::authorization::AuthorizationDataScope::TextCode],
            images: false,
            index_dir: None,
            root: root.clone(),
            workspace_roots: vec![root],
            model: "qwen/text-embedding-v4".into(),
            endpoint: "https://once.example.test/embedding".into(),
            endpoint_host: "once.example.test".into(),
        });
    manager
        .refresh_index_for_scan(options, false, Some(WatchSelection::default()))
        .await
        .expect("schedule repair");
    let first = jobs.recv().await.expect("rule repair");
    assert!(first.allow_remote);
    assert_eq!(first.authorized_remote.len(), 1);
    // A new recovery request arrives after the caller has returned.
    runtime.require_reconciliation();
    executor.release.add_permits(1);
    let next = tokio::time::timeout(Duration::from_secs(2), jobs.recv())
        .await
        .expect("follow-up repair started")
        .expect("follow-up repair");
    executor.release.add_permits(1);
    assert!(!next.allow_remote);
    assert!(next.authorized_remote.is_empty());
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn background_scheduling_failure_does_not_imply_changed_files() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (endpoint, server) = start_mock_embedding_server().await;
    let engine = mock_remote_search_engine(&root, &endpoint).await;
    let (_sender, receiver) = mpsc::channel(8);
    let manager = WorkspaceRuntimeManager::new(
        Arc::new(RecordingExecutor::default()),
        Arc::new(BusyWatcherFactory {
            inner: ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            },
            busy: AtomicBool::new(true),
            blocked: tokio::sync::Notify::new(),
        }),
        SchedulerConfig::default(),
    );
    let result = manager
        .search(&engine, hybrid_search(&root, RefreshPolicy::Background))
        .await
        .expect("read despite refresh failure");
    assert_eq!(result.freshness.as_deref(), Some("fresh"));
    assert_eq!(result.background_refresh.as_deref(), Some("failed"));
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
    server.abort();
}

#[tokio::test]
async fn parent_watcher_cannot_confirm_an_independent_child_index() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let child = root.join("child");
    std::fs::create_dir(&child).expect("child workspace");
    let (endpoint, server) = start_mock_embedding_server().await;
    let engine = mock_remote_search_engine(&root, &endpoint).await;
    let (manager, _sender) = fixture(Arc::new(RecordingExecutor::default()));
    let inherited = manager
        .search_with_watcher(&engine, hybrid_search(&child, RefreshPolicy::Wait))
        .await
        .expect("parent index");
    assert_eq!(inherited.result.root, root);
    assert_eq!(inherited.checked_workspace_status(), "fresh");

    let child_engine = empty_search_engine(&child).await;
    let independent = manager
        .search_with_watcher(&child_engine, lexical_search(&child, RefreshPolicy::Off))
        .await
        .expect("independent child index");
    assert_eq!(independent.result.root, child);
    assert_eq!(independent.result.freshness.as_deref(), Some("fresh"));
    assert_eq!(independent.checked_workspace_status(), "possibly_stale");
    manager.shutdown_all().await.expect("shutdown");
    child_engine.close();
    engine.close();
    server.abort();
}

#[tokio::test]
async fn restarting_a_watcher_requires_a_new_reconciliation() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial refresh");
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    let before = runtime.search_freshness();
    assert!(before.watcher_reconciled_since(before, &root));
    manager.stop_watching(&root).await.expect("watcher stopped");
    assert!(
        manager
            .refresh_index(options, true)
            .await
            .expect("repair watcher gap")
    );
    let after = runtime.search_freshness();
    assert!(after.watcher_reconciled_since(after, &root));
    assert!(!after.watcher_reconciled_since(before, &root));
    assert_eq!(executor.calls.lock().expect("calls").len(), 2);
    manager.shutdown_all().await.expect("shutdown");
}

struct PartiallyFailingExecutor;
#[async_trait]
impl IndexExecutor for PartiallyFailingExecutor {
    async fn index(&self, _options: IndexOptions) -> Result<IndexResult, EngineError> {
        Ok(IndexResult {
            files_failed: 1,
            ..IndexResult::default()
        })
    }
}

struct ResultExecutor {
    result: Mutex<IndexResult>,
}

#[async_trait]
impl IndexExecutor for ResultExecutor {
    async fn index(&self, _options: IndexOptions) -> Result<IndexResult, EngineError> {
        Ok(self.result.lock().expect("index result").clone())
    }
}

#[tokio::test]
async fn failed_manual_index_changes_remain_stale_until_full_repair() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = empty_search_engine(&root).await;
    let executor = Arc::new(ResultExecutor {
        result: Mutex::new(IndexResult {
            files_added: 1,
            files_failed: 1,
            ..Default::default()
        }),
    });
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..Default::default()
    };
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("manual index partially fails before watcher activation");
    let failed = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("search after partial failure");
    assert!(failed.items.is_empty());
    assert_eq!(failed.freshness.as_deref(), Some("possibly_stale"));

    *executor.result.lock().expect("index result") = IndexResult {
        files_pending: 1,
        files_failed: 1,
        ..Default::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect_err("retry still fails without rediscovering additions");
    let retried = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("search after retry");
    assert_eq!(retried.freshness.as_deref(), Some("possibly_stale"));

    *executor.result.lock().expect("index result") = IndexResult::default();
    manager
        .refresh_index(options, true)
        .await
        .expect("successful full repair");
    let repaired = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("search after repair");
    assert_eq!(repaired.freshness.as_deref(), Some("fresh"));
    assert!(repaired.indexing.is_none());
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

#[tokio::test]
async fn failed_health_repairs_keep_cli_warnings_until_full_repair() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (endpoint, server) = start_mock_embedding_server().await;
    let engine = mock_remote_search_engine(&root, &endpoint).await;
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        allow_remote: true,
        ..Default::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial reconciliation");
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    let mut info = inspected_info();
    info.status = Some(IndexStats {
        files_scanned: 10,
        files_unchanged: 9,
        files_pending: 1,
        files_failed: 1,
        ..Default::default()
    });
    let epoch = super::super::lock(&runtime.index_status).invalidate();
    let job = manager.job_for_root(&root).map(|job| (job.id, job.state));
    assert!(runtime.record_status(epoch, &info, job));
    executor.fail.store(true, Ordering::Release);
    for _ in 0..2 {
        manager
            .search(&engine, hybrid_search(&root, RefreshPolicy::Background))
            .await
            .expect("background retry");
        runtime.settle_jobs(&manager.inner.scheduler, None).await;
        let failed = manager
            .search_with_watcher(&engine, lexical_search(&root, RefreshPolicy::Off))
            .await
            .expect("search after failed retry");
        assert_eq!(failed.checked_workspace_status(), "possibly_stale");
        assert_eq!(failed.result.freshness.as_deref(), Some("fresh"));
        let indexing = failed
            .result
            .indexing
            .expect("unrepaired health still warns");
        assert_eq!(indexing.state, "failed");
    }
    server.abort();
    executor.fail.store(false, Ordering::Release);
    deliver(
        &manager,
        &sender,
        &root,
        WorkspaceChange::Upsert("unrelated.rs".into()),
    )
    .await;
    let unrelated = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("search after unrelated narrow update");
    assert!(
        unrelated.indexing.is_some(),
        "narrow updates cannot repair known failures"
    );
    manager
        .refresh_index(options, true)
        .await
        .expect("successful full repair");
    let repaired = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("search after repair");
    assert!(repaired.indexing.is_none());
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

#[tokio::test]
async fn watcher_updates_do_not_reuse_previous_ready_completion_counts() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = empty_search_engine(&root).await;
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(1),
    });
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..Default::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial reconciliation");
    jobs.recv().await.expect("initial job");
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    for path in ["added.rs", "modified.rs"] {
        let mut info = inspected_info();
        info.status = Some(IndexStats {
            files_scanned: 10,
            files_unchanged: 10,
            ..Default::default()
        });
        let epoch = super::super::lock(&runtime.index_status).invalidate();
        let job = manager.job_for_root(&root).map(|job| (job.id, job.state));
        assert!(runtime.record_status(epoch, &info, job));
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert(path.into())],
            })
            .await
            .expect("notification");
        manager.flush_watcher(&runtime).await.expect("flush");
        let running = jobs.recv().await.expect("watcher job running");
        let result = manager
            .search(&engine, lexical_search(&root, RefreshPolicy::Off))
            .await
            .expect("search during update");
        let indexing = result.indexing.expect("changed file warning");
        assert_eq!(indexing.state, "running");
        assert_eq!(
            (indexing.completed, indexing.total),
            (None, None),
            "old 10/10 inspection is no longer a valid baseline"
        );
        running.on_progress.expect("progress reporter").report(
            zg_engine::api::index::progress::IndexProgress {
                phase: zg_engine::api::index::progress::IndexProgressPhase::Indexing,
                setup_warning: None,
                files_total: Some(1),
                files_indexed: Some(0),
                files_failed: Some(0),
                detail: None,
                embedding: None,
            },
        );
        let progress = manager
            .search(&engine, lexical_search(&root, RefreshPolicy::Off))
            .await
            .expect("search with progress")
            .indexing
            .expect("progress warning");
        assert_eq!((progress.completed, progress.total), (Some(0), Some(1)));
        executor.release.add_permits(1);
        runtime.settle_jobs(&manager.inner.scheduler, None).await;
    }
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

#[tokio::test]
async fn partial_index_failure_is_not_cached_as_fresh_or_retried_forever() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (manager, _sender) = fixture(Arc::new(PartiallyFailingExecutor));
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        manager.refresh_index(options.clone(), true),
    )
    .await
    .expect("bounded failure")
    .expect_err("not fresh");
    assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
    assert!(
        !manager
            .runtime(root, &options)
            .expect("runtime")
            .is_reconciled()
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn cancelled_wait_releases_refresh_coordination_without_losing_the_job_proof() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root),
        ..IndexOptions::default()
    };
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    jobs.recv().await.expect("first refresh");
    first.abort();
    assert!(first.await.expect_err("cancelled").is_cancelled());
    executor.release.add_permits(1);
    assert!(
        !manager
            .refresh_index(options, true)
            .await
            .expect("finish existing work")
    );
    assert!(jobs.try_recv().is_err());
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn native_watcher_clean_refreshes_reuse_the_initial_reconciliation() {
    use zg_engine::api::index::options::EmbeddingModelSpec;
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = Arc::new(zg_engine::ZvecGrep::new());
    let manager = WorkspaceRuntimeManager::native(engine.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        embedding: Some(EmbeddingModelSpec {
            reference: "qwen/text-embedding-v4".into(),
            revision: None,
            cache_dir: None,
            endpoint: None,
            device: zg_engine::api::index::options::Device::Cpu,
        }),
        endpoint: Some("http://127.0.0.1:1/empty-index".into()),
        api_key: Some("fixture-key".into()),
        allow_remote: true,
        ..IndexOptions::default()
    };
    manager
        .submit_index(options.clone(), true)
        .await
        .expect("empty index");
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial watcher reconciliation");
    let id = manager.job_for_root(&root).expect("initial job").id;
    for wait in [true, false, true] {
        assert!(
            !manager
                .refresh_index(options.clone(), wait)
                .await
                .expect("unchanged workspace")
        );
        assert_eq!(manager.job_for_root(&root).expect("same job").id, id);
    }
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

#[tokio::test]
async fn rejected_watcher_batches_require_full_repair_after_queue_pressure_ends() {
    let workspace = tempdir().expect("workspace");
    let other = tempdir().expect("other workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(1),
    });
    let (sender, receiver) = mpsc::channel(8);
    let manager = WorkspaceRuntimeManager::new(
        executor.clone(),
        Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        }),
        SchedulerConfig {
            concurrency: 1,
            queue_capacity: 0,
        },
    );
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial refresh");
    jobs.recv().await.expect("initial scan");
    let blocker = manager
        .inner
        .scheduler
        .submit(
            other.path().to_path_buf(),
            IndexOptions::default(),
            JobReason::Manual,
        )
        .expect("other writer");
    jobs.recv().await.expect("other writer running");
    deliver(
        &manager,
        &sender,
        &root,
        WorkspaceChange::Upsert("lost.rs".into()),
    )
    .await;
    assert!(
        !manager
            .runtime(root, &options)
            .expect("runtime")
            .is_reconciled()
    );
    executor.release.add_permits(1);
    manager
        .inner
        .scheduler
        .wait(blocker.job.id)
        .await
        .expect("other writer finishes");
    executor.release.add_permits(1);
    assert!(
        manager
            .refresh_index(options, true)
            .await
            .expect("repair rejected change")
    );
    assert_eq!(
        jobs.recv().await.expect("repair job").changes,
        [IndexChange::Rescan]
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn background_refresh_accounts_for_late_watcher_notifications() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(1),
    });
    let (manager, sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(root.clone()),
        ..IndexOptions::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial reconciliation");
    jobs.recv().await.expect("initial job");
    assert!(
        !manager
            .refresh_index(options.clone(), false)
            .await
            .expect("idle without events")
    );

    // Native backends can deliver another notification after a fresh query returns.
    sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("fresh.txt".into())],
        })
        .await
        .expect("late notification");
    let runtime = manager.runtime(root, &options).expect("runtime");
    manager
        .flush_watcher(&runtime)
        .await
        .expect("notification delivered");
    let incremental = jobs.recv().await.expect("watcher job started");
    assert_eq!(
        incremental.changes,
        [IndexChange::Upsert("fresh.txt".into())]
    );
    let scheduled = tokio::time::timeout(
        Duration::from_secs(1),
        manager.refresh_index(options.clone(), false),
    )
    .await
    .expect("background does not wait for watcher job")
    .expect("background status");
    assert!(scheduled, "the late watcher job is still running");

    executor.release.add_permits(1);
    assert!(
        !manager
            .refresh_index(options.clone(), true)
            .await
            .expect("drain existing update")
    );
    assert!(
        !manager
            .refresh_index(options, false)
            .await
            .expect("idle again")
    );
    assert!(
        jobs.try_recv().is_err(),
        "no unnecessary full reconciliation"
    );
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn concurrent_waiters_receive_progress_before_shared_refresh_finishes() {
    use zg_engine::api::index::progress::{
        IndexProgress, IndexProgressPhase, IndexProgressReporter,
    };
    let workspace = tempdir().expect("workspace");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture(executor.clone());
    let options = IndexOptions {
        root: Some(workspace.path().to_path_buf()),
        ..IndexOptions::default()
    };
    let first = tokio::spawn({
        let manager = manager.clone();
        let options = options.clone();
        async move { manager.refresh_index(options, true).await }
    });
    let running = jobs.recv().await.expect("shared job");
    let (progress, mut received) = mpsc::unbounded_channel();
    let second = tokio::spawn({
        let manager = manager.clone();
        async move {
            manager
                .refresh_index(
                    IndexOptions {
                        on_progress: Some(IndexProgressReporter::new(move |event| {
                            let _ = progress.send(event);
                        })),
                        ..options
                    },
                    true,
                )
                .await
        }
    });
    running
        .on_progress
        .expect("scheduler reporter")
        .report(IndexProgress {
            phase: IndexProgressPhase::Indexing,
            setup_warning: None,
            files_total: Some(7),
            files_indexed: Some(2),
            files_failed: Some(0),
            detail: None,
            embedding: None,
        });
    let event = tokio::time::timeout(Duration::from_secs(2), received.recv())
        .await
        .expect("second waiter receives live progress")
        .expect("event");
    assert_eq!(event.files_total, Some(7));
    assert!(!first.is_finished());
    assert!(!second.is_finished());
    executor.release.add_permits(1);
    first.await.expect("first task").expect("first refresh");
    second.await.expect("second task").expect("second refresh");
    assert!(jobs.try_recv().is_err());
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn waiting_image_search_and_consent_use_the_rebuilt_collections() {
    use zg_engine::api::context::options::CollectionKind;

    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = empty_search_engine(&root).await;
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (manager, _sender) = fixture(executor.clone());
    let rebuild = IndexOptions {
        root: Some(root.clone()),
        rebuild: true,
        embedding: Some(EmbeddingModelSpec {
            reference: "local/embeddinggemma-2".into(),
            revision: None,
            cache_dir: None,
            endpoint: None,
            device: Device::Cpu,
        }),
        ..IndexOptions::default()
    };
    manager
        .submit_index(rebuild.clone(), false)
        .await
        .expect("submit rebuild");
    jobs.recv().await.expect("rebuild running");
    let request = ContextOptions {
        root: Some(root),
        query: Some("orchard".into()),
        target_kinds: vec![CollectionKind::Image],
        refresh: Some(RefreshPolicy::Wait),
        ..ContextOptions::default()
    };

    // The scheduler knows about the rebuild before it takes the workspace lock.
    let busy = manager
        .query_authorizations(ContextOptions {
            lock_timeout_ms: Some(0),
            ..request.clone()
        })
        .await
        .expect_err("consent waits for the scheduled job");
    assert_eq!(busy.code(), EngineError::RESOURCE_BUSY);
    let mut search = std::pin::pin!(manager.search(&engine, request.clone()));
    let mut consent = std::pin::pin!(manager.query_authorizations(request));
    assert!(futures::poll!(&mut search).is_pending());
    assert!(futures::poll!(&mut consent).is_pending());

    engine
        .index(rebuild)
        .await
        .expect("publish empty multimodal index");
    executor.release.add_permits(8);
    assert!(consent.await.expect("local consent").is_empty());
    assert!(search.await.expect("valid image target").items.is_empty());
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

#[tokio::test]
async fn public_wait_reuses_reconciliation_without_engine_rescan() {
    use zg_engine::api::context::options::RefreshPolicy;
    use zg_transport_mcp::IndexOperationProvider;
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (endpoint, server) = start_mock_embedding_server().await;
    let engine = mock_remote_search_engine(&root, &endpoint).await;
    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender) = fixture(executor.clone());
    let mut request = hybrid_search(&root, RefreshPolicy::Wait);
    request.query = Some("probe".into());
    manager
        .search(&engine, request.clone())
        .await
        .expect("initial reconciliation");
    // Keep the controlled watcher quiet. Resident Wait covers delivered events,
    // so an unreported file must not trigger another engine disk scan/index job.
    std::fs::write(root.join("probe.txt"), "probe").expect("scan probe");
    for _ in 0..2 {
        let reply = manager
            .search(&engine, request.clone())
            .await
            .expect("reuse daemon proof");
        assert_eq!(reply.freshness.as_deref(), Some("fresh"));
        assert!(
            reply.items.is_empty(),
            "resident Wait reuses watcher proof without disk rescan"
        );
    }
    assert_eq!(executor.calls.lock().expect("calls").len(), 1);
    // Direct Wait scans disk and deterministically indexes the unreported probe.txt via the mock server (§5.3).
    let direct = engine
        .context(request)
        .await
        .expect("direct Wait deterministically refreshes probe.txt");
    assert_eq!(direct.items.len(), 1, "direct Wait refreshed probe.txt");
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
    server.abort();
}

#[tokio::test]
async fn t25_daemon_pure_fts_on_remote_workspace_runs_offline_and_rejects_explicit_refresh() {
    use zg_engine::api::index::options::EmbeddingModelSpec;
    use zg_transport_mcp::IndexOperationProvider;

    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = zg_engine::ZvecGrep::new();
    engine
        .index(IndexOptions {
            root: Some(root.clone()),
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: zg_engine::api::index::options::Device::Cpu,
            }),
            endpoint: Some("http://127.0.0.1:1/empty-index".into()),
            api_key: Some("fixture-key".into()),
            allow_remote: true,
            ..IndexOptions::default()
        })
        .await
        .expect("remote empty index");
    // Add a dirty file that would trigger a remote refresh if pure FTS did not enforce offline.
    std::fs::write(root.join("dirty.txt"), "dirty content").expect("dirty file");

    let executor = Arc::new(RecordingExecutor::default());
    let (manager, _sender) = fixture(executor.clone());

    // 1. Default pure FTS (omitted refresh, default auto_update=true) -> RefreshPolicy::Off, zero refresh calls!
    let default_fts = zg_engine::api::context::ContextOptions {
        root: Some(root.clone()),
        routes: vec![ContextRoute {
            mode: ContextRouteMode::Fts,
            query: "dirty".into(),
        }],
        ..Default::default()
    };
    let reply = manager
        .search(&engine, default_fts)
        .await
        .expect("default pure FTS succeeds offline");
    assert_eq!(reply.background_refresh.as_deref(), Some("off"));
    assert!(
        executor.calls.lock().expect("calls").is_empty(),
        "pure FTS must not schedule any refresh on a remote workspace"
    );

    // 2. Explicit Wait / Background on remote pure FTS -> INVALID_ARGUMENT EVEN WITH allow_remote=true (S01 / T25)!
    for conflicting in [RefreshPolicy::Wait, RefreshPolicy::Background] {
        for allow_remote in [false, true] {
            let err = manager
                .search(
                    &engine,
                    zg_engine::api::context::ContextOptions {
                        root: Some(root.clone()),
                        routes: vec![ContextRoute {
                            mode: ContextRouteMode::Fts,
                            query: "dirty".into(),
                        }],
                        refresh: Some(conflicting),
                        allow_remote,
                        ..Default::default()
                    },
                )
                .await
                .expect_err("explicit refresh conflicts with pure-FTS offline mode");
            assert_eq!(err.code(), EngineError::INVALID_ARGUMENT);
        }
    }
    assert!(executor.calls.lock().expect("calls").is_empty());

    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

struct BufferedWatcher {
    session: ManualWatchSession,
    registration_failed: AtomicBool,
    fail_flush: AtomicBool,
    sender: mpsc::Sender<WorkspaceChangeBatch>,
    pending: AtomicBool,
    flushed: mpsc::UnboundedSender<()>,
}

#[async_trait]
impl WorkspaceWatchSessionPort for BufferedWatcher {
    fn registration_intact(&self) -> bool {
        !self.registration_failed.load(Ordering::Acquire)
    }

    async fn next_changes(&self, control: &TaskControl) -> Result<WorkspaceChangeBatch, HostError> {
        self.session.next_changes(control).await
    }

    async fn flush(&self) -> Result<(), HostError> {
        if self.fail_flush.load(Ordering::Acquire) {
            // Native flush can publish a rescan before returning the registration error.
            self.sender
                .send(WorkspaceChangeBatch {
                    changes: vec![WorkspaceChange::Rescan],
                })
                .await
                .expect("initial rescan");
            drop(
                self.sender
                    .reserve_many(self.sender.max_capacity())
                    .await
                    .expect("rescan drained"),
            );
            self.registration_failed.store(true, Ordering::Release);
            return Err(HostError::storage_failure(
                "watcher",
                "registration refresh failed",
            ));
        }
        Ok(())
    }

    async fn flush_pending(&self) -> Result<(), HostError> {
        if self.pending.swap(false, Ordering::AcqRel) {
            self.sender
                .send(WorkspaceChangeBatch {
                    changes: vec![WorkspaceChange::Upsert("during-index.txt".into())],
                })
                .await
                .expect("buffered event");
        }
        let _ = self.flushed.send(());
        Ok(())
    }

    async fn close(&self) -> Result<(), HostError> {
        self.session.close().await
    }
}

struct BufferedWatcherFactory(Mutex<Arc<BufferedWatcher>>);

#[async_trait]
impl WorkspaceWatcherFactoryPort for BufferedWatcherFactory {
    async fn watch(
        &self,
        _request: &WatchRequest,
        _control: &TaskControl,
    ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
        Ok(self.0.lock().expect("next session").clone())
    }
}

fn buffered_watcher() -> (Arc<BufferedWatcher>, mpsc::UnboundedReceiver<()>) {
    let (sender, receiver) = mpsc::channel(8);
    let (flushed, barriers) = mpsc::unbounded_channel();
    let watcher = Arc::new(BufferedWatcher {
        registration_failed: AtomicBool::new(false),
        fail_flush: AtomicBool::new(false),
        session: ManualWatchSession {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            closes: Arc::new(AtomicUsize::new(0)),
        },
        sender,
        pending: AtomicBool::new(false),
        flushed,
    });
    (watcher, barriers)
}

#[tokio::test]
async fn scan_repair_keeps_a_repeated_observation_during_registration() {
    #[derive(Default)]
    struct PausedFactory {
        registering: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    #[async_trait]
    impl WorkspaceWatcherFactoryPort for PausedFactory {
        async fn watch(
            &self,
            _request: &WatchRequest,
            _control: &TaskControl,
        ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
            self.registering.notify_one();
            self.resume.notified().await;
            Ok(buffered_watcher().0)
        }
    }

    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let factory = Arc::new(PausedFactory::default());
    let manager = WorkspaceRuntimeManager::new(
        Arc::new(RecordingExecutor::default()),
        factory.clone(),
        SchedulerConfig::default(),
    );
    let runtime = manager
        .runtime(root, &IndexOptions::default())
        .expect("runtime");
    let register = |observed: WatchSelection| async {
        let (result, ()) = tokio::join!(manager.ensure_watching(Arc::clone(&runtime)), async {
            factory.registering.notified().await;
            runtime.observe_scan_for_refresh(observed);
            factory.resume.notify_one();
        });
        result.expect("register watcher");
    };
    let a = WatchSelection::default();
    let hidden = super::super::ScanRulesUpdate {
        include_hidden: Some(true),
        ..Default::default()
    }
    .apply(&a.scan)
    .expect("changed rules");
    register(a.clone()).await;
    for b in [
        WatchSelection {
            scan: Arc::new(hidden),
            ..a.clone()
        },
        WatchSelection {
            images_enabled: true,
            ..a.clone()
        },
    ] {
        // Both searches see B, but the factory read A between the searches.
        runtime.observe_scan_for_refresh(b.clone());
        register(b.clone()).await;
        assert_eq!(
            super::super::lock(&runtime.freshness).pending_scan.as_ref(),
            Some(&b)
        );
        // A subsequent registration covers the latest observation.
        register(a.clone()).await;
        assert!(
            super::super::lock(&runtime.freshness)
                .pending_scan
                .is_none()
        );
    }
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn first_flush_failure_keeps_the_only_session_for_native_recovery() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (initial, _) = buffered_watcher();
    initial.fail_flush.store(true, Ordering::Release);
    let executor = Arc::new(RecordingExecutor::default());
    let manager = WorkspaceRuntimeManager::new(
        executor.clone(),
        Arc::new(BufferedWatcherFactory(initial.clone().into())),
        SchedulerConfig::default(),
    );
    let runtime = manager
        .runtime(root.clone(), &IndexOptions::default())
        .expect("runtime");
    assert!(manager.ensure_watching(Arc::clone(&runtime)).await.is_err());
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert_eq!(initial.session.closes.load(Ordering::Acquire), 0);
    // The native backend retries independently and emits a rescan upon recovery.
    initial.fail_flush.store(false, Ordering::Release);
    deliver(&manager, &initial.sender, &root, WorkspaceChange::Rescan).await;
    assert_eq!(executor.calls.lock().expect("jobs").len(), 2);
    assert!(
        !runtime.is_reconciled(),
        "a registration gap invalidates coverage"
    );
    manager.shutdown_all().await.expect("shutdown");
    assert_eq!(initial.session.closes.load(Ordering::Acquire), 1);
}

#[tokio::test]
async fn scan_repair_keeps_the_old_session_when_the_first_flush_fails() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (initial, _) = buffered_watcher();
    let factory = Arc::new(BufferedWatcherFactory(initial.clone().into()));
    let executor = Arc::new(RecordingExecutor::default());
    let manager = WorkspaceRuntimeManager::new(
        executor.clone(),
        factory.clone(),
        SchedulerConfig::default(),
    );
    let runtime = manager
        .runtime(root.clone(), &IndexOptions::default())
        .expect("runtime");
    manager
        .ensure_watching(Arc::clone(&runtime))
        .await
        .expect("warm watcher");
    simulate_previous_scan_rules(&runtime);
    runtime.observe_scan_for_refresh(WatchSelection::default());
    let (failed, _) = buffered_watcher();
    failed.fail_flush.store(true, Ordering::Release);
    *factory.0.lock().expect("next session") = failed.clone();
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        manager.ensure_watching(Arc::clone(&runtime)),
    )
    .await
    .expect("drain during flush");
    assert!(result.is_err());
    runtime.settle_jobs(&manager.inner.scheduler, None).await;
    assert_eq!(initial.session.closes.load(Ordering::Acquire), 0);
    assert_eq!(failed.session.closes.load(Ordering::Acquire), 1);
    assert!(!runtime.is_reconciled());
    *factory.0.lock().expect("next session") = buffered_watcher().0;
    deliver(
        &manager,
        &initial.sender,
        &root,
        WorkspaceChange::Upsert("still-watched.txt".into()),
    )
    .await;
    assert_eq!(
        executor.calls.lock().expect("jobs").len(),
        2,
        "initial rescan and old watcher's upsert"
    );
    manager
        .ensure_watching(Arc::clone(&runtime))
        .await
        .expect("retry");
    assert_eq!(initial.session.closes.load(Ordering::Acquire), 1);
    manager.shutdown_all().await.expect("shutdown");
}

#[tokio::test]
async fn scan_repair_retries_a_degraded_registration_without_losing_the_old_session() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (endpoint, server) = start_mock_embedding_server().await;
    let engine = mock_remote_search_engine(&root, &endpoint).await;
    let (initial, _) = buffered_watcher();
    let factory = Arc::new(BufferedWatcherFactory(initial.clone().into()));
    let manager = WorkspaceRuntimeManager::new(
        Arc::new(RecordingExecutor::default()),
        factory.clone(),
        SchedulerConfig::default(),
    );
    let search = |policy| manager.search_with_watcher(&engine, hybrid_search(&root, policy));
    search(RefreshPolicy::Wait).await.expect("warm watcher");
    let runtime = manager
        .existing_activity(Some(&root))
        .expect("lookup")
        .expect("runtime");
    simulate_previous_scan_rules(&runtime);

    // Native initialization can return a session while registration is retrying.
    let (degraded, _) = buffered_watcher();
    degraded.registration_failed.store(true, Ordering::Release);
    *factory.0.lock().expect("next session") = degraded.clone();
    assert!(search(RefreshPolicy::Wait).await.is_err());
    assert_eq!(initial.session.closes.load(Ordering::Acquire), 0);
    assert_eq!(degraded.session.closes.load(Ordering::Acquire), 1);
    let (replacement, _) = buffered_watcher();
    *factory.0.lock().expect("next session") = replacement.clone();
    let repaired = search(RefreshPolicy::Wait).await.expect("retry");
    assert_eq!(repaired.checked_workspace_status(), "fresh");
    assert_eq!(initial.session.closes.load(Ordering::Acquire), 1);

    // A gap after installation also invalidates the session, even with matching rules.
    replacement
        .registration_failed
        .store(true, Ordering::Release);
    *factory.0.lock().expect("next session") = buffered_watcher().0;
    let checked = search(RefreshPolicy::Off).await.expect("read only");
    assert_eq!(checked.checked_workspace_status(), "possibly_stale");
    let retried = search(RefreshPolicy::Wait)
        .await
        .expect("recover registration");
    assert_eq!(retried.checked_workspace_status(), "fresh");
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
    server.abort();
}

#[tokio::test]
async fn checked_search_requires_uninterrupted_watcher_registration() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (endpoint, server) = start_mock_embedding_server().await;
    let engine = mock_remote_search_engine(&root, &endpoint).await;
    let (watcher, _barriers) = buffered_watcher();
    let manager = WorkspaceRuntimeManager::new(
        Arc::new(RecordingExecutor::default()),
        Arc::new(BufferedWatcherFactory(watcher.clone().into())),
        SchedulerConfig::default(),
    );
    let warm = manager
        .search_with_watcher(&engine, hybrid_search(&root, RefreshPolicy::Wait))
        .await
        .expect("reconciled watcher");
    assert_eq!(warm.checked_workspace_status(), "fresh");
    watcher.registration_failed.store(true, Ordering::Release);
    deliver(&manager, &watcher.sender, &root, WorkspaceChange::Rescan).await;
    std::fs::write(root.join("unobserved.txt"), "needle").expect("unobserved addition");
    let checked = manager
        .search_with_watcher(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("checked CLI search");
    assert!(checked.result.items.is_empty());
    assert_eq!(checked.checked_workspace_status(), "possibly_stale");
    let mcp = manager
        .search(&engine, lexical_search(&root, RefreshPolicy::Off))
        .await
        .expect("MCP search");
    assert_eq!(mcp.freshness.as_deref(), Some("fresh"));
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
    server.abort();
}

#[tokio::test]
async fn waited_rebuild_drains_buffered_workspace_changes_before_returning() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let engine = empty_search_engine(&root).await;
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(0),
    });
    let (watcher, _barriers) = buffered_watcher();
    let manager = WorkspaceRuntimeManager::new(
        executor.clone(),
        Arc::new(BufferedWatcherFactory(watcher.clone().into())),
        SchedulerConfig::default(),
    );
    let options = IndexOptions {
        root: Some(root.clone()),
        rebuild: true,
        ..IndexOptions::default()
    };
    let runtime = manager.runtime(root.clone(), &options).expect("runtime");
    manager
        .ensure_watching(Arc::clone(&runtime))
        .await
        .expect("watcher");
    let mut rebuild = tokio::spawn({
        let manager = manager.clone();
        async move { manager.submit_index(options, true).await }
    });
    assert!(jobs.recv().await.expect("manual job").rebuild);
    watcher.pending.store(true, Ordering::Release);
    executor.release.add_permits(1);

    tokio::select! {
        job = jobs.recv() => assert_eq!(
            job.expect("watch job").changes,
            [IndexChange::Upsert("during-index.txt".into())]
        ),
        _ = &mut rebuild => panic!("rebuild returned with a buffered workspace change"),
    }
    assert!(!rebuild.is_finished());
    executor.release.add_permits(1);
    rebuild.await.expect("wait task").expect("rebuilt");
    let snapshot = manager.runtime_snapshot(&root);
    assert_eq!(snapshot.indexed_revision, snapshot.dirty_revision);
    let info = manager
        .info(
            &engine,
            InfoOptions {
                root: Some(root),
                include_status: true,
                include_counts: false,
            },
        )
        .await
        .expect("immediate status");
    assert_eq!(
        info.index_status(),
        zg_engine::api::info::result::IndexStatus::Ready
    );
    manager.shutdown_all().await.expect("shutdown");
    engine.close();
}

#[tokio::test]
async fn waiting_for_existing_job_flushes_events_buffered_during_that_job() {
    let workspace = tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("root");
    let (started, mut jobs) = mpsc::unbounded_channel();
    let executor = Arc::new(GatedExecutor {
        started,
        release: tokio::sync::Semaphore::new(1),
    });
    let (watcher, mut barriers) = buffered_watcher();
    let manager = WorkspaceRuntimeManager::new(
        executor.clone(),
        Arc::new(BufferedWatcherFactory(watcher.clone().into())),
        SchedulerConfig::default(),
    );
    let options = IndexOptions {
        root: Some(root.clone()),
        ..Default::default()
    };
    manager
        .refresh_index(options.clone(), true)
        .await
        .expect("initial reconcile");
    jobs.recv().await.expect("initial job");
    watcher
        .sender
        .send(WorkspaceChangeBatch {
            changes: vec![WorkspaceChange::Upsert("before-index.txt".into())],
        })
        .await
        .expect("first event");
    jobs.recv().await.expect("existing job");
    while barriers.try_recv().is_ok() {}
    let waiting = tokio::spawn({
        let manager = manager.clone();
        async move { manager.refresh_index(options, true).await }
    });
    barriers.recv().await.expect("pre-wait flush");
    watcher.pending.store(true, Ordering::Release);
    executor.release.add_permits(1);
    let followup = tokio::time::timeout(Duration::from_secs(2), jobs.recv())
        .await
        .expect("post-wait flush schedules buffered event")
        .expect("followup");
    assert_eq!(
        followup.changes,
        [IndexChange::Upsert("during-index.txt".into())]
    );
    assert!(!waiting.is_finished());
    executor.release.add_permits(1);
    waiting.await.expect("wait task").expect("fresh");
    assert!(!watcher.pending.load(Ordering::Acquire));
    manager.shutdown_all().await.expect("shutdown");
}
