use serde_json::json;
use std::{
    fs,
    net::TcpListener,
    process::{Command, Output},
};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    user: TempDir,
}
impl Fixture {
    fn new() -> Self {
        Self {
            root: TempDir::new().expect("workspace"),
            user: TempDir::new().expect("user home"),
        }
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zg"));
        command
            .current_dir(self.root.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("ZVEC_GREP_HOME", self.user.path().join("runtime"));
        for key in [
            "ZVEC_GREP_DEVICE",
            "ZVEC_GREP_EMBEDDING",
            "ZVEC_GREP_API_KEY",
            "ZVEC_GREP_ENDPOINT",
            "ZVEC_GREP_MODEL_CACHE",
            "ZVEC_GREP_MODE",
        ] {
            command.env_remove(key);
        }
        command.args(args);
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run CLI")
    }
    fn success(&self, args: &[&str]) -> Output {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }
    fn write_config(&self, config: &serde_json::Value) {
        let directory = self.user.path().join(".zvec-grep");
        fs::create_dir_all(&directory).expect("global config directory");
        fs::write(
            directory.join("config.json"),
            serde_json::to_vec(&config).expect("global config JSON"),
        )
        .expect("global config");
    }

    fn write_languages(&self, languages: &serde_json::Value) {
        let directory = self.user.path().join(".zvec-grep");
        fs::create_dir_all(&directory).expect("config directory");
        fs::write(
            directory.join("fts-languages.json"),
            json!({"version": 1, "languages": languages}).to_string(),
        )
        .expect("language mappings");
    }
}

struct ServerCleanup<'a>(&'a Fixture);

#[test]
fn fts_refresh_compares_effective_filters_in_both_modes() {
    for mode in ["direct", "server"] {
        let fixture = Fixture::new();
        let _cleanup = ServerCleanup(&fixture);
        if mode == "server" {
            fixture.success(&[
                "--server",
                "on",
                "--listen",
                &format!("127.0.0.1:{}", available_port()),
            ]);
        }
        let args = ["--index", "--mode", mode];
        let index = |flags: &[&str]| fixture.success(&[args.as_slice(), flags].concat());
        let requires_rebuild = |flags: &[&str], expected, requested| {
            let output = fixture.run(&[args.as_slice(), flags].concat());
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{mode} {flags:?}");
            assert!(
                error.contains(&format!(
                    "FTS filters would change from {expected} to {requested}"
                )),
                "{error}"
            );
            assert!(error.contains("--rebuild"), "{error}");
        };
        let manifest_path = fixture.root.path().join(".zvec-grep/manifest.json");
        let manifest = || {
            serde_json::from_slice::<serde_json::Value>(
                &fs::read(&manifest_path).expect("manifest"),
            )
            .expect("JSON")
        };
        let with_code = r#"["code", "lowercase"]"#;
        let without_code = r#"["lowercase"]"#;
        let lowercase = ["--fts-filter", "lowercase"];

        // Whitespace keeps the corpus classifiable without downloading a model.
        let document = fixture.root.path().join("notes.md");
        fs::write(&document, "   ").expect("document");
        index(&["--fts-filter", "code,lowercase"]);
        let original = manifest();
        requires_rebuild(&lowercase, with_code, without_code);
        assert_eq!(manifest()["index"], original["index"]);
        assert_eq!(
            manifest()["storageGeneration"],
            original["storageGeneration"]
        );

        fs::rename(document, fixture.root.path().join("lib.rs"))
            .expect("switch to a code workspace");
        let refresh = index(&lowercase);
        assert!(!String::from_utf8_lossy(&refresh.stderr).contains("Automatically added"));
        assert_eq!(
            manifest()["storageGeneration"],
            original["storageGeneration"]
        );
        requires_rebuild(
            &["--fts-filter", "lowercase", "--no-auto-code-filter"],
            with_code,
            without_code,
        );

        index(&[
            "--rebuild",
            "--fts-filter",
            "lowercase",
            "--no-auto-code-filter",
        ]);
        index(&[]);
        index(&["--fts-tokenizer", "standard"]);
        requires_rebuild(&lowercase, without_code, with_code);
    }
}

