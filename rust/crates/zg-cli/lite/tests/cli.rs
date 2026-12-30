#![cfg(feature = "cli")]

use std::{
    error::Error,
    fs,
    process::{Command, Output},
};

use tempfile::TempDir;

const ZG: &str = env!("CARGO_BIN_EXE_zg");

struct Fixture {
    root: TempDir,
    home: TempDir,
}

impl Fixture {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            root: TempDir::new()?,
            home: TempDir::new()?,
        })
    }

    fn register_storage(&self, name: &str) -> Result<(), Box<dyn Error>> {
        let root = self.root.path().canonicalize()?;
        let storage = root.join(name).canonicalize()?;
        let config = self.home.path().join(".zvec-grep");
        fs::create_dir(&config)?;
        fs::write(
            config.join("config.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "workspaceStorage": {root.to_str().expect("UTF-8 root"): storage}
            }))?,
        )?;
        Ok(())
    }

    fn run(&self, program: &str, args: &[&str], status: i32) -> Output {
        self.run_in(self.root.path(), program, args, status)
    }

    fn run_in(&self, root: &std::path::Path, program: &str, args: &[&str], status: i32) -> Output {
        let mut command = Command::new(program);
        if program == ZG {
            command.env("PATH", self.home.path());
        }
        command
            .current_dir(root)
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path())
            .env("ZVEC_GREP_HOME", self.home.path().join("runtime"))
            .env("ZVEC_GREP_MODE", "server")
            .env("ZVEC_GREP_EMBEDDING", "missing/no-model")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("NO_COLOR", "1");
        for key in [
            "GIT_CONFIG_GLOBAL",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "RIPGREP_CONFIG_PATH",
        ] {
            command.env_remove(key);
        }
        let output = command.args(args).output().expect("run test command");
        assert_eq!(
            output.status.code(),
            Some(status),
            "{program} {args:?}: {output:?}"
        );
        output
    }
}

#[test]
fn only_a_route_flag_selects_rg() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    fs::write(fixture.root.path().join("--rg"), "--rg\n")?;
    for args in [
        &["needle"][..],
        &["--index"],
        &["-e", "--rg"],
        &["--", "--rg"],
    ] {
        fixture.run(ZG, args, 2);
    }
    let output = fixture.run(ZG, &["-n", "-e", "--rg", "--rg", "--", "--rg"], 0);
    assert_eq!(output.stdout, b"1:--rg\n");
    fixture.run(ZG, &["--rg", "absent", "--", "--rg"], 1);
    assert!(!fixture.root.path().join(".zvec-grep").exists());
    assert!(!fixture.home.path().join("runtime").exists());
    Ok(())
}

#[test]
fn embedded_help_and_version_use_the_release_number() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let short = String::from_utf8(fixture.run(ZG, &["--rg", "-V"], 0).stdout)?;
    let version = short
        .trim_end()
        .strip_prefix("ripgrep ")
        .expect("rg version");
    assert_eq!(version.split('.').count(), 3);
    assert!(version.split('.').all(|part| part.parse::<u32>().is_ok()));
    for flag in ["--version", "-h", "--help"] {
        let output = fixture.run(ZG, &["--rg", flag], 0);
        assert!(output.stdout.starts_with(short.as_bytes()), "{flag}");
        assert!(output.stderr.is_empty());
    }
    let man = String::from_utf8(fixture.run(ZG, &["--rg", "--generate", "man"], 0).stdout)?;
    assert!(man.contains(&format!("\"{version}\"")));
    assert!(!man.contains(" (rev "));
    Ok(())
}

#[test]
fn unrestricted_search_includes_git_but_excludes_storage_without_a_home()
-> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let root = fixture.root.path();
    for name in [".git", ".zvec-grep"] {
        fs::create_dir(root.join(name))?;
        fs::write(root.join(name).join("private"), "needle")?;
    }
    fs::write(root.join("visible"), "needle")?;
    let output = Command::new(ZG)
        .current_dir(root)
        .env_remove("HOME")
        .env_remove("USERPROFILE")
        .args([
            "--rg",
            "--no-config",
            "-uu",
            "--sort",
            "path",
            "-l",
            "needle",
        ])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?.replace('\\', "/"),
        ".git/private\nvisible\n"
    );
    assert!(output.stderr.is_empty());

    let config = fixture.home.path().join(".zvec-grep");
    fs::create_dir(&config)?;
    fs::write(config.join("config.json"), "{")?;
    let invalid = fixture.run(ZG, &["--rg", "--no-config", "needle", "."], 2);
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Invalid global config JSON"));
    Ok(())
}

