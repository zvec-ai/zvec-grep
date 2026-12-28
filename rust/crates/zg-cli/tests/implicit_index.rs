use std::{
    fs,
    io::Read,
    net::TcpListener,
    process::{Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::json;
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Child,
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "support/terminal.rs"]
mod terminal;

#[path = "implicit_index/embedding_policy.rs"]
mod embedding_policy;

struct Fixture {
    root: TempDir,
    user: TempDir,
    server_started: bool,
}

fn assert_ready_coverage(output: &str) {
    let coverage = output.lines().next().expect("coverage field");
    assert!(coverage.starts_with("  Coverage    "), "{output}");
    let (progress, counts) = coverage.rsplit_once('%').expect("coverage percentage");
    let (completed, total) = counts
        .trim()
        .strip_suffix(" files")
        .expect("ready coverage has no failure or pending state")
        .split_once(" / ")
        .expect("coverage file counts");
    assert_eq!(completed, total, "{output}");
    assert!(
        progress.ends_with(if total == "0" { "  0" } else { "100" }),
        "{output}"
    );
}

impl Fixture {
    fn new() -> Self {
        Self {
            root: TempDir::new().expect("empty workspace"),
            user: TempDir::new().expect("isolated user home"),
            server_started: false,
        }
    }

    fn start_server(&mut self) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("available port");
        let address = listener.local_addr().expect("address").to_string();
        drop(listener);
        self.server_started = true;
        self.success(&["--server", "on", "--listen", &address]);
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_with_executable(env!("CARGO_BIN_EXE_zg"), args)
    }

    fn command_with_executable(
        &self,
        executable: impl AsRef<std::ffi::OsStr>,
        args: &[&str],
    ) -> Command {
        let mut command = Command::new(executable);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("ZVEC_GREP_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(self.root.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("ZVEC_GREP_HOME", self.user.path().join("runtime"))
            .env("ZVEC_GREP_MODEL_CACHE", self.user.path().join("models"))
            .env_remove("DASHSCOPE_API_KEY")
            .env_remove("QWEN_API_KEY")
            .args(args);
        command
    }

    fn success(&self, args: &[&str]) -> Output {
        success(self.command(args).output().expect("run CLI"))
    }

    fn assert_model(&self, mode: &str, reference: &str) {
        let output = self.status_after_index(mode);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_ready_coverage(&stdout);
        assert!(
            stdout.contains(&format!("  Text\n    Embedding   {reference}")),
            "{stdout}"
        );
    }

    fn assert_index_types(&self, mode: &str, expected: &str) {
        let output = self.status_after_index(mode);
        let status = String::from_utf8_lossy(&output.stdout);
        assert!(
            status.lines().any(|line| line
                .trim_start()
                .strip_prefix("Index types")
                .is_some_and(|value| value.trim() == expected)),
            "{status}"
        );
    }

    fn status_after_index(&self, mode: &str) -> Output {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let output = self
                .command(&[
                    "--status",
                    "--mode",
                    mode,
                    "--check-ready",
                    "--color",
                    "never",
                ])
                .output()
                .expect("workspace status");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            // As in server_lifecycle, watcher jobs can invalidate a status scan.
            // Retry only this server state; other errors and assertions stay strict.
            let unknown = mode == "server"
                && output.status.code() == Some(1)
                && stdout.lines().next() == Some("  Coverage    Unavailable (status unknown)")
                && stderr.trim() == "Error: workspace index is not ready";
            if !unknown {
                return success(output);
            }
            assert!(
                Instant::now() < deadline,
                "server status remained unknown after indexing\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.server_started {
            let _ = self.command(&["--server", "off"]).output();
        }
    }
}

fn success(output: Output) -> Output {
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn graph_only_index_in_direct_mode() {
    check_graph_only_index("direct");
}

#[test]
fn graph_only_index_in_server_mode() {
    check_graph_only_index("server");
}

fn check_graph_only_index(mode: &str) {
    let mut fixture = Fixture::new();
    let caller = fixture.root.path().join("Caller.java");
    fs::write(
        &caller,
        "class Caller {\n  void run() {\n    Target.harvest();\n  }\n}\n",
    )
    .expect("caller");
    fs::write(
        fixture.root.path().join("Target.java"),
        "class Target {\n  static void harvest() {}\n}\n",
    )
    .expect("target");
    fs::write(
        fixture.root.path().join("notes.md"),
        "# Unrelated document\n",
    )
    .expect("non-code file");
    if mode == "server" {
        fixture.start_server();
    }
    success(
        fixture
            .command(&["--index", "--index-types", "graph", "--mode", mode])
            .env("ZVEC_GREP_EMBEDDING", "unsupported/model")
            .output()
            .expect("build graph"),
    );
    let index = fixture.root.path().join(".zvec-grep/index");
    let schema: serde_json::Value =
        serde_json::from_slice(&fs::read(index.join("schema.json")).expect("schema"))
            .expect("schema JSON");
    assert_eq!(schema["indexes"], json!([]));
    assert!(index.join("symbols").is_dir());
    assert!(!index.join("text").exists() && !index.join("image").exists());
    for flag in ["--graph", "--graph=true"] {
        fixture.success(&["--index", flag, "--mode", mode]);
        fixture.assert_index_types(mode, "graph");
    }
    for (flag, symbol, target) in [
        ("--callers", "harvest", "Caller::run"),
        ("--callees", "run", "Target::harvest"),
    ] {
        let result = fixture.success(&[flag, symbol, "--mode", mode]);
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(
            stdout.contains(target) && stdout.contains("call at Caller.java:3:"),
            "{stdout}"
        );
    }
    for (flag, message) in [
        ("--fts", "FTS"),
        ("--vector", "vector search"),
        ("--hybrid", "FTS"),
    ] {
        let result = fixture
            .command(&[flag, "harvest", "--refresh", "wait", "--mode", mode])
            .output()
            .expect("query");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains(&format!(
                "Error[ZG.ENGINE.UNSUPPORTED]: {message} is not enabled for this workspace index"
            )),
            "{stderr}"
        );
    }
    fs::write(&caller, "class Caller {\n  void run() {}\n}\n").expect("remove call site");
    fixture.success(&["--index", "--mode", mode]);
    let result = fixture.success(&["--callers", "harvest", "--mode", mode]);
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        stdout.contains("Target::harvest") && !stdout.contains("Caller::run"),
        "{stdout}"
    );
}

#[test]
fn index_type_switching_in_direct_mode() {
    check_index_type_switching("direct");
}

#[test]
fn index_type_switching_in_server_mode() {
    check_index_type_switching("server");
}

fn check_index_type_switching(mode: &str) {
    let mut fixture = Fixture::new();
    if mode == "server" {
        fixture.start_server();
    }
    let index = |flags: &[&str]| {
        let mut args = vec!["--index", "--mode", mode];
        args.extend_from_slice(flags);
        fixture.command(&args).output().expect("run index")
    };
    let reject = |flags: &[&str], message: &str| {
        let output = index(flags);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            stderr.contains("Error[ZG.ENGINE.INVALID_ARGUMENT]"),
            "{stderr}"
        );
        assert!(stderr.contains(message), "{stderr}");
    };

    // The empty workspace exercises profile rebuilds without embedding downloads.
    success(index(&["--embedding", "local/potion-code-16m-v2"]));
    fixture.assert_index_types(mode, "fts,vector");
    reject(
        &["--graph"],
        "graph indexing would change from disabled to enabled",
    );
    success(index(&["--rebuild", "--graph"]));
    fixture.assert_index_types(mode, "fts,vector,graph");
    reject(
        &["--graph=false"],
        "graph indexing would change from enabled to disabled",
    );
    success(index(&["--rebuild", "--graph=false"]));
    fixture.assert_index_types(mode, "fts,vector");
    success(index(&["--rebuild", "--index-types", "graph,vector,fts"]));
    fixture.assert_index_types(mode, "fts,vector,graph");
    reject(
        &["--index-types", "graph"],
        "changing index types requires --rebuild",
    );
    success(index(&["--rebuild", "--index-types", "graph"]));
    success(index(&["--rebuild"]));
    reject(
        &["--rebuild", "--graph=false"],
        "--graph=false would leave no index types",
    );
    fixture.assert_index_types(mode, "graph");
    reject(
        &["--index-types", "fts,vector"],
        "changing index types requires --rebuild",
    );
    success(index(&[
        "--rebuild",
        "--index-types",
        "fts,vector",
        "--embedding",
        "local/potion-code-16m-v2",
    ]));
    success(index(&["--index-types", "fts,vector"]));
    fixture.assert_index_types(mode, "fts,vector");
    let output = fixture
        .command(&["--callers", "harvest", "--mode", mode])
        .output()
        .expect("query graph");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Error[ZG.ENGINE.UNSUPPORTED]: graph support is disabled"),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_index_type_switch_preserves_published_graph() {
    let embedding = GatedEmbedding::start().await;
    for mode in ["direct", "server"] {
        let mut fixture = Fixture::new();
        fs::write(
            fixture.root.path().join("Caller.java"),
            "class Caller { void rejectIndexCaller() { Target.rejectIndexTarget(); } }\n",
        )
        .expect("caller");
        fs::write(
            fixture.root.path().join("Target.java"),
            "class Target { static void rejectIndexTarget() {} }\n",
        )
        .expect("target");
        if mode == "server" {
            fixture.start_server();
        }
        fixture.success(&["--index", "--index-types", "graph", "--mode", mode]);
        let storage = fixture.root.path().join(".zvec-grep");
        let manifest = storage.join("manifest.json");
        let published = fs::read_to_string(&manifest).expect("published graph");
        let before = embedding.authorized_requests.load(Ordering::SeqCst);
        let output = fixture
            .command(&[
                "--index",
                "--rebuild",
                "--index-types",
                "fts,vector",
                "--embedding",
                "qwen/text-embedding-v4",
                "--endpoint",
                &embedding.endpoint,
                "--allow-remote",
                "--api-key",
                "local-test-key",
                "--mode",
                mode,
            ])
            .output()
            .expect("run failing rebuild");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(embedding.authorized_requests.load(Ordering::SeqCst) > before);
        assert_eq!(output.status.code(), Some(1), "{mode}: {stderr}");
        assert_eq!(
            fs::read_to_string(&manifest).expect("active manifest"),
            published,
            "{mode}"
        );
        assert!(
            stderr.contains("Error[ZG.ENGINE.STORAGE_FAILURE]: All 2 files failed while changing index types. The existing index was kept."),
            "{mode}: {stderr}"
        );
        assert!(!storage.join("temp/new").exists(), "{mode}");
        fixture.assert_index_types(mode, "graph");
        let callers = fixture.success(&["--callers", "rejectIndexTarget", "--mode", mode]);
        assert!(String::from_utf8_lossy(&callers.stdout).contains("Caller::rejectIndexCaller"));
    }
}

