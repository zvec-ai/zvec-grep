#[path = "external_storage/concurrency.rs"]
mod concurrency;

use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::{TempDir, tempdir};

struct Fixture {
    root: TempDir,
    user: TempDir,
    storage: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            root: tempdir().expect("test fixture"),
            user: tempdir().expect("test fixture"),
            storage: tempdir().expect("test fixture"),
        }
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zg"));
        command
            .current_dir(self.root.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("ZVEC_GREP_HOME", self.user.path().join("daemon"));
        for key in [
            "ZVEC_GREP_MODE",
            "ZVEC_GREP_EMBEDDING",
            "ZVEC_GREP_DEVICE",
            "ZVEC_GREP_API_KEY",
            "ZVEC_GREP_ENDPOINT",
            "ZVEC_GREP_MODEL_CACHE",
        ] {
            command.env_remove(key);
        }
        command.args(args);
        command
    }
    fn success(&self, args: &[&str]) -> Output {
        let output = self.command(args).output().expect("test fixture");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
    fn config_path(&self) -> PathBuf {
        self.user.path().join(".zvec-grep/config.json")
    }
    fn mapping(&self) -> Value {
        serde_json::from_slice::<Value>(&fs::read(self.config_path()).expect("test fixture"))
            .expect("test fixture")["workspaceStorage"]
            .clone()
    }
    fn index(&self, target: &Path) {
        self.success(&[
            "--index",
            "--mode",
            "direct",
            "--index-dir",
            target.to_str().expect("UTF-8 fixture path"),
        ]);
    }
}

#[test]
fn external_storage_is_registered_discovered_and_removed_on_drop() {
    let f = Fixture::new();
    let target = f.storage.path().join("index-home");
    // Simulate a cloud client replacing another machine's symlink with a file.
    fs::write(f.root.path().join(".zvec-grep"), "cloud placeholder").expect("test fixture");
    fs::create_dir_all(f.user.path().join(".zvec-grep")).expect("test fixture");
    fs::write(
        f.config_path(),
        json!({"version":1,"log":{"level":"debug"}}).to_string(),
    )
    .expect("test fixture");
    f.index(&target);
    let root = fs::canonicalize(f.root.path()).expect("test fixture");
    let target = fs::canonicalize(target).expect("test fixture");
    assert_eq!(
        f.mapping()[root.to_str().expect("UTF-8 fixture path")],
        target.to_str().expect("UTF-8 fixture path")
    );
    let before = fs::read(f.config_path()).expect("test fixture");
    f.index(&target);
    assert_eq!(fs::read(f.config_path()).expect("test fixture"), before);
    let nested = f.root.path().join("src/nested");
    fs::create_dir_all(&nested).expect("test fixture");
    let output = f
        .command(&["--status", "--mode", "direct"])
        .current_dir(&nested)
        .output()
        .expect("test fixture");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status = String::from_utf8(output.stdout).expect("UTF-8 status");
    let reported_index_dir = status
        .lines()
        .find_map(|line| line.strip_prefix("  Index dir   "))
        .expect("Index dir status field");
    assert_eq!(
        fs::canonicalize(reported_index_dir).expect("reported index dir"),
        target,
        "{status}"
    );
    f.success(&["--index", "--drop", "--mode", "direct"]);
    assert!(f.mapping().is_null());
    let config: Value = serde_json::from_slice(&fs::read(f.config_path()).expect("test fixture"))
        .expect("test fixture");
    assert_eq!(config["log"]["level"], "debug");
    f.index(&target);
    assert!(target.join("manifest.json").exists());
    assert_eq!(
        fs::read_to_string(f.root.path().join(".zvec-grep")).expect("test fixture"),
        "cloud placeholder"
    );
}

