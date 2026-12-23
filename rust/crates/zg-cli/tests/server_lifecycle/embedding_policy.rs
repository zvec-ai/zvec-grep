use super::*;

const CODE: &str = "local/potion-code-16m-v2";
const TEXT: &str = "local/bekko-256-int8";

fn isolate(command: &mut Command, home: &Path) {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("ZVEC_GREP_") {
            command.env_remove(key);
        }
    }
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("ZVEC_GREP_MODEL_CACHE", home.join("models"));
}

fn workspace_files(root: &Path, text: bool) -> std::io::Result<()> {
    // Nonempty whitespace exercises size weights without loading embedding models.
    std::fs::write(root.join("large.rs"), " ".repeat(512 * 1024))?;
    if text {
        for name in ["one.md", "two.md"] {
            std::fs::write(root.join(name), "\n".repeat(48 * 1024))?;
        }
    }
    Ok(())
}

fn cli_index(
    guard: &ServerGuard,
    root: &Path,
    mode: &str,
    rebuild: bool,
) -> Result<(), Box<dyn Error>> {
    let mut command = Command::new(&guard.binary);
    isolate(&mut command, &guard.home);
    command
        .current_dir(root)
        .args(["--index", "--mode", mode, "--home"])
        .arg(&guard.home)
        .args(["--color", "never"]);
    if rebuild {
        command.arg("--rebuild");
    }
    let output = command.output()?;
    assert_command_success(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(if rebuild {
            "existing index"
        } else {
            "Using recommended"
        }),
        "{stderr}"
    );
    Ok(())
}

fn mcp_index(
    port: u16,
    root: &Path,
    rebuild: bool,
    expect_code_warning: bool,
) -> Result<(), Box<dyn Error>> {
    let response = rpc(&modern_post(
        port,
        "tools/call",
        json!({
            "name": "zvec_grep_index", "arguments": {"root": root, "wait": true, "rebuild": rebuild}
        }),
        "",
    )?);
    assert!(response["error"].is_null(), "{response}");
    assert_ne!(response["result"]["isError"], true, "{response}");
    assert_eq!(
        response["result"]["structuredContent"]["state"], "succeeded",
        "{response}"
    );
    let warnings = &response["result"]["structuredContent"]["warnings"];
    if expect_code_warning {
        assert!(
            warnings[0]
                .as_str()
                .is_some_and(|message| message.contains("Automatically added 'code'")),
            "{response}"
        );
        let status = rpc(&modern_post(
            port,
            "tools/call",
            json!({"name": "zvec_grep_index_status", "arguments": {"root": root}}),
            "",
        )?);
        let result = &status["result"]["structuredContent"];
        assert_eq!(
            result["runtime"]["warning_job_id"], response["result"]["structuredContent"]["job_id"],
            "{status}"
        );
        assert_eq!(result["runtime"]["warnings"], *warnings, "{status}");
    } else {
        assert!(warnings.is_null(), "{response}");
    }
    Ok(())
}

#[test]
fn background_code_filter_warning_survives_watcher_refresh() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let (mut guard, _) = start_server(&binary, &home, "full", None, |command| {
        isolate(command, home.path());
    })?;
    let port = guard.listen.parse::<SocketAddr>()?.port();
    let root = TempDir::new()?;
    workspace_files(root.path(), false)?;
    let call = |name: &str| -> Result<serde_json::Value, Box<dyn Error>> {
        let response = rpc(&modern_post(
            port,
            "tools/call",
            json!({"name": name, "arguments": {"root": root.path()}}),
            "",
        )?);
        Ok(response["result"]["structuredContent"].clone())
    };
    let submitted = call("zvec_grep_index")?;
    let id = submitted["job_id"].as_str().expect("background job");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = call("zvec_grep_index_status")?;
        let runtime = &status["runtime"];
        if runtime["watcher_active"] == true
            && runtime["job_state"] == "succeeded"
            && runtime["active_job_id"] != id
        {
            assert_eq!(runtime["warning_job_id"], id, "{status}");
            assert!(
                runtime["warnings"][0]
                    .as_str()
                    .is_some_and(|message| message.contains("Automatically added 'code'")),
                "{status}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Watcher did not settle: {status}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    mcp_index(port, root.path(), true, false)?;
    let status = call("zvec_grep_index_status")?;
    assert!(status["runtime"]["warnings"].is_null(), "{status}");
    assert!(status["runtime"]["warning_job_id"].is_null(), "{status}");
    assert_command_success(&guard.stop()?);
    Ok(())
}

fn assert_model(guard: &ServerGuard, root: &Path, model: &str) -> Result<(), Box<dyn Error>> {
    let mut command = Command::new(&guard.binary);
    isolate(&mut command, &guard.home);
    // Watcher notifications may invalidate readiness after a successful rebuild.
    // Read the persisted model directly so this assertion does not depend on
    // transient workspace readiness or the daemon's short health-check timeout.
    let output = command
        .current_dir(root)
        .args(["--status", "--mode", "direct", "--home"])
        .arg(&guard.home)
        .args(["--color", "never"])
        .output()?;
    assert_command_success(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("  Embedding   {model}")),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn embedding_policy_matches_direct_server_and_mcp() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let (mut guard, _) = start_server(&binary, &home, "full", None, |command| {
        isolate(command, home.path());
    })?;
    let port = guard.listen.parse::<SocketAddr>()?.port();
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.path().join("daemon/instance.lock"))?)?;
    assert_eq!(record["daemonProtocolVersion"], 3);
    for text in [false, true] {
        let expected = if text { TEXT } else { CODE };
        for mode in ["direct", "server", "mcp"] {
            let root = TempDir::new()?;
            workspace_files(root.path(), text)?;
            if mode == "mcp" {
                mcp_index(port, root.path(), false, !text)?;
            } else {
                cli_index(&guard, root.path(), mode, false)?;
            }
            assert_model(&guard, root.path(), expected)?;
            // Reverse the scene; an omitted model on rebuild must retain the saved choice.
            if text {
                std::fs::remove_file(root.path().join("one.md"))?;
                std::fs::remove_file(root.path().join("two.md"))?;
            } else {
                workspace_files(root.path(), true)?;
            }
            if mode == "mcp" {
                mcp_index(port, root.path(), true, text)?;
            } else {
                cli_index(&guard, root.path(), mode, true)?;
            }
            assert_model(&guard, root.path(), expected)?;
        }
    }
    let cache = home.path().join("models");
    assert!(!cache.exists() || std::fs::read_dir(cache)?.next().is_none());
    assert_command_success(&guard.stop()?);
    Ok(())
}

