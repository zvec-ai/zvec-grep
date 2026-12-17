//! End-to-end coverage of managed grep on immutable Git revisions.

use std::{
    error::Error,
    fs,
    process::{Command, Output},
};

use tempfile::TempDir;

struct Repo {
    root: TempDir,
    user: TempDir,
}

impl Repo {
    fn new() -> Self {
        let repo = Self {
            root: TempDir::new().expect("workspace"),
            user: TempDir::new().expect("test home"),
        };
        repo.git(&["init", "-q"]);
        repo
    }

    fn command(&self, executable: &str) -> Command {
        let mut command = Command::new(executable);
        command
            .current_dir(self.root.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("XDG_CONFIG_HOME", self.user.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("ZVEC_GREP_HOME", self.user.path().join("runtime"))
            .env("NO_COLOR", "1");
        for key in [
            "GIT_CONFIG_GLOBAL",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "ZVEC_GREP_MODE",
            "ZVEC_GREP_EMBEDDING",
        ] {
            command.env_remove(key);
        }
        command
    }

    fn git(&self, args: &[&str]) -> Output {
        let output = self
            .command("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", message]);
    }

    // Write raw names directly to the index, independent of filesystem encoding.
    fn commit_entries(&self, entries: &[u8]) -> Result<(), Box<dyn Error>> {
        let records = self.user.path().join("entries");
        fs::write(&records, entries)?;
        let update = self
            .command("git")
            .args(["update-index", "-z", "--index-info"])
            .stdin(fs::File::open(records)?)
            .output()?;
        assert!(update.status.success(), "{update:?}");
        self.git(&["commit", "-qm", "non-UTF-8 names"]);
        Ok(())
    }

    fn zg(&self, mode: &str) -> Command {
        let mut command = self.command(env!("CARGO_BIN_EXE_zg"));
        command.args(["--mode", mode, "--rg"]);
        command
    }

    fn search(&self, mode: &str, rev: &str, args: &[&str]) -> String {
        let output = self
            .zg(mode)
            .args(["--rev", rev])
            .args(args)
            .output()
            .expect("run zg");
        assert!(output.status.success(), "{mode} {rev} {args:?}: {output:?}");
        String::from_utf8(output.stdout).expect("UTF-8 results")
    }
}

fn diagnostics(output: &Output) -> serde_json::Value {
    assert!(output.status.success(), "{output:?}");
    let stderr = std::str::from_utf8(&output.stderr).expect("UTF-8 diagnostics");
    let diagnostics = stderr
        .lines()
        .find_map(|line| line.strip_prefix("Diagnostics: "))
        .unwrap_or_else(|| panic!("missing diagnostics: {stderr}"));
    let value: serde_json::Value = serde_json::from_str(diagnostics).expect("diagnostics JSON");
    value["rg"].clone()
}

#[test]
fn revision_and_context_ignore_checkout_changes_in_both_modes() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    let file = root.join("source.txt");
    fs::write(&file, "before\nneedle old\nafter \t\n")?;
    fs::write(root.join("removed.txt"), "needle gone")?;
    repo.commit("base");
    fs::write(&file, "needle current \t\n")?;
    fs::remove_file(root.join("removed.txt"))?;
    repo.commit("head");
    fs::write(&file, "needle dirty\n")?;
    fs::write(root.join("untracked.txt"), "needle extra\n")?;

    for mode in ["direct", "server"] {
        assert_eq!(
            repo.search(mode, "HEAD^", &["-C1", "-F", "needle"]),
            "removed.txt\n  1: needle gone\n\nsource.txt\n  1: before\nneedle old\nafter \t\n"
        );
        assert_eq!(
            repo.search(mode, "HEAD", &["-F", "needle"]),
            "source.txt\n  1: needle current \t\n"
        );
        let local = repo
            .zg(mode)
            .args(["-nH", "--sort", "path", "-F", "needle"])
            .output()?;
        assert!(local.status.success(), "{local:?}");
        assert_eq!(
            local.stdout,
            b"source.txt:1:needle dirty\nuntracked.txt:1:needle extra\n"
        );
    }
    assert_eq!(fs::read_to_string(&file)?, "needle dirty\n");
    assert!(!root.join(".zvec-grep").exists());
    assert!(!repo.user.path().join("runtime").exists());
    Ok(())
}