#[test]
fn drop_missing_source_cleans_registered_storage_and_reports_outcome() {
    for scenario in ["renamed", "deleted", "both_deleted", "ancestors_deleted"] {
        let f = Fixture::new();
        let source = f.root.path().join("projects/app");
        fs::create_dir_all(&source).expect("source");
        let root = source.canonicalize().expect("registered root");
        let target = f.storage.path().join("index-home");
        f.success(&[
            "--index",
            source.to_str().expect("source path"),
            "--mode",
            "direct",
            "--index-dir",
            target.to_str().expect("storage path"),
        ]);
        let renamed = f.root.path().join("app-new");
        match scenario {
            "renamed" => fs::rename(&source, &renamed).expect("rename source"),
            "ancestors_deleted" => {
                fs::remove_dir_all(source.parent().expect("parent")).expect("delete parents");
            }
            _ => fs::remove_dir(&source).expect("delete source"),
        }
        if scenario == "both_deleted" {
            fs::remove_dir_all(&target).expect("delete storage");
        }
        // A missing child must not select the registered parent or modify configuration.
        let before = fs::read(f.config_path()).expect("config");
        let failed = f
            .command(&[
                "--index",
                source.join("missing-child").to_str().expect("child path"),
                "--drop",
                "--mode",
                "direct",
            ])
            .output()
            .expect("unknown root");
        assert!(!failed.status.success());
        assert_eq!(fs::read(f.config_path()).expect("config"), before);

        let output = f.success(&[
            "--index",
            source.to_str().expect("source path"),
            "--drop",
            "--mode",
            "direct",
        ]);
        let notice = String::from_utf8_lossy(&output.stdout);
        assert!(
            notice.contains("does not exist. Removed its index path mapping."),
            "{scenario}: {notice}"
        );
        assert!(
            notice.contains(if scenario == "both_deleted" {
                "No index data found at"
            } else {
                "Removed index data at"
            }),
            "{notice}"
        );
        assert!(
            notice.contains(
                target
                    .file_name()
                    .expect("storage name")
                    .to_str()
                    .expect("storage name")
            )
        );
        assert!(f.mapping()[root.to_str().expect("root path")].is_null());
        assert!(!target.join("manifest.json").exists());
        assert!(!target.join("index").exists());
        if scenario == "both_deleted" {
            assert!(!target.exists(), "drop must not recreate missing storage");
        }
        // The old storage location is now available to a different source root.
        fs::create_dir_all(&renamed).expect("new source");
        f.success(&[
            "--index",
            renamed.to_str().expect("new source path"),
            "--mode",
            "direct",
            "--index-dir",
            target.to_str().expect("storage path"),
        ]);
        assert!(target.join("manifest.json").is_file());
    }
}

#[test]
fn drop_missing_source_retains_mapping_when_storage_cleanup_fails() {
    let f = Fixture::new();
    let source = f.root.path().join("app");
    fs::create_dir(&source).expect("source");
    let target = f.storage.path().join("index-home");
    f.success(&[
        "--index",
        source.to_str().expect("source path"),
        "--mode",
        "direct",
        "--index-dir",
        target.to_str().expect("storage path"),
    ]);
    fs::remove_dir(&source).expect("delete source");
    // A directory at a file path produces a portable cleanup failure, including on Windows.
    let key = target.join("credentials.key");
    fs::create_dir(&key).expect("invalid credentials key");
    let before = fs::read(f.config_path()).expect("config");
    let args = [
        "--index",
        source.to_str().expect("source path"),
        "--drop",
        "--mode",
        "direct",
    ];
    let failed = f.command(&args).output().expect("failed drop");
    assert!(!failed.status.success());
    assert_eq!(fs::read(f.config_path()).expect("config"), before);
    fs::remove_dir(key).expect("repair cleanup target");
    f.success(&args);
    assert!(f.mapping().is_null());
    assert!(!target.join("manifest.json").exists());
}

#[test]
fn changing_default_storage_requires_drop() {
    let f = Fixture::new();
    let target = f.storage.path().join("index-home");
    let manifest = f.root.path().join(".zvec-grep/manifest.json");
    f.success(&["--index", "--mode", "direct"]);
    let before = fs::read(&manifest).expect("default index manifest");
    for rebuild in [false, true] {
        let mut command = f.command(&[
            "--index",
            "--mode",
            "direct",
            "--index-dir",
            target.to_str().expect("UTF-8 fixture path"),
        ]);
        if rebuild {
            command.arg("--rebuild");
        }
        let output = command.output().expect("test fixture");
        assert!(
            !output.status.success(),
            "existing default index must prevent relocation (rebuild={rebuild})"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("Drop the existing index"));
        assert_eq!(fs::read(&manifest).expect("default index manifest"), before);
        assert!(!target.exists());
        assert!(!f.config_path().exists());
    }
    f.success(&["--index", "--drop", "--mode", "direct"]);
    f.index(&target);
    assert!(!manifest.exists());
    assert!(target.join("manifest.json").exists());
    let root = fs::canonicalize(f.root.path()).expect("test fixture");
    assert_eq!(
        f.mapping()[root.to_str().expect("UTF-8 fixture path")],
        fs::canonicalize(target)
            .expect("test fixture")
            .to_str()
            .expect("UTF-8 fixture path")
    );
}

