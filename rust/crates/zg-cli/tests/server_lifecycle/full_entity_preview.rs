use super::*;
use zg_daemon_protocol::{DaemonCommand, DaemonReply, ExecutionResult};
use zg_engine::api::context::{
    ContextOptions,
    options::{ContextRoute, ContextRouteMode, RefreshPolicy},
    result::{EntityMetadata, MarkdownMetadata},
};

fn fixtures() -> Vec<(&'static str, String, String, String)> {
    // Blank lines mark the cuts. The middle entity also includes the previous
    // 540 UTF-16 units. Keep the overlap at a line boundary for LF and CRLF.
    let markdown = |path, heading: &str, neighbor: &str, newline: &str| {
        let line = "调查报告显示，就业人数持续增长，各地工资也有所提高。\n";
        let overlap_line = "界".repeat(540 - 2 * newline.len());
        (
            path,
            format!("{heading}\n\n{}sectionbefore\n", line.repeat(450)).replace('\n', newline),
            format!(
                "{overlap_line}\n\nentitybegin 😀\n{}{}\nquasarneedle\n{}entityend\n\n",
                line.repeat(210),
                "调查数据来自本年度报告。".repeat(260),
                line.repeat(153),
            )
            .replace('\n', newline),
            format!("sectionafter\n{}\n{neighbor}\n", line.repeat(100)).replace('\n', newline),
        )
    };
    let statement = "    observe('The indexed function keeps its context across overlapping retrieval fragments.');\n";
    vec![
        markdown(
            "long.md",
            "# Neighbor before\n\nexcludedbefore\n\n# Complete entity",
            "# Neighbor after\n\nexcludedafter",
            "\n",
        ),
        markdown(
            "nested-crlf.md",
            "前言 😀\n\n# Parent\nparent intro\n\n## Neighbor before\nexcludedbefore\n\nComplete entity\n---------------",
            "## Complete entity\n\nexcludedafter",
            "\r\n",
        ),
        (
            "long.ts",
            "function before() { return 'excludedbefore'; }\n\n".into(),
            format!(
                "function entitybegin() {{\n{}    const needle = 'quasarneedle';\n{}    return 'entityend';\n}}",
                statement.repeat(200),
                statement.repeat(200),
            ),
            "\n\nfunction after() { return 'excludedafter'; }\n".into(),
        ),
    ]
}

#[test]
fn full_preview_returns_complete_markdown_and_code_entities_across_transports()
-> Result<(), Box<dyn Error>> {
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let workspace = TempDir::new()?;
    let embedding = EmbeddingServer::start()?;
    for (path, prefix, entity, suffix) in fixtures() {
        std::fs::write(
            workspace.path().join(path),
            format!("{prefix}{entity}{suffix}"),
        )?;
    }
    std::fs::write(
        workspace.path().join("decoder.py"),
        format!(
            "class Decoder:\n    \"\"\"Decoder notes.\n{}    \"\"\"\n    def decode(self, ciphertext):\n        return decrypt(ciphertext)\n",
            "    Additional background.\n".repeat(20)
        ),
    )?;
    let configure = |command: &mut Command| {
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("ZVEC_GREP_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(workspace.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("ZVEC_GREP_HOME", home.path().join("runtime"))
            .env(
                "ZVEC_GREP_WORKSPACE_REGISTRY",
                home.path().join("workspaces.json"),
            )
            .env("ZVEC_GREP_API_KEY", "local-test-key");
    };
    let run = |args: &[&str]| -> std::io::Result<Output> {
        let mut command = Command::new(&binary);
        configure(&mut command);
        command.args(args).output()
    };
    assert_command_success(&run(&[
        "--index",
        "--mode",
        "direct",
        "--allow-remote",
        "--embedding",
        "qwen/text-embedding-v4",
        "--endpoint",
        &format!("http://{}/embeddings", embedding.address),
    ])?);
    // Search must use stored entity content, not reread the source file to expand it.
    for (path, _, _, _) in fixtures() {
        std::fs::write(workspace.path().join(path), "changedondisk\n")?;
    }
    let (guard, _) = start_server(&binary, &home, "agent", None, configure)?;
    verify_fragmented_entities(&guard.listen, workspace.path())?;
    for mode in ["direct", "server"] {
        for preview in ["short", "full"] {
            let output = run(&[
                "--mode",
                mode,
                "--home",
                path_text(home.path())?,
                "--fts",
                "decrypt ciphertext",
                "--glob",
                "decoder.py",
                "--preview",
                preview,
                "--refresh",
                "off",
            ])?;
            assert_command_success(&output);
            let text = String::from_utf8(output.stdout)?;
            assert!(
                text.contains("symbol: [class] Decoder"),
                "{mode}/{preview}: {text}"
            );
            assert!(!text.contains("#2 "), "{mode}/{preview}: {text}");
            assert!(
                text.contains("return decrypt(ciphertext)"),
                "{mode}/{preview}: {text}"
            );
            assert_eq!(text.contains("class Decoder:"), preview == "full", "{text}");
        }
    }
    let mut bridge = StdioBridge::spawn_with_toolset(&binary, home.path(), &guard.listen, None)?;
    bridge.request(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": { "name": "full-entity-preview-test", "version": "1" } }
    }))?;
    bridge.notify(
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized", "params": {} }),
    )?;
    verify_previews(&run, home.path(), workspace.path(), &mut bridge)?;
    bridge.close()?;
    Ok(())
}

