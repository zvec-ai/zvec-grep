//! Unqualified member calls inside the same C++ class.
//!
//! AACR-Bench `opencv__opencv@e3e45c8`: `--callers print_info` answered
//! `No resolved call sites` although `D3D9WinApp` calls
//! `print_info(pSurface, mode, ...)` without `this->`
//! (`samples/directx/d3d9_interop.cpp:209`, definition on line 237).
//!
//! The fixture keeps the three spellings side by side: `this->print_info(...)`
//! and `w.print_info(...)` resolve, the bare call on line 5 does not. The
//! passing test pins the two working spellings so the ignored test cannot pass
//! for the wrong reason.

#[allow(dead_code)]
mod support;

use std::fs;

use serde_json::Value;
use support::{EmbeddingServer, configure_remote_model, index_options};
use zg_engine::{ZvecGrep, api::relationships::RelationshipOptions};

const SOURCE: &str = "class Widget {\n\
public:\n\
    void draw() {\n\
        this->print_info(1);\n\
        print_info(2);\n\
        Widget w;\n\
        w.print_info(3);\n\
    }\n\
    void print_info(int value) { (void)value; }\n\
};\n";

/// Returns the caller edges of `Widget::print_info` as `(symbol, line)` pairs.
async fn caller_edges() -> Vec<(String, u64)> {
    let temporary = tempfile::tempdir().expect("workspace");
    let root = temporary.path().canonicalize().expect("canonical root");
    fs::write(root.join("widget.cpp"), SOURCE).expect("source");
    let server = EmbeddingServer::start().expect("embedding server");
    configure_remote_model(&root, server.address).expect("embedding configuration");
    let engine = ZvecGrep::new();
    let mut options = index_options(&root);
    options.graph_indexing = Some(true);
    options.rebuild = true;
    let indexed = engine.index(options).await.expect("index sources");
    assert_eq!(indexed.files_failed, 0, "{indexed:?}");
    let result = engine
        .callers(RelationshipOptions {
            root: Some(root.clone()),
            symbol: "Widget::print_info".into(),
            limit: Some(50),
            ..RelationshipOptions::default()
        })
        .await
        .expect("query callers");
    let actual = serde_json::to_value(result.matches).expect("serialize matches");
    engine.close();
    edges(&actual)
}

fn edges(matches: &Value) -> Vec<(String, u64)> {
    matches
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|matched| matched.get("edges"))
        .filter_map(Value::as_array)
        .flatten()
        .map(|edge| {
            let name = edge
                .get("symbol")
                .and_then(|symbol| symbol.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("<anonymous>")
                .to_owned();
            let line = edge.get("line").and_then(Value::as_u64).unwrap_or(0);
            (name, line)
        })
        .collect()
}

/// Control: `this->print_info(...)` and `w.print_info(...)` both resolve.
#[tokio::test]
async fn qualified_and_object_receiver_call_edges_resolve() {
    let found = caller_edges().await;
    assert!(
        found.iter().any(|(_, line)| *line == 4),
        "missing `this->print_info` edge, got {found:?}"
    );
    assert!(
        found.iter().any(|(_, line)| *line == 7),
        "missing `w.print_info` edge, got {found:?}"
    );
}

/// Expected: the bare `print_info(2);` call on line 5 also produces an edge.
#[tokio::test]
#[ignore = "known gap: bare same-class member call produces no caller edge"]
async fn bare_member_call_produces_caller_edge() {
    let found = caller_edges().await;
    assert!(
        found.iter().any(|(_, line)| *line == 5),
        "missing bare `print_info` edge, got {found:?}"
    );
}
