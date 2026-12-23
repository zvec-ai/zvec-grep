//! End-to-end coverage of search over immutable Git revisions.

#[path = "rg_revision/definitions.rs"]
mod definitions;

use std::{
    error::Error,
    fmt::Write,
    fs,
    process::{Command, Output},
};

use tempfile::TempDir;

struct Repo {
    root: TempDir,
    user: TempDir,
}

impl Repo {
    fn uninitialized() -> Self {
        Self {
            root: TempDir::new().expect("workspace"),
            user: TempDir::new().expect("test home"),
        }
    }

    fn new() -> Self {
        let repo = Self::uninitialized();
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
fn resolve_local_revisions_without_git_and_ignore_replacements() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    fs::create_dir(root.join("src"))?;
    fs::write(root.join("src/old.txt"), "needle original\n")?;
    fs::write(root.join("outside.txt"), "needle outside\n")?;
    repo.commit("original");
    let sha = String::from_utf8(repo.git(&["rev-parse", "HEAD"]).stdout)?;
    repo.git(&["tag", "-a", "saved", "-m", "annotated tag"]);
    repo.git(&["branch", "original"]);
    fs::rename(root.join("src/old.txt"), root.join("src/new.txt"))?;
    repo.commit("rename");
    repo.git(&["replace", sha.trim(), "HEAD"]);

    for (rev, path) in [
        (sha.trim(), "src/old.txt"),
        (&sha[..10], "src/"),
        ("HEAD^", "src/"),
        ("HEAD~1", "src/"),
        ("original", "src/"),
        ("saved", "src/"),
    ] {
        let output = repo
            .zg("direct")
            .env("PATH", repo.user.path())
            .args(["--rev", rev, "-F", "-e", "needle", "--", path])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            output.stdout,
            format!("{rev}:src/old.txt:needle original\n").as_bytes()
        );
    }
    Ok(())
}

#[test]
fn commit_message_regex_selects_the_git_snapshot_or_fails() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let file = repo.root.path().join("file");
    fs::write(&file, "needle old\n")?;
    repo.commit("first|second");
    fs::write(&file, "needle new\n")?;
    repo.commit("second marker");
    fs::write(&file, "needle dirty\n")?;

    let rev = "HEAD^{/first|second}";
    assert_eq!(
        repo.search("direct", rev, &["needle"]),
        format!("{rev}:file:needle new\n")
    );
    let output = repo
        .zg("direct")
        .env("PATH", repo.user.path())
        .args(["--rev", rev, "needle"])
        .output()?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn named_reftable_revision_reads_committed_bytes() -> Result<(), Box<dyn Error>> {
    let repo = Repo::uninitialized();
    let help = repo.command("git").args(["init", "-h"]).output()?;
    if ![help.stdout, help.stderr]
        .iter()
        .any(|text| String::from_utf8_lossy(text).contains("ref-format"))
    {
        return Ok(());
    }
    repo.git(&["init", "-q", "--ref-format=reftable"]);
    let file = repo.root.path().join("file");
    fs::write(&file, "needle saved\n")?;
    repo.commit("base");
    fs::write(&file, "needle dirty\n")?;
    assert_eq!(
        repo.search("direct", "HEAD", &["needle"]),
        "HEAD:file:needle saved\n"
    );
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
    let mut expected = String::from("HEAD:src/deep.rs:Needle first\n");
    for i in 0..129 {
        let name = format!("src/deep/{i:03}.rs");
        fs::write(root.join(&name), format!("Needle {i}\nneedle more\n"))?;
        writeln!(expected, "HEAD:{name}:Needle {i}")?;
    }
    repo.commit("paths");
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
    Ok(())
}