#[test]
fn changing_external_storage_requires_drop_and_unavailable_storage_never_falls_back() {
    let f = Fixture::new();
    let first = f.storage.path().join("first");
    let second = f.storage.path().join("second");
    f.index(&first);
    let failed = f
        .command(&[
            "--index",
            "--rebuild",
            "--mode",
            "direct",
            "--index-dir",
            second.to_str().expect("UTF-8 fixture path"),
        ])
        .output()
        .expect("test fixture");
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("Drop the existing index"));
    assert!(!second.exists());
    f.success(&["--index", "--drop", "--mode", "direct"]);
    f.index(&second);
    fs::rename(&second, f.storage.path().join("offline")).expect("test fixture");
    for rebuild in [false, true] {
        let mut command = f.command(&[
            "--index",
            "--mode",
            "direct",
            "--index-dir",
            second.to_str().expect("target"),
        ]);
        if rebuild {
            command.arg("--rebuild");
        }
        let output = command.output().expect("explicit unavailable target");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("unavailable"));
        assert!(
            !second.exists(),
            "must not recreate an unavailable registered directory"
        );
    }
    let output = f
        .command(&["--status", "--mode", "direct"])
        .output()
        .expect("test fixture");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unavailable"));
    assert!(!f.root.path().join(".zvec-grep").exists());
}

#[test]
fn invalid_targets_and_failed_config_write_do_not_start_indexing() {
    let f = Fixture::new();
    let occupied = f.storage.path().join("occupied");
    fs::create_dir(&occupied).expect("test fixture");
    fs::write(occupied.join("keep.txt"), "keep").expect("test fixture");
    for target in [f.root.path(), occupied.as_path()] {
        let output = f
            .command(&[
                "--index",
                "--mode",
                "direct",
                "--index-dir",
                target.to_str().expect("UTF-8 fixture path"),
            ])
            .output()
            .expect("test fixture");
        assert!(!output.status.success());
    }
    assert!(!f.config_path().exists());
    fs::create_dir_all(f.config_path()).expect("test fixture");
    let output = f
        .command(&[
            "--index",
            "--mode",
            "direct",
            "--index-dir",
            f.storage
                .path()
                .join("valid")
                .to_str()
                .expect("UTF-8 fixture path"),
        ])
        .output()
        .expect("test fixture");
    assert!(!output.status.success());
    assert!(!f.root.path().join(".zvec-grep").exists());
    assert!(!f.storage.path().join("valid/index").exists());
}

#[test]
fn invalid_index_options_do_not_register_storage() {
    let f = Fixture::new();
    let target = f.storage.path().join("index-home");
    for args in [["--fts-tokenizer", "not-a-tokenizer"], ["--glob", "["]] {
        let output = f
            .command(&[
                "--index",
                "--mode",
                "direct",
                "--index-dir",
                target.to_str().expect("UTF-8 fixture path"),
                args[0],
                args[1],
            ])
            .output()
            .expect("test fixture");
        assert!(!output.status.success(), "{args:?}");
        assert!(!f.config_path().exists(), "{args:?}");
        assert!(!target.exists(), "{args:?}");
    }
}

#[test]
fn registered_storage_cannot_be_shared_or_nested_for_another_workspace() {
    let f = Fixture::new();
    let other = tempdir().expect("test fixture");
    let target = f.storage.path().join("index-home");
    f.index(&target);
    let before = fs::read(f.config_path()).expect("test fixture");
    for path in [
        target.clone(),
        target.join("nested"),
        f.storage.path().to_path_buf(),
    ] {
        let output = f
            .command(&[
                "--index",
                "--mode",
                "direct",
                "--index-dir",
                path.to_str().expect("UTF-8 fixture path"),
            ])
            .current_dir(other.path())
            .output()
            .expect("test fixture");
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("overlaps"), "{stderr}");
        assert!(stderr.contains("--drop"), "{stderr}");
        assert_eq!(fs::read(f.config_path()).expect("test fixture"), before);
    }
}

