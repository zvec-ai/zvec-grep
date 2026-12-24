use super::*;

#[test]
fn invalid_relationship_queries_do_not_start_a_daemon() -> Result<(), Box<dyn Error>> {
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let directory = TempDir::new()?;
    let home = directory.path().join("daemon-home");
    for (symbol, limit, message) in [
        (" ", "1", "symbol must contain"),
        ("target", "0", "relationship limit must be positive"),
    ] {
        for tool in ["--callers", "--callees", "--find-definition"] {
            let message = if tool == "--find-definition" && limit == "0" {
                "definition limit must be"
            } else {
                message
            };
            let output = Command::new(&binary)
                .args([tool, symbol, "--limit", limit, "--mode", "auto", "--home"])
                .arg(&home)
                .current_dir(directory.path())
                .env("ZVEC_GREP_HOME", &home)
                .output()?;
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains(message));
            assert!(
                !home.exists(),
                "invalid input must not initialize daemon state"
            );
        }
    }
    Ok(())
}

#[test]
fn unindexed_definitions_match_across_direct_daemon_and_mcp() -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let file = Path::new("plain.rs");
    std::fs::write(
        workspace.path().join(file),
        "fn target() {\n}\nfn caller() { target(); }\n",
    )?;
    write_long_signature(workspace.path())?;
    let (mut guard, _) = start_server(&binary, &home, "agent", None, |_| {})?;
    let mut bridge =
        StdioBridge::spawn_with_toolset(&binary, home.path(), &guard.listen, Some("agent"))?;
    bridge.request(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "source-test", "version": "1"}}
    }))?;
    bridge.notify(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
    assert_calls(
        &binary,
        home.path(),
        workspace.path(),
        &mut bridge,
        file,
        true,
    )?;
    assert_definitions(&binary, home.path(), workspace.path(), &mut bridge, file)?;
    assert_definition_previews(&binary, home.path(), workspace.path(), &mut bridge)?;
    assert!(!workspace.path().join(".zvec-grep").exists());
    bridge.close()?;
    assert_command_success(&guard.stop()?);
    Ok(())
}

#[test]
fn persisted_calls_match_across_direct_daemon_and_mcp() -> Result<(), Box<dyn Error>> {
    assert_persisted_calls(Path::new("calls.rs"))
}

// macOS test filesystems reject non-UTF-8 filenames on creation.
#[cfg(target_os = "linux")]
#[test]
fn non_unicode_relationship_paths_match_across_direct_daemon_and_mcp() -> Result<(), Box<dyn Error>>
{
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    assert_persisted_calls(&PathBuf::from(OsString::from_vec(
        b"calls-\xff.rs".to_vec(),
    )))
}

fn assert_persisted_calls(file: &Path) -> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let embedding = EmbeddingServer::start()?;
    std::fs::write(
        workspace.path().join(file),
        "fn target() {\n}\n\nfn caller() {\n    target();\n}\n",
    )?;
    write_long_signature(workspace.path())?;
    let indexed = Command::new(&binary)
        .current_dir(workspace.path())
        .env("ZVEC_GREP_HOME", home.path())
        .env(
            "ZVEC_GREP_WORKSPACE_REGISTRY",
            home.path().join("workspaces.json"),
        )
        .env("ZVEC_GREP_API_KEY", "local-test-key")
        .args([
            "--index",
            "--graph",
            "--mode",
            "direct",
            "--allow-remote",
            "--embedding",
            "qwen/text-embedding-v4",
            "--endpoint",
        ])
        .arg(format!("http://{}/embeddings", embedding.address))
        .output()?;
    assert_command_success(&indexed);
    // Relationship reads must work with the embedding service shut down.
    drop(embedding);
    let (mut guard, _) = start_server(&binary, &home, "agent", None, |_| {})?;
    let mut bridge =
        StdioBridge::spawn_with_toolset(&binary, home.path(), &guard.listen, Some("agent"))?;
    bridge.request(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "relationships-test", "version": "1"}}
    }))?;
    bridge.notify(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
    assert_calls(
        &binary,
        home.path(),
        workspace.path(),
        &mut bridge,
        file,
        false,
    )?;
    assert_definitions(&binary, home.path(), workspace.path(), &mut bridge, file)?;
    assert_definition_previews(&binary, home.path(), workspace.path(), &mut bridge)?;
    assert_suggestions(&binary, home.path(), workspace.path(), &mut bridge, file)?;
    if file.to_str().is_some() {
        assert_glob_filters(&binary, home.path(), workspace.path(), &mut bridge)?;
        assert_revision_ignores_locked_index(&binary, home.path(), workspace.path())?;
    }
    bridge.close()?;
    assert_command_success(&guard.stop()?);
    Ok(())
}

