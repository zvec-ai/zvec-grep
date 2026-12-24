use super::*;

#[path = "migration_safety.rs"]
mod migration_safety;

fn instance_record(home: &Path) -> Result<serde_json::Value, Box<dyn Error>> {
    Ok(serde_json::from_slice(&std::fs::read(
        home.join("daemon").join("instance.lock"),
    )?)?)
}

fn write_record(home: &Path, record: &serde_json::Value) -> Result<(), Box<dyn Error>> {
    std::fs::write(
        home.join("daemon").join("instance.lock"),
        serde_json::to_vec(record)?,
    )?;
    Ok(())
}

fn legacy_record(home: &Path) -> Result<serde_json::Value, Box<dyn Error>> {
    let mut record = instance_record(home)?;
    assert_eq!(record["daemonProtocolVersion"], 4);
    let fields = record.as_object_mut().ok_or("instance record object")?;
    // Keep a real process and shutdown endpoint, but publish the Node.js record
    // shape. This exercises migration without requiring Node.js on the runner.
    fields.remove("daemonProtocolVersion");
    fields.remove("listen");
    write_record(home, &record)?;
    Ok(record)
}

fn cli(guard: &ServerGuard, args: &[&str]) -> Command {
    let mut command = Command::new(&guard.binary);
    command
        .args(args)
        .arg("--home")
        .arg(&guard.home)
        .current_dir(&guard.home)
        .env("HOME", &guard.home)
        .env("USERPROFILE", &guard.home)
        .env_remove("ZVEC_GREP_SERVER_TOKEN")
        .env_remove("ZVEC_GREP_SERVER_TOKEN_FILE")
        .env_remove("ZVEC_GREP_MCP_TOOLSET");
    command
}

fn assert_failure(output: &Output, message: &str) {
    assert!(!output.status.success(), "unexpected success: {output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(message),
        "expected {message}: {output:?}"
    );
}

fn assert_healthy(listen: &str) -> Result<(), Box<dyn Error>> {
    let mut stream = TcpStream::connect(listen)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    write!(
        stream,
        "GET /healthz HTTP/1.1\r\nHost: {listen}\r\nConnection: close\r\n\r\n"
    )?;
    assert!(read_http_response(&mut stream)?.starts_with("HTTP/1.1 200"));
    Ok(())
}

