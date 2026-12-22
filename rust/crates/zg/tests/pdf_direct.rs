use std::{error::Error, fs, process::Command};
use tempfile::TempDir;

#[test]
fn unindexed_workspace_searches_pdf_raw_bytes_and_ordinary_text() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    let home = TempDir::new()?;
    fs::write(root.path().join("README.md"), "recovery calls missing.go\n")?;
    fs::write(root.path().join("raw.pdf"), "%PDF-1.7\nrecovery missing.go")?;
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_zg"))
            .current_dir(root.path())
            .env("ZVEC_GREP_HOME", home.path())
            .env_remove("RIPGREP_CONFIG_PATH")
            .args(args)
            .output()
    };
    for args in [
        vec!["--rg", "-F", "recovery", "."],
        vec!["--mode", "direct", "--color", "never", "missing.go"],
    ] {
        let output = run(&args)?;
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(stdout.contains("README.md"), "{stdout}");
        assert!(stdout.contains("raw.pdf"), "{stdout}");
        assert!(!stdout.to_lowercase().contains("pages:"), "{stdout}");
        assert!(!stderr.contains("extraction index"), "{stderr}");
        assert!(!stderr.contains("zg --index"), "{stderr}");
        assert!(!root.path().join(".zvec-grep").exists());
    }
    let output = run(&["--rg", "-F", "recovery", "raw.pdf"])?;
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    assert_eq!(stdout, "recovery missing.go\n");
    assert!(!stderr.contains("Warning:"), "{stderr}");
    fs::write(
        root.path().join("binary.pdf"),
        b"%PDF-1.7\n\0binary-needle\n",
    )?;
    let output = run(&["--rg", "-F", "binary-needle", "binary.pdf"])?;
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8(output.stdout)?.starts_with("binary file matches"));
    let output = run(&["--rg", "-a", "-F", "binary-needle", "binary.pdf"])?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"\0binary-needle\n");
    assert!(!root.path().join(".zvec-grep").exists());
    Ok(())
}

#[test]
fn unreadable_index_warns_without_blocking_raw_pdf_search() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    let home = TempDir::new()?;
    fs::create_dir(root.path().join(".zvec-grep"))?;
    fs::write(root.path().join(".zvec-grep/manifest.json"), "not json")?;
    fs::write(root.path().join("raw.pdf"), "%PDF-1.7\nrecovery")?;
    fs::write(root.path().join("other.pdf"), "%PDF-1.7\nrecovery")?;
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_zg"))
            .current_dir(root.path())
            .env("ZVEC_GREP_HOME", home.path())
            .env_remove("RIPGREP_CONFIG_PATH")
            .arg("--rg")
            .args(args)
            .output()
    };
    let output = run(&["-F", "recovery", "."])?;
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stdout.contains("raw.pdf") && stdout.contains("recovery"),
        "{stdout}"
    );
    assert!(!stdout.to_lowercase().contains("pages:"), "{stdout}");
    assert!(stdout.contains("other.pdf"), "{stdout}");
    assert_eq!(
        stderr
            .matches("Warning: Cannot read extraction index")
            .count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains("manifest"), "{stderr}");
    assert!(!stderr.contains("possibly_stale"), "{stderr}");

    let silent = run(&["--no-messages", "recovery", "raw.pdf"])?;
    assert!(silent.status.success(), "{silent:?}");
    assert_eq!(silent.stdout, b"recovery\n");
    assert!(silent.stderr.is_empty(), "{silent:?}");

    let files = run(&["--files", "."])?;
    assert!(files.status.success(), "{files:?}");
    assert!(files.stderr.is_empty(), "{files:?}");
    assert_eq!(fs::read_dir(root.path().join(".zvec-grep"))?.count(), 1);
    Ok(())
}