fn assert_calls(
    binary: &Path,
    home: &Path,
    workspace: &Path,
    bridge: &mut StdioBridge,
    file: &Path,
    unindexed: bool,
) -> Result<(), Box<dyn Error>> {
    let location = if unindexed { "3:15" } else { "5:5" };
    for (id, tool, symbol, endpoint) in [
        (2, "callers", "target", "caller"),
        (3, "callees", "caller", "target"),
    ] {
        let mut replies = Vec::new();
        for mode in ["direct", "server", "auto"] {
            let mut command = Command::new(binary);
            command
                .arg(format!("--{tool}"))
                .arg(format!(" {symbol} "))
                .arg(workspace)
                .args(["--mode", mode, "--home"])
                .arg(home);
            let output = command.output()?;
            assert_command_success(&output);
            let text = String::from_utf8(output.stdout)?;
            assert!(text.contains(symbol));
            assert!(text.contains(endpoint));
            assert!(
                text.contains(&format!("call at {}:{location}", file.display())),
                "{text}"
            );
            assert_eq!(text.contains("[source scan]"), unindexed);
            replies.push(text);
            let (reader, writer) = std::io::pipe()?;
            drop(reader);
            let output = command.stdout(Stdio::from(writer)).output()?;
            assert_command_success(&output);
            assert!(output.stderr.is_empty(), "{tool} {mode}: {output:?}");
        }
        assert!(replies.iter().all(|reply| reply == &replies[0]));
        let mcp = bridge.request(&json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": format!("zvec_grep_{tool}"), "arguments": {"root": workspace, "symbol": format!(" {symbol} ")}}
        }))?;
        assert_eq!(mcp["result"]["content"][0]["text"], replies[0]);
        assert!(mcp["result"].get("structuredContent").is_none());
    }
    Ok(())
}

fn assert_revision_ignores_locked_index(
    binary: &Path,
    home: &Path,
    workspace: &Path,
) -> Result<(), Box<dyn Error>> {
    let git = |args: &[&str]| -> std::io::Result<Output> {
        let mut command = Command::new("git");
        zg_testkit::isolate_git(&mut command, home);
        let output = command
            .current_dir(workspace)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()?;
        assert_command_success(&output);
        Ok(output)
    };
    git(&["init", "-q"])?;
    let old = workspace.join("old.rs");
    std::fs::write(&old, "fn target() { historical(); }\nfn historical(){}\n")?;
    git(&["add", "old.rs"])?;
    git(&["commit", "-qm", "base"])?;
    let sha = String::from_utf8(git(&["rev-parse", "HEAD"])?.stdout)?;
    std::fs::remove_file(old)?;
    let run = |mode: &str, args: &[&str]| -> std::io::Result<Output> {
        Command::new(binary)
            .current_dir(workspace)
            .args(args)
            .args(["--mode", mode, "--home"])
            .arg(home)
            .output()
    };
    // Open the workspace runtime before taking its exclusive index lock.
    assert_command_success(&run("server", &["--status"])?);
    let lock = std::fs::File::options()
        .read(true)
        .write(true)
        .open(workspace.join(".zvec-grep/locks/home"))?;
    lock.try_lock()?;
    let mut replies = Vec::new();
    for mode in ["direct", "server", "auto"] {
        for (tool, name) in [("--callers", "historical"), ("--callees", "target")] {
            let calls = run(mode, &[tool, name, "--rev", "HEAD"])?;
            assert_command_success(&calls);
            let text = String::from_utf8(calls.stdout)?;
            assert!(
                text.starts_with(&format!("[commit {}]\n[source scan]", sha.trim())),
                "{text}"
            );
            assert!(text.contains("call at old.rs:1:15"), "{text}");
            assert!(!text.contains("calls.rs"));
        }
        let output = run(
            mode,
            &["--find-definition", "--rev", "HEAD", "target", "-g", "*.rs"],
        )?;
        assert_command_success(&output);
        let text = String::from_utf8(output.stdout)?;
        assert!(
            text.starts_with(&format!("[commit {}]\n", sha.trim())),
            "{text}"
        );
        assert!(
            text.contains("old.rs:1") && text.contains("historical()"),
            "{text}"
        );
        assert!(!text.contains("calls.rs"), "{text}");
        replies.push(text);
    }
    assert!(replies.iter().all(|reply| reply == &replies[0]));
    Ok(())
}

