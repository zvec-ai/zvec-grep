use super::*;

const MODEL: &str = "qwen/qwen3-vl-embedding";
const GRANT: &[&str] = &[
    "--auth",
    "grant",
    "--capability",
    "embedding",
    "--scope",
    "workspace",
];
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4, 0,
    0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5, 1, 1,
    39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
const ENCODED: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

fn embeddings() -> std::io::Result<EmbeddingServer> {
    EmbeddingServer::start_with_handler(|mut stream, _| {
        let (_, request) = read_embedding_request(&stream)?;
        if request["model"] == "text-embedding-v4" {
            let mut vector = vec![0; 1024];
            vector[1] = 1;
            let data = request["input"]
                .as_array()
                .expect("text inputs")
                .iter()
                .enumerate()
                .map(|(index, text)| {
                    assert!(text.is_string());
                    json!({"index":index, "embedding":vector})
                })
                .collect::<Vec<_>>();
            return write_embedding_response(&mut stream, &json!({"data":data}));
        }
        assert_eq!(request["model"], "qwen3-vl-embedding");
        let vectors = request["input"]["contents"]
            .as_array()
            .expect("contents")
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let mut vector = vec![0; 2560];
                if let Some(data) = item["image"].as_str() {
                    assert_eq!(data, format!("data:image/png;base64,{ENCODED}"));
                    vector[0] = 1;
                } else if item["text"] == "tiny picture" {
                    vector[0] = 1;
                } else {
                    vector[1] = 1;
                }
                json!({"index":index, "embedding":vector})
            })
            .collect::<Vec<_>>();
        write_embedding_response(&mut stream, &json!({"output":{"embeddings":vectors}}))
    })
}

