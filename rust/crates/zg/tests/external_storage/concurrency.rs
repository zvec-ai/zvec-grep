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
    assert!(!f.config_path().exists());
    assert!(
        !f.user
            .path()
            .join(".zvec-grep/locks/workspace-locations")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn existing_indexes_can_be_queried_with_a_read_only_home() {
    use std::os::unix::fs::PermissionsExt;
    struct Restore(Vec<(PathBuf, fs::Permissions)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            for (path, permissions) in &self.0 {
                fs::set_permissions(path, permissions.clone()).expect("restore permissions");
            }
        }
    }
    for external in [false, true] {
        let f = Fixture::new();
        if external {
            f.index(&f.storage.path().join("external"));
        } else {
            f.success(&["--index", "--mode", "direct"]);
        }
        let mut restore = Restore(Vec::new());
        let mut pending = vec![f.user.path().to_path_buf()];
        while let Some(path) = pending.pop() {
            let metadata = fs::metadata(&path).expect("metadata");
            if metadata.is_dir() {
                pending.extend(
                    fs::read_dir(&path)
                        .expect("directory")
                        .map(|entry| entry.expect("entry").path()),
                );
            }
            restore.0.push((path.clone(), metadata.permissions()));
            fs::set_permissions(
                path,
                fs::Permissions::from_mode(if metadata.is_dir() { 0o555 } else { 0o444 }),
            )
            .expect("read-only home");
        }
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