#[test]
fn relative_internal_storage_is_excluded_from_subsequent_indexing() {
    let f = Fixture::new();
    f.success(&[
        "--index",
        "--mode",
        "direct",
        "--index-dir",
        "cache/index-home",
    ]);
    let target = fs::canonicalize(f.root.path().join("cache/index-home")).expect("test fixture");
    // Indexing its own manifest or this document would load an embedding model.
    fs::write(target.join("should-not-index.md"), "storage is not source").expect("test fixture");
    f.success(&["--index", "--mode", "direct"]);
    for args in [
        vec![
            "--rg",
            "storage is not source",
            "--mode",
            "direct",
            "--no-ignore",
            "--hidden",
        ],
        vec![
            "--rg",
            "--files",
            "--mode",
            "direct",
            "--no-ignore",
            "--hidden",
        ],
    ] {
        let output = f.command(&args).output().expect("raw search");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        if args.contains(&"--files") {
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
        } else {
            // rg treats an implicit search with no eligible input as an error.
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stderr).contains("No files were searched"));
        }
    }
    let root = fs::canonicalize(f.root.path()).expect("test fixture");
    assert_eq!(
        f.mapping()[root.to_str().expect("UTF-8 fixture path")],
        target.to_str().expect("UTF-8 fixture path")
    );
    let manifest: Value =
        serde_json::from_slice(&fs::read(target.join("manifest.json")).expect("test fixture"))
            .expect("test fixture");
    assert_eq!(
        manifest["sourceRoot"]["recordedPath"],
        root.to_str().expect("UTF-8 fixture path")
    );
    assert!(!f.root.path().join(".zvec-grep").exists());
}

#[test]
fn dropping_removes_the_override_and_next_index_uses_default_storage() {
    let f = Fixture::new();
    let external = f.storage.path().join("index-home");
    f.index(&external);
    f.success(&["--index", "--drop", "--mode", "direct"]);
    assert!(f.mapping().is_null());
    f.success(&["--index", "--mode", "direct"]);
    assert!(f.mapping().is_null());
    assert!(!external.join("manifest.json").exists());
    assert!(f.root.path().join(".zvec-grep/manifest.json").is_file());
}

#[test]
fn drop_clears_a_mapping_when_external_storage_was_already_removed() {
    let f = Fixture::new();
    let target = f.storage.path().join("index-home");
    f.index(&target);
    fs::remove_dir_all(&target).expect("test fixture");
    let output = f.success(&["--index", "--drop", "--mode", "direct"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Removed index path mapping"), "{stdout}");
    assert!(stdout.contains("No index data found at"), "{stdout}");
    assert!(f.mapping().is_null());
    assert!(!target.exists());
    assert!(!f.root.path().join(".zvec-grep").exists());
}

#[test]
fn default_storage_cannot_open_or_delete_another_workspaces_registered_directory() {
    let f = Fixture::new();
    let other = tempdir().expect("other source");
    let target = other.path().join(".zvec-grep");
    f.index(&target);
    let before = fs::read(target.join("manifest.json")).expect("original manifest");
    for args in [
        vec!["--index", "--mode", "direct"],
        vec!["--index", "--drop", "--mode", "direct"],
        vec!["--status", "--mode", "direct"],
    ] {
        let output = f
            .command(&args)
            .current_dir(other.path())
            .output()
            .expect("conflicting operation");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("overlaps"));
        assert_eq!(
            fs::read(target.join("manifest.json")).expect("original manifest retained"),
            before
        );
    }
}

#[test]
fn explicit_storage_cannot_be_nested_in_an_existing_default_index() {
    let f = Fixture::new();
    let other = tempdir().expect("other source");
    f.success(&["--index", "--mode", "direct"]);
    let target = f.root.path().join(".zvec-grep/index/nested");
    let output = f
        .command(&[
            "--index",
            "--mode",
            "direct",
            "--index-dir",
            target.to_str().expect("UTF-8 fixture path"),
        ])
        .current_dir(other.path())
        .output()
        .expect("conflicting index");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("overlaps"));
    assert!(!target.exists());
    assert!(!f.config_path().exists());
}

