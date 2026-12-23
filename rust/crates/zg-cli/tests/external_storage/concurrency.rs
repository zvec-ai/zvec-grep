use super::*;
use std::{
    fs::{File, OpenOptions},
    process::{Child, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Build(Option<Child>);

impl Build {
    fn start(f: &Fixture, target: Option<&Path>) -> Self {
        let mut command = f.command(&["--index", "--mode", "direct", "--no-ignore"]);
        if let Some(target) = target {
            command.arg("--index-dir").arg(target);
        }
        Self(Some(
            command
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn build"),
        ))
    }

    fn wait_for_stage(&mut self, storage: &Path) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if storage.join("temp/build.json").is_file() && storage.join("temp/new").is_dir() {
                return;
            }
            if self
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("poll")
                .is_some()
            {
                let output = self.finish();
                panic!(
                    "build exited before staging: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            assert!(
                Instant::now() < deadline,
                "build never staged at {}",
                storage.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn finish(&mut self) -> Output {
        self.0
            .take()
            .expect("child")
            .wait_with_output()
            .expect("build output")
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn lock_config(f: &Fixture) -> File {
    let path = f.user.path().join(".zvec-grep/locks/config");
    fs::create_dir_all(path.parent().expect("parent")).expect("lock directory");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .expect("lock file");
    file.lock().expect("configuration lock");
    file
}

#[test]
fn concurrent_external_builds_register_one_winner_and_discard_the_loser() {
    race(false, false);
}

#[test]
fn concurrent_default_and_external_builds_publish_one_winner() {
    race(true, false);
}

#[test]
fn concurrent_builds_inside_source_do_not_index_each_others_storage() {
    race(false, true);
}

fn race(default: bool, internal: bool) {
    let f = Fixture::new();
    let parent = if internal {
        f.root.path()
    } else {
        f.storage.path()
    };
    let first = if default {
        f.root.path().join(".zvec-grep")
    } else {
        parent.join("first")
    };
    let second = parent.join("second");
    let guard = lock_config(&f);
    let mut a = Build::start(&f, (!default).then_some(first.as_path()));
    let mut b = Build::start(&f, Some(&second));
    // Neither command can publish until both have reached their own staging directory.
    a.wait_for_stage(&first);
    b.wait_for_stage(&second);
    assert!(!f.config_path().exists());
    assert!(!first.join("manifest.json").exists());
    assert!(!second.join("manifest.json").exists());
    drop(guard);
    let a = a.finish();
    let b = b.finish();
    assert_ne!(
        a.status.success(),
        b.status.success(),
        "a: {}\nb: {}",
        String::from_utf8_lossy(&a.stderr),
        String::from_utf8_lossy(&b.stderr)
    );
    let (winner, loser, failure) = if a.status.success() {
        (&first, &second, &b)
    } else {
        (&second, &first, &a)
    };
    assert!(String::from_utf8_lossy(&failure.stderr).contains("Drop the existing index"));
    assert!(winner.join("manifest.json").is_file());
    for path in ["manifest.json", "index", "temp/build.json", "temp/new"] {
        assert!(!loser.join(path).exists(), "losing build retained {path}");
    }
    if default && winner == &first {
        assert!(
            !f.config_path().exists(),
            "default index must not register itself"
        );
    } else {
        let root = f.root.path().canonicalize().expect("root");
        assert_eq!(
            f.mapping()[root.to_str().expect("UTF-8 root")],
            winner
                .canonicalize()
                .expect("winner")
                .to_str()
                .expect("UTF-8 target")
        );
    }
    assert!(
        !f.user
            .path()
            .join(".zvec-grep/locks/workspace-locations")
            .exists()
    );
    f.success(&["--fts", "absent", "--refresh", "off", "--mode", "direct"]);
}

#[test]
fn default_build_rejects_an_already_registered_external_index_at_publication() {
    let f = Fixture::new();
    let default = f.root.path().join(".zvec-grep");
    let external = f.storage.path().join("external");
    let guard = lock_config(&f);
    let mut build = Build::start(&f, None);
    build.wait_for_stage(&default);
    // Simulate another process completing its registration before this build gets the lock.
    fs::create_dir(&external).expect("external storage");
    let root = f.root.path().canonicalize().expect("root");
    fs::write(f.config_path(), json!({"version":1,"workspaceStorage":{root.to_str().expect("root"):external.canonicalize().expect("target")}}).to_string()).expect("winning registration");
    let before = fs::read(f.config_path()).expect("configuration");
    drop(guard);
    let failed = build.finish();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("Drop the existing index"));
    assert!(!default.join("manifest.json").exists());
    assert!(!default.join("temp/build.json").exists());
    assert_eq!(fs::read(f.config_path()).expect("configuration"), before);
}

#[test]
fn ordinary_reads_do_not_acquire_the_configuration_lock() {
    let f = Fixture::new();
    f.success(&["--index", "--mode", "direct"]);
    let _guard = lock_config(&f);
    f.success(&["--fts", "absent", "--refresh", "off", "--mode", "direct"]);
    f.success(&["--status", "--mode", "direct"]);
    // Existing default storage updates, rebuilds, and drops also avoid the global config lock.
    f.success(&["--index", "--mode", "direct"]);
    f.success(&["--index", "--rebuild", "--mode", "direct"]);
    f.success(&["--index", "--drop", "--mode", "direct"]);
    assert!(!f.config_path().exists());
    assert!(
        !f.user
            .path()
            .join(".zvec-grep/locks/workspace-locations")
            .exists()
    );
}

#[cfg(unix)]
struct RestorePermissions(Vec<(PathBuf, fs::Permissions)>);

#[cfg(unix)]
impl Drop for RestorePermissions {
    fn drop(&mut self) {
        for (path, permissions) in &self.0 {
            fs::set_permissions(path, permissions.clone()).expect("restore permissions");
        }
    }
}

#[cfg(unix)]
fn freeze_tree_read_only(root: &Path) -> RestorePermissions {
    use std::os::unix::fs::PermissionsExt;

    let mut restore = RestorePermissions(Vec::new());
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = fs::metadata(&path).expect("metadata");
        if metadata.is_dir() {
            pending.extend(
                fs::read_dir(&path)
                    .expect("directory")
                    .map(|entry| entry.expect("entry").path()),
            );
        }
        restore.0.push((path, metadata.permissions()));
    }
    // Apply read-only permissions bottom-up so parent directories stay traversable while descending.
    for (path, _) in restore.0.iter().rev() {
        let mode = if fs::metadata(path).expect("metadata").is_dir() {
            0o555
        } else {
            0o444
        };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("read-only mode");
    }
    restore
}

#[cfg(unix)]
#[test]
fn existing_default_storage_lifecycle_works_with_a_read_only_home() {
    let f = Fixture::new();
    f.success(&["--index", "--mode", "direct"]);
    let _restore = freeze_tree_read_only(f.user.path());
    f.success(&["--index", "--mode", "direct"]);
    f.success(&["--index", "--rebuild", "--mode", "direct"]);
    f.success(&["--fts", "absent", "--refresh", "off", "--mode", "direct"]);
    f.success(&["--status", "--mode", "direct"]);
    f.success(&["--index", "--drop", "--mode", "direct"]);
}

#[cfg(unix)]
#[test]
fn first_default_build_does_not_bypass_config_lock_when_home_is_read_only() {
    // Case 1: simulate a sandboxed CLI with a read-only view of HOME while an unsandboxed
    // process holds the writable config lock and publishes an external index for the same root.
    let f = Fixture::new();
    let default = f.root.path().join(".zvec-grep");
    let external = f.storage.path().join("external");
    let host_guard = lock_config(&f);
    let restore = freeze_tree_read_only(f.user.path());
    let failed = f
        .command(&["--index", "--mode", "direct"])
        .output()
        .expect("default build with read-only home");
    assert!(
        !failed.status.success(),
        "first default build must not publish unlocked when HOME is read-only"
    );
    for path in ["manifest.json", "index", "temp/build.json", "temp/new"] {
        assert!(!default.join(path).exists(), "failed build retained {path}");
    }
    drop(restore);
    drop(host_guard);
    f.index(&external);
    assert!(external.join("manifest.json").is_file());
    assert!(!default.join("manifest.json").exists());

    // Case 2: a fresh read-only HOME with no ~/.zvec-grep directory yet must also reject
    // first default publication rather than bypassing cross-process arbitration.
    let fresh = Fixture::new();
    let _restore_fresh = freeze_tree_read_only(fresh.user.path());
    let failed = fresh
        .command(&["--index", "--mode", "direct"])
        .output()
        .expect("first default build with fresh read-only home");
    assert!(!failed.status.success());
    let fresh_default = fresh.root.path().join(".zvec-grep");
    for path in ["manifest.json", "index", "temp/build.json", "temp/new"] {
        assert!(
            !fresh_default.join(path).exists(),
            "failed build retained {path}"
        );
    }
}

#[test]
fn missing_storage_drop_preserves_storage_reused_by_another_workspace() {
    let f = Fixture::new();
    let target = f.storage.path().join("shared");
    f.index(&target);

    // Keep the second workspace empty so indexing never downloads embedding models.
    let other_root = tempdir().expect("other workspace");
    let staged_other = f.storage.path().join("other-staged");
    let index_other = f
        .command(&[
            "--index",
            "--mode",
            "direct",
            "--index-dir",
            staged_other.to_str().expect("UTF-8 staged path"),
        ])
        .current_dir(other_root.path())
        .output()
        .expect("index other workspace");
    assert!(
        index_other.status.success(),
        "{}",
        String::from_utf8_lossy(&index_other.stderr)
    );
    let expected_manifest = fs::read(staged_other.join("manifest.json")).expect("other manifest");

    fs::remove_dir_all(&target).expect("remove first workspace storage");
    let guard = lock_config(&f);
    let mut drop_a = Build(Some(
        f.command(&["--index", "--drop", "--mode", "direct"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn drop a"),
    ));
    thread::sleep(Duration::from_millis(200));

    // Reassign the path to the second workspace while drop A is blocked on the config lock.
    fs::rename(&staged_other, &target).expect("reuse path for second workspace");
    fs::write(target.join("credentials.key"), b"other-key").expect("other sentinel key");
    let root_b = other_root.path().canonicalize().expect("other root");
    let canonical_target = target.canonicalize().expect("canonical target");
    fs::write(
        f.config_path(),
        json!({
            "version": 1,
            "workspaceStorage": {
                root_b.to_str().expect("UTF-8 root b"): canonical_target.to_str().expect("UTF-8 target")
            }
        })
        .to_string(),
    )
    .expect("rewrite workspaceStorage");
    drop(guard);

    let output = drop_a.finish();
    assert!(
        !output.status.success(),
        "stale drop must fail when registration changed"
    );
    assert_eq!(
        fs::read(target.join("manifest.json")).expect("manifest preserved"),
        expected_manifest
    );
    assert!(target.join("index").is_dir());
    assert_eq!(
        fs::read(target.join("credentials.key")).expect("sentinel preserved"),
        b"other-key"
    );
    let status_other = f
        .command(&["--status", "--mode", "direct"])
        .current_dir(other_root.path())
        .output()
        .expect("status reused workspace");
    assert!(
        status_other.status.success(),
        "{}",
        String::from_utf8_lossy(&status_other.stderr)
    );
}

#[test]
fn missing_storage_drop_reacquires_local_lock_when_directory_reappears() {
    let f = Fixture::new();
    let target = f.storage.path().join("reappearing");
    let parked = f.storage.path().join("parked");
    f.index(&target);
    fs::rename(&target, &parked).expect("hide storage");

    let guard = lock_config(&f);
    let mut drop_same = Build(Some(
        f.command(&["--index", "--drop", "--mode", "direct"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn drop same"),
    ));
    thread::sleep(Duration::from_millis(200));

    fs::rename(&parked, &target).expect("restore storage");
    let reader_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(target.join("locks/home"))
        .expect("open storage lock");
    reader_lock.lock_shared().expect("acquire shared lock");
    drop(guard);

    thread::sleep(Duration::from_millis(150));
    assert!(
        drop_same
            .0
            .as_mut()
            .expect("child")
            .try_wait()
            .expect("poll")
            .is_none(),
        "drop must wait for storage-local write lock after reappearance"
    );
    assert!(target.join("manifest.json").is_file());
    drop(reader_lock);

    let done = drop_same.finish();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    assert!(!target.join("manifest.json").exists());
    assert!(!target.join("index").exists());
    assert!(f.mapping().is_null());
}

#[test]
fn losing_first_external_build_with_api_key_cleans_credentials_key_for_retry() {
    let f = Fixture::new();
    let target = f.storage.path().join("external");
    let winner = f.storage.path().join("winner");
    fs::create_dir(&winner).expect("winner storage");
    let guard = lock_config(&f);
    let mut command = f.command(&[
        "--index",
        "--mode",
        "direct",
        "--index-dir",
        target.to_str().expect("target"),
        "--embedding",
        "qwen/text-embedding-v4",
        "--endpoint",
        "https://provider.test/embeddings",
        "--api-key",
        "test-secret-key",
        "--allow-remote",
    ]);
    let mut build = Build(Some(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn remote build"),
    ));
    build.wait_for_stage(&target);
    assert!(
        target.join("credentials.key").is_file(),
        "first build creates credentials key before publication"
    );
    let root = f.root.path().canonicalize().expect("root");
    fs::write(
        f.config_path(),
        json!({
            "version": 1,
            "workspaceStorage": {
                root.to_str().expect("root"): winner.canonicalize().expect("winner")
            }
        })
        .to_string(),
    )
    .expect("winning registration");
    drop(guard);
    let failed = build.finish();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("Drop the existing index"));
    assert!(
        !target.join("credentials.key").exists(),
        "abandoned first build must not leave credentials.key blocking retries"
    );
    f.success(&["--index", "--drop", "--mode", "direct"]);
    f.index(&target);
    assert!(target.join("manifest.json").is_file());
}

#[cfg(unix)]
#[test]
fn existing_indexes_can_be_queried_with_a_read_only_home() {
    for external in [false, true] {
        let f = Fixture::new();
        if external {
            f.index(&f.storage.path().join("external"));
        } else {
            f.success(&["--index", "--mode", "direct"]);
        }
        let restore = freeze_tree_read_only(f.user.path());
        f.success(&["--fts", "absent", "--refresh", "off", "--mode", "direct"]);
        f.success(&["--status", "--mode", "direct"]);
        drop(restore);
    }
}

#[test]
fn interrupted_unregistered_build_can_be_retried() {
    let f = Fixture::new();
    let target = f.storage.path().join("external");
    let guard = lock_config(&f);
    let mut build = Build::start(&f, Some(&target));
    build.wait_for_stage(&target);
    drop(build);
    assert!(!f.config_path().exists());
    assert!(!target.join("manifest.json").exists());
    // Also exercise the earliest durable state: only the atomic ownership record survives.
    fs::remove_dir_all(target.join("temp/new")).expect("remove unfinished storage");
    let _ = fs::remove_file(target.join("temp/manifest.json"));
    drop(guard);
    f.index(&target);
    assert!(target.join("manifest.json").is_file());
    assert!(!target.join("temp/build.json").exists());
}