#[test]
fn fts_auto_code_filter_is_applied_only_on_builds_in_both_modes() {
    for mode in ["direct", "server"] {
        let fixture = Fixture::new();
        let _cleanup = ServerCleanup(&fixture);
        if mode == "server" {
            fixture.success(&[
                "--server",
                "on",
                "--listen",
                &format!("127.0.0.1:{}", available_port()),
            ]);
        }
        // Exercise discovery at the 60% threshold without downloading a model.
        fs::write(fixture.root.path().join("main.rs"), " ".repeat(60)).expect("code");
        fs::write(fixture.root.path().join("notes.md"), " ".repeat(40)).expect("docs");
        fixture.success(&["--config", "fts", "set", "--fts-lang", "en"]);
        let defaults = fixture.user.path().join(".zvec-grep/fts.json");
        let original = fs::read(&defaults).expect("global defaults");
        let index = |args: &[&str], expected: &[&str], warned: bool| {
            let output =
                fixture.success(&[&["--index", "--mode", mode, "--color", "never"], args].concat());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.matches("Automatically added 'code'").count(),
                usize::from(warned),
                "{mode} {args:?}: {stderr}"
            );
            assert_eq!(stderr.contains("--no-auto-code-filter"), warned, "{stderr}");
            if warned {
                let warning = stderr
                    .find("Warning: Code-dominant")
                    .expect("setup warning");
                // Fast server jobs can coalesce scanning into a later snapshot.
                let stage = stderr
                    .find("Scanning")
                    .or_else(|| stderr.find("Finishing index"));
                assert!(
                    warning < stage.expect("index progress"),
                    "{mode} {args:?}: {stderr}"
                );
            }
            assert!(!String::from_utf8_lossy(&output.stdout).contains("Automatically added"));
            let manifest: serde_json::Value = serde_json::from_slice(
                &fs::read(fixture.root.path().join(".zvec-grep/manifest.json")).expect("manifest"),
            )
            .expect("JSON");
            let fts = &manifest["index"]["descriptor"]["fts"];
            assert_eq!(fts["filters"], json!(expected), "{mode} {args:?}");
            assert_eq!(fts["extraParams"]["stemmer_lang"], "english");
        };
        let english = &["code", "lowercase", "stemmer"];
        index(&["--embedding", "local/potion-code-16m-v2"], english, true);
        index(&["--fts-lang", "en"], english, false);
        index(&["--rebuild"], english, false);
        index(
            &[
                "--rebuild",
                "--fts-filter",
                "lowercase",
                "--no-auto-code-filter",
            ],
            &["lowercase"],
            false,
        );
        index(&[], &["lowercase"], false);
        index(&["--rebuild"], &["code", "lowercase"], true);
        index(
            &["--rebuild", "--fts-filter", "ascii_folding,lowercase"],
            &["code", "ascii_folding", "lowercase"],
            true,
        );
        index(
            &["--rebuild", "--fts-filter", "lowercase,code"],
            &["lowercase", "code"],
            false,
        );
        index(&["--rebuild", "--fts-filter", ""], &["code"], true);
        index(
            &["--rebuild", "--fts-filter", "", "--no-auto-code-filter"],
            &[],
            false,
        );
        index(&["--rebuild", "--fts-lang", "en"], english, true);
        assert_eq!(
            fs::read(defaults).expect("unchanged global defaults"),
            original
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn fts_language_configuration_lists_sources_and_saves_only_expanded_values() {
    let fixture = Fixture::new();
    let builtins = fixture.success(&["--config", "fts", "langs"]);
    let builtins = String::from_utf8_lossy(&builtins.stdout);
    for name in ["en", "nl", "ru", "zh"] {
        assert!(
            builtins
                .lines()
                .any(|line| line.starts_with(&format!("{name}  ")) && line.contains("built-in")),
            "{builtins}"
        );
    }
    assert!(!fixture.user.path().join(".zvec-grep").exists());
    let custom = json!({"tokenizer": "standard", "filters": ["lowercase", "stemmer"], "extraParams": {"stemmer_lang": "russian", "max_token_length": 512}});
    fixture.write_languages(&json!({
        "en": {"tokenizer": "standard", "filters": [], "extraParams": {}},
        "ru-docs": custom
    }));
    let listing = fixture.success(&["--config", "fts", "langs"]);
    let listing = String::from_utf8_lossy(&listing.stdout);
    assert!(
        listing.lines().any(|line| line.starts_with("en  ")
            && line.contains("\"filters\":[]")
            && line.contains("fts-languages.json")),
        "{listing}"
    );
    assert!(
        listing
            .lines()
            .any(|line| line.starts_with("ru-docs  ") && line.contains("512")),
        "{listing}"
    );
    let original = json!({"version": 1, "client": {"mode": "direct"}});
    fixture.write_config(&original);
    let shared_path = fixture.user.path().join(".zvec-grep/config.json");
    let shared_bytes = fs::read(&shared_path).expect("shared config");
    let path = fixture.user.path().join(".zvec-grep/fts.json");
    let defaults = || -> serde_json::Value {
        serde_json::from_slice(&fs::read(&path).expect("config")).expect("JSON")
    };
    fixture.success(&["--config", "fts", "set", "--fts-lang", "ru-docs"]);
    assert_eq!(fs::read(shared_path).expect("shared config"), shared_bytes);
    assert_eq!(defaults(), custom);
    fixture.success(&["--config", "fts", "set", "--fts-lang", "zh"]);
    assert_eq!(
        defaults(),
        json!({"tokenizer":"jieba","filters":["lowercase"],"extraParams":{}})
    );
    fixture.success(&[
        "--config",
        "fts",
        "set",
        "--fts-lang",
        "ru",
        "--fts-tokenizer",
        "whitespace",
        "--fts-filter",
        "",
        "--fts-extra-params",
        "{}",
    ]);
    assert_eq!(
        defaults(),
        json!({"tokenizer":"whitespace","filters":[],"extraParams":{}})
    );
    fs::write(
        fixture.user.path().join(".zvec-grep/fts-languages.json"),
        "invalid JSON",
    )
    .expect("broken mapping");
    let before = fs::read(&path).expect("config bytes");
    for args in [
        vec!["--config", "fts", "langs"],
        vec!["--config", "fts", "set", "--fts-lang", "en"],
    ] {
        let result = fixture.run(&args);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("fts-languages.json"));
        assert_eq!(fs::read(&path).expect("unchanged config"), before);
    }
    fixture.success(&["--config", "fts", "set", "--fts-filter", "lowercase"]);
    assert_eq!(defaults()["filters"], json!(["lowercase"]));
}

#[test]
#[allow(clippy::too_many_lines)]
fn fts_language_snapshots_are_stable_across_mapping_edits_in_both_modes() {
    let russian = json!({"tokenizer":"standard","filters":["lowercase","stemmer"],"extraParams":{"stemmer_lang":"russian"}});
    let whitespace = json!({"tokenizer":"whitespace","filters":[],"extraParams":{}});
    for mode in ["direct", "server"] {
        let fixture = Fixture::new();
        let _cleanup = ServerCleanup(&fixture);
        fixture.write_languages(&json!({"zh": whitespace, "ru-docs": russian}));
        if mode == "server" {
            fixture.success(&[
                "--server",
                "on",
                "--listen",
                &format!("127.0.0.1:{}", available_port()),
            ]);
        }
        fixture.success(&[
            "--index",
            "--mode",
            mode,
            "--embedding",
            "local/potion-code-16m-v2",
        ]);
        let path = fixture.root.path().join(".zvec-grep/manifest.json");
        let analysis = || -> serde_json::Value {
            let value: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).expect("manifest")).expect("JSON");
            value["index"]["descriptor"]["fts"].clone()
        };
        assert_eq!(
            analysis(),
            json!({"tokenizer":"standard","filters":["lowercase"],"extraParams":{}}),
            "omission must not select the overridden zh preset"
        );
        let before = fs::read(&path).expect("manifest bytes");
        let denied = fixture.run(&["--index", "--mode", mode, "--fts-lang", "ru-docs"]);
        assert!(!denied.status.success());
        assert!(String::from_utf8_lossy(&denied.stderr).contains("rebuild"));
        assert_eq!(fs::read(&path).expect("unchanged manifest"), before);
        fixture.success(&[
            "--index",
            "--mode",
            mode,
            "--rebuild",
            "--fts-lang",
            "ru-docs",
        ]);
        assert_eq!(analysis(), russian);
        // Selecting the same effective configuration needs no rebuild.
        fixture.success(&["--index", "--mode", mode, "--fts-lang", "ru-docs"]);
        fixture.success(&["--config", "fts", "set", "--fts-lang", "ru-docs"]);
        fixture.write_languages(&json!({"ru-docs": whitespace}));
        let global: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.user.path().join(".zvec-grep/fts.json")).expect("defaults"),
        )
        .expect("JSON");
        assert_eq!(
            global, russian,
            "mapping edits do not rewrite global snapshots"
        );
        fixture.success(&["--index", "--mode", mode]);
        fixture.success(&["--index", "--mode", mode, "--rebuild"]);
        assert_eq!(analysis(), russian);
        let denied = fixture.run(&["--index", "--mode", mode, "--fts-lang", "ru-docs"]);
        assert!(!denied.status.success());
        fixture.success(&[
            "--index",
            "--mode",
            mode,
            "--rebuild",
            "--fts-lang",
            "ru-docs",
        ]);
        assert_eq!(analysis(), whitespace);
        fixture.success(&["--config", "fts", "set", "--fts-lang", "ru-docs"]);
        let global: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.user.path().join(".zvec-grep/fts.json")).expect("defaults"),
        )
        .expect("JSON");
        assert_eq!(global, whitespace);
        fs::write(
            fixture.user.path().join(".zvec-grep/fts-languages.json"),
            "invalid JSON",
        )
        .expect("broken mapping");
        let query = fixture.run(&["--fts", "needle", "--mode", mode, "--refresh", "off"]);
        assert!(
            matches!(query.status.code(), Some(0 | 1)),
            "{}",
            String::from_utf8_lossy(&query.stderr)
        );
        fixture.success(&["--index", "--mode", mode, "--rebuild"]);
        assert_eq!(analysis(), whitespace);
        let before = fs::read(&path).expect("manifest bytes");
        let invalid = fixture.run(&[
            "--index",
            "--mode",
            mode,
            "--rebuild",
            "--fts-lang",
            "ru-docs",
        ]);
        assert!(!invalid.status.success());
        assert!(String::from_utf8_lossy(&invalid.stderr).contains("fts-languages.json"));
        assert_eq!(fs::read(&path).expect("unchanged manifest"), before);
    }
}