fn isolate(command: &mut Command, root: &Path, home: &Path) {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("ZVEC_GREP_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(root)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("ZVEC_GREP_HOME", home)
        .env("ZVEC_GREP_API_KEY", "fixture");
}

#[test]
fn shared_vision_model_across_cli_daemon_and_mcp() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let root = workspace.path();
    let backend = embeddings()?;
    let endpoint = format!("http://{}/vision", backend.address);
    std::fs::write(root.join("tiny.png"), PNG)?;
    std::fs::write(root.join("report.txt"), "A report about fruit")?;
    let configure = |command: &mut Command| {
        isolate(command, root, home.path());
        command.env("ZVEC_GREP_ENDPOINT", &endpoint);
    };
    let run = |args: &[&str]| -> std::io::Result<Output> {
        let mut command = Command::new(&binary);
        configure(&mut command);
        command.args(args).output()
    };
    let index = [
        "--index",
        "--mode",
        "direct",
        "--embedding",
        MODEL,
        "--endpoint",
        &endpoint,
    ];
    let denied = run(&index)?;
    assert!(!denied.status.success());
    assert_eq!(backend.requests.load(Ordering::SeqCst), 0);
    assert_command_success(&run(GRANT)?);
    assert_command_success(&run(&index)?);
    for kind in ["image", "text"] {
        assert!(root.join(".zvec-grep/index").join(kind).is_dir());
    }
    let (mut guard, _) = start_server(&binary, &home, "full", None, configure)?;
    for mode in ["direct", "server"] {
        let query = |args: &[&str]| -> std::io::Result<String> {
            let mut all = vec!["--mode", mode, "--refresh", "off", "--limit", "1"];
            all.extend_from_slice(args);
            let before = backend.requests.load(Ordering::SeqCst);
            let output = run(&all)?;
            assert_command_success(&output);
            assert_eq!(
                backend.requests.load(Ordering::SeqCst),
                before + 1,
                "{args:?}"
            );
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        for result in [
            query(&["--vector", "tiny picture"])?,
            query(&["--input", "tiny.png"])?,
        ] {
            assert_eq!(result, "#1 tiny.png\n", "{mode}");
        }
        let text = query(&["--input", "tiny.png", "--kind", "text"])?;
        assert!(text.contains("report.txt"), "{text}");
        let picture = query(&["tiny picture", "--kind", "image"])?;
        assert_eq!(picture, "#1 tiny.png\n", "{mode}");
        let detail = query(&["--input", "tiny.png", "--preview", "detail"])?;
        assert!(
            detail.contains(&format!("[image:png bytes={}]", PNG.len())),
            "{detail}"
        );
        let before = backend.requests.load(Ordering::SeqCst);
        for kinds in [
            &["--kind", "image"][..],
            &["--kind", "text", "--kind", "image"],
        ] {
            let mut args = vec!["--mode", mode, "--fts", "tiny"];
            args.extend_from_slice(kinds);
            let invalid = run(&args)?;
            assert!(!invalid.status.success(), "{args:?}");
        }
        assert_eq!(backend.requests.load(Ordering::SeqCst), before);
    }
    check_mcp_inputs(guard.listen.parse::<SocketAddr>()?.port(), root)?;
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
fn image_policy_persists_without_blocking_explicit_image_queries() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let root = workspace.path();
    let backend = embeddings()?;
    let endpoint = format!("http://{}/vision", backend.address);
    std::fs::write(root.join("tiny.png"), PNG)?;
    std::fs::write(root.join("report.txt"), "A report about fruit")?;
    let configure = |command: &mut Command| {
        isolate(command, root, home.path());
        command.env("ZVEC_GREP_ENDPOINT", &endpoint);
    };
    let run = |mode: &str, args: &[&str]| -> std::io::Result<String> {
        let mut command = Command::new(&binary);
        configure(&mut command);
        let output = command.args(["--mode", mode]).args(args).output()?;
        assert_command_success(&output);
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    };
    run(
        "direct",
        &[
            "--index",
            "--embedding",
            MODEL,
            "--image=false",
            "--allow-remote",
        ],
    )?;
    let image_dir = root.join(".zvec-grep/index/image");
    assert!(!image_dir.exists());
    let (mut guard, _) = start_server(&binary, &home, "full", None, configure)?;
    for mode in ["server", "direct"] {
        // An unchanged refresh must leave the image file out without a grant.
        let before = backend.requests.load(Ordering::SeqCst);
        run(mode, &["--index"])?;
        assert_eq!(backend.requests.load(Ordering::SeqCst), before);
        let status = run(mode, &["--status", "--color", "never"])?;
        assert!(
            status.contains("\n  Image\n    Indexing    disabled\n"),
            "{status}"
        );
        let result = run(
            mode,
            &[
                "--input",
                "tiny.png",
                "--kind",
                "text",
                "--refresh",
                "off",
                "--allow-remote",
            ],
        )?;
        assert!(result.contains("report.txt"), "{result}");
    }
    run(
        "server",
        &["--index", "--rebuild", "--image", "--allow-remote"],
    )?;
    assert!(image_dir.is_dir());
    let enabled = run("direct", &["--status", "--color", "never"])?;
    assert!(
        enabled.contains("\n  Image\n    Indexing    enabled\n"),
        "{enabled}"
    );
    // The same multimodal model still indexes both collections in auto mode.
    run("server", &["--index", "--image=auto"])?;
    let automatic = run("direct", &["--status", "--color", "never"])?;
    assert!(
        automatic.contains(&format!("\n  Image\n    Embedding   {MODEL}\n")),
        "{automatic}"
    );
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
fn waited_refresh_repairs_image_watcher_after_direct_rebuild() -> Result<(), Box<dyn Error>> {
    check_image_watch_repair("wait")
}

#[test]
fn background_refresh_repairs_image_watcher_after_direct_rebuild() -> Result<(), Box<dyn Error>> {
    check_image_watch_repair("background")
}

fn check_image_watch_repair(refresh: &str) -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let root = workspace.path();
    let backend = embeddings()?;
    let endpoint = format!("http://{}/vision", backend.address);
    let configure = |command: &mut Command| {
        isolate(command, root, home.path());
        command.env("ZVEC_GREP_ENDPOINT", &endpoint);
    };
    let run = |args: &[&str]| -> std::io::Result<Output> {
        let mut command = Command::new(&binary);
        configure(&mut command);
        let output = command.args(args).output()?;
        assert_command_success(&output);
        Ok(output)
    };
    run(GRANT)?;
    // Keep the effective text model fixed while the default adds and removes images.
    let text_only = "local/potion-code-16m-v2";
    run(&[
        "--index",
        "--mode",
        "direct",
        "--embedding",
        text_only,
        "--embedding",
        "text=qwen/qwen3-vl-embedding",
        "--endpoint",
        &endpoint,
    ])?;
    let (mut guard, _) = start_server(&binary, &home, "full", None, configure)?;
    // A refresh needs a vector route. Keep status polling offline.
    let check = |route: &str, refresh: &str| {
        run(&[
            "--mode",
            "server",
            "--refresh",
            refresh,
            "--check-workspace",
            route,
            "needle",
        ])
    };
    let wait_until_fresh = || -> std::io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let output = check("--fts", "off")?;
            if output.stderr == b"status: fresh\n" {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "{output:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let rebuild_and_refresh = |setting: &str| -> std::io::Result<()> {
        run(&[
            "--index",
            "--mode",
            "direct",
            "--rebuild",
            "--embedding",
            setting,
        ])?;
        assert_eq!(check("--fts", "off")?.stderr, b"status: possibly_stale\n");
        let output = check("--hybrid", refresh)?;
        if refresh == "wait" {
            assert_eq!(output.stderr, b"status: fresh\n");
        } else {
            assert_eq!(output.stderr, b"status: possibly_stale\n");
            wait_until_fresh()?;
        }
        Ok(())
    };
    assert_eq!(check("--hybrid", "wait")?.stderr, b"status: fresh\n");
    rebuild_and_refresh(MODEL)?;

    // Only the replacement watcher can submit this image before the next query.
    let before = backend.requests.load(Ordering::SeqCst);
    std::fs::write(root.join("later.png"), PNG)?;
    backend.wait_for_request_after(before, "later.png", home.path());
    // A separate reader waits for the watcher's write lock without requesting a refresh.
    let result = run(&[
        "--mode",
        "direct",
        "--refresh",
        "off",
        "--vector",
        "tiny picture",
        "--kind",
        "image",
    ])?;
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("later.png"),
        "{result:?}"
    );
    wait_until_fresh()?;
    rebuild_and_refresh(text_only)?;
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
fn unchanged_refresh_needs_no_remote_grant_in_either_mode() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let root = workspace.path();
    let backend = embeddings()?;
    let endpoint = format!("http://{}/vision", backend.address);
    std::fs::write(root.join("tiny.png"), PNG)?;
    std::fs::write(root.join("report.txt"), "A report about fruit")?;
    let configure = |command: &mut Command| {
        isolate(command, root, home.path());
        command
            .env("ZVEC_GREP_EMBEDDING", MODEL)
            .env("ZVEC_GREP_ENDPOINT", &endpoint);
    };
    let run = |mode: &str, args: &[&str]| -> std::io::Result<Output> {
        let mut command = Command::new(&binary);
        configure(&mut command);
        command
            .args(["--mode", mode, "--index"])
            .args(args)
            .output()
    };
    assert_command_success(&run("direct", &["--allow-remote"])?);
    assert!(root.join(".zvec-grep/index/image").is_dir());
    let (mut guard, _) = start_server(&binary, &home, "full", None, configure)?;
    let before = backend.requests.load(Ordering::SeqCst);
    assert!(before > 0);
    for mode in ["direct", "server"] {
        assert_command_success(&run(mode, &[])?);
        // Pinning the same model and returning to inheritance affect only future choices.
        assert_command_success(&run(
            mode,
            &["--embedding", "text=qwen/qwen3-vl-embedding"],
        )?);
        assert_command_success(&run(mode, &["--embedding", "text=default"])?);
    }
    std::fs::write(root.join("new.png"), PNG)?;
    for mode in ["direct", "server"] {
        let denied = run(mode, &[])?;
        assert!(!denied.status.success(), "{mode}");
    }
    assert_eq!(backend.requests.load(Ordering::SeqCst), before);
    assert_command_success(&guard.stop()?);
    Ok(())
}

