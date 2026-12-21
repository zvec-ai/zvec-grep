use std::{error::Error, fs, process::Command};

use tempfile::TempDir;

#[test]
fn direct_and_server_use_native_rg_for_text_search() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    fs::write(root.path().join("source.rs"), "fn needle() {}\n")?;
    for mode in ["direct", "server"] {
        let output = Command::new(env!("CARGO_BIN_EXE_zg"))
            .current_dir(root.path())
            .args(["--mode", mode, "--debug", "--rg", "--no-config"])
            .args(["-P", r"(?<=fn )needle", "source.rs"])
            .output()?;
        assert!(output.status.success(), "{mode}: {output:?}");
        assert_eq!(output.stdout, b"fn needle() {}\n");
        let stderr = String::from_utf8(output.stderr)?;
        assert!(stderr.contains("DEBUG"), "{stderr}");
        assert!(!stderr.contains("Diagnostics:"), "{stderr}");
        assert!(!stderr.contains("structure_enrichment"), "{stderr}");
    }
    assert!(!root.path().join(".zvec-grep").exists());
    Ok(())
}

#[test]
fn native_rg_propagates_miss_and_error_status() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    fs::write(root.path().join("input"), "needle\n")?;
    for (pattern, status) in [("absent", 1), ("[", 2)] {
        let output = Command::new(env!("CARGO_BIN_EXE_zg"))
            .current_dir(root.path())
            .args(["--rg", "--no-config", pattern, "input"])
            .output()?;
        assert_eq!(output.status.code(), Some(status), "{output:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr.is_empty(), status == 1, "{output:?}");
    }
    Ok(())
}

#[test]
fn global_limit_counts_selected_files_for_negative_path_output() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    for (name, body) in [("a", "needle"), ("b", "other"), ("c", "other")] {
        fs::write(root.path().join(name), body)?;
    }
    let output = Command::new(env!("CARGO_BIN_EXE_zg"))
        .current_dir(root.path())
        .args([
            "--rg",
            "--no-config",
            "--limit=1",
            "--files-without-match",
            "needle",
            "a",
            "b",
            "c",
        ])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"b\n");
    Ok(())
}

#[test]
fn global_limit_applies_across_files_with_rg_config() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    fs::write(root.path().join("a"), "NEEDLE\nneedle\n")?;
    fs::write(root.path().join("b"), "needle\n")?;
    let config = root.path().join("rg.conf");
    fs::write(&config, "--ignore-case\n--line-number\n")?;
    let output = Command::new(env!("CARGO_BIN_EXE_zg"))
        .current_dir(root.path())
        .env("RIPGREP_CONFIG_PATH", config)
        .args(["--rg", "-j1", "--limit", "1", "needle", "a", "b"])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"a:1:NEEDLE\n");
    Ok(())
}

#[cfg(unix)]
#[test]
fn native_rg_preserves_non_utf8_paths_in_arguments_and_output() -> Result<(), Box<dyn Error>> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let root = TempDir::new()?;
    let file = OsStr::from_bytes(b"input-\xff.txt");
    // A lossy argument conversion would silently select this different file.
    fs::write(
        root.path().join(file.to_string_lossy().as_ref()),
        "needle\n",
    )?;
    // macOS file systems reject invalid UTF-8 names. On other Unix systems
    // also verify that the printer emits the original bytes for real paths.
    #[cfg(not(target_os = "macos"))]
    fs::write(root.path().join(file), "needle\n")?;
    for args in [vec!["-l0", "needle"], vec!["--files", "-0"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_zg"))
            .current_dir(root.path())
            .args(["--rg", "--no-config"])
            .args(args)
            .arg(file)
            .output()?;
        if cfg!(target_os = "macos") {
            assert_eq!(output.status.code(), Some(2), "{output:?}");
            assert!(output.stdout.is_empty());
            assert!(String::from_utf8_lossy(&output.stderr).contains("input-"));
        } else {
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, b"input-\xff.txt\0");
            assert!(output.stderr.is_empty());
        }
    }
    Ok(())
}