#[test]
fn centralized_storage_under_user_configuration_directory_is_allowed() {
    let f = Fixture::new();
    // Create a pre-existing HOME grant before centralized storage exists so both
    // leftover authorization.json and retained authorization.lock are exercised.
    let pre_grant = f
        .command(&[
            "--auth",
            "grant",
            ".",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
            "--embedding",
            "qwen/text-embedding-v4",
        ])
        .current_dir(f.user.path())
        .env("USER", "zg-centralized-test-user")
        .env("USERNAME", "zg-centralized-test-user")
        .output()
        .expect("initial home auth grant");
    assert!(
        pre_grant.status.success(),
        "{}",
        String::from_utf8_lossy(&pre_grant.stderr)
    );

    for (index, subdir) in ["indexes/project", "workspaces/project"]
        .into_iter()
        .enumerate()
    {
        let unrelated_in_home = f.user.path().join("work").join(subdir.replace('/', "-"));
        fs::create_dir_all(&unrelated_in_home).expect("unrelated repo in home");
        let target = f.user.path().join(".zvec-grep").join(subdir);
        f.index(&target);
        assert!(target.join("manifest.json").is_file());
        assert!(!f.root.path().join(".zvec-grep").exists());

        // Centralized storage under ~/.zvec-grep must not block ancestor discovery in HOME.
        for dir in [unrelated_in_home.as_path(), f.user.path()] {
            let status = f
                .command(&["--status", "--mode", "direct"])
                .current_dir(dir)
                .output()
                .expect("status in home");
            assert!(
                status.status.success(),
                "{}: {}",
                dir.display(),
                String::from_utf8_lossy(&status.stderr)
            );
        }
        assert_home_auth_behavior(&f, index == 0);
        assert_unrelated_subdir_auth_behavior(&f, &unrelated_in_home);

        f.success(&["--index", "--drop", "--mode", "direct"]);
        assert!(f.mapping().is_null());

        // Dropping the last centralized storage must leave HOME and subdirs inspectable.
        for dir in [unrelated_in_home.as_path(), f.user.path()] {
            let status = f
                .command(&["--status", "--mode", "direct"])
                .current_dir(dir)
                .output()
                .expect("post-drop status in home");
            assert!(
                status.status.success(),
                "post-drop {}: {}",
                dir.display(),
                String::from_utf8_lossy(&status.stderr)
            );
        }
    }
    for reserved_subdir in [
        "locks/project",
        "daemon/project",
        "models/project",
        "index/project",
        "Index/project",
        "temp/project",
        "Temp/project",
    ] {
        let reserved = f.user.path().join(".zvec-grep").join(reserved_subdir);
        let failed = f
            .command(&[
                "--index",
                "--mode",
                "direct",
                "--index-dir",
                reserved.to_str().expect("reserved path"),
            ])
            .output()
            .expect("reserved global path");
        assert!(
            !failed.status.success(),
            "reserved global subdir must fail: {reserved_subdir}"
        );
    }
}

