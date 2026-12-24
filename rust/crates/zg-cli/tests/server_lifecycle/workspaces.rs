use super::*;

pub(super) fn call_tool(
    bridge: &mut StdioBridge,
    name: &str,
    arguments: &serde_json::Value,
) -> Result<serde_json::Value, Box<dyn Error>> {
    static REQUEST_ID: AtomicUsize = AtomicUsize::new(2);
    let response = bridge.request(&json!({
        "jsonrpc": "2.0", "id": REQUEST_ID.fetch_add(1, Ordering::Relaxed), "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    }))?;
    assert_eq!(response["result"]["isError"], false, "{name}: {response}");
    Ok(response["result"]["structuredContent"].clone())
}

fn runtime_count(bridge: &mut StdioBridge) -> Result<u64, Box<dyn Error>> {
    call_tool(bridge, "zvec_grep_server_status", &json!({}))?["active_runtimes"]
        .as_u64()
        .ok_or_else(|| "missing active runtime count".into())
}

#[test]
fn mcp_workspaces_are_ephemeral_and_ignore_legacy_registries() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let sources = TempDir::new()?;
    let roots = [
        sources.path().join("first/docs"),
        sources.path().join("second/docs"),
    ];
    for root in &roots {
        std::fs::create_dir_all(root)?;
    }
    let config_home = home.path().join(".zvec-grep");
    std::fs::create_dir(&config_home)?;
    let registry = config_home.join("workspaces.json");
    let overridden_registry = home.path().join("legacy-workspaces.json");
    let stale = serde_json::to_vec(&json!({
        "version": 1,
        "workspaces": [{"name": "docs", "root": roots[0].canonicalize()?}]
    }))?;

    // Restarts must neither restore runtime entries nor consult legacy files.
    for legacy in [Some(stale), Some(b"invalid legacy JSON".to_vec()), None] {
        for path in [&registry, &overridden_registry] {
            if let Some(bytes) = &legacy {
                std::fs::write(path, bytes)?;
            } else {
                std::fs::remove_file(path)?;
            }
        }
        let (mut guard, _) = start_server(&binary, &home, "full", None, |command| {
            command
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("ZVEC_GREP_WORKSPACE_REGISTRY", &overridden_registry)
                .env("ZVEC_GREP_WATCHER_IDLE_TIMEOUT_SECONDS", "3");
        })?;
        let mut bridge = StdioBridge::spawn(&binary, home.path(), &guard.listen)?;
        bridge.request(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": { "name": "workspace-lifecycle-test", "version": "1" } }
        }))?;
        bridge.notify(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        assert_eq!(runtime_count(&mut bridge)?, 0);
        for root in &roots {
            let result = call_tool(
                &mut bridge,
                "zvec_grep_index",
                &json!({
                    "root": root, "wait": true, "embedding": "local/potion-code-16m-v2"
                }),
            )?;
            assert_eq!(result["state"], "succeeded", "{result}");
        }
        for root in &roots {
            let info = call_tool(
                &mut bridge,
                "zvec_grep_index_status",
                &json!({"root": root}),
            )?;
            let workspace = &info["persistent"]["workspace_index"];
            assert!(workspace.get("name").is_none(), "{info}");
            assert!(workspace.get("id").is_none(), "{info}");
            assert_eq!(
                workspace["root"],
                json!(zg_app::output_path(&root.canonicalize()?)),
                "{info}"
            );
        }
        assert_eq!(runtime_count(&mut bridge)?, 2);
        let deadline = Instant::now() + Duration::from_secs(15);
        while runtime_count(&mut bridge)? != 0 {
            assert!(
                Instant::now() < deadline,
                "idle workspaces were not retired"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        // S01 / T25: Pure FTS runs strictly offline without reactivating a retired watcher.
        call_tool(
            &mut bridge,
            "zvec_grep_search",
            &json!({
                "root": roots[0], "fts": ["absent"]
            }),
        )?;
        assert_eq!(runtime_count(&mut bridge)?, 0);
        // Local indexes survive retirement and a hybrid search reactivates only its requested root.
        call_tool(
            &mut bridge,
            "zvec_grep_search",
            &json!({
                "root": roots[0], "query": "absent"
            }),
        )?;
        assert_eq!(runtime_count(&mut bridge)?, 1);
        bridge.close()?;
        assert_command_success(&guard.stop()?);
        for path in [&registry, &overridden_registry] {
            assert_eq!(std::fs::read(path).ok(), legacy);
            assert!(!path.with_extension("json.lock").exists());
        }
    }
    Ok(())
}

#[test]
fn external_storage_survives_restart_and_direct_relocation() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let source = TempDir::new()?;
    let storage = TempDir::new()?;
    let first = storage.path().join("first");
    let second = storage.path().join("second");
    let configure = |command: &mut Command| {
        command
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env_remove("ZVEC_GREP_EMBEDDING")
            .env_remove("ZVEC_GREP_ENDPOINT")
            .env_remove("ZVEC_GREP_DEVICE");
    };
    let cli = |args: &[&str]| -> Result<Output, std::io::Error> {
        let mut command = Command::new(&binary);
        configure(&mut command);
        command
            .current_dir(source.path())
            .args(args)
            .arg("--home")
            .arg(home.path());
        command.output()
    };
    for restart in [false, true] {
        let (mut guard, _) = start_server(&binary, &home, "full", None, configure)?;
        let mut bridge = StdioBridge::spawn(&binary, home.path(), &guard.listen)?;
        bridge.request(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": { "name": "storage-lifecycle-test", "version": "1" } }
        }))?;
        bridge.notify(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        if !restart {
            let result = call_tool(
                &mut bridge,
                "zvec_grep_index",
                &json!({
                    "root": source.path(), "indexDir": first, "wait": true,
                    "embedding": "local/potion-code-16m-v2"
                }),
            )?;
            assert_eq!(result["state"], "succeeded", "{result}");
            assert!(first.join("manifest.json").is_file());
        }
        let info = call_tool(
            &mut bridge,
            "zvec_grep_index_status",
            &json!({"root": source.path()}),
        )?;
        assert_eq!(
            info["persistent"]["workspace_index"]["root"],
            json!(zg_app::output_path(&source.path().canonicalize()?))
        );
        call_tool(
            &mut bridge,
            "zvec_grep_search",
            &json!({"root": source.path(), "fts": ["absent"]}),
        )?;
        assert_command_success(&cli(&["--index", "--mode", "server"])?);
        if restart {
            // Keep the daemon alive while a direct client drops and relocates its index.
            assert_command_success(&cli(&["--index", "--drop", "--mode", "direct"])?);
            assert_command_success(&cli(&[
                "--index",
                "--mode",
                "direct",
                "--index-dir",
                second.to_str().ok_or("storage path")?,
            ])?);
            call_tool(
                &mut bridge,
                "zvec_grep_search",
                &json!({"root": source.path(), "fts": ["absent"]}),
            )?;
            let result = call_tool(
                &mut bridge,
                "zvec_grep_index",
                &json!({"root": source.path(), "wait": true}),
            )?;
            assert_eq!(result["state"], "succeeded", "{result}");
            assert!(!first.join("manifest.json").exists());
            assert!(second.join("manifest.json").is_file());
        }
        bridge.close()?;
        assert_command_success(&guard.stop()?);
    }
    assert!(!source.path().join(".zvec-grep").exists());
    let config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join(".zvec-grep/config.json"))?)?;
    assert_eq!(
        config["workspaceStorage"][source.path().canonicalize()?.to_str().ok_or("root path")?],
        json!(second.canonicalize()?)
    );
    Ok(())
}