async fn search_args(
    root: &std::path::Path,
    args: &[&str],
) -> Result<zg_engine::api::context::ContextResult, Box<dyn Error>> {
    let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
    let mut request = zg_cli::parse_managed_rg_args(&args)?;
    request.root = Some(root.to_path_buf());
    // Exercise the same serialized options used across the daemon boundary.
    let request = serde_json::from_value(serde_json::to_value(request)?)?;
    Ok(zg_engine::ZvecGrep::new().context(request).await?)
}

fn start_lines(reply: &zg_engine::api::context::ContextResult) -> Vec<usize> {
    reply
        .items
        .iter()
        .map(|item| match item.range {
            zg_engine::api::context::result::ContentRange::Text { start_line, .. } => start_line,
            _ => panic!("expected text coordinates"),
        })
        .collect()
}

#[tokio::test]
async fn managed_rg_match_ranges_survive_context_and_wire_roundtrip() -> Result<(), Box<dyn Error>>
{
    use zg_engine::api::context::result::ContentRange;
    let root = TempDir::new()?;
    let source = "忽略\r\n前😀\r\nNeedle needle\r\n后\r\n";
    fs::write(root.path().join("sample.txt"), source)?;
    let reply = search_args(root.path(), &["-s", "-C1", "needle", "sample.txt"]).await?;
    let wire = serde_json::to_value(&reply)?;
    let decoded: zg_engine::api::context::ContextResult = serde_json::from_value(wire.clone())?;
    assert_eq!(reply, decoded);
    let item = &decoded.items[0];
    assert_eq!(item.content_range.start_line(), Some(2));
    assert_eq!(item.match_ranges.len(), 1);
    let ContentRange::Text {
        start_byte_offset,
        end_byte_offset,
        ..
    } = item.match_ranges[0]
    else {
        panic!("text match coordinates");
    };
    assert_eq!(&source[start_byte_offset..end_byte_offset], "needle");
    let mut output = Vec::new();
    zg_cli::write_context_with_options(
        &mut output,
        &decoded,
        zg_cli::OutputOptions {
            color: zg_cli::ColorMode::Always,
            ..zg_cli::OutputOptions::default()
        },
        false,
    )?;
    let output = String::from_utf8(output)?;
    assert!(
        output.contains("前😀\r\nNeedle \x1b[1;33mneedle\x1b[0m\r\n后"),
        "{output:?}"
    );
    let mut legacy = wire;
    legacy["items"][0]
        .as_object_mut()
        .expect("item object")
        .remove("match_ranges");
    let legacy: zg_engine::api::context::ContextResult = serde_json::from_value(legacy)?;
    assert!(legacy.items[0].match_ranges.is_empty());
    Ok(())
}