#[test]
fn top_level_help_and_version_tolerate_a_closed_pipe() -> std::io::Result<()> {
    for flag in ["--help", "--version"] {
        let (reader, writer) = std::io::pipe()?;
        drop(reader);
        let output = Command::new(ZG).arg(flag).stdout(writer).output()?;
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty());
    }
    Ok(())
}

#[test]
fn raw_pdf_search_uses_pcre2_without_opening_an_index() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let root = fixture.root.path();
    fs::create_dir(root.join(".zvec-grep"))?;
    fs::write(root.join(".zvec-grep/manifest.json"), "not an index")?;
    fs::write(root.join("raw.pdf"), b"%PDF-1.7\n\0raw needle\n")?;
    let output = fixture.run(ZG, &["--rg", "-aP", "(?<=raw )needle", "raw.pdf"], 0);
    assert_eq!(output.stdout, b"\0raw needle\n");
    assert!(output.stderr.is_empty(), "{output:?}");
    Ok(())
}

#[test]
fn hidden_files_do_not_expose_workspace_storage() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let root = fixture.root.path();
    fs::write(root.join(".visible"), "needle")?;
    for name in [".git", ".zvec-grep", "store"] {
        fs::create_dir(root.join(name))?;
        fs::write(root.join(name).join("private"), "needle")?;
    }
    fixture.register_storage("store")?;
    for mode in ["direct", "server"] {
        let output = fixture.run(
            ZG,
            &[
                "--mode", mode, "--rg", "--hidden", "--files", "--sort", "path",
            ],
            0,
        );
        assert_eq!(
            String::from_utf8(output.stdout)?.replace('\\', "/"),
            ".git/private\n.visible\n"
        );
        let ordinary = fixture.run(ZG, &["--mode", mode, "--rg", "--files"], 1);
        assert!(ordinary.stdout.is_empty());
    }
    let named = fixture.run(ZG, &["--rg", "needle", "store/private"], 0);
    assert_eq!(named.stdout, b"needle\n");
    Ok(())
}

#[test]
fn git_aliases_still_exclude_registered_storage() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let root = fixture.root.path();
    fs::create_dir_all(root.join(".git/store"))?;
    fs::create_dir_all(root.join("src/store"))?;
    fs::write(root.join(".git/HEAD"), "needle")?;
    fs::write(root.join(".git/store/private"), "needle")?;
    fs::write(root.join("src/store/public"), "needle")?;
    fixture.register_storage(".git/store")?;

    for threads in ["-j1", "-j4"] {
        for args in [
            &["--rg", threads, "--hidden", "--files", ".."][..],
            &["--rg", threads, "--hidden", "-l", "needle", ".."],
        ] {
            let output = fixture.run_in(&root.join("src"), ZG, args, 0);
            let stdout = String::from_utf8(output.stdout)?.replace('\\', "/");
            let mut files = stdout.lines().collect::<Vec<_>>();
            files.sort_unstable();
            assert_eq!(files, ["../.git/HEAD", "../src/store/public"]);
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(".git", root.join("vcs"))?;
        let alias = fixture.run(ZG, &["--rg", "--files", "vcs"], 0);
        assert_eq!(alias.stdout, b"vcs/HEAD\n");
        let followed = fixture.run(ZG, &["--rg", "-L", "--files", "--sort", "path"], 0);
        assert_eq!(followed.stdout, b"src/store/public\nvcs/HEAD\n");
    }
    let named = fixture.run(ZG, &["--rg", "needle", ".git/store/private"], 0);
    assert_eq!(named.stdout, b"needle\n");
    Ok(())
}