#[test]
fn home_auth_under_indexed_ancestor_does_not_leak_to_parent() {
    let f = Fixture::new();
    let parent = tempdir().expect("parent workspace");
    let home = parent.path().join("home");
    fs::create_dir(&home).expect("nested home");

    let run = |dir: &Path, args: &[&str]| {
        let mut command = f.command(args);
        command
            .current_dir(dir)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("ZVEC_GREP_HOME", home.join("daemon"))
            .env("USER", "zg-nested-home-user")
            .env("USERNAME", "zg-nested-home-user");
        command.output().expect("command")
    };

    let parent_grant = run(
        parent.path(),
        &[
            "--auth",
            "grant",
            ".",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
            "--embedding",
            "qwen/text-embedding-v4",
        ],
    );
    assert!(
        parent_grant.status.success(),
        "{}",
        String::from_utf8_lossy(&parent_grant.stderr)
    );

    let centralized = home.join(".zvec-grep/indexes/project");
    let indexed = run(
        f.root.path(),
        &[
            "--index",
            "--mode",
            "direct",
            "--index-dir",
            centralized.to_str().expect("centralized path"),
        ],
    );
    assert!(
        indexed.status.success(),
        "{}",
        String::from_utf8_lossy(&indexed.stderr)
    );

    let home_status = run(&home, &["--auth", "status", "--color", "never"]);
    assert!(
        home_status.status.success(),
        "{}",
        String::from_utf8_lossy(&home_status.stderr)
    );
    assert!(
        String::from_utf8_lossy(&home_status.stdout).contains("not authorized"),
        "{}",
        String::from_utf8_lossy(&home_status.stdout)
    );

    let home_revoke = run(&home, &["--auth", "revoke"]);
    assert!(
        home_revoke.status.success(),
        "{}",
        String::from_utf8_lossy(&home_revoke.stderr)
    );
    let parent_status = run(parent.path(), &["--auth", "status", "--color", "never"]);
    assert!(parent_status.status.success());
    assert!(
        String::from_utf8_lossy(&parent_status.stdout).contains("qwen/text-embedding-v4"),
        "revoking HOME must not remove parent workspace grant"
    );

    let home_grant = run(
        &home,
        &[
            "--auth",
            "grant",
            ".",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
            "--embedding",
            "qwen/text-embedding-v4",
        ],
    );
    assert!(!home_grant.status.success());
    assert!(
        String::from_utf8_lossy(&home_grant.stderr).contains("overlaps"),
        "{}",
        String::from_utf8_lossy(&home_grant.stderr)
    );
}

fn assert_home_auth_behavior(f: &Fixture, expect_existing_grant: bool) {
    let home_status = f
        .command(&["--auth", "status", "--color", "never"])
        .current_dir(f.user.path())
        .env("USER", "zg-centralized-test-user")
        .env("USERNAME", "zg-centralized-test-user")
        .output()
        .expect("home auth status");
    assert!(
        home_status.status.success(),
        "{}",
        String::from_utf8_lossy(&home_status.stderr)
    );
    let stdout = String::from_utf8_lossy(&home_status.stdout);
    if expect_existing_grant {
        assert!(stdout.contains("qwen/text-embedding-v4"), "{stdout}");
    } else {
        assert!(stdout.contains("not authorized"), "{stdout}");
    }
    let home_revoke = f
        .command(&["--auth", "revoke"])
        .current_dir(f.user.path())
        .output()
        .expect("home auth revoke");
    assert!(
        home_revoke.status.success(),
        "{}",
        String::from_utf8_lossy(&home_revoke.stderr)
    );
    let home_grant = f
        .command(&[
            "--auth",
            "grant",
            ".",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
            "--embedding",
            "qwen/text-embedding-v4",
        ])
        .current_dir(f.user.path())
        .env("USER", "zg-centralized-test-user")
        .env("USERNAME", "zg-centralized-test-user")
        .output()
        .expect("home auth grant");
    assert!(!home_grant.status.success());
    assert!(
        String::from_utf8_lossy(&home_grant.stderr).contains("overlaps"),
        "{}",
        String::from_utf8_lossy(&home_grant.stderr)
    );
}

fn assert_unrelated_subdir_auth_behavior(f: &Fixture, dir: &Path) {
    let auth_status = f
        .command(&["--auth", "status", "--color", "never"])
        .current_dir(dir)
        .output()
        .expect("auth status in home");
    assert!(
        auth_status.status.success(),
        "{}",
        String::from_utf8_lossy(&auth_status.stderr)
    );
    assert!(String::from_utf8_lossy(&auth_status.stdout).contains("not authorized"));
    let auth_grant = f
        .command(&[
            "--auth",
            "grant",
            ".",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
            "--embedding",
            "qwen/text-embedding-v4",
        ])
        .current_dir(dir)
        .env("USER", "zg-centralized-test-user")
        .env("USERNAME", "zg-centralized-test-user")
        .output()
        .expect("auth grant in home");
    assert!(
        auth_grant.status.success(),
        "{}",
        String::from_utf8_lossy(&auth_grant.stderr)
    );
    let auth_revoke = f
        .command(&["--auth", "revoke"])
        .current_dir(dir)
        .output()
        .expect("auth revoke in home");
    assert!(
        auth_revoke.status.success(),
        "{}",
        String::from_utf8_lossy(&auth_revoke.stderr)
    );
}
