use std::process::{Command, Output};

fn run(root: &std::path::Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zg"))
        .args(arguments)
        .current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("ZVEC_GREP_HOME", root.join("state"))
        .env("NO_COLOR", "1")
        .env("ZVEC_GREP_EMBEDDING", "unsupported/model")
        .env_remove("ZVEC_GREP_MODE")
        .env_remove("RIPGREP_CONFIG_PATH")
        .output()
        .expect("run zg")
}

#[test]
fn command_shaped_queries_warn_once_and_still_search() {
    let root = tempfile::tempdir().expect("workspace");
    std::fs::write(
        root.path().join("source.txt"),
        "query\nsearch\nindex\nstatus\ninstall\nuninstall\nconfig\nauth\nserver\nhelp\nversion\n",
    )
    .expect("fixture");
    for word in [
        "query",
        "search",
        "index",
        "status",
        "install",
        "uninstall",
        "config",
        "auth",
        "server",
        "help",
        "version",
    ] {
        let output = run(root.path(), &[word, "--rg", "-Hx", "source.txt"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{word}: {stderr}");
        assert_eq!(stderr.matches("Warning:").count(), 1, "{stderr}");
        let message = format!("`{word}` is not a subcommand; the search text is \"{word}\".");
        assert!(stderr.contains(&message), "{stderr}");
        if matches!(word, "query" | "search") {
            assert_eq!(stderr.trim_end().lines().count(), 1, "{stderr}");
        } else {
            assert_eq!(stderr.trim_end().lines().count(), 2, "{stderr}");
            assert!(stderr.contains(&format!("`zg --{word}`")), "{stderr}");
        }
        if word == "index" {
            assert!(
                stderr.contains("To build the index, use `zg --index`."),
                "{stderr}"
            );
        }
        assert!(!stderr.contains('\u{1b}'), "{stderr}");
        assert_eq!(stdout, format!("source.txt:{word}\n"));
        assert!(!stdout.contains("Warning:"), "{stdout}");
    }
    assert!(!root.path().join(".zvec-grep").exists());
}

#[test]
fn help_flags_select_single_known_topics_without_search_warnings() {
    let root = tempfile::tempdir().expect("workspace");
    for (arguments, topic) in [
        (vec!["server", "--help"], "server"),
        (vec!["config", "--help"], "config"),
        (vec!["models", "-h"], "models"),
        (vec!["query", "--help"], "search"),
        (vec!["server", "timeout", "--help"], "search"),
        (vec!["asdf", "afsd", "asd", "asdf", "--help"], "search"),
        (vec!["--mode", "server", "--help"], "search"),
        (vec!["server", "--mode", "direct", "--help"], "server"),
        (vec!["server", "--mode", "server", "--help"], "server"),
        (vec!["--server", "--help"], "server"),
        (vec!["--help", "server"], "server"),
    ] {
        let output = run(root.path(), &arguments);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{arguments:?}: {stderr}");
        assert!(stderr.is_empty(), "{stderr}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let help = zg_cli::help_text(Some(topic)).expect("known help topic");
        assert_eq!(stdout, format!("{help}\n"), "{arguments:?}");
    }
    assert!(!root.path().join(".zvec-grep").exists());
    assert!(!root.path().join("state").exists());
}

#[test]
fn literal_flags_and_command_words_do_not_warn_or_run_actions() {
    let root = tempfile::tempdir().expect("workspace");
    std::fs::write(
        root.path().join("source.txt"),
        "query\n--index\n--human\n--help\n--mode\n--rg\n--rev\n--limit\n--\n",
    )
    .expect("fixture");
    for word in [
        "query", "--index", "--human", "--help", "--mode", "--rg", "--rev", "--limit", "--",
    ] {
        for pattern_option in ["--", "-e", "-Fe", "--regexp"] {
            let mut arguments = vec!["--rg", "-H", pattern_option, word, "source.txt"];
            if pattern_option != "--" {
                arguments.extend(["--limit", "3"]);
            }
            let output = run(root.path(), &arguments);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{word}: {stderr}");
            assert!(!stderr.contains("Warning:"), "{stderr}");
            assert!(stdout.contains("source.txt"), "{stdout}");
            assert!(stdout.contains(word), "{stdout}");
        }
    }
    assert!(!root.path().join(".zvec-grep").exists());
}

#[test]
fn native_rg_reports_invalid_extensions_and_index_only_options() {
    let root = tempfile::tempdir().expect("workspace");
    for args in [
        vec!["--rev=", "needle"],
        vec!["needle", "--rev"],
        vec!["--rev=--help", "needle"],
        vec!["--rev", "HEAD", "--rev", "main", "needle"],
        vec!["--mode", "invalid", "needle"],
        vec!["--limit", "0", "needle"],
        vec![
            "--modified-after",
            "2000",
            "--modified-before",
            "1000",
            "needle",
        ],
        vec!["--files", "--limit", "1"],
        vec!["--files", "--hybrid", "query"],
        vec!["--files", "--refresh", "wait"],
        vec!["--files", "--check-workspace"],
        vec!["--files", "--json"],
        vec!["--files=true"],
        vec!["needle", "--check-workspace"],
        vec!["needle", "--no-color"],
        vec!["needle", "--human"],
        vec!["needle", "--compact"],
        vec!["needle", "--nested-git=false"],
        vec!["needle", "--fts-lang", "ru"],
        vec!["needle", "--fts-tokenizer", "standard"],
        vec!["needle", "--fts-filter", ""],
        vec!["needle", "--fts-extra-params", "{}"],
        vec!["needle", "--embedding-concurrency", "4"],
        vec!["needle", "--index-embedding-concurrency=4"],
    ] {
        let output = run(root.path(), &[&["--rg"][..], &args].concat());
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(!output.stderr.is_empty(), "{args:?}: {output:?}");
        if matches!(args[0], "--rev" | "--modified-after") {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(args[0]),
                "{output:?}"
            );
        }
    }
    assert!(!root.path().join(".zvec-grep").exists());
}

#[test]
fn removed_flags_and_ambiguous_actions_fail_without_side_effects() {
    let root = tempfile::tempdir().expect("workspace");
    for arguments in [
        vec!["index", "--drop", "--yes"],
        vec!["--human", "needle"],
        vec!["--index", "--status"],
    ] {
        let output = run(root.path(), &arguments);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        if arguments[0] == "index" {
            assert!(stderr.contains("`zg --index`"), "{stderr}");
        }
        if arguments[0] == "--human" {
            assert!(stderr.contains("--human has been removed"), "{stderr}");
        }
    }
    assert!(!root.path().join(".zvec-grep").exists());
}

#[test]
fn index_drop_runs_without_confirmation_and_rejects_the_removed_yes_flag() {
    for mode in ["direct", "auto"] {
        let root = tempfile::tempdir().expect("workspace");
        let index = root.path().join(".zvec-grep/index");
        std::fs::create_dir_all(&index).expect("orphaned index fixture");
        std::fs::write(root.path().join("source.txt"), "keep source").expect("source fixture");

        let rejected = run(root.path(), &["--index", "--drop", "--yes", "--mode", mode]);
        assert!(!rejected.status.success());
        assert!(
            String::from_utf8_lossy(&rejected.stderr).contains("--yes"),
            "{rejected:?}"
        );
        assert!(
            index.is_dir(),
            "invalid arguments must not delete the index"
        );

        // output() supplies no interactive terminal or confirmation input.
        let dropped = run(root.path(), &["--index", "--drop", "--mode", mode]);
        assert!(dropped.status.success(), "{dropped:?}");
        assert!(String::from_utf8_lossy(&dropped.stdout).contains("Dropped index"));
        assert!(!index.exists());
        assert_eq!(
            std::fs::read_to_string(root.path().join("source.txt")).expect("source remains"),
            "keep source"
        );

        let absent = run(root.path(), &["--index", "--drop", "--mode", mode]);
        assert!(absent.status.success(), "{absent:?}");
        assert!(String::from_utf8_lossy(&absent.stdout).contains("No index found"));
    }
}

const PATH_LOOKUP_NOTICE: &str =
    "Warning: automatically performing path lookup; use --hybrid to force hybrid search.\n";
const COLORED_PATH_LOOKUP_NOTICE: &str = "\x1b[33mWarning:\x1b[0m automatically performing path lookup; use --hybrid to force hybrid search.\n";
const TEXT_FALLBACK_NOTICE: &str =
    "Warning: no matching file paths; searching current file contents literally (rg).\n";

#[test]
fn file_lookup_prints_ranked_path_matches_in_every_client_mode_without_a_daemon() {
    let root = tempfile::tempdir().expect("workspace");
    for file in [
        "auth.ts",
        "src/auth.ts",
        "otherauth.ts",
        "node_modules/auth.ts",
        "ignored/auth.ts",
    ] {
        let path = root.path().join(file);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directories");
        std::fs::write(path, b"").expect("empty file");
    }
    std::fs::write(root.path().join(".gitignore"), "ignored/\n").expect("ignore rules");
    for mode in ["direct", "server", "auto"] {
        for (query, filter, expected) in [
            (
                "auth.ts",
                None,
                vec!["auth.ts", "node_modules/auth.ts", "src/auth.ts"],
            ),
            ("src/auth.ts", None, vec!["src/auth.ts"]),
            (".\\src\\auth.ts", None, vec!["src/auth.ts"]),
            ("auth.ts", Some("src/**"), vec!["src/auth.ts"]),
        ] {
            let mut args = vec![query, "--mode", mode, "--color", "never"];
            if let Some(filter) = filter {
                args.extend(["-g", filter, "--limit", "1"]);
            }
            let output = run(root.path(), &args);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{args:?}: {stderr}");
            assert_eq!(stderr, PATH_LOOKUP_NOTICE);
            let expected: Vec<_> = expected
                .iter()
                .enumerate()
                .map(|(index, path)| format!("#{} {path}", index + 1))
                .collect();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let actual: Vec<_> = stdout.lines().collect();
            assert_eq!(actual, expected, "{args:?}");
        }
    }
    assert!(!root.path().join(".zvec-grep").exists());
    assert!(!root.path().join("state").exists());
}

#[test]
fn explicit_routes_continue_to_indexed_search() {
    let root = tempfile::tempdir().expect("workspace");
    std::fs::write(root.path().join("auth.ts"), "export const auth = true;").expect("source");
    let home = root.path().join(".zvec-grep");
    std::fs::create_dir(&home).expect("workspace home");
    std::fs::write(
        home.join("manifest.json"),
        serde_json::to_vec(&serde_json::json!({
            "sourceRoot": {
                "recordedPath": std::fs::canonicalize(root.path()).expect("source root").to_string_lossy(),
                "recordedUsername": std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).ok(),
            },
            "scan": {},
            "indexVersion": 3,
            "createdTime": 0,
            "updatedTime": 0,
            "index": { "state": "disabled" },
        }))
        .expect("manifest json"),
    )
    .expect("disabled manifest");
    for mut args in [
        vec!["authentication"],
        vec!["find auth.ts"],
        vec!["auth.ts", "login"],
        vec!["--hybrid", "auth.ts"],
        vec!["--fts", "auth.ts"],
        vec!["--vector", "auth.ts"],
        vec!["auth.ts", "--prefer-symbol"],
    ] {
        args.extend(["--mode", "direct"]);
        let output = run(root.path(), &args);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}: {stdout}");
        assert!(!stdout.contains("auth.ts"), "{stdout}");
        assert!(!stderr.contains("No index found"), "{stderr}");
        assert!(
            stderr.contains("ZG.ENGINE.UNSUPPORTED"),
            "{args:?}: {stderr}"
        );
        assert!(
            stderr.contains("workspace indexing is disabled"),
            "{args:?}: {stderr}"
        );
        assert!(
            !stderr.contains("automatically performing path lookup"),
            "{stderr}"
        );
        assert!(!stderr.contains(TEXT_FALLBACK_NOTICE), "{stderr}");
    }
}

