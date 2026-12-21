//! Managed-rg presentation preserves file paths, all matches and requested context.

use rmcp::model::{CallToolResult, ContentBlock};
use std::collections::BTreeMap;
use zg_engine::api::{
    context::{
        ContextResult,
        result::{ContentRange, ContextCoverage, ContextItem, ContextItemStatus, EmptyReason},
    },
    files::FilesResult,
};

pub(crate) fn files(reply: &FilesResult, limit: Option<usize>, null: bool) -> CallToolResult {
    let count = limit.unwrap_or(reply.paths.len()).min(reply.paths.len());
    let mut paths = String::new();
    for path in &reply.paths[..count] {
        paths.push_str(&path.to_string_lossy());
        paths.push(if null { '\0' } else { '\n' });
    }
    let mut content = vec![ContentBlock::text(paths)];
    if count < reply.paths.len() {
        content.push(ContentBlock::text("More files were omitted by the explicit output bound. Remove or increase the trailing `head` bound to see them."));
    }
    content.extend(
        reply
            .errors
            .iter()
            .map(|error| ContentBlock::text(format!("Error: {error}"))),
    );
    if reply.errors.is_empty() {
        CallToolResult::success(content)
    } else {
        CallToolResult::error(content)
    }
}

pub(crate) fn matching_files(reply: &ContextResult, limit: Option<usize>) -> String {
    let mut paths = BTreeMap::new();
    for item in &reply.items {
        *paths.entry(&item.relative_path).or_insert(false) |=
            item.status == ContextItemStatus::PossiblyStale;
    }
    let count = limit.unwrap_or(paths.len());
    let truncated = count < paths.len();
    let mut lines = Vec::new();
    let mut warnings = Vec::new();
    for (path, stale) in paths.into_iter().take(count) {
        let path = path.display().to_string();
        if stale {
            warnings.push(format!("Warning: {path} (status: possibly_stale)"));
        }
        lines.push(path);
    }
    if lines.is_empty() {
        lines.push(empty_result(reply).to_owned());
    }
    if truncated {
        lines.push("More files were omitted by the explicit output bound. Remove or increase the trailing `head` bound to see them.".to_owned());
    }
    lines.extend(warnings);
    lines.extend(zg_cli::rg_warnings(reply).map(|warning| format!("Warning: {warning}")));
    lines.join("\n")
}

fn empty_result(reply: &ContextResult) -> &'static str {
    if reply.diagnostics.empty_reason == Some(EmptyReason::NoSearchableFiles) {
        "No searchable files."
    } else {
        "No matches."
    }
}

pub(crate) fn format(reply: &ContextResult) -> String {
    let mut lines = Vec::new();
    let mut items: Vec<_> = reply.items.iter().collect();
    items.sort_by_key(|item| item.rank);
    let mut files: Vec<Vec<&ContextItem>> = Vec::new();
    for item in items {
        if let Some(group) = files
            .iter_mut()
            .find(|group| group[0].relative_path == item.relative_path)
        {
            group.push(item);
        } else {
            files.push(vec![item]);
        }
    }
    if files.is_empty() {
        lines.push(empty_result(reply).to_owned());
    }
    let revision = reply
        .diagnostics
        .rg
        .as_ref()
        .is_some_and(|rg| rg.revision.is_some());
    for file in files {
        lines.push(zg_cli::rg_path_heading(&file[0].relative_path, revision));
        lines.extend(source(&file).into_iter().map(|text| format!("  {text}")));
    }
    if reply.coverage == ContextCoverage::RgTruncated {
        lines.push("\nMore matches were omitted by the explicit output bound. Remove or increase the trailing `head` bound to see them.".to_owned());
    }
    lines.extend(zg_cli::rg_warnings(reply).map(|warning| format!("Warning: {warning}")));
    lines.join("\n")
}