#[test]
fn fts_partial_options_inherit_the_tokenizer_in_new_workspaces() {
    for mode in ["direct", "server"] {
        let fixture = Fixture::new();
        let _cleanup = ServerCleanup(&fixture);
        if mode == "server" {
            fixture.success(&[
                "--server",
                "on",
                "--listen",
                &format!("127.0.0.1:{}", available_port()),
            ]);
        }
        for global in [None, Some("whitespace")] {
            if let Some(tokenizer) = global {
                fixture.success(&["--config", "fts", "set", "--fts-tokenizer", tokenizer]);
            }
            for (option, value, filters) in [
                ("--fts-filter", "", json!([])),
                ("--fts-extra-params", "{}", json!(["lowercase"])),
            ] {
                let workspace = TempDir::new().expect("new workspace");
                fixture.success(&[
                    "--index",
                    workspace.path().to_str().expect("workspace path"),
                    "--mode",
                    mode,
                    "--embedding",
                    "local/potion-code-16m-v2",
                    option,
                    value,
                ]);
                let manifest: serde_json::Value = serde_json::from_slice(
                    &fs::read(workspace.path().join(".zvec-grep/manifest.json")).expect("manifest"),
                )
                .expect("JSON");
                assert_eq!(
                    manifest["index"]["descriptor"]["fts"],
                    json!({"tokenizer": global.unwrap_or("standard"), "filters": filters, "extraParams": {}}),
                    "{mode} {option} with global tokenizer {global:?}"
                );
            }
        }
    }
}

#[test]
fn version_mismatch_rebuild_uses_current_fts_defaults_in_direct_and_server_modes() {
    for mode in ["direct", "server"] {
        let fixture = Fixture::new();
        let _cleanup = ServerCleanup(&fixture);
        if mode == "server" {
            fixture.success(&[
                "--server",
                "on",
                "--listen",
                &format!("127.0.0.1:{}", available_port()),
            ]);
        }
        fixture.success(&[
            "--index",
            "--mode",
            mode,
            "--embedding",
            "local/potion-code-16m-v2",
            "--fts-tokenizer",
            "jieba",
        ]);
        let path = fixture.root.path().join(".zvec-grep/manifest.json");
        let read_manifest = || -> serde_json::Value {
            serde_json::from_slice(&fs::read(&path).expect("manifest")).expect("JSON")
        };
        let mut previous = read_manifest();
        assert_eq!(previous["index"]["descriptor"]["fts"]["tokenizer"], "jieba");
        previous["indexVersion"] = json!(2);
        fs::write(&path, previous.to_string()).expect("previous version");

        fixture.success(&["--config", "fts", "set", "--fts-lang", "en"]);
        let refresh = fixture.run(&["--index", "--mode", mode]);
        assert!(!refresh.status.success());
        assert!(String::from_utf8_lossy(&refresh.stderr).contains("--rebuild"));
        fixture.success(&["--index", "--rebuild", "--mode", mode]);
        let rebuilt = read_manifest();
        assert_eq!(rebuilt["indexVersion"], 3);
        assert_ne!(rebuilt["storageGeneration"], previous["storageGeneration"]);
        assert_eq!(
            rebuilt["index"]["descriptor"]["fts"],
            json!({"tokenizer": "standard", "filters": ["lowercase", "stemmer"], "extraParams": {"stemmer_lang": "english"}})
        );
    }
}

