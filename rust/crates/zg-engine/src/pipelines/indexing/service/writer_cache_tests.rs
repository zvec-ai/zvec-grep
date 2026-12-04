use super::{tests::empty_index_options, *};
use crate::api::context::{
    ContextOptions,
    options::{ContextRoute, ContextRouteMode, RefreshPolicy},
};
use std::{
    fs,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use tempfile::tempdir;

async fn ready(root: &Path) -> (WorkspaceIndexService, ModelRuntimeManager, IndexOptions) {
    let service = WorkspaceIndexService::new();
    service.writers.enable_cache().expect("cache");
    let models = ModelRuntimeManager::new();
    let options = empty_index_options(root);
    fs::write(root.join("source.txt"), "orchard initial").expect("source");
    service
        .index(&models, options.clone())
        .await
        .expect("build");
    fs::write(root.join("source.txt"), "orchard cached").expect("edit");
    service
        .index(&models, options.clone())
        .await
        .expect("incremental");
    (service, models, options)
}

fn layout(root: &Path) -> WorkspaceLayout {
    WorkspaceLayout::new(root).expect("layout")
}

#[tokio::test]
async fn changed_passes_reuse_storage_through_info_and_fresh_queries() {
    let directory = tempdir().expect("workspace");
    let root = directory.path();
    let (service, models, options) = ready(root).await;
    let lease = service
        .writers
        .borrow(layout(root).storage_dir())
        .expect("idle writer");
    let original = Arc::as_ptr(&lease.session.storage);
    assert!(lease.session.is_idle());
    drop(lease);
    let info = service
        .info(InfoOptions {
            root: Some(root.into()),
            include_status: true,
            include_counts: true,
        })
        .await
        .expect("status through writer");
    assert!(info.indexed);
    let query = ContextOptions {
        root: Some(root.into()),
        refresh: Some(RefreshPolicy::Wait),
        inspect_index_status: true,
        routes: vec![ContextRoute {
            mode: ContextRouteMode::Fts,
            query: "orchard".into(),
        }],
        ..ContextOptions::default()
    };
    let result =
        crate::pipelines::indexed_search::service::context(&service, &models, &query, None, None)
            .await
            .expect("fresh idle query");
    assert!(
        result.indexing.is_none(),
        "idle writer must not report running"
    );
    assert_eq!(
        service
            .index(&models, options.clone())
            .await
            .expect("no-op")
            .files_unchanged,
        1
    );
    fs::write(root.join("source.txt"), "orchard renewed marker").expect("edit");
    service.index(&models, options).await.expect("reuse");
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 2);
    let lease = service
        .writers
        .borrow(layout(root).storage_dir())
        .expect("cached again");
    assert_eq!(Arc::as_ptr(&lease.session.storage), original);
    assert!(
        !lease
            .session
            .storage
            .search_fts("renewed", 5, None)
            .expect("new text")
            .is_empty()
    );
    drop(lease);
    service.writers.close();
    models.close();
}