#[tokio::test]
async fn waiting_graph_only_query_uses_prepared_image() {
    const PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4,
        0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5,
        1, 1, 39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    for mode in ["direct", "server"] {
        let mut fixture = Fixture::new();
        fixture.success(&["--index", "--index-types", "graph", "--mode", "direct"]);
        if mode == "server" {
            fixture.start_server();
        }
        let image = fixture.user.path().join("query.png");
        fs::write(&image, PNG).expect("query image");
        let locks = fixture.root.path().join(".zvec-grep/locks");
        let writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(locks.join("home"))
            .expect("workspace lock");
        writer.try_lock().expect("hold workspace lock");
        let intent = locks.join("write-intent");
        fs::remove_file(&intent).expect("reset admission marker in isolated workspace");
        let mut query = spawn_cli(fixture.command(&[
            "--input",
            image.to_str().expect("image path"),
            "--refresh",
            "wait",
            "--mode",
            mode,
        ]))
        .expect("start waiting image query");
        // This reader creates the intent file after preparing the image and before waiting on home.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !intent.exists() {
            assert!(
                query.try_wait().expect("query status").is_none(),
                "{mode}: query exited before admission"
            );
            assert!(
                tokio::time::Instant::now() < deadline,
                "{mode}: query never reached admission"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        fs::remove_file(image).expect("remove the prepared image");
        drop(writer);
        let output = tokio::time::timeout(Duration::from_secs(15), query.wait_with_output())
            .await
            .expect("query completed")
            .expect("query output");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{mode}: {stderr}");
        assert!(
            stderr.contains("Error[ZG.ENGINE.UNSUPPORTED]: vector search is not enabled for this workspace index"),
            "{mode}: {stderr}"
        );
    }
}

#[test]
fn status_groups_text_settings_and_respects_explicit_color_policy() {
    let fixture = Fixture::new();
    let root = fs::canonicalize(fixture.root.path()).expect("canonical workspace");
    let run = |color: &str, no_color: bool| {
        let mut command = fixture.command(&["--status", "--mode", "direct", "--color", color]);
        command.env("HOME", &root).env("USERPROFILE", &root);
        if no_color {
            command.env("NO_COLOR", "1");
        } else {
            command.env_remove("NO_COLOR");
        }
        let output = success(command.output().expect("workspace status"));
        String::from_utf8(output.stdout).expect("UTF-8 status")
    };

    let plain = run("never", false);
    assert!(
        plain.starts_with("  Coverage    Unavailable (index not configured)\n"),
        "{plain}"
    );
    assert!(plain.ends_with(
        "\n\n  Text\n    Embedding   Not configured\n    FTS         Not configured\n\n  Index dir   .zvec-grep\n"
    ), "{plain}");
    assert!(!plain.contains("\u{1b}["), "{plain}");
    assert!(!plain.contains("Root:"), "{plain}");
    assert!(!plain.contains("Index path:"), "{plain}");
    assert_eq!(
        run("auto", false),
        plain,
        "piped auto output stays uncolored"
    );
    assert_eq!(
        run("auto", true),
        plain,
        "NO_COLOR suppresses automatic color"
    );
    assert_eq!(run("never", true), plain);

    let colored = run("always", true);
    assert!(colored.contains("index not configured"), "{colored:?}");
    assert!(
        colored.contains("\u{1b}[36m.zvec-grep\u{1b}[0m"),
        "{colored:?}"
    );
    assert!(
        colored.contains("\u{1b}[2mIndex dir   \u{1b}[0m"),
        "{colored:?}"
    );
    assert!(
        !fixture.root.path().join(".zvec-grep").exists(),
        "status must not create an index"
    );
}

// macOS filesystems reject non-UTF-8 names before the CLI can observe them.
#[cfg(target_os = "linux")]
#[test]
fn status_debug_preserves_exit_behavior_in_non_utf8_workspace() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let fixture = Fixture::new();
    let root = fixture
        .root
        .path()
        .join(OsString::from_vec(b"workspace-\xff".to_vec()));
    fs::create_dir(&root).expect("non-UTF-8 workspace");
    let root = fs::canonicalize(root).expect("canonical workspace");
    for check_ready in [false, true] {
        let mut args = vec!["--status", "--mode", "direct", "--color", "never"];
        if check_ready {
            args.push("--check-ready");
        }
        let plain = fixture
            .command(&args)
            .current_dir(&root)
            .output()
            .expect("normal status");
        args.push("--debug");
        let debug = fixture
            .command(&args)
            .current_dir(&root)
            .output()
            .expect("debug status");
        let stderr = String::from_utf8(debug.stderr).expect("UTF-8 diagnostics");
        assert_eq!(plain.status.code(), Some(i32::from(check_ready)));
        assert_eq!(debug.status.code(), plain.status.code(), "{stderr}");
        assert_eq!(debug.stdout, plain.stdout);
        let diagnostics = stderr
            .lines()
            .find_map(|line| line.strip_prefix("Status diagnostics: "))
            .expect("status diagnostics");
        let diagnostics: serde_json::Value =
            serde_json::from_str(diagnostics).expect("JSON diagnostics");
        assert_eq!(diagnostics["state"], "uninitialized");
        assert_eq!(diagnostics["info"]["root"], root.to_string_lossy().as_ref());
        assert_eq!(
            diagnostics["info"]["index_path"],
            root.join(".zvec-grep/index").to_string_lossy().as_ref()
        );
        assert_eq!(
            stderr.contains("Error: workspace index is not ready"),
            check_ready,
            "{stderr}"
        );
    }
    assert!(!root.join(".zvec-grep").exists());
}

#[test]
fn status_check_ready_keeps_direct_and_server_exit_semantics() {
    let mut fixture = Fixture::new();
    fixture.start_server();
    let check = |expected_state: Option<&str>, ready: bool| {
        for mode in ["direct", "server"] {
            let output = fixture
                .command(&[
                    "--status",
                    "--mode",
                    mode,
                    "--check-ready",
                    "--color",
                    "never",
                ])
                .output()
                .expect("readiness status");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), ready, "{mode}: {stdout}\n{stderr}");
            let coverage = stdout.lines().next().expect("coverage field");
            assert!(coverage.starts_with("  Coverage    "), "{mode}: {stdout}");
            if let Some(state) = expected_state {
                assert!(
                    coverage.ends_with(&format!("({state})")),
                    "{mode}: {stdout}"
                );
            }
            assert_eq!(
                stderr.contains("workspace index is not ready"),
                !ready,
                "{mode}: {stderr}"
            );
            if ready {
                assert_ready_coverage(&stdout);
                assert!(stdout.contains("0 / 0 files"), "{mode}: {stdout}");
            } else if expected_state == Some("needs update") {
                assert!(coverage.contains("0 / 1 files"), "{mode}: {stdout}");
            } else {
                assert!(coverage.contains("Unavailable"), "{mode}: {stdout}");
            }
        }
    };

    check(Some("index not configured"), false);
    // An empty local index never loads or downloads the embedding model.
    fixture.success(&[
        "--index",
        "--mode",
        "direct",
        "--embedding",
        "local/potion-code-16m-v2",
        "--color",
        "never",
    ]);
    check(None, true);
    fs::write(fixture.root.path().join("added.rs"), "fn added() {}\n").expect("new source file");
    check(Some("needs update"), false);
}