#[test]
fn revision_reads_committed_bytes_without_checkout() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let dir = fixture.root.path().join("src");
    fs::create_dir(&dir)?;
    let file = dir.join("file.txt");
    fixture.run("git", &["init", "-q"], 0);
    fs::write(&file, "needle saved\n")?;
    fs::write(fixture.root.path().join("outside.txt"), "needle outside\n")?;
    fixture.run("git", &["add", "."], 0);
    fixture.run(
        "git",
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-qm",
            "base",
        ],
        0,
    );
    fs::write(&file, "needle changed\n")?;
    let output = fixture.run_in(&dir, ZG, &["--rg", "--rev", "HEAD", "needle"], 0);
    assert_eq!(output.stdout, b"HEAD:file.txt:needle saved\n");
    let new_dir = dir.join("new");
    fs::create_dir(&new_dir)?;
    fs::write(new_dir.join("file.txt"), "needle untracked")?;
    fixture.run_in(&new_dir, ZG, &["--rg", "--rev", "HEAD", "needle"], 1);
    let mut query = zg_lite::PatternQuery::new("needle");
    query.options.revision = Some("HEAD".into());
    let hits = zg_lite::pattern_search(&dir, query)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, std::path::Path::new("file.txt"));
    assert_eq!(hits[0].content, b"needle saved");
    for revision in [None, Some("HEAD".into())] {
        let mut query = zg_lite::PatternQuery::new("needle");
        query.options.paths.push("file.txt".into());
        query.options.walk.max_filesize = Some(1);
        query.options.revision = revision;
        assert!(zg_lite::pattern_search(&dir, query)?.is_empty());
    }
    assert_eq!(fs::read(file)?, b"needle changed\n");
    Ok(())
}

#[test]
fn top_level_help_reflects_the_code_feature() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let help = fixture.run(ZG, &["--help"], 0);
    assert_eq!(
        String::from_utf8(help.stdout)?.contains("--find-definition"),
        cfg!(feature = "code")
    );
    #[cfg(not(feature = "code"))]
    {
        let output = fixture.run(ZG, &["--find-definition", "--help"], 2);
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8(output.stderr)?.contains("--find-definition"));
        fs::write(fixture.root.path().join("source"), "--find-definition\n")?;
        let rg = fixture.run(ZG, &["-e", "--find-definition", "--rg", "source"], 0);
        assert_eq!(rg.stdout, b"--find-definition\n");
    }
    Ok(())
}

#[cfg(feature = "code")]
#[test]
fn find_definition_scans_source_files_without_an_index() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let root = fixture.root.path();
    fs::write(
        root.join("a.rs"),
        "fn helper() {}\n\npub fn needle(count: usize) -> Vec<String> {\n    let items = Vec::new();\n    items\n}\n",
    )?;
    fs::create_dir(root.join("sub"))?;
    fs::write(root.join("sub/b.rs"), "pub fn needle() -> u32 { 0 }\n")?;
    fs::write(root.join("use.rs"), "fn main() { crate::needle(1); }\n")?;
    let output = fixture.run(ZG, &["--find-definition", "needle"], 0);
    assert_eq!(
        String::from_utf8(output.stdout.clone())?.replace('\\', "/"),
        "needle  a.rs:3-6\n  3 | pub fn needle(count: usize) -> Vec<String> {\n  4 |     let items = Vec::new();\n  5 |     items\n  6 | }\nneedle  sub/b.rs:1\n  1 | pub fn needle() -> u32 { 0 }\n"
    );
    assert!(output.stderr.is_empty(), "{output:?}");
    let output = fixture.run(ZG, &["--find-definition", "needle", "-g", "!use.rs"], 0);
    assert_eq!(
        String::from_utf8(output.stdout)?.replace('\\', "/"),
        "needle  a.rs:3-6\n  3 | pub fn needle(count: usize) -> Vec<String> {\n  4 |     let items = Vec::new();\n  5 |     items\n  6 | }\nneedle  sub/b.rs:1\n  1 | pub fn needle() -> u32 { 0 }\n"
    );
    Ok(())
}

#[cfg(feature = "code")]
#[test]
fn find_definition_runs_from_an_explicit_root() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let root = fixture.root.path();
    fs::write(root.join("a.rs"), "fn needle() -> u32 { 0 }\n")?;
    fs::create_dir(root.join("sub"))?;
    let output = fixture.run_in(
        &root.join("sub"),
        ZG,
        &["--find-definition", "needle", ".."],
        0,
    );
    assert_eq!(
        output.stdout,
        b"needle  a.rs:1\n  1 | fn needle() -> u32 { 0 }\n"
    );
    Ok(())
}