#[test]
fn fts_jieba_dictionary_paths_must_be_absolute_before_saving_or_indexing() {
    let fixture = Fixture::new();
    let dictionary = fixture.root.path().join("user.dict");
    fs::write(&dictionary, "自定义词 10 n\n").expect("valid dictionary");
    let absolute = dictionary.display().to_string();
    for delimiter in [";", "|"] {
        let params = json!({"user_dict_path": format!("{absolute}{delimiter}{absolute}")});
        fixture.success(&[
            "--config",
            "fts",
            "set",
            "--fts-lang",
            "zh",
            "--fts-extra-params",
            &params.to_string(),
        ]);
    }
    let defaults = fixture.user.path().join(".zvec-grep/fts.json");
    let saved = fs::read(&defaults).expect("absolute dictionary defaults");
    let _cleanup = ServerCleanup(&fixture);
    fixture.success(&[
        "--server",
        "on",
        "--listen",
        &format!("127.0.0.1:{}", available_port()),
    ]);
    for (key, value) in [
        ("jieba_dict_dir", "dict".to_owned()),
        ("user_dict_path", "user.dict".to_owned()),
        ("user_dict_path", format!("{absolute};user.dict")),
        ("user_dict_path", format!("{absolute}|user.dict")),
    ] {
        let params = json!({(key): value}).to_string();
        for args in [
            ["--config", "fts", "set"],
            ["--index", "--mode", "direct"],
            ["--index", "--mode", "server"],
        ] {
            let output = fixture
                .command(&args)
                .args(["--fts-lang", "zh", "--fts-extra-params", &params])
                .output()
                .expect("run CLI");
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{args:?}");
            assert!(
                error.contains(key) && error.contains("absolute path"),
                "{error}"
            );
        }
    }
    assert_eq!(fs::read(defaults).expect("preserved defaults"), saved);
    assert!(
        !fixture
            .root
            .path()
            .join(".zvec-grep/manifest.json")
            .exists()
    );
}

#[test]
fn fts_global_configuration_replaces_lists_and_parameter_objects() {
    let fixture = Fixture::new();
    fixture.success(&[
        "--config",
        "fts",
        "set",
        "--fts-tokenizer",
        "standard",
        "--fts-filter",
        "lowercase,stemmer",
        "--fts-extra-params",
        r#"{"stemmer_lang":"russian","max_token_length":100}"#,
    ]);
    let path = fixture.user.path().join(".zvec-grep/fts.json");
    let read = || -> serde_json::Value {
        serde_json::from_slice(&fs::read(&path).expect("config")).expect("JSON")
    };
    fixture.success(&[
        "--config",
        "fts",
        "set",
        "--fts-extra-params",
        r#"{"stemmer_lang":"en","extension":{"values":[1,2]}}"#,
    ]);
    assert_eq!(
        read()["extraParams"],
        json!({"stemmer_lang": "en", "extension": {"values": [1, 2]}})
    );
    fixture.success(&[
        "--config",
        "fts",
        "set",
        "--fts-filter",
        "",
        "--fts-extra-params",
        "{}",
    ]);
    let expected = json!({"tokenizer": "standard", "filters": [], "extraParams": {}});
    assert_eq!(read(), expected);
    for args in [
        vec!["--config", "fts", "set"],
        vec!["--config", "fts", "set", "--fts-filter", "unknown"],
        vec!["--config", "fts", "set", "--fts-extra-params", "[]"],
        vec![
            "--config",
            "fts",
            "set",
            "--fts-extra-params",
            r#"{"max_token_length":0}"#,
        ],
    ] {
        assert!(!fixture.run(&args).status.success(), "{args:?}");
        assert_eq!(
            read(),
            expected,
            "invalid update must not overwrite defaults"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn fts_workspace_settings_have_the_same_lifecycle_in_direct_and_server_modes() {
    for mode in ["direct", "server"] {
        let fixture = Fixture::new();
        let _cleanup = ServerCleanup(&fixture);
        if mode == "server" {
            fixture.success(&[
                "--server",
                "on",
                "--listen",
                &format!("127.0.0.1:{}", available_port()),
            ]);
        }
        fixture.success(&[
            "--config",
            "fts",
            "set",
            "--fts-tokenizer",
            "standard",
            "--fts-filter",
            "lowercase,stemmer",
            "--fts-extra-params",
            r#"{"stemmer_lang":"russian"}"#,
        ]);
        let manifest_path = fixture.root.path().join(".zvec-grep/manifest.json");
        let manifest = || -> serde_json::Value {
            serde_json::from_slice(&fs::read(&manifest_path).expect("manifest")).expect("JSON")
        };
        fixture.success(&[
            "--index",
            "--mode",
            mode,
            "--embedding",
            "local/potion-code-16m-v2",
        ]);
        let initial = manifest();
        let expected = json!({"tokenizer": "standard", "filters": ["lowercase", "stemmer"], "extraParams": {"stemmer_lang": "russian"}});
        assert_eq!(initial["index"]["descriptor"]["fts"], expected);
        let status = fixture.success(&["--status", "--mode", mode]);
        let status = String::from_utf8_lossy(&status.stdout);
        assert!(status.contains("tokenizer=standard"), "{status}");
        assert!(status.contains("stemmer_lang"), "{status}");

        // A running daemon reads updated global defaults for new workspaces,
        // while both refresh and rebuild preserve an existing workspace's analysis.
        fixture.success(&[
            "--config",
            "fts",
            "set",
            "--fts-tokenizer",
            "whitespace",
            "--fts-filter",
            "",
            "--fts-extra-params",
            "{}",
        ]);
        fixture.success(&["--index", "--mode", mode]);
        assert_eq!(manifest()["index"]["descriptor"]["fts"], expected);
        assert_eq!(
            manifest()["storageGeneration"],
            initial["storageGeneration"]
        );
        fixture.success(&["--index", "--mode", mode, "--rebuild"]);
        assert_eq!(manifest()["index"]["descriptor"]["fts"], expected);
        assert_ne!(
            manifest()["storageGeneration"],
            initial["storageGeneration"]
        );

        let saved = fs::read(&manifest_path).expect("manifest bytes");
        let invalid = fixture.run(&[
            "--index",
            "--mode",
            mode,
            "--rebuild",
            "--fts-tokenizer",
            "unknown-tokenizer",
        ]);
        assert!(!invalid.status.success());
        assert!(String::from_utf8_lossy(&invalid.stderr).contains("unknown-tokenizer"));
        assert_eq!(fs::read(&manifest_path).expect("preserved manifest"), saved);
        let rejected = fixture.run(&[
            "--index",
            "--mode",
            mode,
            "--fts-tokenizer",
            "whitespace",
            "--fts-filter",
            "",
            "--fts-extra-params",
            "{}",
        ]);
        assert!(!rejected.status.success());
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("rebuild"));
        assert_eq!(fs::read(&manifest_path).expect("unchanged manifest"), saved);

        fixture.success(&[
            "--index",
            "--mode",
            mode,
            "--rebuild",
            "--fts-tokenizer",
            "whitespace",
            "--fts-filter",
            "",
            "--fts-extra-params",
            "{}",
        ]);
        assert_eq!(
            manifest()["index"]["descriptor"]["fts"],
            json!({"tokenizer":"whitespace","filters":[],"extraParams":{}})
        );

        let other = fixture.root.path().join("other");
        fs::create_dir(&other).expect("independent workspace");
        let other_path = other.to_str().expect("workspace path");
        fixture.success(&[
            "--index",
            other_path,
            "--mode",
            mode,
            "--embedding",
            "local/potion-code-16m-v2",
        ]);
        let read_other = || -> serde_json::Value {
            serde_json::from_slice(
                &fs::read(other.join(".zvec-grep/manifest.json")).expect("other manifest"),
            )
            .expect("JSON")
        };
        assert_eq!(
            read_other()["index"]["descriptor"]["fts"]["tokenizer"],
            "whitespace"
        );
        fixture.success(&[
            "--index",
            other_path,
            "--mode",
            mode,
            "--rebuild",
            "--fts-tokenizer",
            "ngram",
            "--fts-extra-params",
            r#"{"ngram_min":2,"ngram_max":3}"#,
        ]);
        assert_eq!(
            read_other()["index"]["descriptor"]["fts"]["tokenizer"],
            "ngram"
        );
        assert_eq!(
            manifest()["index"]["descriptor"]["fts"]["tokenizer"],
            "whitespace"
        );
    }
}

impl Drop for ServerCleanup<'_> {
    fn drop(&mut self) {
        let _ = self.0.run(&["--server", "off"]);
    }
}

fn available_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("available listen port")
        .local_addr()
        .expect("listen address")
        .port()
}