#[test]
fn claude_reinstall_keeps_full_guidance_for_a_compatible_older_daemon() -> Result<(), Box<dyn Error>>
{
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let (mut guard, _) = start_server(&binary, &home, "full", None, |_| {})?;
    let mut older_record = instance_record(home.path())?;
    assert_eq!(older_record["daemonProtocolVersion"], 4);
    // Older Rust daemons have the same protocol version and no guidance capability.
    older_record
        .as_object_mut()
        .ok_or("instance record object")?
        .remove("compactClaudeInstructions");
    write_record(home.path(), &older_record)?;

    let claude = home.path().join("claude");
    std::fs::create_dir_all(&claude)?;
    let guidance = claude.join("CLAUDE.md");
    std::fs::write(&guidance, "# Personal guidance\n")?;
    std::fs::create_dir_all(home.path().join(".zvec-grep"))?;
    let port = guard.listen.parse::<SocketAddr>()?.port();
    std::fs::write(
        home.path().join(".zvec-grep/config.json"),
        json!({"version": 1, "server": {"host": "127.0.0.1", "port": port}}).to_string(),
    )?;
    let install = |transport, server_url: Option<&str>| {
        let mut command = Command::new(&binary);
        command
            .args([
                "--install",
                "--target",
                "claude",
                "--yes",
                "--mcp-toolset",
                "full",
                "--mcp-transport",
                transport,
            ])
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("ZVEC_GREP_HOME", home.path())
            .env("CLAUDE_CONFIG_DIR", &claude)
            .env_remove("ZVEC_GREP_INSTALL_SKIP_SERVER")
            .env("ZVEC_GREP_SERVER_URL", server_url.unwrap_or(""));
        command.output()
    };
    for transport in ["stdio", "http"] {
        let output = install(transport, None)?;
        assert_command_success(&output);
        assert!(String::from_utf8_lossy(&output.stderr).contains("Kept the full Claude guidance"));
        let installed = std::fs::read_to_string(&guidance)?;
        assert!(installed.contains("### Retrieval routing"), "{installed}");
        assert!(installed.contains("requires an explicit user request or authorization"));
        assert_eq!(instance_record(home.path())?, older_record);
    }

    assert_command_success(&guard.stop()?);
    guard.active = true;
    for transport in ["http", "stdio"] {
        assert_command_success(&install(transport, None)?);
        let installed = std::fs::read_to_string(&guidance)?;
        assert!(installed.starts_with("# Personal guidance\n"));
        assert_eq!(installed.matches("<!-- ZVEC_GREP_START -->").count(), 1);
        assert!(installed.contains("Follow the connected zvec-grep MCP server instructions"));
        assert!(!installed.contains("### Retrieval routing"));
    }
    assert_command_success(&install("http", Some("http://127.0.0.1:1/mcp"))?);
    assert!(std::fs::read_to_string(guidance)?.contains("### Retrieval routing"));
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
fn legacy_checks_fail_without_requests_or_direct_fallback_and_off_still_works()
-> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let (mut guard, _) = start_server(&binary, &home, "agent", None, |_| {})?;
    let legacy = legacy_record(home.path())?;

    for args in [
        vec!["--server", "status"],
        vec!["--server", "status", "--check-ready"],
        vec!["--status", "--mode", "auto"],
        vec!["--status", "--mode", "server"],
    ] {
        let output = cli(&guard, &args).output()?;
        assert_failure(&output, "legacy zvec-grep daemon");
        assert_failure(&output, "zg --server on");
        assert_eq!(instance_record(home.path())?, legacy);
    }
    assert_healthy(&guard.listen)?;
    assert_command_success(&cli(&guard, &["--status", "--mode", "direct"]).output()?);
    assert_command_success(&guard.stop()?);
    assert!(!home.path().join("daemon").join("instance.lock").exists());

    // A stale legacy record is stopped state, not a compatibility error.
    write_record(home.path(), &legacy)?;
    let stopped = cli(&guard, &["--server", "status"]).output()?;
    assert_command_success(&stopped);
    assert!(String::from_utf8_lossy(&stopped.stdout).contains("Server: stopped"));
    guard.active = true;
    assert_command_success(&cli(&guard, &["--server", "on", "--listen", &guard.listen]).output()?);
    assert_eq!(instance_record(home.path())?["daemonProtocolVersion"], 4);
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
fn older_daemons_reject_indexing_until_replaced() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let root = TempDir::new()?;
    let (mut guard, _) = start_server(&binary, &home, "agent", None, |_| {})?;
    let mut legacy = instance_record(home.path())?;
    for version in [2, 3] {
        legacy["daemonProtocolVersion"] = json!(version);
        write_record(home.path(), &legacy)?;
        for mode in ["auto", "server"] {
            for options in [
                vec![],
                vec!["--fts-lang", "zh"],
                vec!["--embedding", "text=qwen/qwen3-vl-embedding"],
                vec!["--embedding", "image=qwen/qwen3-vl-embedding"],
            ] {
                let output = cli(&guard, &["--index", "--mode", mode])
                    .arg(root.path())
                    .args(options)
                    .output()?;
                assert_failure(&output, "zg --server on");
                assert_eq!(instance_record(home.path())?, legacy);
            }
        }
    }
    assert_healthy(&guard.listen)?;
    assert_command_success(&cli(&guard, &["--server", "on", "--listen", &guard.listen]).output()?);
    let current = instance_record(home.path())?;
    assert_eq!(current["daemonProtocolVersion"], 4);
    assert_ne!(current["pid"], legacy["pid"]);
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
fn concurrent_starts_replace_one_legacy_daemon_and_reuse_the_new_protocol()
-> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let token_file = home.path().join("token.txt");
    std::fs::write(
        &token_file,
        "migration-token-012345678901234567890123456789",
    )?;
    let (mut guard, _) = start_server(&binary, &home, "full", Some(&token_file), |command| {
        command
            .env_remove("ZVEC_GREP_SERVER_TOKEN")
            .env_remove("ZVEC_GREP_SERVER_TOKEN_FILE");
    })?;
    let mut legacy = instance_record(home.path())?;
    legacy["daemonProtocolVersion"] = json!(3);
    write_record(home.path(), &legacy)?;
    let mut children = Vec::new();
    for _ in 0..4 {
        children.push(
            cli(
                &guard,
                &[
                    "--server",
                    "on",
                    "--listen",
                    &guard.listen,
                    "--mcp-toolset",
                    "agent",
                ],
            )
            .arg("--token-file")
            .arg(&token_file)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
        );
    }
    let outputs = children
        .into_iter()
        .map(Child::wait_with_output)
        .collect::<Result<Vec<_>, _>>()?;
    let current = instance_record(home.path())?;
    assert_eq!(current["daemonProtocolVersion"], 4);
    assert_eq!(current["mcpToolset"], "agent");
    assert_ne!(current["pid"], legacy["pid"]);
    assert_ne!(current["instanceToken"], legacy["instanceToken"]);
    for output in outputs {
        assert_command_success(&output);
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(&format!("PID: {}", current["pid"]))
        );
    }
    assert!(!home.path().join("daemon").join("startup.lock").exists());
    assert_command_success(&cli(&guard, &["--server", "on"]).output()?);
    assert_eq!(instance_record(home.path())?, current);

    let direct = cli(
        &guard,
        &["--status", "--mode", "direct", "--color", "never"],
    )
    .output()?;
    let server = cli(
        &guard,
        &["--status", "--mode", "server", "--color", "never"],
    )
    .env("ZVEC_GREP_SERVER_TOKEN_FILE", &token_file)
    .output()?;
    assert_command_success(&direct);
    assert_command_success(&server);
    assert_eq!(direct.stdout, server.stdout);
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
fn stdio_bootstrap_replaces_a_legacy_daemon_before_mcp_connects() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let (mut guard, _) = start_server(&binary, &home, "full", None, |_| {})?;
    let legacy = legacy_record(home.path())?;
    let mut bridge = StdioBridge::spawn_with_toolset(&binary, home.path(), &guard.listen, None)?;
    bridge.request(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": { "name": "protocol-upgrade-test", "version": "1" } }
    }))?;
    bridge.notify(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
    let tools = bridge.request(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))?;
    let mut names = tools["result"]["tools"]
        .as_array()
        .ok_or("tool list")?
        .iter()
        .map(|tool| tool["name"].as_str().ok_or("tool name"))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "zvec_grep_callees",
            "zvec_grep_callers",
            "zvec_grep_find_definition",
            "zvec_grep_read_media",
            "zvec_grep_search"
        ]
    );
    let current = instance_record(home.path())?;
    assert_eq!(current["daemonProtocolVersion"], 4);
    assert_ne!(current["pid"], legacy["pid"]);
    assert_ne!(current["instanceToken"], legacy["instanceToken"]);
    bridge.close()?;
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
fn unsupported_protocol_is_rejected_without_replacing_the_daemon() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let (mut guard, _) = start_server(&binary, &home, "agent", None, |_| {})?;
    for version in [0, 5] {
        let mut record = instance_record(home.path())?;
        record["daemonProtocolVersion"] = json!(version);
        write_record(home.path(), &record)?;
        for args in [
            vec!["--server", "status", "--check-ready"],
            vec!["--status", "--mode", "auto"],
            vec!["--status", "--mode", "server"],
            vec!["--server", "on"],
            vec!["--server", "--stdio"],
        ] {
            let output = cli(&guard, &args).stdin(Stdio::null()).output()?;
            assert_failure(&output, &format!("uses daemonProtocolVersion {version}"));
            assert_eq!(instance_record(home.path())?, record);
        }
        assert_healthy(&guard.listen)?;
    }
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
fn rejected_legacy_shutdown_preserves_the_daemon_until_credentials_are_provided()
-> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let token_file = home.path().join("token.txt");
    std::fs::write(
        &token_file,
        "migration-token-012345678901234567890123456789",
    )?;
    let (mut guard, _) = start_server(&binary, &home, "agent", Some(&token_file), |command| {
        command
            .env_remove("ZVEC_GREP_SERVER_TOKEN")
            .env_remove("ZVEC_GREP_SERVER_TOKEN_FILE");
    })?;
    let legacy = legacy_record(home.path())?;
    for action in ["on", "off"] {
        let mut command = cli(&guard, &["--server", action]);
        if action == "on" {
            command.args(["--listen", &guard.listen]);
        }
        let output = command.output()?;
        assert_failure(&output, "shutdown request failed with HTTP 401");
        assert_eq!(instance_record(home.path())?, legacy);
        assert_healthy(&guard.listen)?;
        assert!(!home.path().join("daemon").join("startup.lock").exists());
    }
    assert_command_success(
        &cli(&guard, &["--server", "on", "--listen", &guard.listen])
            .arg("--token-file")
            .arg(&token_file)
            .output()?,
    );
    assert_eq!(instance_record(home.path())?["daemonProtocolVersion"], 4);
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
#[allow(clippy::too_many_lines)]
fn t18_v3_daemon_is_upgraded_to_v4_and_v4_daemon_accepts_v3_wire_requests()
-> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let root = TempDir::new()?;
    let (mut guard, _) = start_server(&binary, &home, "full", None, |_| {})?;

    // 1. v4 CLI -> v3 daemon: status/auto/server commands report legacy upgrade guidance
    //    without disturbing the running v3 daemon until explicitly replaced.
    let mut v3 = instance_record(home.path())?;
    assert_eq!(v3["daemonProtocolVersion"], 4);
    v3["daemonProtocolVersion"] = json!(3);
    write_record(home.path(), &v3)?;

    for args in [
        vec!["--server", "status"],
        vec!["--status", "--mode", "auto"],
        vec!["--status", "--mode", "server"],
    ] {
        let output = cli(&guard, &args).output()?;
        assert_failure(&output, "legacy zvec-grep daemon");
        assert_failure(&output, "zg --server on");
        assert_eq!(instance_record(home.path())?, v3);
    }
    assert_healthy(&guard.listen)?;

    // 2. Explicit `zg --server on` cleanly replaces the v3 daemon with v4.
    assert_command_success(&cli(&guard, &["--server", "on", "--listen", &guard.listen]).output()?);
    let upgraded = instance_record(home.path())?;
    assert_eq!(upgraded["daemonProtocolVersion"], 4);
    assert_ne!(upgraded["pid"], v3["pid"]);
    assert_ne!(upgraded["instanceToken"], v3["instanceToken"]);

    // 3. v3 wire request -> v4 daemon: a real v3-shape `/admin/execute` JSON payload
    //    (omitting all v4-only fields) succeeds against the live v4 daemon!
    let port = guard.listen.parse::<SocketAddr>()?.port();
    let v3_wire_request = json!({
        "kind": "info",
        "request": {
            "root": root.path(),
            "include_status": false
        }
    });
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let body = v3_wire_request.to_string();
    write!(
        stream,
        "POST /admin/execute HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let raw_response = read_http_response(&mut stream)?;
    assert!(
        raw_response.starts_with("HTTP/1.1 200"),
        "v4 daemon must accept v3 wire requests: {raw_response}"
    );
    assert!(
        raw_response.contains("\"status\":\"success\""),
        "v3 wire info command must return structured success: {raw_response}"
    );

    // 4. Stdio MCP bootstrap also cleanly upgrades a running v3 daemon to v4 and exposes all Agent tools.
    let mut v3_again = instance_record(home.path())?;
    v3_again["daemonProtocolVersion"] = json!(3);
    write_record(home.path(), &v3_again)?;
    let mut bridge = StdioBridge::spawn_with_toolset(&binary, home.path(), &guard.listen, None)?;
    bridge.request(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": { "name": "v3-to-v4-stdio-test", "version": "1" } }
    }))?;
    bridge.notify(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
    let tools = bridge.request(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))?;
    let mut names = tools["result"]["tools"]
        .as_array()
        .ok_or("tool list")?
        .iter()
        .map(|tool| tool["name"].as_str().ok_or("tool name"))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "zvec_grep_callees",
            "zvec_grep_callers",
            "zvec_grep_find_definition",
            "zvec_grep_read_media",
            "zvec_grep_search",
        ]
    );
    let current = instance_record(home.path())?;
    assert_eq!(current["daemonProtocolVersion"], 4);
    assert_ne!(current["pid"], v3_again["pid"]);
    bridge.close()?;

    // 5. S03: Frozen v3 client discovery inspecting the REAL live v4 daemon MUST reject with
    //    `DaemonError::ProtocolMismatch { actual: 4, expected: 3 }` and actionable upgrade
    //    guidance without disturbing the running v4 daemon!
    let rt = tokio::runtime::Runtime::new()?;
    let v3_client_err = rt
        .block_on(zg_daemon::server_status_for_protocol(home.path(), 3))
        .expect_err("S03: frozen v3 client must reject live v4 daemon via protocol discovery");
    assert!(
        matches!(
            v3_client_err,
            zg_daemon::DaemonError::ProtocolMismatch {
                actual: 4,
                expected: 3,
                ..
            }
        ),
        "S03: expected ProtocolMismatch {{ actual: 4, expected: 3 }}, got: {v3_client_err:?}"
    );
    let err_msg = v3_client_err.to_string();
    assert!(
        err_msg.contains("daemonProtocolVersion 4") && err_msg.contains("requires 3"),
        "S03: mismatch error must state actual vs expected protocol versions: {err_msg}"
    );
    assert_healthy(&guard.listen)?;
    assert_eq!(instance_record(home.path())?["daemonProtocolVersion"], 4);

    // 6. S03: Real CLI binary discovering a newer daemon record (v5) MUST also surface the
    //    exact `ProtocolMismatch` error and leave the running daemon undisturbed.
    let mut v5 = instance_record(home.path())?;
    v5["daemonProtocolVersion"] = json!(5);
    write_record(home.path(), &v5)?;
    let newer_status = cli(&guard, &["--server", "status"]).output()?;
    assert_failure(&newer_status, "daemonProtocolVersion 5");
    assert_failure(&newer_status, "requires 4");
    assert_healthy(&guard.listen)?;
    write_record(home.path(), &current)?;

    assert_command_success(&guard.stop()?);
    Ok(())
}