fn check_mcp_inputs(port: u16, root: &Path) -> Result<(), Box<dyn Error>> {
    for input in [
        json!({"source":"path","path":root.join("tiny.png")}),
        json!({"source":"bytes","format":"png","data":ENCODED}),
    ] {
        let result = rpc(&modern_post(
            port,
            "tools/call",
            json!({
                "name":"zvec_grep_search","arguments":{
                    "root":root,"queryImage":input,"kinds":["image"],"autoUpdate":false
                }
            }),
            "",
        )?);
        let text = result["result"]["content"][0]["text"]
            .as_str()
            .expect("text");
        assert!(
            text.contains("tiny.png:file") && text.contains("image:png"),
            "{result}"
        );
        assert!(!text.contains(ENCODED));
    }
    Ok(())
}

#[test]
fn remote_text_and_local_images_only_prepare_the_used_model() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let root = workspace.path();
    let cache = TempDir::new()?;
    let backend = embeddings()?;
    let endpoint = format!("http://{}/mock", backend.address);
    std::fs::write(root.join("report.rs"), "fn orchard() {}")?;
    let configure = |command: &mut Command| {
        isolate(command, root, home.path());
        command.env_remove("ZVEC_GREP_API_KEY");
    };
    let (mut guard, _) = start_server(&binary, &home, "full", None, configure)?;
    for mode in ["direct", "server"] {
        let run = |args: &[&str]| -> std::io::Result<Output> {
            let mut command = Command::new(&binary);
            configure(&mut command);
            command
                .args(["--mode", mode, "--allow-remote"])
                .args(args)
                .output()
        };
        let before = backend.requests.load(Ordering::SeqCst);
        assert_command_success(&run(&[
            "--index",
            "--rebuild",
            "--embedding",
            "local/embeddinggemma-2",
            "--embedding",
            "text=qwen/text-embedding-v4",
            "--device",
            "cpu",
            "--model-cache",
            cache.path().to_str().expect("cache path"),
            "--endpoint",
            &endpoint,
            "--api-key",
            "fixture",
        ])?);
        assert!(root.join(".zvec-grep/index/image").is_dir());
        // A text-only search must use the saved remote settings and leave the local cache empty.
        let result = run(&["--vector", "orchard", "--kind", "text", "--refresh", "off"])?;
        assert_command_success(&result);
        assert!(String::from_utf8_lossy(&result.stdout).contains("report.rs"));
        assert_eq!(backend.requests.load(Ordering::SeqCst), before + 2);
        assert!(cache.path().read_dir()?.next().is_none());
    }
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
fn independent_models_search_only_compatible_filtered_collections() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let root = workspace.path();
    let backend = embeddings()?;
    let endpoint = format!("http://{}/mock", backend.address);
    std::fs::write(root.join("tiny.png"), PNG)?;
    std::fs::write(root.join("report.rs"), "fn orchard() {}")?;
    let configure = |command: &mut Command| {
        isolate(command, root, home.path());
        command.env("ZVEC_GREP_ENDPOINT", &endpoint);
    };
    let run = |args: &[&str]| -> std::io::Result<Output> {
        let mut command = Command::new(&binary);
        configure(&mut command);
        command.args(args).output()
    };
    // One workspace grant covers both models for subsequent indexing and queries.
    assert_command_success(&run(GRANT)?);
    let (mut guard, _) = start_server(&binary, &home, "full", None, configure)?;
    assert_command_success(&run(&[
        "--index",
        "--mode",
        "server",
        "--embedding",
        MODEL,
        "--embedding",
        "text=qwen/text-embedding-v4",
    ])?);
    for mode in ["direct", "server"] {
        let query = |args: &[&str], calls: usize| -> std::io::Result<String> {
            let mut all = vec!["--mode", mode, "--refresh", "off", "--limit", "1"];
            all.extend_from_slice(args);
            let before = backend.requests.load(Ordering::SeqCst);
            let output = run(&all)?;
            assert_command_success(&output);
            assert_eq!(
                backend.requests.load(Ordering::SeqCst),
                before + calls,
                "{args:?}"
            );
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let both = query(&["tiny picture"], 2)?;
        assert!(
            both.contains("report.rs") && both.contains("tiny.png"),
            "{both}"
        );
        let code = query(&["--vector", "orchard", "--category", "code"], 1)?;
        assert!(
            code.contains("report.rs") && !code.contains("tiny.png"),
            "{code}"
        );
        let image = query(&["--input", "tiny.png"], 1)?;
        assert!(
            !image.contains("report.rs") && image.contains("tiny.png"),
            "{image}"
        );
        let before = backend.requests.load(Ordering::SeqCst);
        assert!(
            !run(&["--mode", mode, "--input", "tiny.png", "--kind", "text"])?
                .status
                .success()
        );
        assert_eq!(backend.requests.load(Ordering::SeqCst), before);
    }
    assert_command_success(&guard.stop()?);
    Ok(())
}