fn assert_definitions(
    binary: &Path,
    home: &Path,
    workspace: &Path,
    bridge: &mut StdioBridge,
    file: &Path,
) -> Result<(), Box<dyn Error>> {
    let mut arguments = json!({"root": workspace, "symbol": "target", "limit": 1});
    if let Some(path) = file.to_str() {
        arguments["globs"] = json!([path]);
    }
    let definition = bridge.request(&json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "zvec_grep_find_definition", "arguments": arguments}
    }))?;
    for mode in ["direct", "server", "auto"] {
        let output = Command::new(binary)
            .args(["--find-definition", "target", "--limit", "1"])
            .arg(workspace)
            .args(["--mode", mode, "--home"])
            .arg(home)
            .output()?;
        assert_command_success(&output);
        let text = String::from_utf8(output.stdout)?;
        assert_eq!(definition["result"]["content"][0]["text"], text);
        assert!(text.contains("  1 | fn target() {\n  2 | }\n"), "{text}");
        assert!(
            text.starts_with(&format!("target  {}:1", file.display())),
            "{text}"
        );
        assert!(
            !text.contains("caller") && !text.contains("call at") && !text.contains("Callers"),
            "{text}"
        );
    }
    Ok(())
}

fn write_long_signature(workspace: &Path) -> std::io::Result<()> {
    std::fs::create_dir(workspace.join("src"))?;
    std::fs::write(
        workspace.join("src/main.py"),
        format!(
            "def nested_entry(data=\"{}\"):\n    pass\n",
            "名".repeat(600)
        ),
    )
}