#[test]
fn client_mode_uses_cli_then_environment_then_global_config() {
    let fixture = Fixture::new();
    fixture.write_config(&json!({"version": 1, "client": {"mode": "server"}}));

    let configured = fixture.run(&["--status"]);
    assert!(
        !configured.status.success(),
        "global server mode should require a running daemon: {}",
        String::from_utf8_lossy(&configured.stdout)
    );
    assert!(String::from_utf8_lossy(&configured.stderr).contains("resident daemon is not ready"));
    fixture.success(&["--status", "--mode", "direct"]);
    fixture.success(&["--status", "--mode", "auto"]);

    let empty_environment = fixture
        .command(&["--status"])
        .env("ZVEC_GREP_MODE", "")
        .output()
        .expect("empty environment mode");
    assert!(
        !empty_environment.status.success(),
        "empty environment mode should defer to global server mode"
    );
    assert!(
        String::from_utf8_lossy(&empty_environment.stderr).contains("resident daemon is not ready")
    );

    let invalid_environment = fixture
        .command(&["--status"])
        .env("ZVEC_GREP_MODE", "invalid")
        .output()
        .expect("invalid environment mode");
    assert!(!invalid_environment.status.success());
    assert!(
        String::from_utf8_lossy(&invalid_environment.stderr)
            .contains("ZVEC_GREP_MODE must be direct, server, or auto")
    );
    let explicit_over_invalid_environment = fixture
        .command(&["--status", "--mode", "direct"])
        .env("ZVEC_GREP_MODE", "invalid")
        .output()
        .expect("explicit mode over invalid environment");
    assert!(
        explicit_over_invalid_environment.status.success(),
        "{}",
        String::from_utf8_lossy(&explicit_over_invalid_environment.stderr)
    );

    let environment = fixture
        .command(&["--status"])
        .env("ZVEC_GREP_MODE", "direct")
        .output()
        .expect("environment mode");
    assert!(
        environment.status.success(),
        "{}",
        String::from_utf8_lossy(&environment.stderr)
    );

    fixture.write_config(&json!({"version": 1, "client": {"mode": "direct"}}));
    let environment = fixture
        .command(&["--status"])
        .env("ZVEC_GREP_MODE", "server")
        .output()
        .expect("environment mode");
    assert!(!environment.status.success());
    assert!(String::from_utf8_lossy(&environment.stderr).contains("resident daemon is not ready"));
    let explicit = fixture
        .command(&["--status", "--mode", "direct"])
        .env("ZVEC_GREP_MODE", "server")
        .output()
        .expect("explicit mode");
    assert!(
        explicit.status.success(),
        "{}",
        String::from_utf8_lossy(&explicit.stderr)
    );
}

#[test]
fn force_direct_uses_resolved_environment_mode() {
    let fixture = Fixture::new();
    fixture.write_config(&json!({"version": 1, "client": {"mode": "server"}}));

    let direct = fixture
        .command(&["--force-direct", "--json", "needle"])
        .env("ZVEC_GREP_MODE", "direct")
        .output()
        .expect("environment direct mode");
    assert!(!direct.status.success());
    assert!(
        String::from_utf8_lossy(&direct.stderr).contains("--json is not supported"),
        "stderr:\n{}",
        String::from_utf8_lossy(&direct.stderr)
    );

    let server = fixture
        .command(&["--force-direct", "--json", "needle"])
        .env("ZVEC_GREP_MODE", "server")
        .output()
        .expect("environment server mode");
    assert!(!server.status.success());
    assert!(
        String::from_utf8_lossy(&server.stderr).contains("--force-direct requires --mode direct"),
        "stderr:\n{}",
        String::from_utf8_lossy(&server.stderr)
    );
}

