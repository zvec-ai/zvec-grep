//! End-to-end coverage of managed grep on immutable Git revisions.

use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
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

    fn search_via(&self, mode: &str, rev: &str, args: &[&str], backend: &str) -> String {
        let output = self
            .zg(mode)
            .args(["--debug", "--rev", rev])
            .args(args)
            .output()
            .expect("search revision");
        assert_eq!(
            diagnostics(&output)["backend"],
            backend,
            "{mode} {rev} {args:?}"
        );
        String::from_utf8(output.stdout).expect("UTF-8 results")
    }

    fn rg_index(&self, mode: &str, args: &[&str]) -> String {
        let output = self
            .command(env!("CARGO_BIN_EXE_zg"))
            .args(["--mode", mode, "--index", "--rg"])
            .args(args)
            .output()
            .expect("manage revision index");
        assert!(output.status.success(), "{mode} {args:?}: {output:?}");
        String::from_utf8(output.stdout).expect("index summary")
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
        let local = repo.zg(mode).args(["-F", "needle"]).output()?;
        assert!(local.status.success(), "{local:?}");
        assert_eq!(
            local.stdout,
            b"source.txt\n  1: needle dirty\n\nuntracked.txt\n  1: needle extra\n"
        );
    }
    assert_eq!(fs::read_to_string(&file)?, "needle dirty\n");
    assert!(!root.join(".zvec-grep").exists());
    assert!(!repo.user.path().join("runtime").exists());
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
        let local = repo.zg("direct").args(args).output()?;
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
fn excluded_non_utf8_files_do_not_hide_matches() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    fs::write(repo.root.path().join("hit.rs"), "needle\n")?;
    repo.commit("base");
    let blob = String::from_utf8(repo.git(&["rev-parse", "HEAD:hit.rs"]).stdout)?;
    let mut entries = Vec::new();
    for name in [b"noise-\xff.bin".as_slice(), b"dir-\xff/noise.bin"] {
        entries.extend_from_slice(format!("100644 {}\t", blob.trim()).as_bytes());
        entries.extend_from_slice(name);
        entries.push(0);
    }
    repo.commit_entries(&entries)?;
    for filter in [
        ["-g", "*.rs"],
        ["--iglob", "*.RS"],
        ["-g", "!*.bin"],
        ["-t", "rust"],
    ] {
        assert_eq!(
            repo.search("direct", "HEAD", &["-F", filter[0], filter[1], "needle"]),
            "hit.rs\n  1: needle\n"
        );
    }
    let selected = repo
        .zg("direct")
        .args(["--rev", "HEAD", "-g", "*.bin", "needle"])
        .output()?;
    assert!(!selected.status.success());
    assert!(String::from_utf8(selected.stderr)?.contains("requires UTF-8 paths"));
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

fn index_files(dir: &Path) -> std::io::Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            files.extend(index_files(&path)?);
        } else {
            let bytes = fs::read(&path)?;
            files.insert(path, bytes);
        }
    }
    Ok(files)
}

#[test]
fn revision_index_queries_match_git_blobs_without_writes() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    fs::create_dir(root.join("src"))?;
    fs::write(root.join("a.rs"), "needle old")?;
    fs::write(root.join("gone"), "needle deleted")?;
    fs::write(root.join("src/original.rs"), "needle shared")?;
    fs::write(root.join("shared.txt"), "needle shared")?;
    fs::write(root.join("binary"), b"\0needle binary")?;
    repo.commit("base");

    fs::write(root.join("a.rs"), "before\nneedle new \t\nafter\n")?;
    fs::remove_file(root.join("gone"))?;
    fs::rename(root.join("src/original.rs"), root.join("src/moved.rs"))?;
    fs::write(root.join("added.txt"), "needle added\nneedle again\n")?;
    repo.commit("head");
    fs::write(root.join("a.rs"), "needle dirty")?;
    fs::write(root.join("untracked"), "needle untracked")?;

    let query = ["-m1", "needle"];
    let expected = concat!(
        "a.rs\n  2: needle new \t\n\nadded.txt\n  1: needle added\n\n",
        "shared.txt\n  1: needle shared\n\nsrc/moved.rs\n  1: needle shared\n",
    );
    assert_eq!(
        repo.search_via("direct", "HEAD", &query, "grep-gix"),
        expected
    );
    let home = repo.user.path().join("runtime");
    assert!(!home.exists());

    for (build, backend) in [(&["--rev", "HEAD^"][..], "grep-delta"), (&[], "grep-index")] {
        repo.rg_index("server", build);
        let before = index_files(&home)?;
        for mode in ["direct", "server", "auto"] {
            assert_eq!(repo.search_via(mode, "HEAD", &query, backend), expected);
        }
        let cases: &[(&[&str], &str)] = &[
            (&["-m1", "needle", "."], expected),
            (
                &["--max-filesize", "13", "needle"],
                "shared.txt\n  1: needle shared\n\nsrc/moved.rs\n  1: needle shared\n",
            ),
            (&["--max-filesize", "0", "needle"], "No matches.\n"),
            (
                &["-C1", "needle new"],
                "a.rs\n  1: before\nneedle new \t\nafter\n",
            ),
        ];
        for &(args, matches) in cases {
            assert_eq!(
                repo.search_via("direct", "HEAD", args, backend),
                matches,
                "{args:?}"
            );
        }
        assert_eq!(
            repo.search_via(
                "server",
                "HEAD",
                &["--limit", "2", "-m1", "needle"],
                backend
            ),
            "a.rs\n  2: needle new \t\n\nadded.txt\n  1: needle added\n"
        );
        assert_eq!(
            repo.search(
                "direct",
                "HEAD",
                &["-g", "*.rs", "--max-filesize", "13", "needle"]
            ),
            "src/moved.rs\n  1: needle shared\n"
        );
        assert_eq!(
            repo.search_via("direct", "HEAD^", &["needle old"], "grep-index"),
            "a.rs\n  1: needle old\n"
        );
        for path in ["src", "src/moved.rs"] {
            assert_eq!(
                repo.search_via("server", "HEAD", &["needle", path], "grep-gix"),
                "src/moved.rs\n  1: needle shared\n"
            );
        }
        assert_eq!(index_files(&home)?, before);
    }
    let local = repo.zg("auto").args(["needle dirty"]).output()?;
    assert!(local.status.success(), "{local:?}");
    assert_eq!(local.stdout, b"a.rs\n  1: needle dirty\n");
    assert!(!root.join(".zvec-grep").exists());
    Ok(())
}