fn verify_fragmented_entities(listen: &str, root: &Path) -> Result<(), Box<dyn Error>> {
    let command = DaemonCommand::Context(ContextOptions {
        root: Some(root.to_owned()),
        routes: vec![ContextRoute {
            mode: ContextRouteMode::Fts,
            query: "quasarneedle".into(),
        }],
        limit: Some(fixtures().len()),
        auto_update: false,
        refresh: Some(RefreshPolicy::Off),
        ..ContextOptions::default()
    });
    let body = serde_json::to_string(&command)?;
    let mut stream = TcpStream::connect(listen)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    write!(
        stream,
        "POST /admin/execute HTTP/1.1\r\nHost: {listen}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let response = read_http_response(&mut stream)?;
    let (headers, body) = response.split_once("\r\n\r\n").ok_or("missing body")?;
    assert!(headers.starts_with("HTTP/1.1 200"), "{response}");
    let ExecutionResult::Success(DaemonReply::Context(reply)) = serde_json::from_str(body)? else {
        return Err(format!("unexpected context reply: {body}").into());
    };
    let result = reply.result;
    assert_eq!(result.items.len(), fixtures().len());
    for (path, prefix, entity, _) in fixtures() {
        let item = result
            .items
            .iter()
            .find(|item| item.relative_path == Path::new(path))
            .ok_or("missing fixture result")?;
        let excerpt = item
            .excerpt_range
            .as_ref()
            .ok_or("fixture was not chunked")?;
        assert!(excerpt.start_line() > item.range.start_line(), "{path}");
        assert!(excerpt.last_line() < item.range.last_line(), "{path}");
        let start = excerpt.start_byte_offset().ok_or("missing excerpt start")? - prefix.len();
        let end = excerpt.end_byte_offset().ok_or("missing excerpt end")? - prefix.len();
        assert!(entity[start..end].contains("quasarneedle"), "{path}");
        assert_eq!(item.content, entity, "{path}");
        assert_eq!(item.range, item.content_range, "{path}");
        assert_eq!(item.range.start_byte_offset(), Some(prefix.len()), "{path}");
        assert_eq!(
            item.range.end_byte_offset(),
            Some(prefix.len() + entity.len()),
            "{path}"
        );
        assert_eq!(
            item.content_range.start_line(),
            Some(prefix.lines().count() + 1)
        );
        assert_eq!(
            item.content_range.line_count(),
            Some(item.content.lines().count())
        );
        if path == "nested-crlf.md" {
            assert_eq!(
                item.metadata,
                Some(EntityMetadata::Markdown(MarkdownMetadata {
                    heading: Some("Complete entity".into()),
                    level: Some(2),
                    scope: Some("Parent".into()),
                }))
            );
            assert!(
                item.content.contains("\r\n"),
                "CRLF content must be preserved"
            );
        }
    }
    Ok(())
}

fn verify_previews(
    run: &impl Fn(&[&str]) -> std::io::Result<Output>,
    home: &Path,
    root: &Path,
    bridge: &mut StdioBridge,
) -> Result<(), Box<dyn Error>> {
    for (path, prefix, entity, _) in fixtures() {
        for preview in ["none", "short", "full", "detail"] {
            let mut outputs = Vec::new();
            for (mode, check_workspace) in [
                ("direct", false),
                ("server", false),
                ("auto", true),
                ("server", true),
            ] {
                let mut args = vec![
                    "--mode",
                    mode,
                    "--home",
                    path_text(home)?,
                    "--fts",
                    "quasarneedle",
                    "--glob",
                    path,
                    "--limit",
                    "1",
                    "--preview",
                    preview,
                    "--refresh",
                    "off",
                    "--color",
                    "never",
                ];
                if check_workspace {
                    args.push("--check-workspace");
                }
                let output = run(&args)?;
                assert_command_success(&output);
                if check_workspace {
                    assert_eq!(output.stderr, b"status: possibly_stale\n");
                } else {
                    assert!(output.stderr.is_empty(), "{output:?}");
                }
                let text = String::from_utf8(output.stdout)?;
                assert!(text.contains(path), "{mode}/{preview}: {text}");
                assert_eq!(
                    text.contains("possibly_stale"),
                    check_workspace,
                    "{mode}/{preview}: {text}"
                );
                for excluded in [
                    "excludedbefore",
                    "excludedafter",
                    "sectionbefore",
                    "sectionafter",
                    "changedondisk",
                ] {
                    assert!(!text.contains(excluded), "{mode}/{preview}: {text}");
                }
                if matches!(preview, "full" | "detail") {
                    assert!(text.contains("quasarneedle"), "{text}");
                    assert!(text.contains("entitybegin"), "{text}");
                    assert!(text.contains("entityend"), "{text}");
                } else {
                    assert!(!text.contains("entityend"), "{preview}: {text}");
                    assert!(text.lines().count() < 25, "bounded preview: {text}");
                }
                if preview == "full" {
                    let first = prefix.lines().count() + 1;
                    for (offset, line) in entity.lines().enumerate() {
                        if !line.is_empty() {
                            assert!(
                                text.contains(&format!("  {}: {line}\n", first + offset)),
                                "{text}"
                            );
                        }
                    }
                    assert!(text.contains("#1 ") && !text.contains("#2 "), "{text}");
                }
                outputs.push(text);
            }
            assert_eq!(outputs[0], outputs[1], "{path}/{preview}");
            assert_eq!(
                outputs[2], outputs[3],
                "checked auto/server {path}/{preview}"
            );
            if matches!(preview, "short" | "full") {
                let reply = bridge.request(&json!({
                    "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": "zvec_grep_search", "arguments": {
                        "root": root, "fts": ["quasarneedle"], "globs": [{"pattern":path}],
                        "limit": 1, "autoUpdate": false, "preview": preview
                    } }
                }))?;
                assert_eq!(reply["result"]["isError"], false, "{reply}");
                let text = reply["result"]["content"][0]["text"]
                    .as_str()
                    .ok_or("missing MCP preview")?;
                // Runtime refresh counters may differ; the stored source preview must not.
                assert!(text.starts_with("freshness: possibly_stale\n"), "{text}");
                let (_, body) = text.split_once("\n\n").ok_or("missing diagnostics")?;
                assert_eq!(body, outputs[2], "checked auto/MCP {path}/{preview}");
            }
        }
    }
    Ok(())
}