#[test]
fn force_direct_uses_resolved_global_mode() {
    let fixture = Fixture::new();
    fixture.write_config(&json!({"version": 1, "client": {"mode": "direct"}}));

    let direct = fixture.run(&["--force-direct", "--json", "needle"]);
    assert!(!direct.status.success());
    assert!(
        String::from_utf8_lossy(&direct.stderr).contains("--json is not supported"),
        "stderr:\n{}",
        String::from_utf8_lossy(&direct.stderr)
    );

    fixture.write_config(&json!({"version": 1, "client": {"mode": "server"}}));
    let server = fixture.run(&["--force-direct", "--json", "needle"]);
    assert!(!server.status.success());
    assert!(
        String::from_utf8_lossy(&server.stderr).contains("--force-direct requires --mode direct"),
        "stderr:\n{}",
        String::from_utf8_lossy(&server.stderr)
    );
}

#[test]
fn server_on_uses_global_listen_address_unless_overridden() {
    let fixture = Fixture::new();
    let _cleanup = ServerCleanup(&fixture);
    let configured_port = available_port();
    let mut explicit_port = available_port();
    while explicit_port == configured_port {
        explicit_port = available_port();
    }
    fixture.write_config(&json!({
        "version": 1,
        "server": {"host": "localhost", "port": configured_port}
    }));

    let configured = fixture.success(&["--server", "on"]);
    assert!(
        String::from_utf8_lossy(&configured.stdout)
            .contains(&format!("URL: http://127.0.0.1:{configured_port}/mcp")),
        "{}",
        String::from_utf8_lossy(&configured.stdout)
    );
    fixture.success(&["--server", "off"]);

    fixture.write_config(&json!({
        "version": 1,
        "server": {"host": "0.0.0.0", "port": configured_port}
    }));
    let invalid_listen = fixture.run(&["--server", "on"]);
    assert!(!invalid_listen.status.success());
    assert!(
        String::from_utf8_lossy(&invalid_listen.stderr).contains("must be loopback"),
        "{}",
        String::from_utf8_lossy(&invalid_listen.stderr)
    );

    let explicit_listen = format!("127.0.0.1:{explicit_port}");
    let explicit = fixture.success(&["--server", "on", "--listen", &explicit_listen]);
    assert!(
        String::from_utf8_lossy(&explicit.stdout)
            .contains(&format!("URL: http://127.0.0.1:{explicit_port}/mcp")),
        "{}",
        String::from_utf8_lossy(&explicit.stdout)
    );
}

#[test]
fn server_on_uses_bracketed_global_ipv6_host_when_available() {
    let Ok(listener) = TcpListener::bind("[::1]:0") else {
        return;
    };
    let port = listener.local_addr().expect("IPv6 listen address").port();
    drop(listener);

    let fixture = Fixture::new();
    let _cleanup = ServerCleanup(&fixture);
    fixture.write_config(&json!({
        "version": 1,
        "server": {"host": "[::1]", "port": port}
    }));
    let started = fixture.success(&["--server", "on"]);
    assert!(
        String::from_utf8_lossy(&started.stdout).contains(&format!("URL: http://[::1]:{port}/mcp")),
        "{}",
        String::from_utf8_lossy(&started.stdout)
    );
}

#[test]
fn config_merges_settings_and_index_consumes_model_defaults() {
    let fixture = Fixture::new();
    let output = fixture.success(&[
        "--config",
        "provider",
        "set",
        "qwen",
        "--api-key",
        "test-secret",
    ]);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("test-secret"));
    fixture.success(&[
        "--config",
        "model",
        "set",
        "local/potion-code-16m-v2",
        "--device",
        "cpu",
        "--default",
    ]);
    fixture.success(&[
        "--config",
        "model",
        "set",
        "qwen/text-embedding-v4",
        "--endpoint",
        "https://example.test/embeddings",
    ]);
    let config_path = fixture.user.path().join(".zvec-grep/config.json");
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(&config_path).expect("config")).expect("JSON");
    assert_eq!(config["providers"]["qwen"]["apiKey"], "test-secret");
    assert_eq!(
        config["models"]["local/potion-code-16m-v2"]["device"],
        "cpu"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(config_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let cache = fixture.user.path().join("index-models");
    fixture.success(&[
        "--index",
        "--mode",
        "direct",
        "--model-cache",
        cache.to_str().expect("cache path"),
    ]);
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(fixture.root.path().join(".zvec-grep/manifest.json")).expect("manifest"),
    )
    .expect("JSON");
    assert_eq!(
        manifest["index"]["descriptor"]["defaultEmbeddingModel"]["model"]["name"],
        "potion-code-16m-v2"
    );
    let runtime = &manifest["index"]["descriptor"]["embeddingConfigs"]["local/potion-code-16m-v2"];
    assert!(runtime.get("device").is_none());
    assert!(runtime.get("cacheDir").is_none());
    assert_eq!(manifest["modelCacheDir"], json!(cache));
    assert!(
        !fixture
            .root
            .path()
            .join(".zvec-grep/credentials.key")
            .exists()
    );
    let status = fixture.success(&["--status", "--mode", "direct"]);
    assert!(
        String::from_utf8_lossy(&status.stdout)
            .contains("  FTS         tokenizer=standard filters=lowercase")
    );
}