#[cfg(feature = "code")]
#[test]
fn find_definition_validates_input_and_limits_results() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let root = fixture.root.path();
    fs::write(root.join("a.rs"), "fn needle() -> u32 { 0 }\n")?;
    fixture.run(ZG, &["--find-definition"], 2);
    fixture.run(ZG, &["--find-definition", "Foo::"], 2);
    fixture.run(ZG, &["--find-definition", "needle", "--limit", "0"], 2);
    fixture.run(ZG, &["--find-definition", "needle", "--limit", "51"], 2);
    fixture.run(ZG, &["--find-definition", "needle", "--bogus"], 2);
    fixture.run(ZG, &["--find-definition", "needle", "--preview", "long"], 2);
    fixture.run(ZG, &["--find-definition", "needle", "-g"], 2);
    let empty = fixture.run(ZG, &["--find-definition", "absent"], 0);
    assert_eq!(empty.stdout, b"No matches.\n");
    assert!(empty.stderr.is_empty());
    let one = fixture.run(
        ZG,
        &["--find-definition", "needle", "--limit", "1", "-g", "a.rs"],
        0,
    );
    assert_eq!(
        one.stdout,
        b"needle  a.rs:1\n  1 | fn needle() -> u32 { 0 }\n"
    );
    let signatures = fixture.run(ZG, &["--find-definition", "needle", "--preview=none"], 0);
    let signatures = String::from_utf8(signatures.stdout)?;
    assert!(signatures.starts_with("needle  a.rs:1\n"), "{signatures}");
    assert!(!signatures.contains(" | "), "{signatures}");
    let help = fixture.run(ZG, &["--find-definition", "--help"], 0);
    assert!(String::from_utf8(help.stdout)?.starts_with("Usage:\n  zg --find-definition"));
    Ok(())
}

#[cfg(feature = "code")]
#[test]
fn find_definition_validates_globs() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let root = fixture.root.path();
    fs::write(root.join("a.rs"), "fn needle() -> u32 { 0 }\n")?;
    fs::write(root.join("b.txt"), "needle\n")?;
    // The pattern compiler treats an empty glob or a lone "!" as a no-op;
    // both fail before searching, as in the full CLI.
    let empty = fixture.run(ZG, &["--find-definition", "needle", "-g", ""], 2);
    assert_eq!(
        String::from_utf8(empty.stderr)?,
        "error: invalid glob \"\": expected a non-empty pattern of at most 4096 bytes\n"
    );
    let negation = fixture.run(ZG, &["--find-definition", "needle", "--iglob", "!"], 2);
    assert_eq!(
        String::from_utf8(negation.stderr)?,
        "error: invalid glob \"!\": expected a non-empty pattern of at most 4096 bytes\n"
    );
    // A missing value must not swallow the next option.
    let missing = fixture.run(
        ZG,
        &["--find-definition", "needle", "-g", "--preview=none"],
        2,
    );
    assert_eq!(
        String::from_utf8(missing.stderr)?,
        "error: -g requires a value\n"
    );
    // An attached value filters like the separate form.
    let output = fixture.run(ZG, &["--find-definition", "needle", "-g*.rs"], 0);
    assert_eq!(
        output.stdout,
        b"needle  a.rs:1\n  1 | fn needle() -> u32 { 0 }\n"
    );
    assert!(output.stderr.is_empty(), "{output:?}");
    Ok(())
}

#[cfg(feature = "code")]
#[test]
fn find_definition_requires_a_directory_root() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let root = fixture.root.path();
    fs::write(root.join("a.rs"), "fn needle() -> u32 { 0 }\n")?;
    // A file root previously searched nothing and exited 0 on a miss.
    let file = fixture.run(ZG, &["--find-definition", "needle", "a.rs"], 2);
    let message = String::from_utf8(file.stderr)?;
    assert!(message.starts_with("error: path must be a directory: "));
    assert!(message.trim_end().ends_with("a.rs"));
    let missing = fixture.run(ZG, &["--find-definition", "needle", "absent"], 2);
    let message = String::from_utf8(missing.stderr.clone())?;
    assert!(
        message.starts_with("error: resolve directory 'absent': "),
        "{message}"
    );
    Ok(())
}

#[cfg(feature = "code")]
#[test]
fn find_definition_marks_omitted_matches_beyond_the_limit() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;
    let root = fixture.root.path();
    for index in 0..12 {
        fs::write(
            root.join(format!("m{index:02}.rs")),
            format!("fn needle() -> u32 {{ {index} }}\n"),
        )?;
    }
    let output = fixture.run(ZG, &["--find-definition", "needle", "--preview", "none"], 0);
    let stdout = String::from_utf8(output.stdout)?;
    let headers = stdout
        .lines()
        .filter(|line| line.starts_with("needle  "))
        .count();
    assert_eq!(headers, 10, "{stdout}");
    assert_eq!(
        stdout.lines().last(),
        Some("... more matches omitted; narrow the scope or globs")
    );
    assert!(output.stderr.is_empty());
    Ok(())
}