#[test]
fn max_bytes_searches_only_the_blob_prefix() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    fs::write(repo.root.path().join("text"), "prefix needle suffix\n")?;
    // Binary detection must also stop at the byte limit.
    fs::write(repo.root.path().join("binary"), b"prefix needle tail\0\n")?;
    repo.commit("base");
    for cap in ["0", "12"] {
        assert!(
            repo.search_status("direct", "HEAD", &["--max-bytes", cap, "needle"], 1)
                .is_empty()
        );
    }
    assert_eq!(
        repo.search("direct", "HEAD", &["--max-bytes", "13", "needle"]),
        "HEAD:binary:prefix needle\nHEAD:text:prefix needle\n"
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
fn absent_paths_never_hide_matches_or_search_the_checkout() -> Result<(), Box<dyn Error>> {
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

    fs::write(repo.root.path().join("missing"), "needle in checkout\n")?;

    for (selector, expected) in [("needle", "HEAD:file:needle\n"), ("--files", "HEAD:file\n")] {
        for (paths, status, stdout) in [
            (&["file", "missing"][..], 0, expected),
            (&[".", "file/"], 0, expected),
            (&["missing", "modules/sub/child", "file/"], 1, ""),
            (&["links", "modules", "links/link", "modules/sub"], 1, ""),
        ] {
            let output = repo
                .zg("direct")
                .args(["--rev", "HEAD", selector, "--"])
                .args(paths)
                .output()?;
            assert_eq!(output.status.code(), Some(status), "{output:?}");
            assert_eq!(output.stdout, stdout.as_bytes());
            assert!(output.stderr.is_empty(), "{output:?}");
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
    Ok(())
}

#[test]
fn invalid_revisions_and_escaping_paths_never_search_the_worktree() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    fs::write(repo.root.path().join("file"), "needle")?;
    repo.commit("base");
    fs::write(repo.root.path().join("empty"), "")?;
    let output = repo
        .zg("direct")
        .current_dir(repo.root.path().join(".git"))
        .args(["--rev", "HEAD", "needle"])
        .output()?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty());
    for (rev, path) in [
        ("missing", "."),
        ("HEAD:file", "."),
        ("HEAD^!", "."),
        ("HEAD..HEAD", "."),
        ("HEAD", "../file"),
    ] {
        for pattern in [&["needle"][..], &["-f", "empty"], &["-m0", "needle"]] {
            let args = [pattern, &[path]].concat();
            assert!(repo.search_status("direct", rev, &args, 2).is_empty());
        }
    }
    for args in [["-f", "empty"], ["-m0", "needle"]] {
        assert!(repo.search_status("direct", "HEAD", &args, 1).is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn structured_empty_patterns_still_validate_the_revision() -> Result<(), Box<dyn Error>> {
    use zg_engine::api::context::{ContextOptions, options::RgOptions};

    let repo = Repo::new();
    fs::write(repo.root.path().join("empty"), "")?;
    repo.commit("base");
    let engine = zg_engine::ZvecGrep::new();
    let request = |rev: &str| ContextOptions {
        root: Some(repo.root.path().to_owned()),
        rg: true,
        revision: Some(rev.into()),
        rg_paths: vec!["empty".into()],
        rg_options: RgOptions {
            pattern_files: vec!["empty".into()],
            ..RgOptions::default()
        },
        ..ContextOptions::default()
    };
    let error = engine
        .context(request("missing"))
        .await
        .expect_err("invalid revision");
    assert_eq!(error.code(), zg_engine::EngineError::INVALID_ARGUMENT);
    let result = engine.context(request("HEAD")).await?;
    engine.close();
    assert!(result.items.is_empty());
    let rg = result.diagnostics.rg.expect("rg diagnostics");
    assert!(rg.missing_paths.is_empty() && rg.searched_paths.is_empty());
    Ok(())
}

#[test]
fn parallel_duplicates_keep_path_order_and_per_path_size_limits() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let mut expected = String::new();
    for i in 0..20 {
        let name = format!("{i:02}.txt");
        let line = format!("needle {}", i % 2);
        fs::write(repo.root.path().join(&name), &line)?;
        writeln!(expected, "HEAD:{name}:{line}")?;
    }
    repo.commit("same blobs across many paths");
    assert_eq!(repo.search("direct", "HEAD", &["-j4", "needle"]), expected);
    assert_eq!(
        repo.search(
            "direct",
            "HEAD",
            &["-j4", "--max-filesize", "1", "needle", ".", "12.txt"]
        ),
        "HEAD:12.txt:needle 0\n"
    );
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