#[tokio::test]
async fn managed_rg_match_ranges_handle_multiline_and_inverted_matches()
-> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    let cases: &[(&[&str], &str, &str)] = &[
        (
            &["-U", r"first\nsecond"],
            "前😀\nfirst\nsecond\n后\n",
            "  2: \x1b[1;33mfirst\nsecond\x1b[0m\n",
        ),
        (
            &["-U", r"first\n"],
            "前😀\nfirst\n后\n",
            "  2: \x1b[1;33mfirst\x1b[0m\n",
        ),
        (&["-v", "-w", "word"], "sword\nword\n", "  1: sword\n"),
        (&["^"], "前😀\n", "  1: 前😀\n"),
    ];
    for (args, source, expected) in cases {
        fs::write(root.path().join("sample.txt"), source)?;
        let mut args = args.to_vec();
        args.push("sample.txt");
        let reply = search_args(root.path(), &args).await?;
        let mut output = Vec::new();
        zg_cli::write_context_with_options(
            &mut output,
            &reply,
            zg_cli::OutputOptions {
                color: zg_cli::ColorMode::Always,
                ..zg_cli::OutputOptions::default()
            },
            false,
        )?;
        assert_eq!(
            String::from_utf8(output)?,
            format!("sample.txt\n{expected}"),
            "{args:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn managed_rg_matching_options_preserve_source_coordinates() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    fs::write(
        root.path().join("sample.txt"),
        "Needle\nneedle\nneedle suffix\nother\nfirst\nsecond\nlast\n",
    )?;
    let cases: &[(&[&str], &[usize])] = &[
        (&["-S", "needle"], &[1, 2, 3]),
        (&["-S", "Needle"], &[1]),
        (&["-is", "needle"], &[2, 3]),
        (&["-si", "needle"], &[1, 2, 3]),
        (&["-i", "--case-sensitive", "needle"], &[2, 3]),
        (&["-ix", "needle"], &[1, 2]),
        (&["-iv", "needle"], &[4, 5, 6, 7]),
        (&["-U", "first\\nsecond"], &[5]),
        (&["-U", "--multiline-dotall", "first.*second"], &[5]),
        (&["-U", "first.*second"], &[]),
        (&["-U", "e"], &[1, 2, 3, 4, 6]),
        (&["-F", "--no-fixed-strings", "^needle$"], &[2]),
        (&["--regexp="], &[1, 2, 3, 4, 5, 6, 7]),
        (&["--max-count", "1", "-i", "needle"], &[1]),
        (&["-m0", "needle"], &[]),
        (&["-i", "--stop-on-nonmatch", "needle"], &[1, 2, 3]),
        (
            &[
                "--engine=default",
                "--regex-size-limit=10M",
                "--dfa-size-limit",
                "10M",
                "needle",
            ],
            &[2, 3],
        ),
    ];
    for (args, expected) in cases {
        let mut args = args.to_vec();
        args.push("sample.txt");
        let reply = search_args(root.path(), &args).await?;
        assert_eq!(start_lines(&reply), *expected, "{args:?}");
    }
    let reply = search_args(root.path(), &["-U", "first\\nsecond", "sample.txt"]).await?;
    assert_eq!(reply.items[0].content, "first\nsecond");
    assert!(matches!(
        reply.items[0].range,
        zg_engine::api::context::result::ContentRange::Text {
            start_line: 5,
            end_line: 6,
            ..
        }
    ));
    let reply = search_args(root.path(), &["-im1", "needle", "sample.txt"]).await?;
    assert_eq!(
        reply.coverage,
        zg_engine::api::context::result::ContextCoverage::RgTruncated
    );
    let reply = search_args(root.path(), &["-m1", "other", "sample.txt"]).await?;
    assert_eq!(
        reply.coverage,
        zg_engine::api::context::result::ContextCoverage::RgExhaustive
    );
    Ok(())
}