#[test]
fn invalid_config_commands_leave_no_config_file() {
    let fixture = Fixture::new();
    for args in [
        vec![
            "--config",
            "provider",
            "set",
            "local",
            "--api-key",
            "test-key",
        ],
        vec![
            "--config",
            "model",
            "set",
            "local/potion-code-16m-v2",
            "--endpoint",
            "https://example.test",
        ],
        vec![
            "--config",
            "model",
            "set",
            "qwen/text-embedding-v4",
            "--device",
            "cpu",
        ],
        vec!["--config", "model", "set", "qwen/text-embedding-v4"],
    ] {
        assert!(!fixture.run(&args).status.success());
    }
    assert!(!fixture.user.path().join(".zvec-grep/config.json").exists());
}

#[test]
fn binary_consumes_color_and_debug_options() {
    let fixture = Fixture::new();
    fs::write(fixture.root.path().join("sample.txt"), "needle\n").expect("source");
    let output = fixture.success(&[
        "--rg",
        "--color",
        "always",
        "--debug",
        "-H",
        "needle",
        "sample.txt",
    ]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("Context"));
    assert!(stdout.contains("sample.txt"));
    assert!(stdout.contains("\x1b[31mneedle\x1b[0m"), "{stdout:?}");
    assert!(stdout.contains("\x1b["));
    assert!(String::from_utf8_lossy(&output.stderr).contains("DEBUG"));
    let output = fixture.success(&["--rg", "--color", "never", "-H", "needle", "sample.txt"]);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "sample.txt:needle\n"
    );
    let removed = fixture.run(&["--rg", "--human", "needle"]);
    assert!(!removed.status.success());
    assert!(String::from_utf8_lossy(&removed.stderr).contains("--human"));
}

#[test]
fn explicit_remote_credentials_and_consent_reach_index_execution() {
    let model = "qwen/text-embedding-v4";
    let original = "https://example.test/embeddings";
    let updated = "https://example.test/updated";
    for mode in ["direct", "server"] {
        let fixture = Fixture::new();
        let _cleanup = ServerCleanup(&fixture);
        if mode == "server" {
            fixture.success(&[
                "--server",
                "on",
                "--listen",
                &format!("127.0.0.1:{}", available_port()),
            ]);
        }
        let args = ["--index", "--mode", mode, "--allow-remote"];
        let index = |flags: &[&str]| fixture.success(&[args.as_slice(), flags].concat());
        let manifest_path = fixture.root.path().join(".zvec-grep/manifest.json");
        let read_manifest = || -> serde_json::Value {
            serde_json::from_slice(&fs::read(&manifest_path).expect("manifest")).expect("JSON")
        };
        index(&[
            "--embedding",
            model,
            "--api-key",
            "test-key",
            "--endpoint",
            original,
        ]);
        let initial = read_manifest();
        let saved = &initial["index"]["descriptor"]["embeddingConfigs"][model];
        assert_eq!(saved["endpoint"], original);
        let credentials = &saved["apiKey"];
        assert!(credentials["nonce"].is_string());
        assert!(credentials["ciphertext"].is_string());
        assert!(!initial.to_string().contains("test-key"));
        assert_eq!(
            fs::read(fixture.root.path().join(".zvec-grep/credentials.key"))
                .expect("workspace key")
                .len(),
            32
        );

        index(&["--endpoint", original]);
        let before = read_manifest();
        assert_eq!(
            &before["index"]["descriptor"]["embeddingConfigs"][model],
            saved
        );

        // Consent to send content does not authorize forwarding the saved key.
        for invocation in [args.as_slice(), &args[..3]] {
            let denied = fixture.run(&[invocation, &["--endpoint", updated]].concat());
            let error = String::from_utf8_lossy(&denied.stderr);
            assert!(!denied.status.success(), "{mode}");
            assert!(error.contains("different endpoint"), "{mode}: {error}");
            assert_eq!(read_manifest(), before, "{mode}");
        }

        index(&["--endpoint", updated, "--api-key", "replacement-key"]);
        let rotated = read_manifest();
        let runtimes = &rotated["index"]["descriptor"]["embeddingConfigs"];
        assert_eq!(runtimes[model]["endpoint"], updated);
        let replacement = &runtimes[model]["apiKey"];
        assert!(replacement["nonce"].is_string());
        assert!(replacement["ciphertext"].is_string());
        assert_ne!(replacement["ciphertext"], credentials["ciphertext"]);
        assert!(!rotated.to_string().contains("replacement-key"));

        fs::write(fixture.root.path().join("empty.txt"), "")
            .expect("trigger refresh without embedding");
        let query = fixture.run(&[
            "--mode",
            mode,
            "--fts",
            "needle",
            "--refresh",
            "wait",
            "--allow-remote",
            "--api-key",
            "temporary-key",
            "--endpoint",
            "https://temporary.test/embeddings",
        ]);
        assert!(
            matches!(query.status.code(), Some(0 | 1)),
            "{}",
            String::from_utf8_lossy(&query.stderr)
        );
        let after = read_manifest();
        assert_eq!(&after["index"]["descriptor"]["embeddingConfigs"], runtimes);
        assert!(!after.to_string().contains("temporary-key"));
    }
}