#[tokio::test]
async fn idle_reader_finishes_before_the_next_mutation() {
    let directory = tempdir().expect("workspace");
    let (service, models, options) = ready(directory.path()).await;
    let lease = service
        .writers
        .borrow(layout(directory.path()).storage_dir())
        .expect("reader");
    fs::write(directory.path().join("source.txt"), "orchard replacement").expect("edit");
    let pending = tokio::spawn({
        let service = service.clone();
        let models = models.clone();
        async move { service.index(&models, options).await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while service
            .writers
            .borrow(layout(directory.path()).storage_dir())
            .is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("old writer stops admitting readers");
    assert!(!pending.is_finished());
    assert!(
        lease
            .session
            .storage
            .search_fts("replacement", 5, None)
            .expect("old snapshot")
            .is_empty()
    );
    drop(lease);
    tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .expect("reader drains")
        .expect("task")
        .expect("index");
    service.writers.close();
    models.close();
}

#[tokio::test]
async fn cancellation_while_draining_releases_ownership_after_the_reader() {
    let directory = tempdir().expect("workspace");
    let root = directory.path();
    let (service, models, mut options) = ready(root).await;
    let lease = service
        .writers
        .borrow(layout(root).storage_dir())
        .expect("reader");
    let signal = CancellationToken::new();
    options.signal = Some(signal.clone());
    let pending = tokio::spawn({
        let service = service.clone();
        let models = models.clone();
        async move { service.index(&models, options).await }
    });
    tokio::task::yield_now().await;
    signal.cancel();
    let error = pending.await.expect("task").expect_err("cancelled");
    assert_eq!(error.code(), EngineError::CANCELLED);
    drop(lease);
    let _lock = LockWait::new(None, Some(1000))
        .expect("budget")
        .acquire(root, &layout(root), LockMode::Exclusive, "after cancel")
        .await
        .expect("released");
    service.writers.close();
    models.close();
}

#[tokio::test]
async fn failure_rebuild_and_drop_retire_cached_handles() {
    let directory = tempdir().expect("workspace");
    let root = directory.path();
    let (mut service, models, mut options) = ready(root).await;
    service.fail_index_completion = true;
    fs::write(root.join("source.txt"), "orchard failed pass").expect("edit");
    assert!(service.index(&models, options.clone()).await.is_err());
    assert!(service.writers.borrow(layout(root).storage_dir()).is_none());
    service.fail_index_completion = false;
    service
        .index(&models, options.clone())
        .await
        .expect("retry");
    options.rebuild = true;
    service
        .index(&models, options.clone())
        .await
        .expect("rebuild closes before rename");
    options.rebuild = false;
    fs::write(root.join("source.txt"), "orchard after rebuild").expect("edit");
    service.index(&models, options).await.expect("cached again");
    assert!(
        service
            .drop_index(&InfoOptions {
                root: Some(root.into()),
                ..InfoOptions::default()
            })
            .await
            .expect("drop")
            .removed
    );
    assert!(!layout(root).has_manifest().expect("manifest absent"));
    service.writers.close();
    models.close();
}

#[tokio::test]
async fn production_read_and_write_admission_drain_another_process() {
    const ROOT: &str = "ZG_TEST_IDLE_WRITER_ROOT";
    const MODE: &str = "ZG_TEST_IDLE_WRITER_MODE";
    const TEST: &str = "pipelines::indexing::service::writer_cache_tests::production_read_and_write_admission_drain_another_process";
    if let Some(root) = std::env::var_os(ROOT) {
        let root = Path::new(&root);
        let layout = layout(root);
        let mode = std::env::var(MODE).expect("mode");
        if mode == "preflight" {
            LockWait::new(None, Some(1500))
                .expect("budget")
                .wait_for_writers(&layout)
                .await
                .expect("idle writer yields to query authorization");
            return;
        }
        let mode = if mode == "read" {
            LockMode::Shared
        } else {
            LockMode::Exclusive
        };
        let _lock = LockWait::new(None, Some(1500))
            .expect("budget")
            .acquire(root, &layout, mode, "foreign request")
            .await
            .expect("cache yields");
        let workspace = read_workspace_manifest(root, &layout)
            .expect("manifest")
            .expect("published");
        let descriptor = workspace.index().descriptor().expect("descriptor");
        let options = if mode == LockMode::Shared {
            WorkspaceIndexStorageOptions::ReadOnly {
                storage_path: layout.index_dir().into(),
                graph_enabled: false,
            }
        } else {
            WorkspaceIndexStorageOptions::ReadWrite {
                storage_path: layout.index_dir().into(),
                graph_enabled: false,
                indexes: descriptor.content_indexes(),
                fts: descriptor.fts(),
            }
        };
        let storage = IndexStore::open(options).expect("native handles released");
        assert!(
            !storage
                .search_fts("orchard", 5, None)
                .expect("published data")
                .is_empty()
        );
        storage.close().expect("close");
        return;
    }
    let directory = tempdir().expect("workspace");
    let (service, models, options) = ready(directory.path()).await;
    for mode in ["read", "write", "preflight"] {
        fs::write(
            directory.path().join("source.txt"),
            format!("orchard request {mode}"),
        )
        .expect("edit");
        service
            .index(&models, options.clone())
            .await
            .expect("retain");
        let started = Instant::now();
        let child = std::process::Command::new(std::env::current_exe().expect("executable"))
            .args(["--exact", TEST, "--nocapture"])
            .env(ROOT, directory.path())
            .env(MODE, mode)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("child");
        let output = tokio::task::spawn_blocking(move || child.wait_with_output())
            .await
            .expect("waiter")
            .expect("child output");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(
            service
                .writers
                .borrow(layout(directory.path()).storage_dir())
                .is_none()
        );
    }
    service.writers.close();
    models.close();
}

#[tokio::test]
async fn expiry_and_shutdown_stop_new_leases_without_closing_active_readers() {
    let directory = tempdir().expect("workspace");
    let root = directory.path();
    let (service, models, options) = ready(root).await;
    let lease = service
        .writers
        .borrow(layout(root).storage_dir())
        .expect("reader");
    service.writers.expire_idle();
    assert!(service.writers.borrow(layout(root).storage_dir()).is_none());
    assert!(
        !lease
            .session
            .storage
            .search_fts("orchard", 5, None)
            .expect("reader survives expiry")
            .is_empty()
    );
    drop(lease);
    fs::write(root.join("source.txt"), "orchard cached again").expect("edit");
    service.index(&models, options).await.expect("cache again");
    let lease = service
        .writers
        .borrow(layout(root).storage_dir())
        .expect("reader");
    service.writers.close();
    assert!(service.writers.borrow(layout(root).storage_dir()).is_none());
    assert!(
        !lease
            .session
            .storage
            .search_fts("orchard", 5, None)
            .expect("reader survives shutdown")
            .is_empty()
    );
    drop(lease);
    let _lock = LockWait::new(None, Some(1000))
        .expect("budget")
        .acquire(root, &layout(root), LockMode::Exclusive, "after shutdown")
        .await
        .expect("released");
    models.close();
}

#[tokio::test]
async fn capacity_evicts_the_oldest_idle_writer() {
    let directory = tempdir().expect("workspace");
    let service = WorkspaceIndexService::new();
    service.writers.enable_cache().expect("cache");
    let models = ModelRuntimeManager::new();
    let mut roots = Vec::new();
    let mut reader = None;
    for i in 0..5 {
        let root = directory.path().join(i.to_string());
        fs::create_dir(&root).expect("project");
        let options = empty_index_options(&root);
        fs::write(root.join("source.txt"), "orchard initial").expect("source");
        service
            .index(&models, options.clone())
            .await
            .expect("build");
        fs::write(root.join("source.txt"), "orchard changed").expect("edit");
        service.index(&models, options).await.expect("cache");
        if i == 0 {
            reader = service.writers.borrow(layout(&root).storage_dir());
        }
        roots.push(root);
    }
    assert!(
        service
            .writers
            .borrow(layout(&roots[0]).storage_dir())
            .is_none()
    );
    for root in &roots[1..] {
        assert!(service.writers.borrow(layout(root).storage_dir()).is_some());
    }
    assert!(
        !reader
            .as_ref()
            .expect("active reader")
            .session
            .storage
            .search_fts("orchard", 5, None)
            .expect("evicted reader survives")
            .is_empty()
    );
    drop(reader);
    let _lock = LockWait::new(None, Some(1000))
        .expect("budget")
        .acquire(
            &roots[0],
            &layout(&roots[0]),
            LockMode::Exclusive,
            "evicted project",
        )
        .await
        .expect("released");
    service.writers.close();
    models.close();
}

#[tokio::test]
async fn graph_and_vector_queries_survive_reuse_and_setting_changes() {
    let directory = tempdir().expect("workspace");
    let root = directory.path();
    let service = WorkspaceIndexService::new();
    service.writers.enable_cache().expect("cache");
    let models = ModelRuntimeManager::new();
    let mut options = empty_index_options(root);
    options.graph_indexing = Some(true);
    let source = root.join("source.rs");
    fs::write(
        &source,
        "fn orchard_seed() {}\nfn orchard_tree() { orchard_seed(); }\n",
    )
    .expect("source");
    service
        .index(&models, options.clone())
        .await
        .expect("build graph");
    fs::write(
        &source,
        "// updated orchard\nfn orchard_seed() {}\nfn orchard_tree() { orchard_seed(); }\n",
    )
    .expect("edit");
    service
        .index(&models, options.clone())
        .await
        .expect("cache graph");
    let result = crate::pipelines::indexed_search::service::context(
        &service,
        &models,
        &ContextOptions {
            root: Some(root.into()),
            auto_update: false,
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Vector,
                query: "orchard tree".into(),
            }],
            ..ContextOptions::default()
        },
        None,
        None,
    )
    .await
    .expect("vector query");
    assert!(!result.items.is_empty());
    crate::pipelines::relationships::service::query(
        &service,
        &crate::api::relationships::RelationshipOptions {
            root: Some(root.into()),
            symbol: "orchard_tree".into(),
            ..crate::api::relationships::RelationshipOptions::default()
        },
        None,
        crate::domain::Direction::Out,
    )
    .await
    .expect("cached relationships");
    options.scan.include_hidden = Some(true);
    service
        .index(&models, options)
        .await
        .expect("changed settings reopen");
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 3);
    service.writers.close();
    models.close();
}