// A single blank page. Only the trailer varies, keeping the xref offsets fixed.
fn protected_pdf(handler: &str) -> String {
    format!(
        "%PDF-1.4\n\
         1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n\
         2 0 obj\n<< /Type /Pages /Count 1 /Kids [3 0 R] >>\nendobj\n\
         3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>\nendobj\n\
         xref\n0 4\n0000000000 65535 f \n0000000009 00000 n \n\
         0000000058 00000 n \n0000000115 00000 n \n\
         trailer\n<< /Size 4 /Root 1 0 R /ID [<00><00>] /Encrypt << {handler} >> >>\n\
         startxref\n186\n%%EOF\n"
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encrypted_pdfs_are_skipped_without_blocking_readiness() {
    let embedding = GatedEmbedding::start().await;
    for mode in ["direct", "server"] {
        let mut fixture = Fixture::new();
        let root = fixture.root.path();
        fs::write(root.join("good.txt"), "searchable orchard").expect("text fixture");
        fs::write(
            root.join("password.pdf"),
            protected_pdf(
                "/Filter /Standard /V 1 /R 2 /P -4 \
                 /U (00000000000000000000000000000000) /O (00000000000000000000000000000000)",
            ),
        )
        .expect("password fixture");
        fs::write(root.join("key.pdf"), protected_pdf("/Filter /Unsupported"))
            .expect("security handler fixture");
        if mode == "server" {
            fixture.start_server();
        }
        let index = || {
            let output = fixture.success(&[
                "--index",
                "--mode",
                mode,
                "--debug",
                "--embedding",
                "qwen/text-embedding-v4",
                "--endpoint",
                &embedding.endpoint,
                "--allow-remote",
                "--api-key",
                "local-test-key",
            ]);
            let stderr = String::from_utf8(output.stderr).expect("index output");
            let diagnostics = stderr
                .lines()
                .find_map(|line| line.strip_prefix("Index diagnostics: "))
                .expect("index diagnostics");
            let result =
                serde_json::from_str::<serde_json::Value>(diagnostics).expect("index JSON");
            (result, stderr)
        };
        let (first, stderr) = index();
        assert_eq!(first["files_failed"], 0, "{mode}: {first}");
        let skips = first["skipped"].as_array().expect("skip samples");
        assert_eq!(skips.len(), 2, "{first}");
        for (path, reason, message) in [
            ("password.pdf", "pdf_password_required", "password required"),
            (
                "key.pdf",
                "pdf_unsupported_security_handler",
                "unsupported security handler",
            ),
        ] {
            assert!(
                stderr.contains(&format!("Warning: {path}: skipped PDF: {message}")),
                "{mode}: {stderr}"
            );
            assert_eq!(first["skipped_counts"][reason], 1, "{first}");
            assert!(skips.iter().any(|file| {
                file["path"].as_str().is_some_and(|p| p.ends_with(path)) && file["reason"] == reason
            }));
        }
        let status = fixture.status_after_index(mode);
        assert_ready_coverage(&String::from_utf8_lossy(&status.stdout));
        let hit = fixture.success(&["--mode", mode, "--fts", "orchard", "--refresh", "off"]);
        assert!(String::from_utf8_lossy(&hit.stdout).contains("good.txt"));
        let (again, stderr) = index();
        assert_eq!(again["files_unchanged"], 3, "{again}");
        assert_eq!(again["skipped"], json!([]), "{again}");
        assert!(!stderr.contains("skipped PDF"), "{mode}: {stderr}");
    }
}

fn with_closed_stdout(mut command: Command) -> Output {
    let (reader, writer) = std::io::pipe().expect("stdout pipe");
    drop(reader);
    command
        .stdout(Stdio::from(writer))
        .output()
        .expect("run with closed stdout")
}

#[test]
fn closed_stdout_preserves_success_and_readiness_errors() {
    let mut fixture = Fixture::new();
    fixture.start_server();
    for args in [
        vec!["--version"],
        vec!["--help"],
        vec!["--server", "status"],
        vec!["--status", "--mode", "direct"],
        vec!["--status", "--mode", "server"],
    ] {
        let output = with_closed_stdout(fixture.command(&args));
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    }
    for mode in ["direct", "server"] {
        let output =
            with_closed_stdout(fixture.command(&["--status", "--mode", mode, "--check-ready"]));
        assert_eq!(output.status.code(), Some(1), "{mode}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "Error: workspace index is not ready\n",
            "{mode}: {output:?}"
        );
    }
    fixture.success(&[
        "--index",
        "--mode",
        "direct",
        "--embedding",
        "local/potion-code-16m-v2",
    ]);
    for mode in ["direct", "server"] {
        for args in [
            vec!["--status", "--mode", mode, "--check-ready"],
            vec!["--fts", "needle", "--mode", mode, "--refresh", "off"],
        ] {
            let output = with_closed_stdout(fixture.command(&args));
            assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
            assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
        }
        // Graph indexing is disabled by default. A closed pipe must not hide
        // this query error; successful relationship output uses a graph-enabled fixture.
        for tool in ["--callers", "--callees"] {
            let output = with_closed_stdout(fixture.command(&[tool, "foo", "--mode", mode]));
            assert_eq!(output.status.code(), Some(1), "{tool} {mode}: {output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("graph support is disabled"),
                "{tool} {mode}: {output:?}"
            );
        }
    }
    fixture.success(&["--server", "off"]);
    fixture.server_started = false;
    let output = with_closed_stdout(fixture.command(&["--server", "status", "--check-ready"]));
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "Error: server is not ready\n"
    );
}

#[test]
fn rg_broken_pipe_during_the_first_file_is_silent() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.path().join("source.txt"),
        format!("needle {}\n", "x".repeat(400)).repeat(10_000),
    )
    .expect("large search fixture");
    let mut child = fixture
        .command(&["--rg", "-H", "needle", "source.txt", "--mode", "direct"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("query producer");
    let mut stdout = child.stdout.take().expect("query stdout");
    let mut prefix = [0; 100];
    stdout.read_exact(&mut prefix).expect("consume first chunk");
    assert!(String::from_utf8_lossy(&prefix).contains("source.txt"));
    drop(stdout);
    let output = child.wait_with_output().expect("query completion");
    // rg 16 only records a match after the file has finished printing.
    // A closed pipe interrupts this file before any result is recorded.
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

struct GatedEmbedding {
    endpoint: String,
    entered: Arc<Semaphore>,
    release: Arc<Semaphore>,
    authorized_requests: Arc<AtomicUsize>,
    server: JoinHandle<()>,
}

impl GatedEmbedding {
    async fn start() -> Self {
        Self::start_with_credential(None).await
    }

    async fn start_with_credential(expected_key: Option<String>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fake embedding listener");
        let endpoint = format!(
            "http://{}/embeddings",
            listener.local_addr().expect("address")
        );
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let authorized_requests = Arc::new(AtomicUsize::new(0));
        let server = tokio::spawn({
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            let authorized_requests = Arc::clone(&authorized_requests);
            async move {
                let mut handlers = JoinSet::new();
                loop {
                    tokio::select! {
                        connection = listener.accept() => {
                            let (stream, _) = connection.expect("embedding connection");
                            let entered = Arc::clone(&entered);
                            let release = Arc::clone(&release);
                            let expected_key = expected_key.clone();
                            let authorized_requests = Arc::clone(&authorized_requests);
                            handlers.spawn(async move {
                                respond_embedding(stream, &entered, &release, expected_key.as_deref(), &authorized_requests).await
                            });
                        }
                        result = handlers.join_next(), if !handlers.is_empty() => {
                            result.expect("embedding handler").expect("embedding task")
                                .expect("embedding response");
                        }
                    }
                }
            }
        });
        Self {
            endpoint,
            entered,
            release,
            authorized_requests,
            server,
        }
    }
}

impl Drop for GatedEmbedding {
    fn drop(&mut self) {
        self.release.close();
        self.server.abort();
    }
}

struct ReleaseIndexGate(Arc<Semaphore>);

impl Drop for ReleaseIndexGate {
    fn drop(&mut self) {
        // Closing also lets any queued background refresh finish during cleanup.
        self.0.close();
    }
}

async fn respond_embedding(
    mut stream: TcpStream,
    entered: &Semaphore,
    release: &Semaphore,
    expected_key: Option<&str>,
    authorized_requests: &AtomicUsize,
) -> std::io::Result<()> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    let (body_start, body_length) = loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(end) = bytes.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
            if let Some(expected_key) = expected_key
                && !headers.lines().any(|line| {
                    line == format!("authorization: bearer {expected_key}").to_ascii_lowercase()
                })
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Expected the newly configured provider credential",
                ));
            }
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .expect("content length")
                .trim()
                .parse::<usize>()
                .expect("length");
            break (end + 4, length);
        }
    };
    while bytes.len() < body_start + body_length {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    let request: serde_json::Value =
        serde_json::from_slice(&bytes[body_start..body_start + body_length])?;
    authorized_requests.fetch_add(1, Ordering::SeqCst);
    let inputs = request["input"].as_array().expect("text inputs");
    if inputs
        .iter()
        .any(|input| input.as_str().expect("text").contains("rejectIndex"))
    {
        return stream
            .write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
    }
    if inputs
        .iter()
        .any(|input| input.as_str().expect("text").contains("hold-index"))
    {
        entered.add_permits(1);
        if let Ok(permit) = release.acquire().await {
            permit.forget();
        }
    }
    let dimension =
        usize::try_from(request["dimensions"].as_u64().expect("dimensions")).expect("dimension");
    let mut vector = vec![0.0_f32; dimension];
    vector[0] = 1.0;
    let body = serde_json::to_vec(&json!({
        "data": inputs.iter().enumerate()
            .map(|(index, _)| json!({"index": index, "embedding": vector}))
            .collect::<Vec<_>>()
    }))?;
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&body).await
}

fn spawn_cli(command: Command) -> Result<Child, String> {
    tokio::process::Command::from(command)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn CLI: {error}"))
}

