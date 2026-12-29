use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tempfile::tempdir_in;
use tokio_util::sync::CancellationToken;
use zg_host_native::{
    AllowAllPaths, HostError, NativeWatcherConfig, NativeWatcherFactory, PathPolicy, RootSpec,
    TaskControl, WatchRequest, WorkspaceChange, WorkspaceWatcherFactoryPort,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn directory_reads_do_not_starve_watcher_reconciliation() -> TestResult {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path().canonicalize()?;
    for number in 0..128 {
        fs::create_dir(root.join(format!("directory-{number}")))?;
    }
    let factory = NativeWatcherFactory::default().with_config(NativeWatcherConfig {
        // Registration reads generate more IN_OPEN events than this queue holds.
        raw_event_capacity: 64,
        reconcile_interval: None,
        resume_check_interval: None,
        ..NativeWatcherConfig::default()
    });
    let control = TaskControl::new(CancellationToken::new());
    let session = factory
        .watch(
            &WatchRequest {
                root: RootSpec::new(root, Arc::new(AllowAllPaths)),
            },
            &control,
        )
        .await?;
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        session.flush().await?;
        session.next_changes(&control).await
    })
    .await;
    session.close().await?;
    assert!(result??.changes.contains(&WorkspaceChange::Rescan));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_debounces_changes_and_obeys_injected_selection_policy() -> TestResult {
    let temporary = tempdir_in(std::env::current_dir()?)?;
    let root = temporary.path();
    fs::create_dir_all(root.join("node_modules/pkg"))?;
    fs::write(root.join("tracked.ts"), "export const value = 1;\n")?;
    fs::write(
        root.join("node_modules/pkg/index.js"),
        "module.exports = 1;\n",
    )?;

    let factory = NativeWatcherFactory::default().with_config(NativeWatcherConfig {
        debounce: Duration::from_millis(30),
        max_wait: Duration::from_millis(200),
        reconcile_interval: None,
        resume_check_interval: None,
        poll_interval: Some(Duration::from_millis(30)),
        ..NativeWatcherConfig::default()
    });
    let control = TaskControl::new(CancellationToken::new());
    let session = factory
        .watch(
            &WatchRequest {
                root: RootSpec::new(
                    root.to_path_buf(),
                    Arc::new(BlockSubtree(root.join("node_modules"))),
                ),
            },
            &control,
        )
        .await?;

    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::write(
        root.join("tracked.ts"),
        "export const value = 200; // changed\n",
    )?;
    fs::write(
        root.join("node_modules/pkg/index.js"),
        "module.exports = 2;\n",
    )?;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let batch = session.next_changes(&control).await?;
            assert!(!batch.changes.iter().any(|change| match change {
                WorkspaceChange::Upsert(path)
                | WorkspaceChange::Delete(path)
                | WorkspaceChange::RescanDirectory(path)
                | WorkspaceChange::DeletePrefix(path) => path.starts_with("node_modules"),
                WorkspaceChange::Rescan => false,
            }));
            if batch
                .changes
                .contains(&WorkspaceChange::Upsert(PathBuf::from("tracked.ts")))
            {
                return Ok::<(), HostError>(());
            }
        }
    })
    .await??;
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_close_does_not_wait_for_a_full_batch_queue() -> TestResult {
    let temporary = tempdir_in(std::env::current_dir()?)?;
    let root = temporary.path();
    let factory = NativeWatcherFactory::default().with_config(NativeWatcherConfig {
        debounce: Duration::from_millis(20),
        max_wait: Duration::from_millis(80),
        reconcile_interval: None,
        resume_check_interval: None,
        poll_interval: Some(Duration::from_millis(20)),
        batch_capacity: 1,
        ..NativeWatcherConfig::default()
    });
    let control = TaskControl::new(CancellationToken::new());
    let session = factory
        .watch(
            &WatchRequest {
                root: RootSpec::new(
                    root.to_path_buf(),
                    Arc::new(BlockSubtree(root.join("node_modules"))),
                ),
            },
            &control,
        )
        .await?;

    tokio::time::sleep(Duration::from_millis(60)).await;
    fs::write(root.join("first.rs"), "fn first() {}\n")?;
    tokio::time::sleep(Duration::from_millis(80)).await;
    fs::write(root.join("second.rs"), "fn second() {}\n")?;
    tokio::time::sleep(Duration::from_millis(80)).await;

    tokio::time::timeout(Duration::from_secs(1), session.close()).await??;
    Ok(())
}

