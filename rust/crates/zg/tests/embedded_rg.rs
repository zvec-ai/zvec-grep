use std::{
    error::Error,
    fs,
    path::Path,
    process::{Command, Output},
};

use tempfile::TempDir;

fn zg(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zg"))
        .current_dir(root)
        .env("PATH", root)
        .env("ZVEC_GREP_HOME", root.join("runtime"))
        .env_remove("RIPGREP_CONFIG_PATH")
        .args(args)
        .output()
        .expect("run zg without an external rg")
}

#[test]
fn native_search_owns_output_and_exit_status_in_every_mode() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    fs::write(root.path().join("file.txt"), b"before\nneedle  \nafter\n")?;
    for mode in ["direct", "server", "auto"] {
        let run = |args: &[&str]| {
            let mut command = vec!["--mode", mode, "--rg"];
            command.extend_from_slice(args);
            zg(root.path(), &command)
        };
        let hit = run(&["-nC1", "-P", "(?<=nee)dle", "file.txt"]);
        assert!(hit.status.success(), "{hit:?}");
        assert_eq!(hit.stdout, b"1-before\n2:needle  \n3-after\n");
        assert!(hit.stderr.is_empty());
        let miss = run(&["absent", "file.txt"]);
        assert_eq!(miss.status.code(), Some(1));
        assert!(miss.stdout.is_empty() && miss.stderr.is_empty());
        let error = run(&["[", "file.txt"]);
        assert_eq!(error.status.code(), Some(2));
        assert!(error.stdout.is_empty() && !error.stderr.is_empty());
        let files = run(&["--files", "--sort=path", "-0"]);
        assert_eq!(files.stdout, b"file.txt\0");
        let json = run(&["--json", "needle", "file.txt"]);
        let text = std::str::from_utf8(&json.stdout)?;
        let mut events = text.lines();
        let first = events.next().expect("begin");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(first)?["type"],
            "begin"
        );
        let last = events.next_back().expect("summary");
        let mut summary = serde_json::from_str::<serde_json::Value>(last)?;
        assert_eq!(summary["type"], "summary");
        summary.sort_all_objects();
        assert_eq!(last, serde_json::to_string(&summary)?);
    }
    assert!(!root.path().join("runtime").exists());
    Ok(())
}

#[test]
fn routing_respects_option_values_and_the_separator() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    fs::write(
        root.path().join("input"),
        "--rev\n--managed\n--mode\n--rg\n--limit\n",
    )?;
    for pattern in ["--rev", "--managed", "--mode", "--rg", "--limit"] {
        for args in [
            vec!["--rg", "--mode=server", "-nFe", pattern, "input"],
            vec!["--mode=auto", "--rg", "-nF", "--", pattern, "input"],
            vec![
                "--rg", "-nF", "--regexp", pattern, "input", "--mode", "direct",
            ],
        ] {
            let out = zg(root.path(), &args);
            assert!(out.status.success(), "{args:?} {out:?}");
            assert!(String::from_utf8(out.stdout)?.ends_with(&format!(":{pattern}\n")));
        }
    }
    let replacement = zg(root.path(), &["--rg", "-r", "--rev", "^--rg$", "input"]);
    assert_eq!(replacement.stdout, b"--rev\n");
    for flag in [
        "--mode=oops",
        "--rev=",
        "--limit=0",
        "--hidden=false",
        "--managed",
    ] {
        let out = zg(root.path(), &["--rg", flag, "input"]);
        assert!(!out.status.success() && !out.stderr.is_empty(), "{out:?}");
    }
    Ok(())
}

#[test]
fn config_and_managed_extensions_use_separate_parsers() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    fs::write(root.path().join("rg.conf"), "-n\n-i\n")?;
    fs::write(root.path().join("data"), "Needle\nneedle\n")?;
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_zg"))
            .current_dir(root.path())
            .env("RIPGREP_CONFIG_PATH", root.path().join("rg.conf"))
            .args(["--mode", "server", "--rg"])
            .args(args)
            .output()
    };
    assert_eq!(run(&["needle", "data"])?.stdout, b"1:Needle\n2:needle\n");
    assert_eq!(run(&["--no-config", "needle", "data"])?.stdout, b"needle\n");
    for flag in ["--limit=1", "--modified-after=1"] {
        let output = run(&[flag, "needle", "data"])?;
        assert!(output.status.success(), "{flag} {output:?}");
        assert_eq!(output.stdout, b"data\n  2: needle\n");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn non_utf8_paths_are_forwarded_verbatim() -> Result<(), Box<dyn Error>> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let root = TempDir::new()?;
    let name = OsStr::from_bytes(b"file-\xff");
    // APFS cannot create the invalid name. A lossy conversion would
    // accidentally select this real file on every Unix platform.
    fs::write(root.path().join("file-\u{fffd}"), "needle\n")?;
    fs::write(root.path().join("other"), "needle\n")?;
    let output = Command::new(env!("CARGO_BIN_EXE_zg"))
        .current_dir(root.path())
        .env_remove("RIPGREP_CONFIG_PATH")
        .args(["--rg", "-H", "needle"])
        .arg(name)
        .arg("other")
        .output()?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(output.stdout, b"other:needle\n");
    assert!(!output.stderr.is_empty());
    Ok(())
}

#[test]
fn storage_is_excluded_only_from_recursive_search() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    fs::create_dir_all(root.path().join("nested/.zvec-grep"))?;
    let stored = "nested/.zvec-grep/metadata.txt";
    fs::write(root.path().join(stored), "needle\n")?;
    fs::write(root.path().join("source.txt"), "needle\n")?;
    for mode in ["direct", "server", "auto"] {
        for action in ["--files", "needle"] {
            let output = zg(
                root.path(),
                &[
                    "--mode", mode, "--rg", "-uu", "-g", "*.txt", action, "--", ".",
                ],
            );
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8(output.stdout)?;
            assert!(
                stdout.contains("source.txt") && !stdout.contains("metadata.txt"),
                "{stdout}"
            );
        }
        let output = zg(
            root.path(),
            &["--mode", mode, "--rg", "needle", "--", stored],
        );
        assert_eq!(output.stdout, b"needle\n");
    }
    Ok(())
}