async fn wait_cli(child: &mut Child, limit: Duration) -> Result<Output, String> {
    let mut stdout = child.stdout.take().expect("CLI stdout");
    let mut stderr = child.stderr.take().expect("CLI stderr");
    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = tokio::time::timeout(limit, async {
        tokio::try_join!(
            child.wait(),
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err),
        )
    })
    .await;
    let failure = match result {
        Ok(Ok((status, _, _))) if status.success() => {
            return Ok(Output {
                status,
                stdout: out,
                stderr: err,
            });
        }
        Ok(Ok((status, _, _))) => format!("CLI exited with {status}"),
        result => {
            // Kill and reap before returning a timeout or I/O failure.
            let cleanup = child.kill().await;
            format!("CLI did not finish within {limit:?}: {result:?}; kill/reap: {cleanup:?}")
        }
    };
    Err(format!(
        "{failure}\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err)
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn indexed_cli_queries_do_not_wait_for_incremental_writer() {
    let mut embedding = GatedEmbedding::start().await;
    let mut fixture = Fixture::new();
    // Drop the release guard before Fixture stops the daemon, even on panic.
    let release = ReleaseIndexGate(Arc::clone(&embedding.release));
    fs::write(
        fixture.root.path().join("anchor.txt"),
        "orchard anchor documentation",
    )
    .expect("anchor");
    fs::write(
        fixture.root.path().join("changing.txt"),
        "original documentation",
    )
    .expect("changing source");
    let index_args = |mode| {
        [
            "--index",
            "--mode",
            mode,
            "--embedding",
            "qwen/text-embedding-v4",
            "--endpoint",
            embedding.endpoint.as_str(),
            "--allow-remote",
            "--api-key",
            "local-test-key",
            "--color",
            "never",
        ]
    };
    // Build before starting the daemon so no watcher can race the explicit update.
    let mut initial = spawn_cli(fixture.command(&index_args("direct"))).expect("initial CLI");
    wait_cli(&mut initial, Duration::from_secs(30))
        .await
        .expect("initial index");
    fixture.start_server();
    fs::write(
        fixture.root.path().join("changing.txt"),
        "hold-index vineyard documentation",
    )
    .expect("changed source");
    let mut writer = spawn_cli(fixture.command(&index_args("server"))).expect("incremental CLI");
    let result: Result<(), String> = async {
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                permit = embedding.entered.acquire() => {
                    permit.map_err(|error| error.to_string())?.forget();
                    Ok(())
                }
                status = writer.wait() => Err(format!("index exited before embedding gate: {status:?}")),
            }
        }).await.map_err(|error| format!("index did not reach embedding gate: {error}"))??;
        for mode in ["server", "auto"] {
            for refresh in ["off", "background"] {
                let mut query = spawn_cli(fixture.command(&[
                    "--mode", mode, "--fts", "orchard", "--refresh", refresh,
                    "--allow-remote", "--api-key", "local-test-key", "--color", "never",
                ]))?;
                // The unreleased gate proves nonblocking behavior without timing process startup.
                let output = wait_cli(&mut query, Duration::from_secs(30)).await;
                if writer.try_wait().map_err(|error| error.to_string())?.is_some() {
                    return Err("incremental writer exited while its embedding was gated".into());
                }
                let output = output.map_err(|error| format!(
                    "--mode {mode} --refresh {refresh} blocked while incremental embedding remained gated: {error}"
                ))?;
                let stdout = String::from_utf8_lossy(&output.stdout);
                if !stdout.contains("anchor.txt") {
                    return Err(format!("--mode {mode} --refresh {refresh} did not return anchor.txt: {stdout}"));
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
                if stderr.contains("status:") || stderr.contains("background_refresh:") {
                    return Err(format!("unchecked --mode {mode} --refresh {refresh} reported workspace status: {stderr}"));
                }
            }
        }
        Ok(())
    }.await;

    // Finish cleanup before surfacing the regression assertion.
    drop(release);
    let indexed = wait_cli(&mut writer, Duration::from_secs(30)).await;
    let stopped = fixture.command(&["--server", "off"]).output();
    if stopped.as_ref().is_ok_and(|output| output.status.success()) {
        fixture.server_started = false;
    }
    drop(fixture);
    embedding.server.abort();
    let _ = (&mut embedding.server).await;
    indexed.expect("incremental index completes after gate release");
    success(stopped.expect("stop daemon"));
    result.expect("indexed CLI queries must finish before the writer is released");
}

#[test]
#[cfg(target_os = "macos")]
fn metal_startup_reexec_depends_on_the_query_and_environment() {
    fn image_loads(output: &Output) -> usize {
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .filter(|line| line.ends_with("/libzvec_c_api.dylib"))
            .count()
    }

    let fixture = Fixture::new();
    // The separate executable-path pinning step can re-exec a symlinked Cargo target.
    let executable = fs::canonicalize(env!("CARGO_BIN_EXE_zg")).expect("physical executable");
    let command = |args: &[&str]| {
        let mut command = fixture.command_with_executable(&executable, args);
        command
            .args(["--mode", "direct"])
            .env_remove("GGML_METAL_NO_RESIDENCY")
            .env("DYLD_PRINT_LIBRARIES", "1");
        command
    };
    let query = |args: &[&str], setting: Option<(&str, &str)>| {
        let mut command = command(args);
        if let Some((key, value)) = setting {
            command.env(key, value);
        }
        let output = command.output().expect("run direct query");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("No index found"), "{args:?}: {stderr}");
        image_loads(&output)
    };
    let status = success(command(&["--status"]).output().expect("run direct status"));
    assert_eq!(image_loads(&status), 1);
    assert_eq!(query(&["--fts", "needle"], None), 1);
    assert_eq!(query(&["--fts", "needle", "--refresh", "wait"], None), 2);
    assert_eq!(query(&["--hybrid", "needle"], None), 2);
    assert_eq!(query(&["--fts", "needle", "--vector", "pin"], None), 2);
    let vector = ["--vector", "needle"];
    assert_eq!(query(&vector, None), 2);
    assert_eq!(query(&vector, Some(("GGML_METAL_NO_RESIDENCY", "0"))), 1);
    assert_eq!(
        query(&vector, Some(("ZVEC_GREP_METAL_KEEP_RESIDENCY", "1"))),
        1
    );

    // An interactive FTS query can build a missing index with a Metal model.
    let mut interactive = command(&["--fts", "needle"]);
    interactive.env("TERM", "xterm");
    let cancelled = terminal::run(interactive, &[("Esc Cancel", b"\x1b")]);
    assert_eq!(cancelled.status.code(), Some(130));
    assert_eq!(image_loads(&cancelled), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denied_scan_change_preserves_previously_indexed_files() {
    let fixture = Fixture::new();
    let embedding = GatedEmbedding::start().await;
    fs::write(fixture.root.path().join("old.txt"), "orchard").expect("original file");
    fixture.success(&[
        "--index",
        "--mode",
        "direct",
        "--embedding",
        "qwen/text-embedding-v4",
        "--endpoint",
        &embedding.endpoint,
        "--api-key",
        "local-test-key",
        "--allow-remote",
    ]);
    let search = || {
        fixture
            .success(&["--fts", "orchard", "--mode", "direct", "--refresh", "off"])
            .stdout
    };
    let original = search();
    assert!(String::from_utf8_lossy(&original).contains("old.txt"));

    fs::write(fixture.root.path().join("new.md"), "orchard").expect("new file");
    let update = ["--index", "--mode", "direct", "--glob", "*.md"];
    let denied = fixture.command(&update).output().expect("denied update");
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("authorization required"));
    assert_eq!(embedding.authorized_requests.load(Ordering::SeqCst), 1);
    assert_eq!(search(), original);

    success(
        fixture
            .command(&update)
            .arg("--allow-remote")
            .output()
            .expect("authorized retry"),
    );
    let updated = String::from_utf8(search()).expect("search results");
    assert!(
        updated.contains("new.md") && !updated.contains("old.txt"),
        "{updated}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_queries_skip_workspace_discovery_unless_checked() {
    let embedding = GatedEmbedding::start().await;
    let fixture = Fixture::new();
    let rules = fixture.user.path().join("scan.ignore");
    fs::write(&rules, "").expect("valid ignore file");
    fs::write(fixture.root.path().join("anchor.txt"), "orchard trees").expect("indexed source");
    fixture.success(&[
        "--index",
        "--mode",
        "direct",
        "--embedding",
        "qwen/text-embedding-v4",
        "--endpoint",
        &embedding.endpoint,
        "--allow-remote",
        "--api-key",
        "local-test-key",
        "--ignore-file",
        rules.to_str().expect("ignore file path"),
    ]);
    let query = |route, text| {
        fixture.command(&[
            "--mode",
            "direct",
            route,
            text,
            "--allow-remote",
            "--api-key",
            "local-test-key",
        ])
    };
    let checked = |text, refresh| {
        let mut command = query("--fts", text);
        command.args(["--refresh", refresh, "--check-workspace"]);
        command
    };
    let clean = success(
        checked("kumquat", "off")
            .env("RUST_LOG", "zg_engine::storage::store=debug")
            .output()
            .expect("run direct query"),
    );
    let stderr = String::from_utf8_lossy(&clean.stderr);
    assert!(
        stderr.lines().any(|line| line == "status: fresh"),
        "{stderr}"
    );
    assert_eq!(
        stderr.matches("opened index storage").count(),
        1,
        "{stderr}"
    );
    // Only workspace discovery reads the saved ignore file.
    fs::write(&rules, [0xff]).expect("invalidate scan rules");
    for route in ["--fts", "--vector", "--hybrid"] {
        let hit = success(query(route, "orchard").output().expect("unchecked query"));
        assert!(
            String::from_utf8_lossy(&hit.stdout).contains("anchor.txt"),
            "{hit:?}"
        );
        assert!(hit.stderr.is_empty(), "{hit:?}");
    }
    let failed = checked("kumquat", "off").output().expect("checked query");
    assert!(!failed.status.success());
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("scan.ignore"),
        "{failed:?}"
    );

    fs::write(&rules, "").expect("restore scan rules");
    fs::write(fixture.root.path().join("unmatched.txt"), "vineyard grapes")
        .expect("unindexed source");
    let stale = success(checked("kumquat", "off").output().expect("checked query"));
    assert_eq!(stale.stdout, b"No matches.\n");
    assert_eq!(
        String::from_utf8_lossy(&stale.stderr),
        "status: possibly_stale\nresults: served_from_current_index\nbackground_refresh: idle (1/2)\n"
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let tty = success(terminal::run(checked("kumquat", "off"), &[]));
        assert_eq!(
            String::from_utf8_lossy(&tty.stderr)
                .replace("\r\n", "\n")
                .as_bytes(),
            stale.stderr
        );
    }
    let refreshed = success(
        checked("vineyard", "wait")
            .output()
            .expect("refreshed query"),
    );
    assert!(
        String::from_utf8_lossy(&refreshed.stdout).contains("unmatched.txt"),
        "{refreshed:?}"
    );
    assert_eq!(refreshed.stderr, b"status: fresh\n");
}