fn source(items: &[&ContextItem]) -> Vec<String> {
    let mut numbered: BTreeMap<usize, (bool, String)> = BTreeMap::new();
    let mut unnumbered = Vec::new();
    for item in items {
        if let ContentRange::Pdf { pages, .. } = &item.range {
            unnumbered.push(format!(
                "pages: {}",
                pages
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            ));
            unnumbered.push("kind: text/native".to_owned());
            if item.status == ContextItemStatus::PossiblyStale {
                unnumbered.push("status: possibly_stale".to_owned());
            }
            for (index, (_, text)) in item.visible_content().enumerate() {
                if index > 0 {
                    unnumbered.push("  …".to_owned());
                }
                unnumbered.extend(text.trim_end().lines().map(|line| format!("  {line}")));
            }
            continue;
        }
        let matched = item.excerpt_range.as_ref().unwrap_or(&item.range);
        // A trailing newline is not an extra source line in rg's line-oriented output.
        for (offset, text) in item.content.lines().enumerate() {
            if let Some(first) = item.content_range.start_line() {
                let line = first + offset;
                let hit = matched.start_line().is_none_or(|first| line >= first)
                    && matched.last_line().is_none_or(|last| line <= last);
                numbered
                    .entry(line)
                    .and_modify(|(previous_hit, _)| *previous_hit |= hit)
                    .or_insert((hit, text.to_owned()));
            } else {
                unnumbered.push(format!("\t{text}"));
            }
        }
    }
    numbered
        .into_iter()
        .map(|(line, (hit, text))| format!("{line}{}\t{text}", if hit { ':' } else { '-' }))
        .chain(unnumbered)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn public_rg_tool_returns_plain_code_and_markdown_matches() {
        use std::sync::Arc;

        use rmcp::{ServiceExt, model::CallToolRequestParams};

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let directory = tempfile::tempdir().expect("source directory");
            std::fs::write(directory.path().join("notes.md"), "# Orchard\nneedle\nafter\n")
                .expect("Markdown source");
            std::fs::write(
                directory.path().join("source.rs"),
                "pub fn orchard() {\n    let fruit = \"needle\";\n}\n",
            )
            .expect("code source");
            let engine = Arc::new(zg_engine::ZvecGrep::new());
            let server = crate::ZvecGrepMcpServer::build(
                Arc::clone(&engine),
                crate::McpToolset::Full,
                None,
            );
            let (server_io, client_io) = tokio::io::duplex(4096);
            let task = tokio::spawn(async move {
                server.serve(server_io).await.expect("server").waiting().await
            });
            let client = ().serve(client_io).await.expect("client");
            let rg_request = |command: &str| {
                let mut request = CallToolRequestParams::new("zvec_grep_rg");
                request.arguments = serde_json::json!({
                    "root": directory.path(),
                    "command": command
                })
                .as_object()
                .cloned();
                request
            };
            for command in [
                "rg -L needle .",
                "rg --follow needle .",
                "rg --files -L",
                "rg --files --follow",
            ] {
                let error = client
                    .call_tool(rg_request(command))
                    .await
                    .expect_err("MCP rg rejects symlink following");
                assert!(error.to_string().contains("--follow"), "{error}");
            }
            let files = client.call_tool(rg_request("rg --files")).await.expect("file listing");
            assert!(!files.is_error.unwrap_or(false));
            let rmcp::model::ContentBlock::Text(content) = &files.content[0] else {
                panic!("file listing returns text")
            };
            assert_eq!(content.text, "notes.md\nsource.rs\n");
            let reply = client.call_tool(rg_request("rg -n -C 1 needle .")).await.expect("rg tool result");
            assert!(!reply.is_error.unwrap_or(false));
            assert!(reply.structured_content.is_none());
            assert_eq!(reply.content.len(), 1);
            let rmcp::model::ContentBlock::Text(content) = &reply.content[0] else {
                panic!("rg returns text")
            };
            assert_eq!(
                content.text,
                "notes.md\n  1-\t# Orchard\n  2:\tneedle\n  3-\tafter\nsource.rs\n  1-\tpub fn orchard() {\n  2:\t    let fruit = \"needle\";\n  3-\t}"
            );
            std::fs::write(directory.path().join("notes.md"), "needle\nneedle\n")
                .expect("duplicate matches");
            std::fs::write(directory.path().join("miss.txt"), "unrelated\n").expect("non-match");
            for (command, expected, truncated) in [
                ("rg -nl needle .", "notes.md\nsource.rs", false),
                ("rg --files-with-matches needle . | head -1", "notes.md", true),
                ("rg -l absent .", "No matches.", false),
            ] {
                let reply = client.call_tool(rg_request(command)).await.expect("matching file list");
                assert!(!reply.is_error.unwrap_or(false));
                let text = &reply.content[0].as_text().expect("file list text").text;
                if truncated {
                    let (files, notice) = text.split_once('\n').expect("truncation notice");
                    assert_eq!(files, expected);
                    assert!(notice.starts_with("More files were omitted"));
                } else {
                    assert_eq!(text, expected);
                }
            }
            assert!(!directory.path().join(".zvec-grep").exists());
            client.cancel().await.expect("close client");
            task.await.expect("server task").expect("server stop");
            engine.close();
        })
        .await
        .expect("rg protocol test terminates");
    }

    #[test]
    fn presents_structured_matches_as_plain_source_lines() {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../../compat/mcp/rg-presentation.json"))
                .expect("fixtures");
        let case = fixtures["cases"]
            .as_array()
            .expect("cases")
            .iter()
            .find(|case| case["id"] == "symbol")
            .expect("structured matches");
        for markdown in [false, true] {
            let mut value = case["result"].clone();
            if markdown {
                value["items"][0]["container"]["metadata"] = serde_json::json!({
                    "kind": "markdown", "heading": "Orchard", "level": 1, "scope": null
                });
            }
            let result: ContextResult = serde_json::from_value(value).expect("context");
            assert_eq!(
                format(&result),
                "src/sample.ts\n  10-\tbefore\n  11:\tneedle\n  12-\tafter"
            );
        }
    }

    #[test]
    fn search_warnings_are_visible_with_and_without_matches() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../compat/mcp/rg-presentation.json"))
                .expect("fixtures");
        let mut result: ContextResult =
            serde_json::from_value(fixture["cases"][0]["result"].clone()).expect("result");
        result.coverage = ContextCoverage::RgExhaustive;
        result.diagnostics.rg = Some(zg_engine::api::context::result::RgDiagnostics {
            revision: None,
            skipped_non_utf8_paths: std::num::NonZeroUsize::new(2),
            unindexed_files: vec!["manual.pdf".into()],
            index_warnings: vec![
                "Cannot read extraction index: permission denied; searching raw files instead."
                    .into(),
            ],
            backend: "grep".into(),
            command: "[embedded-grep]".into(),
            args: vec![],
            ignored_directories: vec![],
            missing_paths: vec![],
            searched_paths: vec![],
            limit: None,
            truncated: false,
        });
        for empty in [false, true] {
            if empty {
                result.items.clear();
            }
            let tool_result = crate::context_result_to_tool_result(&result);
            assert_ne!(tool_result.is_error, Some(true));
            let output = &tool_result.content[0]
                .as_text()
                .expect("text response")
                .text;
            assert!(
                output.contains("Warning: searching 1 files as raw content"),
                "{output}"
            );
            assert!(output.contains("zg --index"), "{output}");
            assert!(output.contains("Warning: skipped 2 Git paths"), "{output}");
            assert!(
                output.contains("Warning: Cannot read extraction index: permission denied"),
                "{output}"
            );
            if empty {
                assert!(output.starts_with("No matches."), "{output}");
            }
        }
    }

    #[tokio::test]
    async fn raw_search_only_warns_when_an_index_is_unreadable() {
        use zg_engine::api::context::ContextOptions;
        let directory = tempfile::tempdir().expect("workspace");
        std::fs::write(directory.path().join("raw.pdf"), "%PDF-1.7\nneedle").expect("PDF");
        let engine = zg_engine::ZvecGrep::new();
        for indexed in [false, true] {
            if indexed {
                std::fs::create_dir(directory.path().join(".zvec-grep")).expect("home");
                std::fs::write(
                    directory.path().join(".zvec-grep/manifest.json"),
                    "not JSON",
                )
                .expect("invalid index");
            }
            for query in ["needle", "absent"] {
                let reply = engine
                    .context(ContextOptions {
                        root: Some(directory.path().to_path_buf()),
                        query: Some(query.into()),
                        rg: true,
                        auto_update: false,
                        limit: None,
                        ..Default::default()
                    })
                    .await
                    .expect("raw search succeeds");
                let tool_result = crate::context_result_to_tool_result(&reply);
                assert_ne!(tool_result.is_error, Some(true));
                let text = &tool_result.content[0]
                    .as_text()
                    .expect("text response")
                    .text;
                assert_eq!(text.contains("Warning:"), indexed, "{text}");
                if indexed {
                    assert!(text.contains("manifest"), "{text}");
                    assert!(text.contains("raw files"), "{text}");
                }
                if query == "needle" {
                    assert!(text.contains("raw.pdf"), "{text}");
                } else {
                    assert!(text.starts_with("No matches."), "{text}");
                }
            }
        }
        engine.close();
    }

    fn pdf_rg_result() -> ContextResult {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../compat/mcp/rg-presentation.json"))
                .expect("fixtures");
        let mut result: ContextResult =
            serde_json::from_value(fixture["cases"][0]["result"].clone()).expect("result");
        result.items.truncate(1);
        result.coverage = ContextCoverage::RgExhaustive;
        let item = &mut result.items[0];
        item.relative_path = "manual.pdf".into();
        item.content = "first needle\nnot selected\nsecond needle\n".into();
        let range = |pages, start, end| ContentRange::Pdf {
            pages,
            start_byte_offset: start,
            end_byte_offset: end,
        };
        item.range = range(vec![2, 4], 0, item.content.len());
        item.content_range = range(vec![2, 3, 4], 0, item.content.len());
        item.content_windows = vec![
            range(vec![2], 0, 13),
            range(vec![4], 26, item.content.len()),
        ];
        item.status = ContextItemStatus::Fresh;
        item.match_ranges.clear();
        result
    }

    #[test]
    fn matching_files_warns_once_per_visible_stale_path() {
        let mut result = pdf_rg_result();
        let mut fresh = result.items[0].clone();
        fresh.relative_path = "guide.pdf".into();
        result.items[0].status = ContextItemStatus::PossiblyStale;
        result.items.push(fresh);
        result.items.push(result.items[0].clone());

        assert_eq!(
            matching_files(&result, None),
            "guide.pdf\nmanual.pdf\nWarning: manual.pdf (status: possibly_stale)"
        );
        let limited = matching_files(&result, Some(1));
        assert!(limited.starts_with("guide.pdf\nMore files were omitted"));
        assert!(!limited.contains("possibly_stale"));
    }

    #[test]
    fn pdf_rg_shows_matched_pages_and_omits_unselected_context() {
        let result = pdf_rg_result();
        assert_eq!(
            format(&result),
            "manual.pdf\n  pages: 2,4\n  kind: text/native\n    first needle\n    …\n    second needle"
        );
    }

    #[test]
    fn captured_rg_presentation_uses_plain_matches() {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../../compat/mcp/rg-presentation.json"))
                .expect("fixtures");
        for case in fixtures["cases"].as_array().expect("cases") {
            let result: ContextResult =
                serde_json::from_value(case["result"].clone()).expect("context");
            // Plain rg results retain source coordinates without the Node symbol headers.
            let expected = match case["id"].as_str() {
                Some("symbol") => "src/sample.ts\n  10-\tbefore\n  11:\tneedle\n  12-\tafter",
                Some("symbol-overlap") => {
                    "src/sample.ts\n  10-\tbefore\n  11:\tneedle\n  12:\tafter"
                }
                _ => case["expected"].as_str().expect("expected"),
            };
            assert_eq!(format(&result), expected, "{}", case["id"]);
        }
    }

    #[test]
    fn preserves_long_lines_all_context_and_explicit_truncation() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../compat/mcp/search-presentation.json");
        let mut result: ContextResult = serde_json::from_value(
            zg_testkit::load_mcp_search_cases(&path)
                .expect("fixtures")
                .remove(0)
                .result,
        )
        .expect("result");
        result.items.truncate(1);
        result.items[0].container = None;
        result.items[0].content = (1..=20)
            .map(|line| format!("line-{line}-{}", "x".repeat(200)))
            .collect::<Vec<_>>()
            .join("\n");
        result.coverage = ContextCoverage::RgTruncated;
        let text = format(&result);
        assert!(text.starts_with("src/sample.ts\n"));
        assert!(text.contains(&format!("line-20-{}", "x".repeat(200))));
        assert!(text.contains("More matches were omitted"));
        result.coverage = ContextCoverage::RgExhaustive;
        assert!(!format(&result).contains("More matches were omitted"));
    }
}