#[test]
fn inherited_api_keys_only_go_to_the_configured_model_endpoint() {
    for source in [
        "global",
        "ZVEC_GREP_API_KEY",
        "DASHSCOPE_API_KEY",
        "QWEN_API_KEY",
    ] {
        let fixture = Fixture::new();
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback");
        listener.set_nonblocking(true).expect("nonblocking");
        let address = listener.local_addr().expect("local address");
        let mut config = json!({"version":1, "models": {
            "qwen/text-embedding-v4": {"endpoint":format!("http://{address}/v1")}
        }});
        if source == "global" {
            config["providers"] = json!({"qwen":{"apiKey":"test-credential"}});
        }
        fixture.write_config(&config);
        fs::write(fixture.root.path().join("text.md"), "sample").expect("input");
        let mut command = fixture.command(&[
            "--index",
            "--mode",
            "direct",
            "--embedding",
            "qwen/text-embedding-v4",
            "--endpoint",
            &format!("http://{address}/other"),
            "--allow-remote",
        ]);
        command
            .env_remove("DASHSCOPE_API_KEY")
            .env_remove("QWEN_API_KEY");
        if source != "global" {
            command.env(source, "test-credential");
        }
        let output = command.output().expect("try unconfigured destination");
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("requires an API key for this endpoint"),
            "{error}"
        );
        assert!(!error.contains("test-credential"));
        assert_eq!(
            listener.accept().expect_err("no connection").kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

#[test]
fn environment_and_global_api_keys_are_not_copied_into_the_workspace() {
    for environment in [false, true] {
        let fixture = Fixture::new();
        if !environment {
            fixture.write_config(&json!({
                "version": 1,
                "providers": {"qwen": {"apiKey": "global-secret"}},
                "models": {"qwen/text-embedding-v4": {"endpoint":"https://example.test/embeddings"}}
            }));
        }
        let mut command = fixture.command(&[
            "--index",
            "--mode",
            "direct",
            "--embedding",
            "qwen/text-embedding-v4",
            "--endpoint",
            "https://example.test/embeddings",
            "--allow-remote",
        ]);
        if environment {
            command
                .env("ZVEC_GREP_API_KEY", "environment-secret")
                .env("ZVEC_GREP_ENDPOINT", "https://example.test/embeddings");
        }
        let output = command.output().expect("index empty workspace");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes =
            fs::read(fixture.root.path().join(".zvec-grep/manifest.json")).expect("manifest");
        let manifest: serde_json::Value = serde_json::from_slice(&bytes).expect("manifest JSON");
        assert!(
            manifest["index"]["descriptor"]["embeddingConfigs"]["qwen/text-embedding-v4"]
                .get("apiKey")
                .is_none()
        );
        assert!(
            !fixture
                .root
                .path()
                .join(".zvec-grep/credentials.key")
                .exists()
        );
    }
}

#[test]
fn explicit_device_overrides_environment_and_saved_preferences_do_not() {
    let fixture = Fixture::new();
    fixture.write_config(&json!({
        "version": 1,
        "defaults": {"embedding": "local/potion-code-16m-v2"},
        "models": {"local/potion-code-16m-v2": {"device": "cpu"}}
    }));
    let invalid = fixture
        .command(&["--index", "--mode", "direct"])
        .env("ZVEC_GREP_DEVICE", "invalid")
        .output()
        .expect("environment device");
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Invalid ZVEC_GREP_DEVICE"));
    assert!(
        !fixture
            .root
            .path()
            .join(".zvec-grep/manifest.json")
            .exists()
    );
    let explicit = fixture
        .command(&["--index", "--mode", "direct", "--device", "cpu"])
        .env("ZVEC_GREP_DEVICE", "invalid")
        .output()
        .expect("explicit device");
    assert!(
        explicit.status.success(),
        "{}",
        String::from_utf8_lossy(&explicit.stderr)
    );
    let invalid = fixture
        .command(&["--index", "--mode", "direct"])
        .env("ZVEC_GREP_DEVICE", "invalid")
        .output()
        .expect("environment takes precedence over saved device");
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Invalid ZVEC_GREP_DEVICE"));
}

#[test]
fn local_model_preferences_save_only_explicit_index_options() {
    let fixture = Fixture::new();
    fixture.write_config(&json!({
        "version": 1,
        "defaults": {
            "embedding": "local/potion-code-16m-v2",
            "modelCacheDir": fixture.user.path().join("global-models")
        },
        "models": {"local/potion-code-16m-v2": {"device": "cpu"}}
    }));
    let manifest = || -> serde_json::Value {
        serde_json::from_slice(
            &fs::read(fixture.root.path().join(".zvec-grep/manifest.json")).expect("manifest"),
        )
        .expect("manifest JSON")
    };
    fixture.success(&["--index", "--mode", "direct"]);
    let original = manifest();
    assert!(original.get("modelCacheDir").is_none());
    assert_eq!(
        original["index"]["descriptor"]["embeddingConfigs"]["local/potion-code-16m-v2"],
        json!({})
    );
    let saved_cache = fixture.user.path().join("saved-models");
    fixture.success(&[
        "--index",
        "--mode",
        "direct",
        "--device",
        "cpu",
        "--model-cache",
        saved_cache.to_str().expect("cache path"),
    ]);
    let saved = manifest();
    assert_eq!(
        saved["index"]["descriptor"]["embeddingConfigs"]["local/potion-code-16m-v2"],
        json!({"device": "cpu"})
    );
    assert_eq!(saved["modelCacheDir"], json!(saved_cache));
    let inherited = fixture
        .command(&["--index", "--mode", "direct"])
        .env("ZVEC_GREP_DEVICE", "auto")
        .env(
            "ZVEC_GREP_MODEL_CACHE",
            fixture.user.path().join("environment-models"),
        )
        .output()
        .expect("temporary environment preferences");
    assert!(
        inherited.status.success(),
        "{}",
        String::from_utf8_lossy(&inherited.stderr)
    );
    let inherited = manifest();
    assert_eq!(
        inherited["index"]["descriptor"]["embeddingConfigs"],
        saved["index"]["descriptor"]["embeddingConfigs"]
    );
    assert_eq!(inherited["modelCacheDir"], saved["modelCacheDir"]);

    fixture.success(&["--index", "--mode", "direct", "--device", "auto"]);
    let omitted = manifest();
    assert_eq!(
        omitted["index"]["descriptor"]["embeddingConfigs"]["local/potion-code-16m-v2"],
        json!({"device": "auto"})
    );
    assert_eq!(omitted["modelCacheDir"], saved["modelCacheDir"]);
    let replacement_cache = fixture.user.path().join("replacement-models");
    fixture.success(&[
        "--index",
        "--mode",
        "direct",
        "--model-cache",
        replacement_cache.to_str().expect("replacement cache path"),
    ]);
    let updated = manifest();
    assert_eq!(
        updated["index"]["descriptor"]["embeddingConfigs"]["local/potion-code-16m-v2"],
        json!({"device": "auto"})
    );
    assert_eq!(updated["modelCacheDir"], json!(replacement_cache));
    assert_eq!(updated["storageGeneration"], original["storageGeneration"]);
}