#[test]
fn path_lookup_uses_saved_scan_rules_without_reading_index_data() {
    let root = tempfile::tempdir().expect("workspace");
    let storage = root.path().join(".zvec-grep");
    std::fs::create_dir(&storage).expect("storage");
    std::fs::create_dir(root.path().join("excluded")).expect("excluded directory");
    std::fs::write(
        root.path().join("README.md"),
        "The module missing.go is mentioned here.\n",
    )
    .expect("readme");
    std::fs::write(root.path().join("existing.go"), "package example\n").expect("source");
    std::fs::write(
        root.path().join("excluded/missing.go"),
        "package excluded\n",
    )
    .expect("excluded source");
    std::fs::write(
        root.path().join("excluded/notes.md"),
        "missing.go must stay hidden\n",
    )
    .expect("excluded text");
    for version in [2, 3, 999] {
        let manifest = serde_json::to_vec(&serde_json::json!({
            "sourceRoot": { "recordedPath": root.path().to_string_lossy() },
            "scan": { "globs": [{ "pattern": "!excluded/**" }] },
            "indexVersion": version,
            "createdTime": 0,
            "updatedTime": 0,
            "index": { "state": "disabled" },
        }))
        .expect("manifest");
        std::fs::write(storage.join("manifest.json"), &manifest).expect("save settings");
        for mode in ["direct", "server", "auto"] {
            let output = run(root.path(), &["existing.go", "--mode", mode]);
            assert!(output.status.success(), "{version}/{mode}: {output:?}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), "#1 existing.go\n");
            let output = run(root.path(), &["missing.go", "--mode", mode]);
            assert!(output.status.success(), "{version}/{mode}: {output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stdout.contains("README.md"), "{stdout}");
            assert!(stdout.contains("The module missing.go"), "{stdout}");
            assert!(!stdout.contains("excluded"), "{stdout}");
            assert!(stderr.contains(TEXT_FALLBACK_NOTICE), "{stderr}");
            assert!(!stderr.contains("INDEX_INCOMPATIBLE"), "{stderr}");
            assert!(!stderr.contains("extraction index"), "{stderr}");
        }
        assert_eq!(
            std::fs::read(storage.join("manifest.json")).expect("unchanged settings"),
            manifest
        );
        assert_eq!(
            std::fs::read_dir(&storage).expect("only manifest").count(),
            1
        );
    }
}

#[test]
fn path_queries_use_current_literal_text_and_truthful_no_matches_without_an_index() {
    let root = tempfile::tempdir().expect("workspace");
    for (file, content) in [
        (
            "src/notes.md",
            "Import src/auth.ts to enable authentication.\n",
        ),
        ("excluded/notes.md", "src/auth.ts is excluded.\n"),
        ("ignored/notes.md", "src/auth.ts is ignored.\n"),
        ("src/decoy.md", "src/authXts is a different string.\n"),
    ] {
        let path = root.path().join(file);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directories");
        std::fs::write(path, content).expect("source text");
    }
    std::fs::write(root.path().join(".gitignore"), "ignored/\n").expect("ignore rules");
    for mode in ["direct", "server", "auto"] {
        for query in ["missing.ts", "config.timeout", "v1.2"] {
            let output = run(root.path(), &[query, "--mode", mode]);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{mode}: {stderr}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), "No matches.\n");
            assert_eq!(
                stderr,
                format!("{PATH_LOOKUP_NOTICE}{TEXT_FALLBACK_NOTICE}")
            );
        }
        for query in ["src/auth.ts", "auth.ts"] {
            let output = run(
                root.path(),
                &[query, "--mode", mode, "-g", "src/**", "--limit", "1"],
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{mode}: {stderr}");
            assert!(stdout.contains("src/notes.md"), "{stdout}");
            assert!(stdout.contains("Import src/auth.ts"), "{stdout}");
            assert!(!stdout.contains("decoy.md"), "{stdout}");
            assert!(!stdout.contains("excluded"), "{stdout}");
            assert!(!stdout.contains("ignored"), "{stdout}");
            assert_eq!(
                stderr,
                format!("{PATH_LOOKUP_NOTICE}{TEXT_FALLBACK_NOTICE}")
            );
        }
    }
    assert!(!root.path().join(".zvec-grep").exists());
    assert!(!root.path().join("state").exists());
}

#[test]
fn path_lookup_reports_file_and_text_truncation_without_indexing_in_all_modes() {
    let root = tempfile::tempdir().expect("workspace");
    let contract_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../compat/cli/path-lookup.json");
    let contract =
        zg_testkit::load_cli_case(&contract_path).expect("path lookup compatibility fixture");
    for file in ["a/auth.ts", "b/auth.ts"] {
        let path = root.path().join(file);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(path, b"\xff\x00").expect("binary file names remain searchable");
    }
    for file in ["a.txt", "b.txt"] {
        std::fs::write(root.path().join(file), "before\nImport missing.ts\nafter\n")
            .expect("text fixture");
    }
    for mode in ["direct", "server", "auto"] {
        let files = run(root.path(), &["auth.ts", "--mode", mode, "--limit", "1"]);
        assert_eq!(files.status.code(), Some(contract.expected.exit_code));
        assert_eq!(
            String::from_utf8_lossy(&files.stdout),
            contract.expected.stdout
        );
        assert_eq!(
            String::from_utf8_lossy(&files.stderr),
            contract.expected.stderr
        );
        let text = run(root.path(), &["missing.ts", "--mode", mode, "--limit", "1"]);
        assert!(text.status.success(), "{mode}: {:?}", text.stderr);
        assert_eq!(
            String::from_utf8_lossy(&text.stdout),
            "a.txt\n  1-\tbefore\n  2:\tImport missing.ts\n  3-\tafter\n"
        );
        let stderr = String::from_utf8_lossy(&text.stderr);
        assert!(
            stderr.starts_with(&format!("{PATH_LOOKUP_NOTICE}{TEXT_FALLBACK_NOTICE}")),
            "{stderr}"
        );
        assert_eq!(stderr.matches(PATH_LOOKUP_NOTICE).count(), 1);
        assert_eq!(stderr.matches(TEXT_FALLBACK_NOTICE).count(), 1);
        assert!(stderr.contains("coverage is incomplete"), "{stderr}");
        assert!(!stderr.contains("No index found"), "{stderr}");
    }
    assert!(!root.path().join(".zvec-grep").exists());
    assert!(!root.path().join("state").exists());
}

#[test]
fn path_lookup_deduplicates_entities_beyond_100_files_in_every_mode() {
    let root = tempfile::tempdir().expect("workspace");
    for index in 0..101 {
        let repeated = if index == 100 { "  // auth.ts\n" } else { "" };
        std::fs::write(
            root.path().join(format!("{index:03}.ts")),
            format!(
                "function load() {{\n  // auth.ts\n  // before\n  // middle\n  // after\n{repeated}}}\n"
            ),
        )
        .expect("source references");
    }
    for mode in ["direct", "server", "auto"] {
        let output = run(root.path(), &["auth.ts", "--mode", mode, "--limit", "101"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{mode}: {stderr}");
        assert_eq!(
            stderr,
            format!("{PATH_LOOKUP_NOTICE}{TEXT_FALLBACK_NOTICE}"),
            "{mode}"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            stdout.matches("[function load]").count(),
            101,
            "{mode}: {stdout}"
        );
        assert!(stdout.contains("100.ts\n"), "{mode}: {stdout}");

        let output = run(root.path(), &["auth.ts", "--mode", mode, "--limit", "100"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{mode}: {stderr}");
        assert!(
            stderr.starts_with(&format!("{PATH_LOOKUP_NOTICE}{TEXT_FALLBACK_NOTICE}")),
            "{mode}: {stderr}"
        );
        assert_eq!(stderr.matches(TEXT_FALLBACK_NOTICE).count(), 1);
        assert!(
            stderr.contains("coverage is incomplete"),
            "{mode}: {stderr}"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout)
                .matches("[function load]")
                .count(),
            100
        );
    }
    assert!(!root.path().join(".zvec-grep").exists());
    assert!(!root.path().join("state").exists());
}

#[test]
fn path_lookup_smart_case_highlights_only_literal_matches_in_every_mode() {
    let root = tempfile::tempdir().expect("workspace");
    std::fs::write(root.path().join("refs.txt"), "auth.ts\nAUTH.ts\nAUTHXts\n")
        .expect("source references");
    for mode in ["direct", "server", "auto"] {
        let output = run(
            root.path(),
            &["AUTH.ts", "--mode", mode, "--color", "always"],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{mode}: {stderr}");
        assert_eq!(
            stderr,
            format!("{COLORED_PATH_LOOKUP_NOTICE}{TEXT_FALLBACK_NOTICE}")
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "refs.txt\n  1-\tauth.ts\n  2:\t\x1b[1;33mAUTH.ts\x1b[0m\n  3-\tAUTHXts\n",
            "{mode}"
        );
    }
    assert!(!root.path().join(".zvec-grep").exists());
    assert!(!root.path().join("state").exists());
}

#[test]
fn path_lookup_deduplicates_symbols_before_the_limit_and_highlights_only_matching_text() {
    let root = tempfile::tempdir().expect("workspace");
    std::fs::write(
        root.path().join("refs.ts"),
        "export function load() {\n  const first = 'src/auth.ts';\n  const second = 'src/auth.ts';\n  return first + second;\n}\n\nexport function other() {\n  return 'src/auth.ts';\n}\n",
    )
    .expect("source references");
    for mode in ["direct", "server", "auto"] {
        let output = run(
            root.path(),
            &[
                "src/auth.ts",
                "--mode",
                mode,
                "--limit",
                "2",
                "--color",
                "always",
            ],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{mode}: {stderr}");
        assert_eq!(
            stderr,
            format!("{COLORED_PATH_LOOKUP_NOTICE}{TEXT_FALLBACK_NOTICE}")
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.starts_with("refs.ts\n"), "{stdout}");
        assert_eq!(stdout.matches("[function load]").count(), 1, "{stdout}");
        assert_eq!(stdout.matches("[function other]").count(), 1, "{stdout}");
        assert!(stdout.contains("\x1b[1;33msrc/auth.ts\x1b[0m"), "{stdout}");
        assert!(!stdout.contains("\x1b[1;36m"), "{stdout}");
    }
    assert!(!root.path().join("state").exists());
}