#[tokio::test]
async fn managed_rg_globs_limits_and_discovery_work_in_serial_and_parallel()
-> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    fs::create_dir(root.path().join(".git"))?;
    for file in [
        "keep.rs",
        "drop.txt",
        "ignored.rs",
        "vcs.rs",
        ".hidden.rs",
        ".git/secret.rs",
    ] {
        fs::write(root.path().join(file), "needle\nneedle\n")?;
    }
    fs::write(root.path().join(".ignore"), "ignored.rs\n")?;
    fs::write(root.path().join(".gitignore"), "vcs.rs\n")?;
    let cases: &[(&[&str], &[&str])] = &[
        (
            &["--iglob", "*.RS", "-g", "!keep.rs"],
            &[".hidden.rs", "ignored.rs", "vcs.rs"],
        ),
        (
            &["-g", "!keep.rs", "--iglob", "*.RS"],
            &[".hidden.rs", "ignored.rs", "keep.rs", "vcs.rs"],
        ),
        (&["--no-ignore-dot"], &["drop.txt", "ignored.rs", "keep.rs"]),
        (&["--no-ignore-vcs"], &["drop.txt", "keep.rs", "vcs.rs"]),
        (&["-u"], &["drop.txt", "ignored.rs", "keep.rs", "vcs.rs"]),
        (
            &["-uu"],
            &[".hidden.rs", "drop.txt", "ignored.rs", "keep.rs", "vcs.rs"],
        ),
        (
            &["--glob-case-insensitive", "-g", "*.RS"],
            &[".hidden.rs", "ignored.rs", "keep.rs", "vcs.rs"],
        ),
    ];
    for threads in ["1", "2"] {
        for (args, expected) in cases {
            let mut args = args.to_vec();
            args.extend(["-j", threads, "-m1", "needle", "."]);
            let reply = search_args(root.path(), &args).await?;
            let actual = reply
                .items
                .iter()
                .map(|item| item.relative_path.as_path())
                .collect::<Vec<_>>();
            let expected = expected
                .iter()
                .map(std::path::Path::new)
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "{args:?}");
            assert!(
                reply
                    .diagnostics
                    .rg
                    .as_ref()
                    .expect("rg diagnostics")
                    .truncated
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn managed_rg_handles_crlf_nul_and_multiple_multiline_hits() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    fs::write(root.path().join("crlf.txt"), "needle\r\nother\r\n")?;
    let reply = search_args(root.path(), &["--crlf", "-x", "needle", "crlf.txt"]).await?;
    assert_eq!(start_lines(&reply), [1]);
    assert_eq!(reply.items[0].content, "needle");
    let across = r"^needle\r\nother$";
    assert!(
        search_args(root.path(), &[across, "crlf.txt"])
            .await
            .is_err()
    );
    let reply = search_args(root.path(), &["-U", "--crlf", across, "crlf.txt"]).await?;
    assert_eq!(start_lines(&reply), [1]);
    // `nul.txt` is a reserved Windows device name, not a portable fixture name.
    let nul_path = root.path().join("contains-nul.txt");
    let nul_content = b"before\0needle\nafter\n";
    fs::write(&nul_path, nul_content)?;
    assert_eq!(fs::read(&nul_path)?, nul_content);
    assert!(
        search_args(root.path(), &[r"\x00", "contains-nul.txt"])
            .await
            .is_err()
    );
    let reply = search_args(root.path(), &["-a", r"\x00", "contains-nul.txt"]).await?;
    assert_eq!(start_lines(&reply), [1]);
    let reply = search_args(root.path(), &["-a", "needle", "contains-nul.txt"]).await?;
    assert_eq!(start_lines(&reply), [1]);
    fs::write(
        root.path().join("multi.txt"),
        "first\nsecond\nfirst\nsecond\nlast\n",
    )?;
    let reply = search_args(root.path(), &["-U", "first\\nsecond", "multi.txt"]).await?;
    assert_eq!(start_lines(&reply), [1, 3]);
    let reply = search_args(root.path(), &["-Uv", "first\\nsecond", "multi.txt"]).await?;
    assert_eq!(start_lines(&reply), [5]);
    fs::write(root.path().join("overlap.txt"), "a a\na a\n")?;
    let reply = search_args(root.path(), &["-Um1", "a|\\n", "overlap.txt"]).await?;
    assert_eq!(start_lines(&reply), [1]);
    assert_eq!(reply.items[0].content, "a a");
    assert_eq!(
        reply.coverage,
        zg_engine::api::context::result::ContextCoverage::RgTruncated
    );
    Ok(())
}

#[tokio::test]
async fn managed_rg_explicit_ignore_files_can_be_disabled() -> Result<(), Box<dyn Error>> {
    let root = TempDir::new()?;
    fs::write(root.path().join("sample.txt"), "needle\n")?;
    fs::write(root.path().join(".custom-ignore"), "sample.txt\n")?;
    let reply = search_args(
        root.path(),
        &["--ignore-file", ".custom-ignore", "needle", "."],
    )
    .await?;
    assert!(reply.items.is_empty());
    let reply = search_args(
        root.path(),
        &[
            "--no-ignore-files",
            "--ignore-file",
            ".custom-ignore",
            "needle",
            ".",
        ],
    )
    .await?;
    assert_eq!(reply.items.len(), 1);
    let reply = search_args(
        root.path(),
        &[
            "--no-ignore-files",
            "--ignore-files",
            "--ignore-file",
            ".custom-ignore",
            "needle",
            ".",
        ],
    )
    .await?;
    assert!(reply.items.is_empty());
    Ok(())
}