#[test]
fn drop_missing_source_cleans_storage_via_server_and_mcp() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let sources = TempDir::new()?;
    let storage = TempDir::new()?;
    let (mut guard, _) = start_server(&binary, &home, "full", None, |command| {
        command
            .env("HOME", home.path())
            .env("USERPROFILE", home.path());
    })?;
    let mut bridge = StdioBridge::spawn(&binary, home.path(), &guard.listen)?;
    bridge.request(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": { "name": "missing-source-test", "version": "1" } }
    }))?;
    bridge.notify(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
    for mode in ["server", "zvec_grep_index", "zvec_grep_index_drop"] {
        let source = sources.path().join(mode);
        std::fs::create_dir(&source)?;
        let registered_root = source.canonicalize()?;
        let target = storage.path().join(mode);
        let result = call_tool(
            &mut bridge,
            "zvec_grep_index",
            &json!({
                "root": source, "indexDir": target, "wait": true,
                "embedding": "local/potion-code-16m-v2"
            }),
        )?;
        assert_eq!(result["state"], "succeeded", "{result}");
        assert!(target.join("manifest.json").is_file());
        // Keep a resident runtime while its original source path disappears.
        std::fs::rename(&source, sources.path().join(format!("{mode}-renamed")))?;
        if mode == "zvec_grep_index_drop" {
            std::fs::remove_dir_all(&target)?;
        }
        let notice = if mode == "server" {
            let output = Command::new(&binary)
                .args([
                    "--index",
                    source.to_str().ok_or("source path")?,
                    "--drop",
                    "--mode",
                    "server",
                    "--home",
                ])
                .arg(home.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .output()?;
            assert_command_success(&output);
            String::from_utf8(output.stdout)?
        } else {
            let arguments = if mode == "zvec_grep_index" {
                json!({"root": source, "drop": true})
            } else {
                json!({"root": source})
            };
            let result = call_tool(&mut bridge, mode, &arguments)?;
            let (removed, notice) = if mode == "zvec_grep_index" {
                (&result["dropped"], &result["warnings"][0])
            } else {
                (&result["removed"], &result["notice"])
            };
            assert_eq!(removed, true, "{result}");
            notice.as_str().ok_or("missing cleanup notice")?.to_owned()
        };
        assert!(
            notice.contains("does not exist. Removed its index path mapping."),
            "{notice}"
        );
        assert!(
            notice.contains(if mode == "zvec_grep_index_drop" {
                "No index data found at"
            } else {
                "Removed index data at"
            }),
            "{notice}"
        );
        assert!(!target.join("manifest.json").exists());
        assert!(!target.join("index").exists());
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(home.path().join(".zvec-grep/config.json"))?)?;
        assert!(config["workspaceStorage"][registered_root.to_str().ok_or("root path")?].is_null());
        assert_eq!(runtime_count(&mut bridge)?, 0);
    }
    bridge.close()?;
    assert_command_success(&guard.stop()?);
    Ok(())
}