#[test]
fn attached_booleans_before_revision_keep_search_on_the_git_tree() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let file = repo.root.path().join("source.txt");
    fs::write(&file, "needle committed\n")?;
    repo.commit("base");
    fs::write(&file, "needle dirty\n")?;

    for mode in ["direct", "server", "auto"] {
        for flag in [
            "--hidden=true",
            "--hidden=false",
            "--no-ignore=true",
            "--no-ignore=false",
            "--follow=false",
        ] {
            let output = repo
                .zg(mode)
                .args([flag, "--rev", "HEAD", "needle"])
                .output()?;
            assert!(output.status.success(), "{mode} {flag}: {output:?}");
            assert_eq!(output.stdout, b"source.txt\n  1: needle committed\n");
        }
    }
    Ok(())
}

#[test]
fn multiline_context_prints_only_requested_line_endings() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    fs::write(repo.root.path().join("blank"), "before\nneedle\n\nafter\n")?;
    fs::write(repo.root.path().join("eof"), "before\nneedle \t\r\n")?;
    repo.commit("line endings");

    for mode in ["direct", "server"] {
        for (context, expected) in [("-B1", "before\nneedle\n"), ("-C1", "before\nneedle\n\n")] {
            assert_eq!(
                repo.search(mode, "HEAD", &["-U", context, r"needle\n", "blank"]),
                format!("blank\n  1: {expected}")
            );
        }
        assert_eq!(
            repo.search(mode, "HEAD", &["-U", "-C1", r"needle \t\r\n", "eof"]),
            "eof\n  1: before\nneedle \t\r\n"
        );
    }
    Ok(())
}

#[test]
fn full_commit_id_needs_no_git_executable_and_ignores_replacements() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    fs::create_dir(root.join("src"))?;
    fs::write(root.join("src/old.txt"), "needle original\n")?;
    fs::write(root.join("outside.txt"), "needle outside\n")?;
    repo.commit("original");
    let sha = String::from_utf8(repo.git(&["rev-parse", "HEAD"]).stdout)?;
    fs::rename(root.join("src/old.txt"), root.join("src/new.txt"))?;
    repo.commit("rename");
    repo.git(&["replace", sha.trim(), "HEAD"]);

    for path in ["src/old.txt", "src/"] {
        let output = repo
            .zg("direct")
            .env("PATH", repo.user.path())
            .args([
                "--debug",
                "--rev",
                sha.trim(),
                "-F",
                "-e",
                "needle",
                "--",
                path,
            ])
            .output()?;
        assert_eq!(diagnostics(&output)["backend"], "grep-gix");
        assert_eq!(output.stdout, b"src/old.txt\n  1: needle original\n");
    }
    Ok(())
}

#[test]
fn parallel_queries_keep_git_order_per_file_limits_and_unique_paths() -> Result<(), Box<dyn Error>>
{
    let repo = Repo::new();
    let root = repo.root.path();
    fs::create_dir_all(root.join("src/deep"))?;
    fs::write(root.join("src/deep.rs"), "Needle first\n")?;
    fs::write(root.join("src/ignored.go"), "Needle ignored\n")?;
    fs::write(root.join("outside.rs"), "Needle outside\n")?;
    // The sibling deep.rs sorts before deep/ by Git tree byte order.
    let mut rows = vec![String::from("src/deep.rs\n  1: Needle first\n")];
    for i in 0..129 {
        let name = format!("src/deep/{i:03}.rs");
        fs::write(root.join(&name), format!("Needle {i}\nneedle more\n"))?;
        rows.push(format!("{name}\n  1: Needle {i}\n"));
    }
    repo.commit("paths");
    let expected = rows.join("\n");
    for (mode, threads) in [("direct", "-j1"), ("server", "-j4")] {
        let output = repo
            .zg(mode)
            .args([
                "--debug",
                "--rev",
                "HEAD",
                threads,
                "-i",
                "-m1",
                "-g",
                "*.rs",
                r"^needle\s+\w+$",
                "src/deep/001.rs",
                "missing",
                "src",
                "src/deep",
            ])
            .output()?;
        let rg = diagnostics(&output);
        assert_eq!(rg["missing_paths"], serde_json::json!(["missing"]));
        assert_eq!(rg["truncated"], true);
        assert_eq!(String::from_utf8(output.stdout)?, expected);
    }
    Ok(())
}

