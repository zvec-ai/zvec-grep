use std::{
    error::Error,
    fs,
    path::Path,
    process::{Command, Output},
};

use tempfile::TempDir;

fn list_files(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zg"))
        .current_dir(root)
        .args(["--mode", "direct", "--rg", "--no-config", "--files"])
        .args(args)
        .output()
        .expect("run file discovery")
}

fn assert_files(output: &Output, expected: &[&str]) {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = std::str::from_utf8(&output.stdout)
        .expect("UTF-8 fixture paths")
        .replace('\\', "/");
    let mut actual = stdout.lines().collect::<Vec<_>>();
    actual.sort_unstable();
    assert_eq!(actual, expected);
}

#[test]
fn all_modes_list_files_without_models_index_or_daemon() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    let home = TempDir::new()?;
    fs::create_dir(root.path().join("node_modules"))?;
    let files = ["Cargo.lock", "image.png", "node_modules/dependency.js"];
    for file in files {
        fs::write(root.path().join(file), b"\0\xff")?;
    }
    for mode in ["direct", "server", "auto"] {
        let output = Command::new(env!("CARGO_BIN_EXE_zg"))
            .current_dir(root.path())
            .args(["--mode", mode, "--rg", "--no-config", "--files"])
            .env_remove("HOME")
            .env_remove("USERPROFILE")
            .env("ZVEC_GREP_HOME", home.path())
            .env("ZVEC_GREP_EMBEDDING", "missing/no-model")
            .output()?;
        assert_files(&output, &files);
        assert!(!root.path().join(".zvec-grep").exists());
        assert_eq!(fs::read_dir(home.path())?.count(), 0);
    }
    Ok(())
}

#[test]
fn files_respect_the_modified_time_range() -> Result<(), Box<dyn Error>> {
    use std::time::{Duration, UNIX_EPOCH};

    let root = TempDir::new()?;
    for (name, seconds) in [("old", 10), ("keep", 20), ("new", 30)] {
        let file = fs::File::create(root.path().join(name))?;
        file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))?;
    }
    let output = list_files(
        root.path(),
        &["--modified-after", "15000", "--modified-before", "25000"],
    );
    assert_files(&output, &["keep"]);
    Ok(())
}

#[test]
fn size_limited_scans_exclude_storage_unless_files_are_named() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    let home = TempDir::new()?;
    fs::write(root.path().join("keep.txt"), "needle\n")?;
    fs::write(root.path().join("large.txt"), "needle\n".repeat(200))?;
    for dir in [".git", ".zvec-grep", "registered-storage"] {
        let path = root.path().join(dir);
        fs::create_dir(&path)?;
        fs::write(path.join("private.txt"), "needle\n")?;
    }
    let config = home.path().join(".zvec-grep");
    fs::create_dir(&config)?;
    let storage = root.path().join("registered-storage").canonicalize()?;
    fs::write(
        config.join("config.json"),
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "workspaceStorage": { root.path().to_str().expect("UTF-8 root"): storage }
        }))?,
    )?;

    // Naming a directory bypasses pruning at its root. Its children must still be filtered.
    let explicit = [
        ".git/private.txt",
        ".zvec-grep/private.txt",
        "registered-storage/private.txt",
    ];
    let directories = ["keep.txt", ".git", ".zvec-grep", "registered-storage"];
    let cases: &[(&[&str], &[&str])] = &[
        (&[], &["keep.txt"]),
        (&directories, &["keep.txt"]),
        (&explicit, &explicit),
    ];
    for &(inputs, expected) in cases {
        let rg = |args: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_zg"))
                .current_dir(root.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("NO_COLOR", "1")
                .args([
                    "--rg",
                    "--no-config",
                    "-uu",
                    "--max-filesize",
                    "1K",
                    "-g",
                    "*.txt",
                ])
                .args(args)
                .args(inputs)
                .output()
        };
        assert_files(&rg(&["--files"])?, expected);
        let output = rg(&["-j1", "-Hn", "needle"])?;
        assert!(output.status.success(), "{inputs:?}: {output:?}");
        let matches = expected
            .iter()
            .map(|path| format!("{path}:1:needle"))
            .collect::<Vec<_>>();
        let stdout = String::from_utf8(output.stdout)?.replace('\\', "/");
        let mut actual = stdout.lines().collect::<Vec<_>>();
        actual.sort_unstable();
        assert_eq!(actual, matches);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn recursive_search_prunes_aliases_of_internal_directories() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::symlink;

    let root = TempDir::new()?;
    fs::write(root.path().join("public.txt"), "needle")?;
    for (name, alias) in [(".git", "vcs"), (".zvec-grep", "index")] {
        let dir = root.path().join(name);
        fs::create_dir_all(dir.join("nested"))?;
        fs::write(dir.join("private.txt"), "needle")?;
        fs::write(dir.join("nested/doc"), "needle")?;
        symlink(name, root.path().join(alias))?;
        for threads in ["-j1", "-j4"] {
            for (base, input) in [(root.path(), alias), (dir.as_path(), ".")] {
                let output = list_files(base, &["-uu", threads, input]);
                assert_eq!(output.status.code(), Some(1), "{input:?}: {output:?}");
                assert!(output.stdout.is_empty() && output.stderr.is_empty());
            }
            let upper = name.to_ascii_uppercase();
            if root.path().join(&upper).is_dir() {
                let output = list_files(root.path(), &["-uu", threads, &upper]);
                assert_eq!(output.status.code(), Some(1), "{upper}: {output:?}");
            }
        }
        let explicit = format!("{alias}/private.txt");
        assert_files(&list_files(root.path(), &[&explicit]), &[&explicit]);
    }
    assert_files(&list_files(root.path(), &["-uuL"]), &["public.txt"]);
    Ok(())
}