#[tokio::test]
async fn failed_manifest_publication_never_retains_a_writer() {
    let directory = tempdir().expect("workspace");
    let root = directory.path();
    let (service, models, mut options) = ready(root).await;
    fs::write(root.join("source.txt"), "orchard publication retry").expect("edit");
    let manifest = layout(root).manifest_path().to_path_buf();
    let saved = manifest.with_extension("saved");
    options.on_progress = Some(IndexProgressReporter::new({
        let manifest = manifest.clone();
        let saved = saved.clone();
        move |progress| {
            if progress.phase == IndexProgressPhase::Finalizing
                && progress.detail.as_deref() == Some(DETAIL_SAVING_INDEX)
            {
                fs::rename(&manifest, &saved).expect("save old manifest");
                fs::create_dir(&manifest).expect("block manifest publication");
            }
        }
    }));
    assert!(service.index(&models, options).await.is_err());
    assert!(service.writers.borrow(layout(root).storage_dir()).is_none());
    fs::remove_dir(&manifest).expect("remove blocker");
    fs::rename(saved, manifest).expect("restore manifest");
    let _lock = LockWait::new(None, Some(1000))
        .expect("budget")
        .acquire(
            root,
            &layout(root),
            LockMode::Exclusive,
            "after publication failure",
        )
        .await
        .expect("released");
    service.writers.close();
    models.close();
}