#[tokio::test]
async fn watcher_flush_publishes_reconciliation_without_waiting_for_debounce() -> TestResult {
    let temporary = tempdir_in(std::env::current_dir()?)?;
    let factory = NativeWatcherFactory::default().with_config(NativeWatcherConfig {
        debounce: Duration::from_secs(60),
        max_wait: Duration::from_secs(60),
        ..NativeWatcherConfig::default()
    });
    let control = TaskControl::new(CancellationToken::new());
    let session = factory
        .watch(
            &WatchRequest {
                root: RootSpec::new(temporary.path().to_path_buf(), Arc::new(AllowAllPaths)),
            },
            &control,
        )
        .await?;
    fs::write(temporary.path().join("changed.rs"), "fn changed() {}")?;
    tokio::time::timeout(Duration::from_secs(2), session.flush()).await??;
    let batch =
        tokio::time::timeout(Duration::from_secs(2), session.next_changes(&control)).await??;
    assert!(batch.changes.contains(&WorkspaceChange::Rescan));
    session.close().await?;
    Ok(())
}

#[derive(Debug)]
struct BlockSubtree(PathBuf);

impl PathPolicy for BlockSubtree {
    fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
        Ok(!path.starts_with(&self.0))
    }

    fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
        Ok(!path.starts_with(&self.0))
    }
}

#[derive(Debug)]
struct MutablePolicy {
    blocked: PathBuf,
    control: PathBuf,
    enabled: std::sync::atomic::AtomicBool,
}