#[test]
fn suffix_filters_respect_hidden_files_glob_rules_and_depth() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    fs::create_dir(root.join("src"))?;
    fs::write(root.join(".rs"), "needle")?;
    fs::write(root.join("src/lib.rs"), "needle")?;
    fs::write(root.join("src/example.RS"), "needle")?;
    fs::write(root.join("src/example.rs.bak"), "needle plus")?;
    repo.commit("tracked");
    fs::write(root.join(".gitignore"), "src/\n")?;

    let dotfile = ".rs\n  1: needle\n";
    let rust = ".rs\n  1: needle\n\nsrc/lib.rs\n  1: needle\n";
    let both = ".rs\n  1: needle\n\nsrc/example.RS\n  1: needle\n\nsrc/lib.rs\n  1: needle\n";
    let cases: &[(&[&str], &str)] = &[
        (&["-g", "*.rs", "needle"], rust),
        (&["--max-filesize", "6", "needle"], both),
        (&["--max-filesize", "0", "needle"], "No matches.\n"),
        (&["-g", "*.rs", "--max-depth", "1", "needle"], dotfile),
        (&["-g", "*.rs", "-g", "!src/", "needle"], dotfile),
        (&["--iglob", "*.rs", "needle"], both),
        (&["-g", "*.[rR][sS]", "needle"], both),
        (&["needle", "src/lib.rs/"], "No matches.\n"),
    ];
    for &(args, expected) in cases {
        assert_eq!(repo.search("direct", "HEAD", args), expected, "{args:?}");
    }
    Ok(())
}

#[test]
fn directory_exclusions_start_below_each_explicit_search_path() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    fs::create_dir_all(root.join("src/nested"))?;
    let file = "src/nested/file.txt";
    fs::write(root.join(file), "needle\n")?;
    repo.commit("nested");

    let hit = "src/nested/file.txt\n  1: needle\n";
    let none = "No matches.\n";
    let cases: &[(&[&str], &str)] = &[
        (&["-g", "!src/", "needle"], none),
        (&["-g", "!src/", "needle", "."], none),
        (&["-g", "!src/", "needle", "src"], hit),
        (&["-g", "!src/", "needle", "src/nested"], hit),
        (&["-g", "!src/", "needle", file], hit),
        (&["-g", "!src/", "needle", ".", "src/nested"], hit),
        (&["-g", "!src/nested/", "needle", "src"], none),
        (&["-g", "!*.txt", "needle", "src/nested"], none),
        (&["-g", "!*.txt", "needle", file], hit),
        (&["-t", "rust", "needle", file], hit),
    ];
    for &(args, expected) in cases {
        let local = repo.zg("direct").arg("--limit=1").args(args).output()?;
        assert!(local.status.success(), "{args:?}: {local:?}");
        // Worktree paths use native separators. Git tree paths always use '/'.
        let worktree = String::from_utf8(local.stdout)?.replace('\\', "/");
        assert_eq!(worktree, expected, "{args:?}");
        assert_eq!(repo.search("direct", "HEAD", args), expected, "{args:?}");
    }
    Ok(())
}

