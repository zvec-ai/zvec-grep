use super::{workspaces::call_tool, *};

struct Build(Option<Child>);

impl Drop for Build {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn direct_and_server_builds_arbitrate_external_storage_at_publication() -> Result<(), Box<dyn Error>>
{
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let source = TempDir::new()?;
    let storage = TempDir::new()?;
    let configure = |command: &mut Command| {
        command
            .env("HOME", home.path())
            .env("USERPROFILE", home.path());
        for key in [
            "ZVEC_GREP_EMBEDDING",
            "ZVEC_GREP_ENDPOINT",
            "ZVEC_GREP_DEVICE",
        ] {
            command.env_remove(key);
        }
    };
    let (mut server, _) = start_server(&binary, &home, "full", None, configure)?;
    let config = home.path().join(".zvec-grep/config.json");
    std::fs::create_dir_all(config.parent().ok_or("config parent")?.join("locks"))?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(config.parent().ok_or("config parent")?.join("locks/config"))?;
    lock.lock()?;
    let mut builds = Vec::new();
    for mode in ["direct", "server"] {
        let target = storage.path().join(mode);
        let mut command = Command::new(&binary);
        configure(&mut command);
        let child = command
            .current_dir(source.path())
            .args(["--index", "--mode", mode, "--home"])
            .arg(home.path())
            .arg("--index-dir")
            .arg(&target)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        builds.push((target, Build(Some(child))));
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while !builds
        .iter()
        .all(|(target, _)| target.join("temp/new").is_dir())
    {
        assert!(
            Instant::now() < deadline,
            "both modes must stage before registration"
        );
        for (_, build) in &mut builds {
            if build.0.as_mut().ok_or("build")?.try_wait()?.is_some() {
                let output = build.0.take().ok_or("build")?.wait_with_output()?;
                panic!(
                    "build exited before publication: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!config.exists());
    drop(lock);
    let mut successful = Vec::new();
    for (target, mut build) in builds {
        let output = build.0.take().ok_or("build")?.wait_with_output()?;
        if output.status.success() {
            assert!(target.join("manifest.json").is_file());
            successful.push(target);
        } else {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("Drop the existing index"),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!target.join("manifest.json").exists());
            assert!(!target.join("temp/build.json").exists());
        }
    }
    assert_eq!(successful.len(), 1);
    let config: serde_json::Value = serde_json::from_slice(&std::fs::read(config)?)?;
    assert_eq!(
        config["workspaceStorage"][source.path().canonicalize()?.to_str().ok_or("root")?],
        json!(successful[0].canonicalize()?)
    );
    assert!(!source.path().join(".zvec-grep").exists());
    assert!(
        !home
            .path()
            .join(".zvec-grep/locks/workspace-locations")
            .exists()
    );
    assert_command_success(&server.stop()?);
    Ok(())
}

fn wait_for_stage_dir(dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !dir.join("temp/new").is_dir() {
        assert!(
            Instant::now() < deadline,
            "build did not reach staging at {}",
            dir.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn lock_config_file(home: &Path) -> Result<std::fs::File, std::io::Error> {
    let locks_dir = home.join(".zvec-grep/locks");
    std::fs::create_dir_all(&locks_dir)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks_dir.join("config"))?;
    file.lock()?;
    Ok(file)
}

fn wait_for_job_succeeded(
    bridge: &mut StdioBridge,
    root: &Path,
    manifest: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = call_tool(bridge, "zvec_grep_index_status", &json!({"root": root}))?;
        if status["runtime"]["job_state"] == "succeeded" && manifest.is_none_or(Path::is_file) {
            return Ok(());
        }
        assert!(
            Instant::now() < deadline,
            "index job did not complete: {status}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn external_storage_status_and_search_work_while_indexing_and_rebuilding()
-> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let source = TempDir::new()?;
    let storage = TempDir::new()?;
    let target = storage.path().join("external");
    let configure = |command: &mut Command| {
        command
            .env("HOME", home.path())
            .env("USERPROFILE", home.path());
        for key in [
            "ZVEC_GREP_EMBEDDING",
            "ZVEC_GREP_ENDPOINT",
            "ZVEC_GREP_DEVICE",
        ] {
            command.env_remove(key);
        }
    };
    let (mut server, _) = start_server(&binary, &home, "full", None, configure)?;
    let mut bridge = StdioBridge::spawn(&binary, home.path(), &server.listen)?;
    bridge.request(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": { "name": "external-status-search-test", "version": "1" } }
    }))?;
    bridge.notify(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;

    // 1. Status polling (MCP and CLI --mode server) must succeed while an initial
    //    unregistered external build is still running in the daemon.
    let guard = lock_config_file(home.path())?;
    let started = call_tool(
        &mut bridge,
        "zvec_grep_index",
        &json!({
            "root": source.path(), "indexDir": target, "wait": false,
            "embedding": "local/potion-code-16m-v2"
        }),
    )?;
    assert!(
        matches!(started["state"].as_str(), Some("queued" | "running")),
        "{started}"
    );
    wait_for_stage_dir(&target);

    let status = call_tool(
        &mut bridge,
        "zvec_grep_index_status",
        &json!({"root": source.path()}),
    )?;
    assert!(
        matches!(
            status["runtime"]["job_state"].as_str(),
            Some("queued" | "running")
        ),
        "{status}"
    );
    let mut cli_status = Command::new(&binary);
    configure(&mut cli_status);
    let output = cli_status
        .current_dir(source.path())
        .args(["--status", "--mode", "server", "--home"])
        .arg(home.path())
        .output()?;
    assert_command_success(&output);
    drop(guard);
    wait_for_job_succeeded(
        &mut bridge,
        source.path(),
        Some(&target.join("manifest.json")),
    )?;

    // 2. Searches against an already-published external workspace must not be
    //    mistakenly intercepted as an initial build while a rebuild is active.
    let guard = lock_config_file(home.path())?;
    let rebuild = call_tool(
        &mut bridge,
        "zvec_grep_index",
        &json!({"root": source.path(), "rebuild": true, "wait": false}),
    )?;
    assert!(
        matches!(rebuild["state"].as_str(), Some("queued" | "running")),
        "{rebuild}"
    );
    wait_for_stage_dir(&target);
    // Keep the rebuild active when the search starts, then release publication so
    // the search can acquire the workspace read lock instead of deadlocking on us.
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(guard);
    });

    let search = bridge.request(&json!({
        "jsonrpc": "2.0", "id": 99, "method": "tools/call",
        "params": {
            "name": "zvec_grep_search",
            "arguments": {"root": source.path(), "fts": ["absent"], "autoUpdate": false}
        }
    }))?;
    release.join().expect("release publication lock");
    assert_eq!(search["result"]["isError"], false, "{search}");
    assert_ne!(
        search["result"]["structuredContent"]["status"],
        json!("indexing"),
        "published external workspace must remain searchable during rebuild: {search}"
    );
    wait_for_job_succeeded(&mut bridge, source.path(), None)?;

    bridge.close()?;
    assert_command_success(&server.stop()?);
    Ok(())
}