fn assert_definition_previews(
    binary: &Path,
    home: &Path,
    workspace: &Path,
    bridge: &mut StdioBridge,
) -> Result<(), Box<dyn Error>> {
    let mut replies = Vec::new();
    for mode in ["direct", "server", "auto"] {
        let output = Command::new(binary)
            .args(["--find-definition", "nested_entry", "--preview", "none"])
            .arg(workspace)
            .args(["--mode", mode, "--home"])
            .arg(home)
            .output()?;
        assert_command_success(&output);
        replies.push(String::from_utf8(output.stdout)?);
    }
    assert!(replies.iter().all(|text| text == &replies[0]));
    let mut lines = replies[0].lines();
    assert!(
        lines
            .next()
            .expect("definition location")
            .ends_with("main.py:1-2")
    );
    let signature = lines
        .next()
        .and_then(|line| line.strip_prefix("  "))
        .expect("indented signature");
    assert_eq!(signature.chars().count(), 512);
    assert!(signature.ends_with("名…"));
    assert!(lines.next().is_none());

    let mut id = 100;
    let mut call = |mut arguments: serde_json::Value| {
        id += 1;
        arguments["root"] = json!(workspace);
        arguments["symbol"] = json!("nested_entry");
        bridge.request(&json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "zvec_grep_find_definition", "arguments": arguments}
        }))
    };
    for globs in [
        json!(["src/[mn]ain.py"]),
        json!(["src/**", "!src/other.py"]),
        json!([{"pattern":"src/MAIN.py","caseInsensitive":true}]),
    ] {
        let response = call(json!({"globs": globs, "limit":1, "preview":"none"}))?;
        assert_eq!(
            response["result"]["content"][0]["text"], replies[0],
            "{response}"
        );
    }
    let miss = call(json!({"globs":["other.py"]}))?;
    assert_eq!(miss["result"]["content"][0]["text"], "No matches.\n");
    for invalid in [
        json!({"globs":"src/**"}),
        json!({"globs":r#"["src/main.py"]"#}),
        json!({"globs":["src/main.py",3]}),
        json!({"globs":[{"pattern":"src/**"},"other.py"]}),
        json!({"limit":0}),
        json!({"limit":51}),
    ] {
        let response = call(invalid)?;
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }
    for invalid in [
        json!({"glob":"src/**"}),
        json!({"limit":"1"}),
        json!({"preview":"detail"}),
    ] {
        let response = call(invalid)?;
        assert_eq!(response["result"]["isError"], true, "{response}");
    }
    Ok(())
}

fn assert_glob_filters(
    binary: &Path,
    home: &Path,
    workspace: &Path,
    bridge: &mut StdioBridge,
) -> Result<(), Box<dyn Error>> {
    let nested = workspace.join("src");
    std::fs::create_dir_all(&nested)?;
    for (id, path, matched) in [(50, "calls.rs", true), (51, "missing.py", false)] {
        let mcp = bridge.request(&json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "zvec_grep_callers", "arguments": {"root": workspace, "symbol": "target", "globs": [{"pattern":path}]}}
        }))?;
        for mode in ["direct", "server"] {
            let output = Command::new(binary)
                .current_dir(workspace)
                .args(["--callers", "target"])
                .arg(workspace)
                .args(["--glob", path, "--mode", mode, "--home"])
                .arg(home)
                .output()?;
            assert_command_success(&output);
            assert_eq!(
                mcp["result"]["content"][0]["text"],
                String::from_utf8(output.stdout)?
            );
        }
        let text = mcp["result"]["content"][0]["text"].as_str().ok_or("text")?;
        if matched {
            assert!(text.starts_with("target  calls.rs:1\n"), "{text}");
        } else {
            assert_eq!(text, "No matches.\n");
        }
    }
    for (mode, symbol, path, expected_path, suggestions) in [
        ("direct", "nested_entry", "main.py", "src/main.py", false),
        ("server", "nested_entry", "main.py", "src/main.py", false),
        ("server", "NESTED_ENTRY", "main.py", "src/main.py", true),
        ("direct", "target", "calls.rs", "calls.rs", false),
    ] {
        let output = Command::new(binary)
            .current_dir(&nested)
            .args([
                "--callers",
                symbol,
                "--glob",
                path,
                "--mode",
                mode,
                "--home",
            ])
            .arg(home)
            .output()?;
        assert_command_success(&output);
        let text = String::from_utf8(output.stdout)?;
        assert!(text.replace('\\', "/").contains(expected_path), "{text}");
        assert_eq!(
            text.contains("Suggestions (retry with an exact name):"),
            suggestions
        );
    }
    Ok(())
}

fn assert_suggestions(
    binary: &Path,
    home: &Path,
    workspace: &Path,
    bridge: &mut StdioBridge,
    file: &Path,
) -> Result<(), Box<dyn Error>> {
    let mut replies = Vec::new();
    for mode in ["direct", "server", "auto"] {
        let output = Command::new(binary)
            .args(["--callers", "WrongScope::TARGET"])
            .arg(workspace)
            .args(["--mode", mode, "--home"])
            .arg(home)
            .output()?;
        assert_command_success(&output);
        replies.push(String::from_utf8(output.stdout)?);
    }
    assert!(replies.iter().all(|reply| reply == &replies[0]));
    let mcp = bridge.request(&json!({
        "jsonrpc": "2.0", "id": 20, "method": "tools/call",
        "params": {"name": "zvec_grep_callers", "arguments": {"root": workspace, "symbol": "WrongScope::TARGET"}}
    }))?;
    let text = mcp["result"]["content"][0]["text"].as_str().ok_or("text")?;
    assert_eq!(text, replies[0]);
    assert!(text.starts_with("No matches."));
    assert!(text.contains(&format!(
        "Suggestions (retry with an exact name):\n  target  {}:1\n",
        file.display()
    )));
    Ok(())
}