#[test]
fn revision_paths_observe_entries_even_without_searchable_files() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    fs::write(repo.root.path().join("file"), "needle\n")?;
    repo.commit("base");
    let blob = String::from_utf8(repo.git(&["rev-parse", "HEAD:file"]).stdout)?;
    let commit = String::from_utf8(repo.git(&["rev-parse", "HEAD"]).stdout)?;
    for entry in [
        format!("120000,{},links/link", blob.trim()),
        format!("160000,{},modules/sub", commit.trim()),
    ] {
        repo.git(&["update-index", "--add", "--cacheinfo", &entry]);
    }
    repo.git(&["commit", "-qm", "links only"]);

    for paths in [
        &["links", "modules"][..],
        &[".", "links", "modules", "links/link", "modules/sub"],
    ] {
        let output = repo
            .zg("direct")
            .args(["--debug", "--rev", "HEAD", "-g", "*.rs", "needle", "--"])
            .args(paths)
            .args(["missing", "modules/sub/child", "file/"])
            .output()?;
        let rg = diagnostics(&output);
        assert_eq!(rg["searched_paths"], serde_json::json!(paths));
        assert_eq!(
            rg["missing_paths"],
            serde_json::json!(["missing", "modules/sub/child", "file/"])
        );
        assert_eq!(output.stdout, b"No matches.\n");
    }
    Ok(())
}

#[test]
fn non_utf8_symlink_and_gitlink_names_do_not_hide_matches() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    fs::write(repo.root.path().join("hit.rs"), "needle\n")?;
    repo.commit("base");
    let blob = String::from_utf8(repo.git(&["rev-parse", "HEAD:hit.rs"]).stdout)?;
    let commit = String::from_utf8(repo.git(&["rev-parse", "HEAD"]).stdout)?;
    let mut entries = format!("120000 {}\tlink", blob.trim()).into_bytes();
    entries.extend_from_slice(b"\xff\0");
    entries.extend_from_slice(format!("160000 {}\tmodule", commit.trim()).as_bytes());
    entries.extend_from_slice(b"\xff\0");
    repo.commit_entries(&entries)?;
    assert_eq!(
        repo.search("direct", "HEAD", &["-F", "-g", "*.rs", "needle"]),
        "hit.rs\n  1: needle\n"
    );
    Ok(())
}

