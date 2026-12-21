//! End-to-end coverage of ripgrep over immutable Git revisions.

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
            "RIPGREP_CONFIG_PATH",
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
        self.search_status(mode, rev, args, 0)
    }

    fn search_status(&self, mode: &str, rev: &str, args: &[&str], status: i32) -> String {
        let output = self
            .zg(mode)
            .args(["--rev", rev])
            .args(args)
            .output()
            .expect("run zg");
        assert_eq!(
            output.status.code(),
            Some(status),
            "{mode} {rev} {args:?}: {output:?}"
        );
        String::from_utf8(output.stdout).expect("UTF-8 results")
    }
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
            "HEAD^:removed.txt:needle gone\n--\nHEAD^:source.txt-before\nHEAD^:source.txt:needle old\nHEAD^:source.txt-after \t\n"
        );
        assert_eq!(
            repo.search(mode, "HEAD", &["-F", "needle"]),
            "HEAD:source.txt:needle current \t\n"
        );
        let local = repo
            .zg(mode)
            .args(["--sort", "path", "-F", "needle"])
            .output()?;
        assert!(local.status.success(), "{local:?}");
        assert_eq!(
            local.stdout,
            b"source.txt:needle dirty\nuntracked.txt:needle extra\n"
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
        for (context, expected) in [("-B1", ""), ("-C1", "HEAD:blank-\n")] {
            assert_eq!(
                repo.search(mode, "HEAD", &["-U", context, r"needle\n", "blank"]),
                format!("HEAD:blank-before\nHEAD:blank:needle\n{expected}")
            );
        }
        assert_eq!(
            repo.search(mode, "HEAD", &["-U", "-C1", r"needle \t\r\n", "eof"]),
            "HEAD:eof-before\nHEAD:eof:needle \t\r\n"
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
            .args(["--rev", sha.trim(), "-F", "-e", "needle", "--", path])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            output.stdout,
            format!("{}:src/old.txt:needle original\n", sha.trim()).as_bytes()
        );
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
    let mut rows = vec![String::from("HEAD:src/deep.rs:Needle first\n")];
    for i in 0..129 {
        let name = format!("src/deep/{i:03}.rs");
        fs::write(root.join(&name), format!("Needle {i}\nneedle more\n"))?;
        rows.push(format!("HEAD:{name}:Needle {i}\n"));
    }
    repo.commit("paths");
    let expected = rows.concat();
    for (mode, threads) in [("direct", "-j1"), ("server", "-j4")] {
        let output = repo
            .zg(mode)
            .args([
                "--rev",
                "HEAD",
                threads,
                "-i",
                "-m1",
                "-g",
                "*.rs",
                r"^needle\s+\w+$",
                "src/deep/001.rs",
                "src",
                "src/deep",
            ])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout)?, expected);
        // A global budget spans blobs, even when -m resets and -j requests parallelism.
        assert_eq!(
            repo.search(
                mode,
                "HEAD",
                &[
                    threads, "-i", "-m1", "--limit", "2", "-g", "*.rs", "needle", "src"
                ]
            ),
            rows[..2].concat()
        );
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

    let dotfile = "HEAD:.rs:needle\n";
    let rust = "HEAD:.rs:needle\nHEAD:src/lib.rs:needle\n";
    let both = "HEAD:.rs:needle\nHEAD:src/example.RS:needle\nHEAD:src/lib.rs:needle\n";
    let cases: &[(&[&str], &str)] = &[
        (&["-g", "*.rs", "needle"], rust),
        (&["--max-filesize", "6", "needle"], both),
        (&["-g", "*.rs", "--max-depth", "1", "needle"], dotfile),
        (&["-g", "*.rs", "-g", "!src/", "needle"], dotfile),
        (&["--iglob", "*.rs", "needle"], both),
        (&["-g", "*.[rR][sS]", "needle"], both),
        (
            &["--max-filesize", "1", "needle", ".", "./src/lib.rs"],
            "HEAD:src/lib.rs:needle\n",
        ),
    ];
    for &(args, expected) in cases {
        assert_eq!(repo.search("direct", "HEAD", args), expected, "{args:?}");
    }
    assert!(
        repo.search_status("direct", "HEAD", &["--max-filesize", "0", "needle"], 1)
            .is_empty()
    );
    assert!(
        repo.search_status("direct", "HEAD", &["needle", "src/lib.rs/"], 2)
            .is_empty()
    );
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

    let hit = "HEAD:src/nested/file.txt:needle\n";
    let none = "";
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
        let local = repo.zg("direct").arg("-I").args(args).output()?;
        let status = i32::from(expected.is_empty());
        // rg diagnoses an implicit search where every file was filtered.
        // An explicit Git revision with no selected paths has no matches.
        let local_status = if args == ["-g", "!src/", "needle"] {
            2
        } else {
            status
        };
        assert_eq!(
            local.status.code(),
            Some(local_status),
            "{args:?}: {local:?}"
        );
        assert_eq!(
            local.stdout,
            if expected.is_empty() { "" } else { "needle\n" }.as_bytes()
        );
        assert_eq!(
            repo.search_status("direct", "HEAD", args, status),
            expected,
            "{args:?}"
        );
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
            .args(["--rev", "HEAD", "-g", "*.rs", "needle", "--"])
            .args(paths)
            .output()?;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
        for missing in ["missing", "modules/sub/child", "file/"] {
            let output = repo
                .zg("direct")
                .args(["--rev", "HEAD", "needle", "--"])
                .args(paths)
                .arg(missing)
                .output()?;
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert!(output.stdout.is_empty());
            assert!(String::from_utf8_lossy(&output.stderr).contains(missing));
        }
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
        "HEAD:hit.rs:needle\n"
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
        "HEAD:other.rs:unique\n"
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
        assert_eq!(filtered.stdout, b"HEAD:hit.rs:needle\n");
        assert!(filtered.stderr.is_empty(), "{filtered:?}");
    }
    let head = String::from_utf8(repo.git(&["rev-parse", "HEAD"]).stdout)?;
    for (mode, rev) in [
        ("direct", "HEAD"),
        ("server", head.trim()),
        ("auto", "HEAD"),
    ] {
        let output = repo.zg(mode).args(["--rev", rev, "needle"]).output()?;
        assert!(output.status.success(), "{output:?}");
        #[cfg(unix)]
        {
            let expected: Vec<_> = [
                b"dir-\xff/noise.bin".as_slice(),
                b"hit.rs",
                b"noise-\xfe.bin",
                b"noise-\xff.bin",
            ]
            .iter()
            .flat_map(|name| [rev.as_bytes(), b":", *name, b":needle\n"].concat())
            .collect();
            assert_eq!(output.stdout, expected);
            assert!(output.stderr.is_empty(), "{output:?}");
        }
        #[cfg(not(unix))]
        {
            assert_eq!(output.stdout, format!("{rev}:hit.rs:needle\n").as_bytes());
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
fn snapshot_skips_binary_files_links_and_submodules_and_supports_explicit_encoding()
-> Result<(), Box<dyn Error>> {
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
    assert!(
        repo.search_status("direct", "HEAD", &["-F", "needle"], 1)
            .is_empty()
    );
    assert_eq!(
        repo.search(
            "direct",
            "HEAD",
            &["-E", "utf-16le", "-C1", "needle", "utf16.txt"]
        ),
        "HEAD:utf16.txt-before\nHEAD:utf16.txt:needle decoded\nHEAD:utf16.txt-after\n"
    );
    assert_eq!(
        repo.search("direct", "HEAD", &["-al", "needle"]),
        "HEAD:binary\n"
    );
    assert!(
        repo.search_status("direct", "HEAD", &["needle", "submodule/missing"], 2)
            .is_empty()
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
        assert_eq!(output.status.code(), Some(2), "{rev} {path}: {output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }
    Ok(())
}

#[test]
fn files_json_and_quiet_use_native_ripgrep_output_for_packed_duplicates()
-> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    fs::create_dir(root.join("src"))?;
    for name in ["src/a.rs", "src/b.rs", "other.txt"] {
        fs::write(root.join(name), "first\nneedle\nlast\n")?;
    }
    fs::write(root.join("src/c.rs"), "different\n")?;
    repo.commit("duplicates");
    repo.git(&["tag", "v1"]);
    repo.git(&["repack", "-ad"]);
    fs::remove_file(root.join("src/b.rs"))?;
    fs::write(root.join("untracked.rs"), "needle")?;

    assert_eq!(
        repo.search("direct", "v1", &["--files", "-0", "-t", "rust"]),
        "v1:src/a.rs\0v1:src/b.rs\0v1:src/c.rs\0"
    );
    assert_eq!(
        repo.search("direct", "v1", &["--files", "-t", "rust", "-g", "*.txt"]),
        "v1:other.txt\n"
    );
    assert_eq!(
        repo.search("direct", "v1", &["--files-without-match", "needle"]),
        "v1:src/c.rs\n"
    );
    assert_eq!(
        repo.search("direct", "v1", &["-c", "needle", "src/a.rs"]),
        "v1:src/a.rs:1\n"
    );
    assert!(repo.search("direct", "v1", &["-q", "needle"]).is_empty());
    assert!(
        repo.search_status("direct", "v1", &["-q", "absent"], 1)
            .is_empty()
    );

    let output = repo
        .zg("server")
        .args(["--rev=v1", "--json", "-C1", "needle", "src"])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let records: Vec<serde_json::Value> = String::from_utf8(output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let summary = records.last().expect("summary");
    assert_eq!(summary["type"], "summary");
    assert_eq!(summary["data"]["stats"]["matches"], 2);
    assert_eq!(summary["data"]["stats"]["searches"], 3);
    assert_eq!(
        records
            .iter()
            .filter(|row| row["type"] == "context")
            .count(),
        4
    );
    let paths: Vec<_> = records
        .iter()
        .filter(|row| row["type"] == "match")
        .map(|row| row["data"]["path"]["text"].as_str().expect("path"))
        .collect();
    assert_eq!(paths, ["v1:src/a.rs", "v1:src/b.rs"]);
    Ok(())
}