fn assert_model_form(form: &serde_json::Value, scene: &str, expected: &str, offered: bool) {
    let properties = &form["requestedSchema"]["properties"];
    assert_eq!(properties["model"]["default"], expected, "{form}");
    let message = form["message"].as_str().expect("message");
    assert!(
        !message.contains("Recommended") && !message.contains("FTS filters"),
        "{message}"
    );
    assert_eq!(
        properties["model"]["description"],
        format!("{scene} workspace. Recommended model: {expected}.")
    );
    assert_eq!(
        properties.get("autoCodeFilter").is_some(),
        offered,
        "{form}"
    );
    if offered {
        let field = &properties["autoCodeFilter"];
        assert_eq!(field["type"], "boolean");
        assert_eq!(field["default"], true);
        assert_eq!(
            field["title"],
            "Enable code identifier splitting (Recommended)"
        );
        assert!(
            field["description"]
                .as_str()
                .expect("filter description")
                .contains("[code, lowercase]")
        );
    }
}

#[test]
fn mcp_first_query_recommends_and_builds_the_workspace_model() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let (mut guard, _) = start_server(&binary, &home, "full", None, |command| {
        isolate(command, home.path());
    })?;
    let port = guard.listen.parse::<SocketAddr>()?.port();
    let config = home.path().join(".zvec-grep");
    std::fs::create_dir_all(&config)?;
    for (text, choice, configured, expected_filters) in [
        (false, None, false, json!(["code", "lowercase"])),
        (false, Some(true), false, json!(["code", "lowercase"])),
        (false, Some(false), false, json!(["lowercase"])),
        (true, None, false, json!(["lowercase"])),
        (false, None, true, json!(["lowercase", "code"])),
    ] {
        let filters = if configured {
            json!(["lowercase", "code"])
        } else {
            json!(["lowercase"])
        };
        std::fs::write(
            config.join("fts.json"),
            json!({"filters":filters}).to_string(),
        )?;
        let root = TempDir::new()?;
        workspace_files(root.path(), text)?;
        let expected = if text { TEXT } else { CODE };
        let original =
            json!({"name":"zvec_grep_search", "arguments":{"root":root.path(), "fts":["needle"]}});
        let prompt = rpc(&modern_post(port, "tools/call", original.clone(), "")?);
        assert_eq!(prompt["result"]["resultType"], "input_required", "{prompt}");
        let form = &prompt["result"]["inputRequests"]["index_setup"]["params"];
        let scene = if text {
            "Text-dominant"
        } else {
            "Code-dominant"
        };
        assert_model_form(form, scene, expected, !text && !configured);
        assert!(!root.path().join(".zvec-grep").exists());
        // The selected model can differ from the recommendation. Changing
        // the file mix while the form is open must not change its FTS choice.
        let selected = if choice == Some(true) {
            workspace_files(root.path(), true)?;
            TEXT
        } else {
            expected
        };
        let mut accepted = original.clone();
        accepted["requestState"] = prompt["result"]["requestState"].clone();
        accepted["inputResponses"] =
            json!({"index_setup":{"action":"accept","content":{"model":selected}}});
        if let Some(choice) = choice {
            accepted["inputResponses"]["index_setup"]["content"]["autoCodeFilter"] = json!(choice);
        }
        let submitted = rpc(&modern_post(port, "tools/call", accepted, "")?);
        assert_eq!(
            submitted["result"]["structuredContent"]["status"], "indexing",
            "{submitted}"
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let result = rpc(&modern_post(port, "tools/call", original.clone(), "")?);
            assert_ne!(result["result"]["isError"], true, "{result}");
            assert_ne!(result["result"]["resultType"], "input_required", "{result}");
            if result["result"]["structuredContent"]["status"] != "indexing" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "MCP index did not finish: {result}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_model(&guard, root.path(), selected)?;
        let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(
            root.path().join(".zvec-grep/manifest.json"),
        )?)?;
        assert_eq!(
            manifest["index"]["descriptor"]["fts"]["filters"],
            expected_filters
        );
    }
    assert_command_success(&guard.stop()?);
    Ok(())
}