#[test]
fn oversized_blobs_stay_in_git_alongside_cached_and_empty_blobs() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    fs::write(root.join("small"), "needle small")?;
    repo.commit("small");
    repo.rg_index("direct", &[]);

    let mut large = b"needle large\n".to_vec();
    large.resize(4 * 1024 * 1024 + 1, b'x');
    fs::write(root.join("large"), large)?;
    fs::write(root.join("empty"), "")?;
    repo.commit("large and empty");
    fs::remove_file(root.join("large"))?;
    let expected = "large\n  1: needle large\n\nsmall\n  1: needle small\n";
    for (backend, reused) in [("grep-delta", 1), ("grep-index", 2)] {
        assert_eq!(
            repo.search_via("direct", "HEAD", &["needle"], backend),
            expected
        );
        let summary = repo.rg_index("direct", &[]);
        assert!(
            summary.contains(&format!("{reused} reused blobs, 0 new blob bytes")),
            "{summary}"
        );
    }
    Ok(())
}

#[test]
fn incremental_builds_keep_shared_blobs_after_tree_eviction() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    fs::write(repo.root.path().join("shared"), "needle shared")?;
    for version in 1..=4 {
        let text = format!("needle version {version}");
        fs::write(repo.root.path().join("version"), &text)?;
        repo.commit(&text);
        let summary = repo.rg_index("direct", &[]);
        if version > 1 {
            assert!(
                summary.contains(&format!("{} new blob bytes", text.len())),
                "{summary}"
            );
        }
    }
    for depth in 0..4 {
        let backend = if depth == 3 {
            "grep-delta"
        } else {
            "grep-index"
        };
        let rev = format!("HEAD~{depth}");
        assert_eq!(
            repo.search_via("server", &rev, &["needle"], backend),
            format!(
                "shared\n  1: needle shared\n\nversion\n  1: needle version {}\n",
                4 - depth
            )
        );
    }
    Ok(())
}

#[test]
fn busy_or_corrupt_index_falls_back_to_git() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let file = repo.root.path().join("file");
    fs::write(&file, "needle original")?;
    repo.commit("base");
    fs::write(&file, "needle dirty")?;
    let home = repo.user.path().join("custom");
    let storage = home.to_str().expect("UTF-8 home");
    let query = ["--home", storage, "needle"];
    let expected = "file\n  1: needle original\n";
    repo.rg_index("auto", &["--home", storage]);
    assert_eq!(
        repo.search_via("server", "HEAD", &query, "grep-index"),
        expected
    );
    assert_eq!(
        repo.search_via("direct", "HEAD", &["needle"], "grep-gix"),
        expected
    );
    let files = index_files(&home)?;
    let lock_path = files
        .keys()
        .find(|path| path.ends_with("lock"))
        .expect("index lock");
    let writer = fs::File::options().read(true).write(true).open(lock_path)?;
    writer.lock()?;
    std::thread::scope(|scope| {
        // Release the lock even if a regression makes the child wait for it.
        let (done, release) = std::sync::mpsc::channel::<()>();
        scope.spawn(move || {
            let _ = release.recv_timeout(std::time::Duration::from_secs(30));
            drop(writer);
        });
        assert_eq!(
            repo.search_via("direct", "HEAD", &query, "grep-gix"),
            expected
        );
        drop(done);
    });
    assert_eq!(
        repo.search_via("direct", "HEAD", &query, "grep-index"),
        expected
    );
    let (pack, _) = files
        .iter()
        .find(|(_, data)| data.as_slice() == b"needle original")
        .expect("one packed blob");
    fs::write(pack, "needle tampered")?;
    assert_eq!(
        repo.search_via("direct", "HEAD", &query, "grep-gix"),
        expected
    );
    assert_eq!(fs::read(pack)?, b"needle tampered");
    repo.rg_index("server", &["--home", storage]);
    assert_eq!(
        repo.search_via("auto", "HEAD", &query, "grep-index"),
        expected
    );
    fs::write(home.join("unrelated"), "keep")?;
    let scratch = pack.with_file_name(".atomic-abcdef");
    fs::write(&scratch, "interrupted write")?;
    let catalog = pack.with_file_name("catalog");
    fs::File::create(&catalog)?.set_len(4 * 1024 * 1024 + 1)?;
    assert_eq!(
        repo.search_via("direct", "HEAD", &query, "grep-gix"),
        expected
    );
    repo.rg_index("direct", &["--home", storage, "--drop"]);
    assert!(!scratch.exists() && !catalog.exists() && !pack.exists());
    assert_eq!(
        repo.search_via("server", "HEAD", &query, "grep-gix"),
        expected
    );
    assert_eq!(fs::read(home.join("unrelated"))?, b"keep");
    Ok(())
}