impl PathPolicy for MutablePolicy {
    fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
        self.can_descend(path)
    }

    fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
        Ok(!path.starts_with(&self.blocked)
            || self.enabled.load(std::sync::atomic::Ordering::Acquire))
    }

    fn control_file_changed(&self, path: &Path) -> Result<Option<PathBuf>, HostError> {
        if path != self.control {
            return Ok(None);
        }
        self.enabled.store(
            fs::read_to_string(path).is_ok_and(|value| value == "enabled"),
            std::sync::atomic::Ordering::Release,
        );
        Ok(Some(PathBuf::new()))
    }

    fn control_paths(&self) -> Vec<PathBuf> {
        vec![self.control.clone()]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_updates_registrations_after_external_rule_changes_and_new_directories()
-> TestResult {
    let temporary = tempdir_in(std::env::current_dir()?)?;
    let root = temporary.path().join("workspace");
    fs::create_dir_all(root.join("blocked/deep"))?;
    fs::write(root.join("blocked/deep/source.rs"), "initial")?;
    let control_path = temporary.path().join("external.rules");
    fs::write(&control_path, "disabled")?;
    let policy = Arc::new(MutablePolicy {
        blocked: root.join("blocked"),
        control: control_path.clone(),
        enabled: std::sync::atomic::AtomicBool::new(false),
    });
    let factory = NativeWatcherFactory::default().with_config(NativeWatcherConfig {
        debounce: Duration::from_millis(20),
        max_wait: Duration::from_millis(80),
        reconcile_interval: None,
        resume_check_interval: None,
        poll_interval: Some(Duration::from_millis(20)),
        ..NativeWatcherConfig::default()
    });
    let control = TaskControl::default();
    let session = factory
        .watch(
            &WatchRequest {
                root: RootSpec::new(root.clone(), policy.clone()),
            },
            &control,
        )
        .await?;
    tokio::time::sleep(Duration::from_millis(60)).await;
    fs::write(&control_path, "enabled")?;
    wait_for_change(
        &session,
        &control,
        WorkspaceChange::RescanDirectory(PathBuf::new()),
    )
    .await?;
    assert!(policy.enabled.load(std::sync::atomic::Ordering::Acquire));
    fs::write(
        root.join("blocked/deep/source.rs"),
        "updated after rule change",
    )?;
    wait_for_change(
        &session,
        &control,
        WorkspaceChange::Upsert(PathBuf::from("blocked/deep/source.rs")),
    )
    .await?;
    fs::create_dir(root.join("blocked/deep/new"))?;
    wait_for_change(
        &session,
        &control,
        WorkspaceChange::RescanDirectory(PathBuf::from("blocked/deep/new")),
    )
    .await?;
    fs::write(root.join("blocked/deep/new/added.rs"), "newly watched")?;
    wait_for_change(
        &session,
        &control,
        WorkspaceChange::Upsert(PathBuf::from("blocked/deep/new/added.rs")),
    )
    .await?;
    fs::write(&control_path, "disabled")?;
    wait_for_change(
        &session,
        &control,
        WorkspaceChange::RescanDirectory(PathBuf::new()),
    )
    .await?;
    assert!(!policy.enabled.load(std::sync::atomic::Ordering::Acquire));
    session.close().await?;
    Ok(())
}

async fn wait_for_change(
    session: &Arc<dyn zg_host_native::WorkspaceWatchSessionPort>,
    control: &TaskControl,
    expected: WorkspaceChange,
) -> TestResult {
    let mut observed = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let batch = session.next_changes(control).await?;
            let matched = batch
                .changes
                .iter()
                .any(|actual| covers_change(actual, &expected));
            observed.extend(batch.changes);
            if matched {
                return Ok::<_, HostError>(());
            }
        }
    })
    .await
    .map_err(|error| {
        format!("waiting for {expected:?}: {error}; observed changes: {observed:?}")
    })??;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_watcher_tracks_external_file_symlinks_at_the_depth_limit() -> TestResult {
    let temporary = tempdir_in(std::env::current_dir()?)?;
    let root = temporary.path().join("workspace");
    let outside = temporary.path().join("external");
    fs::create_dir(&root)?;
    fs::create_dir(&outside)?;
    let target = outside.join("target.rs");
    fs::write(&target, "before")?;
    std::os::unix::fs::symlink(&target, root.join("linked.rs"))?;
    let factory = NativeWatcherFactory::default().with_config(NativeWatcherConfig {
        debounce: Duration::from_millis(20),
        max_wait: Duration::from_millis(80),
        reconcile_interval: None,
        resume_check_interval: None,
        ..NativeWatcherConfig::default()
    });
    let mut spec = RootSpec::new(root, Arc::new(AllowAllPaths));
    spec.follow = true;
    spec.max_depth = Some(1);
    let control = TaskControl::default();
    let session = factory
        .watch(&WatchRequest { root: spec }, &control)
        .await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::write(&target, "after native watch registration")?;
    wait_for_change(
        &session,
        &control,
        WorkspaceChange::Upsert(PathBuf::from("linked.rs")),
    )
    .await?;
    fs::remove_file(&target)?;
    wait_for_change_matching(&session, &control, |change| matches!(change,
        WorkspaceChange::Delete(path) | WorkspaceChange::DeletePrefix(path) if path == Path::new("linked.rs"))).await?;
    fs::write(&target, "recreated target")?;
    wait_for_change(
        &session,
        &control,
        WorkspaceChange::Upsert(PathBuf::from("linked.rs")),
    )
    .await?;
    session.close().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polling_ignores_excluded_symlink_loops_and_keeps_selected_aliases_live() -> TestResult {
    let temporary = tempdir_in(std::env::current_dir()?)?;
    let root = temporary.path().join("workspace");
    let outside = temporary.path().join("external");
    fs::create_dir(&root)?;
    fs::create_dir(&outside)?;
    let directory_file = outside.join("source.rs");
    let file_target = temporary.path().join("target.rs");
    let retargeted_file = temporary.path().join("retargeted.rs");
    fs::write(&directory_file, "directory before")?;
    fs::write(&file_target, "file before")?;
    fs::write(&retargeted_file, "retargeted before")?;
    std::os::unix::fs::symlink(&outside, root.join("linked"))?;
    std::os::unix::fs::symlink(&file_target, root.join("linked.rs"))?;
    std::os::unix::fs::symlink("blocked", root.join("blocked"))?;
    let factory = NativeWatcherFactory::default().with_config(NativeWatcherConfig {
        debounce: Duration::from_millis(20),
        max_wait: Duration::from_millis(80),
        reconcile_interval: None,
        resume_check_interval: None,
        poll_interval: Some(Duration::from_millis(20)),
        ..NativeWatcherConfig::default()
    });
    let mut spec = RootSpec::new(root.clone(), Arc::new(BlockSubtree(root.join("blocked"))));
    spec.follow = true;
    let control = TaskControl::default();
    let session = factory
        .watch(&WatchRequest { root: spec }, &control)
        .await?;
    // Registration and subsequent backend polls must both ignore the broken link.
    tokio::time::sleep(Duration::from_millis(100)).await;
    tokio::time::timeout(Duration::from_secs(2), session.flush()).await??;
    wait_for_change(&session, &control, WorkspaceChange::Rescan).await?;

    for (target, alias) in [
        (&directory_file, Path::new("linked/source.rs")),
        (&file_target, Path::new("linked.rs")),
    ] {
        fs::write(target, "changed target contents")?;
        wait_for_change(
            &session,
            &control,
            WorkspaceChange::Upsert(alias.to_path_buf()),
        )
        .await?;
        fs::remove_file(target)?;
        wait_for_change(
            &session,
            &control,
            WorkspaceChange::Delete(alias.to_path_buf()),
        )
        .await?;
        fs::write(target, "recreated target")?;
        wait_for_change(
            &session,
            &control,
            WorkspaceChange::Upsert(alias.to_path_buf()),
        )
        .await?;
        tokio::time::timeout(Duration::from_secs(2), session.flush_pending()).await??;
    }
    // Retarget without waiting for notify's second-resolution symlink mtime.
    fs::remove_file(root.join("linked.rs"))?;
    std::os::unix::fs::symlink(&retargeted_file, root.join("linked.rs"))?;
    wait_for_change(
        &session,
        &control,
        WorkspaceChange::Upsert("linked.rs".into()),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::write(&retargeted_file, "changed after same-second retarget")?;
    wait_for_change(
        &session,
        &control,
        WorkspaceChange::Upsert("linked.rs".into()),
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(2), session.flush_pending()).await??;
    session.close().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn polling_tracks_control_symlink_targets_without_following_source_links() -> TestResult {
    let temporary = tempdir_in(std::env::current_dir()?)?;
    let root = temporary.path().join("workspace");
    let config = temporary.path().join("config");
    let targets = temporary.path().join("targets");
    // Keep staging entries outside the directories scanned by the polling backend.
    let staging = temporary.path().join("staging/updates");
    fs::create_dir(&root)?;
    fs::create_dir(&config)?;
    fs::create_dir(&targets)?;
    fs::create_dir_all(&staging)?;
    let first = targets.join("first.rules");
    let second = targets.join("second.rules");
    let control_path = config.join("rules");
    let replacement = staging.join("rules");
    let first_update = staging.join("first.rules");
    let second_update = staging.join("second.rules");
    fs::write(&first, "disabled")?;
    fs::write(&second, "disabled")?;
    fs::write(&first_update, "enabled")?;
    fs::write(&second_update, "enabled")?;
    std::os::unix::fs::symlink(&first, &control_path)?;
    std::os::unix::fs::symlink(&second, &replacement)?;
    let policy = Arc::new(MutablePolicy {
        blocked: root.join("blocked"),
        control: control_path.clone(),
        enabled: std::sync::atomic::AtomicBool::new(false),
    });
    let factory = NativeWatcherFactory::default().with_config(NativeWatcherConfig {
        debounce: Duration::from_millis(20),
        max_wait: Duration::from_millis(80),
        reconcile_interval: None,
        resume_check_interval: None,
        poll_interval: Some(Duration::from_millis(20)),
        ..NativeWatcherConfig::default()
    });
    let control = TaskControl::default();
    let session = factory
        .watch(
            &WatchRequest {
                root: RootSpec::new(root, policy.clone()),
            },
            &control,
        )
        .await?;
    let rescan = WorkspaceChange::RescanDirectory(PathBuf::new());
    // A rescan from an earlier change can still be queued when the next step starts.
    let rules_changed = |change: &WorkspaceChange, enabled| {
        covers_change(change, &rescan)
            && policy.enabled.load(std::sync::atomic::Ordering::Acquire) == enabled
    };

    // Keep each target edit to one observable transition for the polling backend.
    fs::rename(&first_update, &first)?;
    wait_for_change_matching(&session, &control, |change| rules_changed(change, true))
        .await
        .map_err(|error| format!("enabling rules through the first target: {error}"))?;

    // Replace the link atomically so a missing control cannot look like disabled rules.
    fs::rename(&replacement, &control_path)?;
    wait_for_change_matching(&session, &control, |change| rules_changed(change, false))
        .await
        .map_err(|error| format!("switching to the disabled target: {error}"))?;

    fs::rename(&second_update, &second)?;
    wait_for_change_matching(&session, &control, |change| rules_changed(change, true))
        .await
        .map_err(|error| format!("enabling rules through the second target: {error}"))?;
    tokio::time::timeout(Duration::from_secs(2), session.flush_pending()).await??;
    session.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_recovers_when_a_missing_root_parent_is_recreated_without_control_files()
-> TestResult {
    let temporary = tempdir_in(std::env::current_dir()?)?;
    let parent = temporary.path().join("parent");
    let root = parent.join("workspace");
    fs::create_dir_all(&root)?;
    let factory = NativeWatcherFactory::default().with_config(NativeWatcherConfig {
        debounce: Duration::from_millis(20),
        max_wait: Duration::from_millis(80),
        reconcile_interval: None,
        resume_check_interval: None,
        poll_interval: Some(Duration::from_millis(20)),
        ..NativeWatcherConfig::default()
    });
    let control = TaskControl::default();
    let session = factory
        .watch(
            &WatchRequest {
                root: RootSpec::new(root.clone(), Arc::new(AllowAllPaths)),
            },
            &control,
        )
        .await?;
    fs::remove_dir_all(&parent)?;
    wait_for_change(&session, &control, WorkspaceChange::Rescan).await?;
    fs::create_dir(&parent)?;
    wait_for_change(&session, &control, WorkspaceChange::Rescan).await?;
    fs::create_dir(&root)?;
    wait_for_change(&session, &control, WorkspaceChange::Rescan).await?;
    fs::write(root.join("restored.rs"), "initial")?;
    // Creating the file can also report root metadata; after registration settles,
    // changing its contents must produce the actual narrow file event.
    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::write(root.join("restored.rs"), "changed after recreation")?;
    wait_for_change(
        &session,
        &control,
        WorkspaceChange::Upsert(PathBuf::from("restored.rs")),
    )
    .await?;
    session.close().await?;
    Ok(())
}

async fn wait_for_change_matching(
    session: &Arc<dyn zg_host_native::WorkspaceWatchSessionPort>,
    control: &TaskControl,
    matches: impl Fn(&WorkspaceChange) -> bool,
) -> TestResult {
    let mut observed = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let batch = session.next_changes(control).await?;
            let found = batch.changes.iter().any(&matches);
            observed.extend(batch.changes);
            if found {
                return Ok::<_, HostError>(());
            }
        }
    })
    .await
    .map_err(|error| {
        format!("waiting for matching change: {error}; observed changes: {observed:?}")
    })??;
    Ok(())
}

fn covers_change(actual: &WorkspaceChange, expected: &WorkspaceChange) -> bool {
    actual == expected
        || match (actual, expected) {
            (WorkspaceChange::Rescan, _) => true,
            (
                WorkspaceChange::RescanDirectory(parent),
                WorkspaceChange::Upsert(path)
                | WorkspaceChange::Delete(path)
                | WorkspaceChange::RescanDirectory(path)
                | WorkspaceChange::DeletePrefix(path),
            )
            | (
                WorkspaceChange::DeletePrefix(parent),
                WorkspaceChange::Delete(path) | WorkspaceChange::DeletePrefix(path),
            ) => path.starts_with(parent),
            _ => false,
        }
}

#[derive(Debug)]
struct MarkerPolicy {
    directory: PathBuf,
    marker: PathBuf,
    controls: std::sync::Mutex<Vec<PathBuf>>,
}

impl PathPolicy for MarkerPolicy {
    fn includes_file(&self, path: &Path) -> Result<bool, HostError> {
        self.can_descend(path)
    }

    fn can_descend(&self, path: &Path) -> Result<bool, HostError> {
        if path.starts_with(&self.directory) && self.marker.exists() {
            *self.controls.lock().expect("controls") = vec![self.marker.clone()];
            return Ok(false);
        }
        Ok(!path.starts_with(&self.marker))
    }

    fn control_file_changed(&self, path: &Path) -> Result<Option<PathBuf>, HostError> {
        Ok((path == self.marker).then(|| PathBuf::from("nested")))
    }

    fn control_paths(&self) -> Vec<PathBuf> {
        self.controls.lock().expect("controls").clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_observes_markers_in_rejected_subtrees_and_updates_the_watch_scope() -> TestResult {
    let temporary = tempdir_in(std::env::current_dir()?)?;
    let root = temporary.path().join("workspace");
    let directory = root.join("nested");
    let marker = directory.join(".git");
    fs::create_dir_all(&marker)?;
    fs::create_dir_all(directory.join("src/deep"))?;
    for directory_marker in [true, false] {
        fs::write(
            directory.join(format!("src/deep/source-{directory_marker}.rs")),
            "before",
        )?;
    }
    let policy = Arc::new(MarkerPolicy {
        directory: directory.clone(),
        marker: marker.clone(),
        controls: std::sync::Mutex::new(Vec::new()),
    });
    let factory = NativeWatcherFactory::default().with_config(NativeWatcherConfig {
        debounce: Duration::from_millis(20),
        max_wait: Duration::from_millis(80),
        reconcile_interval: None,
        resume_check_interval: None,
        poll_interval: Some(Duration::from_millis(20)),
        ..NativeWatcherConfig::default()
    });
    let control = TaskControl::default();
    let session = factory
        .watch(
            &WatchRequest {
                root: RootSpec::new(root, policy),
            },
            &control,
        )
        .await?;
    for directory_marker in [true, false] {
        if directory_marker {
            fs::remove_dir(&marker)?;
        } else {
            fs::remove_file(&marker)?;
        }
        wait_for_change(
            &session,
            &control,
            WorkspaceChange::RescanDirectory("nested".into()),
        )
        .await?;
        let relative = PathBuf::from(format!("nested/src/deep/source-{directory_marker}.rs"));
        let expected = WorkspaceChange::Upsert(relative);
        let observed = wait_for_change_matching(&session, &control, |change| change == &expected);
        tokio::pin!(observed);
        let mut writes = tokio::time::interval(Duration::from_millis(100));
        writes.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut revision = 0;
        // Marker removal can overlap a poll or backend recovery. A broad rescan
        // can cover a single edit, so keep probing until the new file watch
        // emits an exact upsert. Each phase has its own file to reject stale events.
        loop {
            tokio::select! {
                result = &mut observed => {
                    result?;
                    break;
                }
                _ = writes.tick() => {
                    revision += 1;
                    fs::write(
                        directory.join(format!("src/deep/source-{directory_marker}.rs")),
                        format!("reopened revision {revision}"),
                    )?;
                }
            }
        }
        fs::write(&marker, "marker file")?;
        wait_for_change(
            &session,
            &control,
            WorkspaceChange::RescanDirectory("nested".into()),
        )
        .await?;
    }
    session.close().await?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn macos_native_recursive_watcher_tracks_subdirs_and_ignores_excluded_noise() -> TestResult {
    let temporary = tempfile::tempdir()?;
    let root = temporary.path().canonicalize()?.join("workspace");
    fs::create_dir_all(root.join("blocked/deep"))?;
    for index in 0..64 {
        fs::create_dir(root.join(format!("dir-{index:02}")))?;
    }
    let noise = root.join("blocked/deep/temp.lock");
    fs::write(&noise, "initial")?;

    let factory = NativeWatcherFactory::default().with_config(NativeWatcherConfig {
        debounce: Duration::from_millis(20),
        max_wait: Duration::from_millis(80),
        raw_event_capacity: 16,
        reconcile_interval: None,
        resume_check_interval: None,
        ..NativeWatcherConfig::default()
    });
    let control = TaskControl::default();
    let root_spec = RootSpec::new(root.clone(), Arc::new(BlockSubtree(root.join("blocked"))));
    let session = factory
        .watch(&WatchRequest { root: root_spec }, &control)
        .await?;
    assert!(session.registration_intact());

    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::remove_file(&noise)?;
    for index in 0..40 {
        let ignored = root.join(format!("blocked/deep/noise-{index}.tmp"));
        fs::write(&ignored, "noise")?;
        fs::remove_file(&ignored)?;
    }
    fs::write(root.join("dir-63/live.rs"), "fn live() {}\n")?;

    let expected = WorkspaceChange::Upsert(PathBuf::from("dir-63/live.rs"));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let batch = session.next_changes(&control).await?;
            assert!(!batch.changes.contains(&WorkspaceChange::Rescan));
            assert!(!batch.changes.iter().any(|change| matches!(
                change,
                WorkspaceChange::Upsert(p)
                    | WorkspaceChange::Delete(p)
                    | WorkspaceChange::RescanDirectory(p)
                    | WorkspaceChange::DeletePrefix(p) if p.starts_with("blocked")
            )));
            if batch.changes.contains(&expected) {
                return Ok::<_, HostError>(());
            }
        }
    })
    .await??;
    assert!(session.registration_intact());
    session.close().await?;
    Ok(())
}