#[test]
fn non_utf8_paths_do_not_hide_matches_or_warn_when_excluded() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    fs::write(repo.root.path().join("hit.rs"), "needle\n")?;
    fs::write(repo.root.path().join("other.rs"), "unique\n")?;
    repo.commit("base");
    let blob = String::from_utf8(repo.git(&["rev-parse", "HEAD:hit.rs"]).stdout)?;
    let mut entries = Vec::new();
    for name in [
        b"noise-\xff.bin".as_slice(),
        b"noise-\xfe.bin",
        b"dir-\xff/noise.bin",
    ] {
        entries.extend_from_slice(format!("100644 {}\t", blob.trim()).as_bytes());
        entries.extend_from_slice(name);
        entries.push(0);
    }
    repo.commit_entries(&entries)?;
    assert_eq!(
        repo.search("direct", "HEAD", &["unique"]),
        "other.rs\n  1: unique\n"
    );
    for filter in [
        ["-g", "*.rs"],
        ["--iglob", "*.RS"],
        ["-g", "!*.bin"],
        ["-t", "rust"],
    ] {
        let filtered = repo
            .zg("direct")
            .args(["--rev", "HEAD", "-F", filter[0], filter[1], "needle"])
            .output()?;
        assert!(filtered.status.success(), "{filtered:?}");
        assert_eq!(filtered.stdout, b"hit.rs\n  1: needle\n");
        assert!(filtered.stderr.is_empty(), "{filtered:?}");
    }
    let head = String::from_utf8(repo.git(&["rev-parse", "HEAD"]).stdout)?;
    for (mode, rev) in [
        ("direct", "HEAD"),
        ("server", head.trim()),
        ("auto", "HEAD"),
    ] {
        let output = repo
            .zg(mode)
            .args(["--debug", "--rev", rev, "needle"])
            .output()?;
        let rg = diagnostics(&output);
        assert_eq!(rg["truncated"], false);
        #[cfg(unix)]
        {
            assert_eq!(
                output.stdout,
                concat!(
                    "\"dir-\\xff/noise.bin\"\n  1: needle\n\n",
                    "hit.rs\n  1: needle\n\n",
                    "\"noise-\\xfe.bin\"\n  1: needle\n\n",
                    "\"noise-\\xff.bin\"\n  1: needle\n"
                )
                .as_bytes()
            );
            assert!(rg.get("skipped_non_utf8_paths").is_none());
        }
        #[cfg(not(unix))]
        {
            assert_eq!(output.stdout, b"hit.rs\n  1: needle\n");
            assert_eq!(rg["skipped_non_utf8_paths"], 3);
            assert!(String::from_utf8(output.stderr)?.contains("Warning: skipped 3 Git paths"));
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn revision_results_preserve_non_utf8_path_bytes_on_the_wire() -> Result<(), Box<dyn Error>> {
    use std::os::unix::ffi::OsStrExt;
    use zg_engine::api::context::{ContextOptions, ContextResult};

    let repo = Repo::new();
    fs::write(repo.root.path().join("file"), "needle\n")?;
    repo.commit("base");
    let blob = String::from_utf8(repo.git(&["rev-parse", "HEAD:file"]).stdout)?;
    let mut entry = format!("100644 {}\t", blob.trim()).into_bytes();
    entry.extend_from_slice(b"dir-\xff/file\0");
    repo.commit_entries(&entry)?;
    let engine = zg_engine::ZvecGrep::new();
    let result = engine
        .context(ContextOptions {
            root: Some(repo.root.path().to_owned()),
            rg: true,
            revision: Some("HEAD".into()),
            query: Some("needle".into()),
            ..ContextOptions::default()
        })
        .await?;
    engine.close();
    let wire = serde_json::to_value(&result)?;
    assert_eq!(wire["items"][1]["relative_path"], "file");
    let decoded: ContextResult = serde_json::from_value(wire)?;
    assert_eq!(
        decoded.items[0].relative_path.as_os_str().as_bytes(),
        b"dir-\xff/file"
    );
    assert_eq!(decoded.items, result.items);
    Ok(())
}

#[test]
fn decode_bom_and_skip_binary_files_links_and_submodules() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    let bytes = "\u{feff}before\nneedle decoded\nafter\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    fs::write(root.join("utf16.txt"), bytes)?;
    fs::write(root.join("binary"), b"\0needle binary\n")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("needle alias", root.join("link"))?;
    repo.git(&["add", "-A"]);
    let hash = String::from_utf8(repo.git(&["hash-object", "--stdin"]).stdout)?;
    let absent = "1".repeat(hash.trim().len());
    repo.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{absent},submodule"),
    ]);
    repo.git(&["commit", "-qm", "encoded"]);
    fs::remove_file(root.join("utf16.txt"))?;
    assert_eq!(
        repo.search("direct", "HEAD", &["-F", "-C1", "needle"]),
        "utf16.txt\n  1: before\nneedle decoded\nafter\n"
    );
    assert_eq!(
        repo.search("direct", "HEAD", &["needle", "submodule/missing"]),
        "No matches.\n"
    );
    Ok(())
}

#[test]
fn invalid_revisions_and_escaping_paths_never_search_the_worktree() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    fs::write(repo.root.path().join("file"), "needle")?;
    repo.commit("base");
    for (rev, path) in [("missing", "."), ("HEAD:file", "."), ("HEAD", "../file")] {
        let output = repo
            .zg("direct")
            .args(["--rev", rev, "needle", path])
            .output()?;
        assert!(!output.status.success(), "{rev} {path}: {output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }
    Ok(())
}