#[test]
fn workspace_checks_follow_the_selected_transport() {
    let mut fixture = Fixture::new();
    let rules = fixture.user.path().join("scan.ignore");
    fs::write(&rules, "").expect("valid scan rules");
    fixture.success(&[
        "--index",
        "--mode",
        "direct",
        "--embedding",
        "local/potion-code-16m-v2",
        "--ignore-file",
        rules.to_str().expect("ignore file path"),
    ]);
    fs::write(&rules, [0xff]).expect("invalidate scan rules");
    let args = |mode| ["--mode", mode, "--fts", "needle", "--refresh", "off"];
    let offline = fixture
        .command(&args("auto"))
        .arg("--check-workspace")
        .output()
        .expect("auto without daemon");
    assert!(!offline.status.success());
    assert!(
        String::from_utf8_lossy(&offline.stderr).contains("scan.ignore"),
        "{offline:?}"
    );
    let server = fixture
        .command(&args("server"))
        .output()
        .expect("offline server");
    let checked = fixture
        .command(&args("server"))
        .arg("--check-workspace")
        .output()
        .expect("offline server check");
    assert!(!server.status.success());
    assert_eq!(checked.status, server.status);
    assert_eq!(checked.stderr, server.stderr);

    let added = fixture.root.path().join("added.txt");
    fs::write(&added, "needle").expect("add a searchable file before the daemon starts");
    fixture.start_server();
    for mode in ["server", "auto"] {
        let unchecked = fixture.success(&args(mode));
        assert_eq!(unchecked.stdout, b"No matches.\n");
        assert!(unchecked.stderr.is_empty(), "{unchecked:?}");
        let checked = success(
            fixture
                .command(&args(mode))
                .arg("--check-workspace")
                .output()
                .expect("online check"),
        );
        assert_eq!(checked.stdout, unchecked.stdout);
        assert_eq!(checked.stderr, b"status: possibly_stale\n");
    }
    fs::write(&rules, "").expect("restore scan rules");
    fs::remove_file(added).expect("restore the empty workspace");
    let reconciled = fixture.success(&[
        "--mode",
        "server",
        "--fts",
        "needle",
        "--refresh",
        "wait",
        "--check-workspace",
    ]);
    assert_eq!(reconciled.stdout, b"No matches.\n");
    assert_eq!(reconciled.stderr, b"status: fresh\n");
    let checked = success(
        fixture
            .command(&args("auto"))
            .arg("--check-workspace")
            .output()
            .expect("online check after reconciliation"),
    );
    assert_eq!(checked.stdout, reconciled.stdout);
    assert_eq!(checked.stderr, reconciled.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waited_refresh_repairs_scan_rules_changed_by_direct_indexing() {
    check_scan_rule_repair("wait").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_refresh_repairs_scan_rules_changed_by_direct_indexing() {
    check_scan_rule_repair("background").await;
}

async fn check_scan_rule_repair(refresh: &str) {
    let mut fixture = Fixture::new();
    let embedding = GatedEmbedding::start().await;
    let hidden = fixture.root.path().join(".hidden");
    fs::create_dir(&hidden).expect("existing hidden directory");
    // The watcher only sends later changes to a locally configured endpoint.
    fixture.success(&[
        "--config",
        "model",
        "set",
        "qwen/text-embedding-v4",
        "--endpoint",
        &embedding.endpoint,
    ]);
    fixture.success(&[
        "--auth",
        "grant",
        "--capability",
        "embedding",
        "--scope",
        "workspace",
    ]);
    fixture.success(&[
        "--index",
        "--mode",
        "direct",
        "--embedding",
        "qwen/text-embedding-v4",
        "--api-key",
        "local-test-key",
    ]);
    fixture.start_server();
    let check = |mode, refresh| {
        [
            "--mode",
            mode,
            "--fts",
            "needle",
            "--refresh",
            refresh,
            "--check-workspace",
        ]
    };
    let warm = fixture.success(&check("server", "wait"));
    assert_eq!(warm.stderr, b"status: fresh\n");
    fixture.success(&["--index", "--mode", "direct", "--hidden"]);
    fs::write(hidden.join("new.txt"), "needle").expect("file outside watcher policy");
    for mode in ["server", "auto"] {
        let result = fixture.success(&check(mode, "off"));
        assert_eq!(result.stdout, b"No matches.\n");
        assert_eq!(result.stderr, b"status: possibly_stale\n");
    }
    let wait_for_hit = |name: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let result = fixture.success(&check("auto", "off"));
            if String::from_utf8_lossy(&result.stdout).contains(name)
                && result.stderr == b"status: fresh\n"
            {
                break;
            }
            assert!(Instant::now() < deadline, "waiting for {name}: {result:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let result = fixture.success(&check("server", refresh));
    if refresh == "wait" {
        assert!(
            String::from_utf8_lossy(&result.stdout).contains("new.txt"),
            "{result:?}"
        );
        assert_eq!(result.stderr, b"status: fresh\n");
    } else {
        assert_eq!(result.stdout, b"No matches.\n");
        assert_eq!(result.stderr, b"status: possibly_stale\n");
        wait_for_hit("new.txt");
    }

    // The initial repair is complete. Only an event from the new watcher can add this file.
    fs::write(hidden.join("later.txt"), "needle").expect("new hidden file");
    wait_for_hit("later.txt");
    fixture.success(&["--index", "--mode", "direct", "--reset-paths"]);
    let narrowed = fixture.success(&check("server", "wait"));
    assert_eq!(narrowed.stdout, b"No matches.\n");
    assert_eq!(narrowed.stderr, b"status: fresh\n");
}

#[test]
fn noninteractive_missing_index_requires_explicit_creation() {
    let fixture = Fixture::new();
    // Missing workspaces never download or execute a model without confirmation.
    let output = fixture
        .command(&["--mode", "direct", "--fts", "needle", "--color", "never"])
        .output()
        .expect("noninteractive query");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("No index found"), "{stderr}");
    assert!(
        stderr.contains("zg --index --embedding <model>"),
        "{stderr}"
    );
    assert!(output.stdout.is_empty());
    assert!(!fixture.root.path().join(".zvec-grep").exists());
}

#[test]
fn incompatible_index_errors_are_actionable_without_rebuilding_existing_data() {
    for mode in ["direct", "server"] {
        let mut fixture = Fixture::new();
        let index_home = fixture.root.path().join(".zvec-grep");
        let legacy_storage = index_home.join("index.zvec");
        fs::create_dir_all(&legacy_storage).expect("legacy storage");
        let manifest_path = index_home.join("manifest.json");
        let manifest = serde_json::to_vec(&json!({
            "manifestVersion": 1,
            "indexVersion": 1,
        }))
        .expect("legacy manifest JSON");
        fs::write(&manifest_path, &manifest).expect("legacy manifest");
        let sentinel_path = legacy_storage.join("original-index-data");
        let sentinel = b"retain the existing index until an explicit rebuild";
        fs::write(&sentinel_path, sentinel).expect("legacy index data");
        if mode == "server" {
            fixture.start_server();
        }

        for (presentation, options) in [
            ("plain", Vec::<&str>::new()),
            ("colored", vec!["--color", "always"]),
            ("debug", vec!["--debug", "--color", "never"]),
        ] {
            let mut arguments = vec!["--mode", mode, "--fts", "needle"];
            arguments.extend(options);
            let output = fixture
                .command(&arguments)
                .env("NO_COLOR", "1")
                .output()
                .expect("query incompatible index");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{mode}/{presentation}: {stderr}"
            );
            assert!(output.stdout.is_empty(), "{mode}/{presentation}");
            assert!(
                stderr.contains("This index is incompatible with the current version of zg."),
                "{mode}/{presentation}: {stderr}"
            );
            assert!(stderr.contains("zg --index --rebuild"), "{stderr}");
            if presentation == "debug" {
                assert!(stderr.contains("unsupported index version 1"), "{stderr}");
                assert!(stderr.contains("expected 3"), "{stderr}");
                assert!(stderr.contains("Error location:"), "{stderr}");
            } else {
                for internal_detail in [
                    "unsupported index version",
                    "expected 3",
                    "manifest.json",
                    "Error location:",
                    "ZG.ENGINE.",
                ] {
                    assert!(!stderr.contains(internal_detail), "{stderr}");
                }
            }
            if presentation == "colored" {
                assert!(stderr.contains("\u{1b}[31m"), "{stderr:?}");
                assert!(stderr.contains("\u{1b}[36m"), "{stderr:?}");
            } else {
                assert!(!stderr.contains("\u{1b}["), "{stderr:?}");
            }
            assert_eq!(
                fs::read(&manifest_path).expect("preserved manifest"),
                manifest
            );
            assert_eq!(
                fs::read(&sentinel_path).expect("preserved index"),
                sentinel.as_slice()
            );
            assert!(!index_home.join("index").exists());
        }
    }
}

#[test]
fn incompatible_parent_index_recovery_targets_the_discovered_workspace() {
    for mode in ["direct", "server"] {
        let mut fixture = Fixture::new();
        let workspace = fixture.root.path().join("project's workspace $root");
        let child = workspace.join("src");
        let index_home = workspace.join(".zvec-grep");
        fs::create_dir_all(&child).expect("query directory");
        fs::create_dir_all(&index_home).expect("parent index directory");
        let manifest_path = index_home.join("manifest.json");
        let manifest = br#"{"indexVersion":1}"#;
        fs::write(&manifest_path, manifest).expect("incompatible parent manifest");
        let sentinel_path = index_home.join("original-index-data");
        fs::write(&sentinel_path, b"original").expect("existing index data");
        let resolved = fs::canonicalize(&workspace).expect("canonical index root");
        let displayed = zg_app::output_path(&resolved).display().to_string();
        if mode == "server" {
            fixture.start_server();
        }

        for action in [vec!["--fts", "needle"], vec!["needle"]] {
            let mut arguments = vec!["--mode", mode, "--color", "never"];
            arguments.extend(action);
            let output = fixture
                .command(&arguments)
                .current_dir(&child)
                .output()
                .expect("access parent index from child");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{mode}: {stderr}");
            assert!(
                stderr.contains(&format!("Rebuild the index for {displayed} to continue")),
                "{mode}: {stderr}"
            );
            let command = stderr
                .lines()
                .find_map(|line| line.trim().strip_prefix("zg --index --rebuild "))
                .expect("rebuild command has an explicit index directory");
            #[cfg(unix)]
            {
                // Interpret the displayed shell syntax without running a real rebuild.
                let script = format!("set -- {command}; test \"$#\" -eq 1 && printf '%s' \"$1\"");
                let parsed = Command::new("/bin/sh")
                    .args(["-c", &script])
                    .output()
                    .expect("parse recovery argument");
                assert!(parsed.status.success(), "{command}");
                assert_eq!(String::from_utf8_lossy(&parsed.stdout), displayed);
            }
            #[cfg(windows)]
            assert_eq!(command, format!("'{}'", displayed.replace('\'', "''")));
            assert_eq!(
                fs::read(&manifest_path).expect("manifest retained"),
                manifest
            );
            assert_eq!(
                fs::read(&sentinel_path).expect("data retained"),
                b"original"
            );
            assert!(!child.join(".zvec-grep").exists());
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn implicit_query_index_progress_does_not_blank_the_live_line() {
    for (mode, server) in [
        ("direct", false),
        ("auto", false),
        ("server", true),
        ("auto", true),
    ] {
        let mut fixture = Fixture::new();
        if server {
            fixture.start_server();
        }
        let mut command = fixture.command(&["--mode", mode, "--fts", "needle", "--color", "never"]);
        command.env_remove("RUST_LOG");
        let output = success(terminal::run(command, &[("Enter Build", b"\r")]));
        let stderr = String::from_utf8_lossy(&output.stderr);
        let (progress, _) = stderr
            .split_once("Building index")
            .and_then(|(_, remainder)| remainder.split_once("No indexable files"))
            .unwrap_or_else(|| panic!("index progress between selection and query: {stderr}"));
        assert!(
            progress.contains("Scanning workspace") || progress.contains("Indexing files"),
            "{mode}: {stderr}"
        );
        assert!(
            !progress.contains("\r\x1b[2K"),
            "{mode}: index progress clears the live line before repainting it: {stderr}"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "No matches.\n",
            "{mode}"
        );
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn configured_local_models_follow_environment_then_global_default_precedence() {
    for (configured, environment, expected) in [
        (
            "local/potion-retrieval-32m",
            None,
            "local/potion-retrieval-32m",
        ),
        (
            "qwen/text-embedding-v4",
            Some(" local/potion-retrieval-32m "),
            "local/potion-retrieval-32m",
        ),
        (
            "local/potion-retrieval-32m",
            Some("local/potion-multilingual-128m"),
            "local/potion-multilingual-128m",
        ),
        (
            "local/potion-retrieval-32m",
            Some("  "),
            "local/potion-retrieval-32m",
        ),
        ("qwen/text-embedding-v4", None, "local/potion-code-16m-v2"),
        (
            "local/potion-retrieval-32m",
            Some("qwen/text-embedding-v4"),
            "local/potion-code-16m-v2",
        ),
    ] {
        let fixture = Fixture::new();
        fixture.success(&["--config", "model", "set", configured, "--default"]);
        let mut command =
            fixture.command(&["--mode", "direct", "--fts", "needle", "--color", "never"]);
        if let Some(reference) = environment {
            command.env("ZVEC_GREP_EMBEDDING", reference);
        }
        let output = success(terminal::run(command, &[("Enter Build", b"\r")]));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Choose a model to build the index and continue this search."),
            "{stderr}"
        );
        fixture.assert_model("direct", expected);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn auto_and_server_build_at_the_query_root_not_the_daemon_working_directory() {
    for (mode, server, expected) in [
        ("auto", false, "local/potion-code-16m-v2"),
        ("server", true, "local/potion-retrieval-32m"),
        ("auto", true, "local/potion-code-16m-v2"),
    ] {
        let mut fixture = Fixture::new();
        if server {
            fixture.start_server();
        }
        let workspace = TempDir::new().expect("query workspace distinct from daemon cwd");
        let mut command = fixture.command(&["--mode", mode, "--fts", "needle", "--color", "never"]);
        command.current_dir(workspace.path());
        if mode == "server" {
            // Query-process defaults must take precedence over the daemon's environment.
            command.env("ZVEC_GREP_EMBEDDING", expected);
        }
        let output = success(terminal::run(command, &[("Enter Build", b"\r")]));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Choose a model to build the index and continue this search."),
            "{stderr}"
        );
        assert!(stderr.contains("No indexable files"), "{stderr}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "No matches.\n");
        let status = success(
            fixture
                .command(&["--status", "--mode", mode, "--color", "never"])
                .current_dir(workspace.path())
                .output()
                .expect("query workspace status"),
        );
        let stdout = String::from_utf8_lossy(&status.stdout);
        assert_ready_coverage(&stdout);
        assert!(
            stdout.contains(&format!("  Text\n    Embedding   {expected}")),
            "{stdout}"
        );
        assert!(!fixture.root.path().join(".zvec-grep").exists());
    }
}

#[test]
fn disabled_workspace_is_not_rebuilt_from_a_nested_query_directory() {
    let mut fixture = Fixture::new();
    let root = fs::canonicalize(fixture.root.path()).expect("canonical workspace");
    let home = root.join(".zvec-grep");
    fs::create_dir(&home).expect("workspace metadata directory");
    fs::write(
        home.join("manifest.json"),
        serde_json::to_vec(&json!({
            "sourceRoot": {
                "recordedPath": root.to_string_lossy(),
                "recordedUsername": std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).ok(),
            },
            "scan": {},
            "indexVersion": 3,
            "createdTime": 0,
            "updatedTime": 0,
            "index": { "state": "disabled" }
        }))
        .expect("disabled metadata"),
    )
    .expect("save disabled workspace");
    let nested = root.join("nested");
    fs::create_dir(&nested).expect("nested query directory");
    fixture.start_server();
    for mode in ["direct", "server", "auto"] {
        let output = fixture
            .command(&["--mode", mode, "--fts", "needle", "--color", "never"])
            .current_dir(&nested)
            .env("ZVEC_GREP_EMBEDDING", "unsupported/model")
            .output()
            .expect("disabled query");
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("No index found"), "{stderr}");
        assert!(!stderr.contains("Index ready"), "{stderr}");
        let status = fixture.success(&["--status", "--mode", mode, "--color", "never"]);
        let stdout = String::from_utf8_lossy(&status.stdout);
        assert!(
            stdout.starts_with("  Coverage    Unavailable (indexing disabled)\n"),
            "{stdout}"
        );
        assert!(!nested.join(".zvec-grep").exists());
    }
}

#[test]
fn rg_never_inspects_or_builds_an_index_even_in_server_mode() {
    let fixture = Fixture::new();
    for mode in ["direct", "auto", "server"] {
        // Invalid model defaults and an absent daemon must not affect local rg.
        let output = fixture
            .command(&["--mode", mode, "--color", "never", "--rg", "needle", "."])
            .env("ZVEC_GREP_EMBEDDING", "unsupported/model")
            .output()
            .expect("rg query");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("No index found"));
        assert!(!fixture.root.path().join(".zvec-grep").exists());
    }
}

#[test]
fn existing_local_and_remote_indexes_are_reused_from_nested_directories() {
    for reference in ["local/potion-retrieval-32m", "qwen/text-embedding-v4"] {
        let mut fixture = Fixture::new();
        fixture.success(&[
            "--index",
            "--mode",
            "direct",
            "--embedding",
            reference,
            "--allow-remote",
            "--api-key",
            "test-key",
            "--color",
            "never",
        ]);
        let nested = fixture.root.path().join("nested");
        fs::create_dir(&nested).expect("nested directory");
        fixture.start_server();
        for mode in ["direct", "server", "auto"] {
            let output = success(
                fixture
                    .command(&[
                        "--mode",
                        mode,
                        "--fts",
                        "needle",
                        "--refresh",
                        "off",
                        "--color",
                        "never",
                    ])
                    .current_dir(&nested)
                    .env("ZVEC_GREP_EMBEDDING", "unsupported/model")
                    .output()
                    .expect("query existing index"),
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!stderr.contains("No index found"), "{stderr}");
            assert!(!stderr.contains("Index ready"), "{stderr}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), "No matches.\n");
            fixture.assert_model(mode, reference);
            assert!(!nested.join(".zvec-grep").exists());
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn implicit_build_does_not_persist_local_overrides_or_query_credentials() {
    for mode in ["direct", "server"] {
        let mut fixture = Fixture::new();
        fixture.success(&[
            "--config",
            "model",
            "set",
            "qwen/text-embedding-v4",
            "--default",
            "--endpoint",
            "https://example.invalid/embeddings",
        ]);
        if mode == "server" {
            fixture.start_server();
        }
        let cache = fixture.user.path().join("explicit-model-cache");
        let mut command = fixture.command(&[
            "--mode",
            mode,
            "--fts",
            "needle",
            "--device",
            "cpu",
            "--api-key",
            "implicit-query-secret",
            "--allow-remote",
            "--color",
            "never",
            "--model-cache",
        ]);
        command
            .arg(&cache)
            .env("ZVEC_GREP_ENDPOINT", "https://example.invalid/override");
        let output = success(terminal::run(
            command,
            &[("Enter Continue", b"\x1b[D"), ("Enter Build", b"\r")],
        ));
        fixture.assert_model(mode, "local/potion-code-16m-v2");
        let manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.root.path().join(".zvec-grep/manifest.json")).expect("manifest"),
        )
        .expect("manifest JSON");
        let runtime =
            &manifest["index"]["descriptor"]["embeddingConfigs"]["local/potion-code-16m-v2"];
        assert!(runtime.get("device").is_none());
        assert!(runtime.get("cacheDir").is_none());
        assert!(manifest.get("modelCacheDir").is_none());
        assert!(runtime.get("apiKey").is_none());
        assert!(runtime.get("endpoint").is_none());
        assert!(!manifest.to_string().contains("implicit-query-secret"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("implicit-query-secret"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("implicit-query-secret"));
    }
}

#[test]
fn query_refresh_keeps_saved_model_preferences() {
    for mode in ["direct", "server"] {
        let mut fixture = Fixture::new();
        let saved_cache = fixture.root.path().join("saved-models");
        fixture.success(&[
            "--index",
            "--mode",
            "direct",
            "--embedding",
            "local/potion-code-16m-v2",
            "--device",
            "cpu",
            "--model-cache",
            saved_cache.to_str().expect("saved cache path"),
        ]);
        let manifest_path = fixture.root.path().join(".zvec-grep/manifest.json");
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest_path).expect("saved manifest"))
                .expect("manifest JSON");
        assert_eq!(saved["modelCacheDir"], json!(saved_cache));
        assert_eq!(
            saved["index"]["descriptor"]["embeddingConfigs"]["local/potion-code-16m-v2"]["device"],
            "cpu"
        );
        if mode == "server" {
            fixture.start_server();
        }
        fs::write(fixture.root.path().join("empty.txt"), "").expect("trigger refresh");
        let output = fixture
            .command(&[
                "--mode",
                mode,
                "--fts",
                "needle",
                "--refresh",
                "wait",
                "--device",
                "auto",
                "--model-cache",
                "temporary-models",
            ])
            .output()
            .expect("query refresh");
        assert!(
            matches!(output.status.code(), Some(0 | 1)),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let updated: serde_json::Value =
            serde_json::from_slice(&fs::read(&manifest_path).expect("updated manifest"))
                .expect("manifest JSON");
        assert_eq!(
            updated["index"]["descriptor"]["embeddingConfigs"],
            saved["index"]["descriptor"]["embeddingConfigs"]
        );
        assert_eq!(updated["storageGeneration"], saved["storageGeneration"]);
        assert_eq!(updated["modelCacheDir"], saved["modelCacheDir"]);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_sigint_during_explicit_index_progress_leaves_the_cursor_visible() {
    assert_sigint_preserves_progress_cursor("direct").await;
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_sigint_during_explicit_index_progress_leaves_the_cursor_visible() {
    assert_sigint_preserves_progress_cursor("server").await;
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn assert_sigint_preserves_progress_cursor(mode: &str) {
    use std::os::unix::process::ExitStatusExt;

    let embedding = GatedEmbedding::start_with_credential(Some("local-test-key".into())).await;
    let mut fixture = Fixture::new();
    // Release any server-side index before Fixture stops the daemon on drop,
    // including when an assertion fails.
    let _release = ReleaseIndexGate(Arc::clone(&embedding.release));
    fs::write(fixture.root.path().join("held.txt"), "hold-index").expect("gated source");
    if mode == "server" {
        fixture.start_server();
    }
    // The loopback fixture holds the actual embedding response so indexing
    // cannot finish between observing a frame and delivering SIGINT. It uses
    // no external service or downloaded model; consent is command-local only.
    let mut command = fixture.command(&[
        "--index",
        "--mode",
        mode,
        "--embedding",
        "qwen/text-embedding-v4",
        "--endpoint",
        &embedding.endpoint,
        "--allow-remote",
        "--api-key",
        "local-test-key",
        "--color",
        "never",
    ]);
    // Debug logging intentionally disables live animation; this test exercises
    // normal terminal presentation regardless of the test runner's environment.
    command.env_remove("RUST_LOG");
    let (signal, ready) = std::sync::mpsc::channel();
    let terminal = tokio::task::spawn_blocking(move || terminal::run_with_sigint(command, ready));
    tokio::time::timeout(Duration::from_secs(60), embedding.entered.acquire())
        .await
        .expect("index embedding reached the gate")
        .expect("open embedding gate")
        .forget();
    signal.send(()).expect("allow PTY helper to send SIGINT");
    let output = tokio::time::timeout(Duration::from_secs(60), terminal)
        .await
        .expect("interrupted CLI exits")
        .expect("PTY task");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.code() == Some(130) || output.status.signal() == Some(2),
        "{mode}: expected SIGINT exit, got {}\n{stderr}",
        output.status
    );
    assert!(
        !stderr.contains("Downloading model"),
        "{mode}: loopback embedding must not download a model: {stderr}"
    );
    assert!(embedding.authorized_requests.load(Ordering::SeqCst) > 0);
    assert!(!fixture.user.path().join("models").exists());
    assert!(!fixture.user.path().join(".zvec-grep/config.json").exists());
    assert!(
        !fixture
            .root
            .path()
            .join(".zvec-grep/authorization.json")
            .exists()
    );
    let last_hide = stderr.rfind("\x1b[?25l");
    let last_show = stderr.rfind("\x1b[?25h");
    assert!(
        last_hide.is_none() || last_show > last_hide,
        "{mode}: SIGINT left the cursor hidden: {stderr:?}"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn cancelling_model_selection_exits_without_error_or_index() {
    for (mode, server) in [
        ("direct", false),
        ("server", true),
        ("auto", false),
        ("auto", true),
    ] {
        for cancellation in [b"\x1b".as_slice(), b"\x03".as_slice()] {
            let mut fixture = Fixture::new();
            if server {
                fixture.start_server();
            }
            let output = terminal::run(
                fixture.command(&["--mode", mode, "--fts", "needle", "--color", "never"]),
                &[("Esc Cancel", cancellation)],
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(130), "{mode}: {stderr}");
            assert!(output.stdout.is_empty());
            assert!(
                !stderr.contains("Index creation cancelled"),
                "{mode}: {stderr}"
            );
            assert!(
                !stderr.to_ascii_lowercase().contains("error["),
                "{mode}: {stderr}"
            );
            assert!(
                !stderr.to_ascii_lowercase().contains("error:"),
                "{mode}: {stderr}"
            );
            assert!(
                stderr.contains("Choose a model to build the index and continue this search."),
                "{mode}: {stderr}"
            );
            assert!(!fixture.root.path().join(".zvec-grep").exists());
            assert!(!fixture.user.path().join("models").exists());
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn remote_authorization_can_return_to_model_selection_without_sending_data() {
    let fixture = Fixture::new();
    // Changing to a text-only model skips this image without a model download.
    let png: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4,
        0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5,
        1, 1, 39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    fs::write(fixture.root.path().join("photo.png"), png).expect("image");
    fixture.success(&[
        "--config",
        "model",
        "set",
        "qwen/qwen3-vl-embedding",
        "--default",
        "--endpoint",
        "http://127.0.0.1:1/no-requests",
    ]);
    let output = success(terminal::run(
        fixture.command(&[
            "--mode",
            "direct",
            "--fts",
            "needle",
            "--device",
            "cpu",
            "--api-key",
            "setup-test-secret",
            "--color",
            "never",
        ]),
        &[
            ("Enter Continue", b"\r"),
            ("Back to model selection", b"\x1b[B\x1b[B\r"),
            ("Enter Continue", b"\x1b[D"),
            ("Enter Build", b"\r"),
        ],
    ));
    assert!(String::from_utf8_lossy(&output.stderr).contains("workspace text, images"));
    fixture.assert_model("direct", "local/potion-code-16m-v2");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(fixture.root.path().join(".zvec-grep/manifest.json")).expect("manifest"),
    )
    .expect("manifest JSON");
    assert!(
        manifest["index"]["descriptor"]["embeddingConfigs"]["local/potion-code-16m-v2"]
            .get("device")
            .is_none()
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("setup-test-secret"));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "No matches.\n");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_allow_once_keeps_query_credentials_temporary_through_build_and_query() {
    let embedding = GatedEmbedding::start_with_credential(Some("setup-test-secret".into())).await;
    for mode in ["direct", "server"] {
        let mut fixture = Fixture::new();
        fixture.success(&[
            "--config",
            "model",
            "set",
            "qwen/text-embedding-v4",
            "--default",
            "--endpoint",
            &embedding.endpoint,
        ]);
        fs::write(
            fixture.root.path().join("needle.txt"),
            "needle workspace documentation",
        )
        .expect("source file");
        if mode == "server" {
            fixture.start_server();
        }
        let command = fixture.command(&[
            "--mode",
            mode,
            "needle",
            "--api-key",
            "setup-test-secret",
            "--refresh",
            "off",
            "--color",
            "never",
        ]);
        let before = embedding.authorized_requests.load(Ordering::SeqCst);
        let output = success(
            tokio::task::spawn_blocking(move || {
                terminal::run(
                    command,
                    &[("Enter Continue", b"\r"), ("Enter Confirm", b"\r")],
                )
            })
            .await
            .expect("interactive setup"),
        );
        assert!(
            embedding.authorized_requests.load(Ordering::SeqCst) >= before + 2,
            "the build and subsequent query must both use the temporary credential"
        );
        fixture.assert_model(mode, "qwen/text-embedding-v4");
        assert!(
            !fixture
                .root
                .path()
                .join(".zvec-grep/authorization.json")
                .exists()
        );
        let manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.root.path().join(".zvec-grep/manifest.json")).expect("manifest"),
        )
        .expect("manifest JSON");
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
        assert!(!manifest.to_string().contains("setup-test-secret"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.starts_with("#1 "), "{stdout}");
        assert!(stdout.contains("needle.txt"));
        assert!(!stdout.contains("setup-test-secret"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("setup-test-secret"));
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_remote_credential_can_be_saved_before_build_and_query() {
    let embedding = GatedEmbedding::start_with_credential(Some("entered-test-secret".into())).await;
    for mode in ["direct", "server"] {
        let mut fixture = Fixture::new();
        fixture.success(&[
            "--config",
            "model",
            "set",
            "qwen/text-embedding-v4",
            "--default",
            "--endpoint",
            &embedding.endpoint,
        ]);
        fs::write(
            fixture.root.path().join("needle.txt"),
            "needle workspace documentation",
        )
        .expect("source file");
        if mode == "server" {
            fixture.start_server();
        }
        let command = fixture.command(&[
            "--mode",
            mode,
            "needle",
            "--device",
            "cpu",
            "--refresh",
            "off",
            "--color",
            "never",
        ]);
        let before = embedding.authorized_requests.load(Ordering::SeqCst);
        let output = success(
            tokio::task::spawn_blocking(move || {
                terminal::run(
                    command,
                    &[
                        ("Enter Build", b"\x1b[C"),
                        ("Enter Continue", b"\r"),
                        ("Enter Save and continue", b"\r"),
                        (
                            "Enter an API Key to continue.",
                            b"\x1b[200~  entered-test-secret\r\n\x1b[201~",
                        ),
                        ("API Key  [ *******************", b"\r"),
                        ("Enter Confirm", b"\x1b[B\x1b[B\r"),
                        ("Credential available", b"\r"),
                        ("Enter Confirm", b"\r"),
                    ],
                )
            })
            .await
            .expect("interactive setup"),
        );
        assert!(
            embedding.authorized_requests.load(Ordering::SeqCst) >= before + 2,
            "the build and subsequent query must both use the entered credential"
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("needle.txt"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("entered-test-secret"));
        assert!(stderr.contains("Index ready"));
        let config: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.user.path().join(".zvec-grep/config.json")).expect("provider config"),
        )
        .expect("config JSON");
        assert_eq!(config["providers"]["qwen"]["apiKey"], "entered-test-secret");
        assert_eq!(
            config["models"]["qwen/text-embedding-v4"]["endpoint"],
            embedding.endpoint
        );
        let manifest = fs::read_to_string(fixture.root.path().join(".zvec-grep/manifest.json"))
            .expect("index manifest");
        assert!(!manifest.contains("entered-test-secret"));
        assert!(
            !fixture
                .root
                .path()
                .join(".zvec-grep/authorization.json")
                .exists()
        );
        fixture.assert_model(mode, "qwen/text-embedding-v4");
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn cancelling_missing_credential_input_does_not_save_or_build() {
    for mode in ["direct", "server"] {
        for cancellation in [b"\x1b".as_slice(), b"\x03".as_slice()] {
            let mut fixture = Fixture::new();
            if mode == "server" {
                fixture.start_server();
            }
            let output = terminal::run(
                fixture.command(&["--mode", mode, "--fts", "needle", "--color", "never"]),
                &[
                    ("Enter Build", b"\x1b[C"),
                    ("Enter Continue", b"\r"),
                    ("Enter Save and continue", b"unsaved-test-secret"),
                    ("API Key  [ *******************", cancellation),
                ],
            );
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            assert!(!String::from_utf8_lossy(&output.stderr).contains("unsaved-test-secret"));
            assert!(!fixture.user.path().join(".zvec-grep/config.json").exists());
            assert!(!fixture.root.path().join(".zvec-grep").exists());
            assert!(!fixture.user.path().join("models").exists());
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn escaping_remote_authorization_leaves_no_index_or_grant() {
    let fixture = Fixture::new();
    fs::write(fixture.root.path().join("guide.txt"), "pending document").expect("document");
    fixture.success(&[
        "--config",
        "model",
        "set",
        "qwen/text-embedding-v4",
        "--default",
        "--endpoint",
        "http://127.0.0.1:1/no-requests",
    ]);
    let output = terminal::run(
        fixture.command(&[
            "--mode",
            "direct",
            "--fts",
            "needle",
            "--api-key",
            "setup-test-secret",
            "--color",
            "never",
        ]),
        &[("Enter Continue", b"\r"), ("Enter Confirm", b"\x1b")],
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!fixture.root.path().join(".zvec-grep").exists());
    assert!(!fixture.user.path().join("models").exists());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_workspace_consent_is_saved_only_after_a_successful_first_build() {
    let embedding = GatedEmbedding::start().await;
    for mode in ["direct", "server"] {
        let mut fixture = Fixture::new();
        let storage = fixture.user.path().join("external");
        let grant = storage.join("authorization.json");
        fs::write(fixture.root.path().join("note.txt"), "pending text").expect("document");
        if mode == "server" {
            fixture.start_server();
        }
        let args = [
            "--index",
            "--mode",
            mode,
            "--index-dir",
            storage.to_str().expect("storage path"),
            "--embedding",
            "qwen/text-embedding-v4",
            "--endpoint",
            &embedding.endpoint,
        ];
        let approve = |with_key: bool| {
            // Explicit --index checks stdout too. Route it to the fixture's stderr PTY.
            let mut command = fixture.command_with_executable(
                "/bin/sh",
                &["-c", r#"exec "$@" >&2"#, "zg", env!("CARGO_BIN_EXE_zg")],
            );
            command.args(args);
            if with_key {
                command.args(["--api-key", "test-key"]);
            }
            terminal::run(command, &[("Choose [1-3]", b"2\n")])
        };
        let failed = approve(false);
        let stderr = String::from_utf8_lossy(&failed.stderr);
        assert!(
            !failed.status.success() && stderr.contains("requires an API key"),
            "{stderr}"
        );
        assert!(!grant.exists());

        let denied = fixture
            .command(&args)
            .args(["--api-key", "test-key"])
            .output()
            .expect("noninteractive retry");
        let stderr = String::from_utf8_lossy(&denied.stderr);
        assert!(
            !denied.status.success() && stderr.contains("authorization"),
            "{stderr}"
        );
        success(approve(true));
        assert!(grant.is_file());
        fixture.success(&["--auth", "revoke"]);
        assert!(!grant.exists());
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_workspace_consent_skips_the_remote_authorization_screen() {
    let fixture = Fixture::new();
    let embedding = GatedEmbedding::start_with_credential(Some("setup-test-secret".into())).await;
    fs::write(fixture.root.path().join("guide.txt"), "pending document").expect("document");
    fixture.success(&[
        "--config",
        "model",
        "set",
        "qwen/text-embedding-v4",
        "--default",
        "--endpoint",
        &embedding.endpoint,
    ]);
    fixture.success(&[
        "--auth",
        "grant",
        fixture.root.path().to_str().expect("root"),
        "--capability",
        "embedding",
        "--scope",
        "workspace",
    ]);
    let output = success(terminal::run(
        fixture.command(&[
            "--mode",
            "direct",
            "--fts",
            "needle",
            "--api-key",
            "setup-test-secret",
            "--color",
            "never",
        ]),
        &[("Enter Continue", b"\r")],
    ));
    fixture.assert_model("direct", "qwen/text-embedding-v4");
    assert_eq!(embedding.authorized_requests.load(Ordering::SeqCst), 1);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("Remote embedding authorization"));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "No matches.\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warm_index_path_lookups_return_current_text_or_no_matches_without_vector_neighbors() {
    let embedding = GatedEmbedding::start().await;
    let fixture = Fixture::new();
    fs::write(
        fixture.root.path().join("anchor.txt"),
        "Unrelated orchard documentation.\n",
    )
    .expect("source");
    let mut index = spawn_cli(fixture.command(&[
        "--index",
        "--mode",
        "direct",
        "--embedding",
        "qwen/text-embedding-v4",
        "--endpoint",
        &embedding.endpoint,
        "--allow-remote",
        "--api-key",
        "local-test-key",
    ]))
    .expect("index process");
    wait_cli(&mut index, Duration::from_secs(30))
        .await
        .expect("warm index");
    let mut vector = spawn_cli(fixture.command(&[
        "--vector",
        "missing.ts",
        "--mode",
        "direct",
        "--refresh",
        "off",
        "--allow-remote",
        "--api-key",
        "local-test-key",
    ]))
    .expect("explicit vector query");
    let neighbors = wait_cli(&mut vector, Duration::from_secs(30))
        .await
        .expect("vector neighbors");
    assert!(String::from_utf8_lossy(&neighbors.stdout).contains("anchor.txt"));
    // New source references must be visible even though the index has not been refreshed.
    fs::write(
        fixture.root.path().join("references.txt"),
        "Import src/auth.ts here.\n",
    )
    .expect("current reference");
    embedding.server.abort();
    for mode in ["direct", "server", "auto"] {
        for query in ["missing.ts", "src/auth.ts"] {
            let mut command = fixture.command(&[query, "--mode", mode]);
            command.env("ZVEC_GREP_EMBEDDING", "unsupported/model");
            let mut query_process = spawn_cli(command).expect("path query");
            let output = wait_cli(&mut query_process, Duration::from_secs(30))
                .await
                .expect("local lookup");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!stdout.contains("anchor.txt"), "{mode}: {stdout}");
            assert_eq!(
                stderr,
                concat!(
                    "Warning: automatically performing path lookup; use --hybrid to force hybrid search.\n",
                    "Warning: no matching file paths; searching current file contents literally (rg).\n"
                )
            );
            if query == "missing.ts" {
                assert_eq!(stdout, "No matches.\n");
            } else {
                assert!(stdout.contains("references.txt"), "{stdout}");
                assert!(stdout.contains("Import src/auth.ts"), "{stdout}");
            }
        }
    }
}
