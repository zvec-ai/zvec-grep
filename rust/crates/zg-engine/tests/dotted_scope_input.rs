//! Dotted scope input (`Type.member`) for relationship queries.
//!
//! Reviewers spell symbols the way the source reads: `DocumentService.get_by_ids`
//! (Python), `Model.Forward` (Go), `DifficultyCalculationUtils.SmoothstepBellCurve`
//! (C#). The `zg-proxy3` AACR-Bench run shows the dotted spelling failing where
//! the indexed form is `Type::member`:
//!
//! - `infiniflow__ragflow@7051234` `DocumentService.get_by_ids` -> `No matches`
//! - `browser-use__browser-use@0b21e50` `Browser._get_playwright_browser` -> `No matches`
//! - `vllm-project__vllm@3fe1893` `MultiModalProfiler.get_mm_num_tokens` -> `No matches`
//! - `ollama__ollama@b6002f6` `Model.Forward` -> `INVALID_ARGUMENT` (>10 definitions)
//!
//! The current engine accepts the dotted spelling, so these tests guard the
//! regression; the `::` spelling stays as the control.

#[allow(dead_code)]
mod support;

use std::fs;

use serde_json::Value;
use support::{EmbeddingServer, configure_remote_model, index_options};
use zg_engine::{ZvecGrep, api::relationships::RelationshipOptions};

async fn caller_names(files: &[(&str, &str)], symbol: &str) -> Vec<String> {
    let temporary = tempfile::tempdir().expect("workspace");
    let root = temporary.path().canonicalize().expect("canonical root");
    for (name, source) in files {
        fs::write(root.join(name), source).expect("fixture file");
    }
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
            symbol: symbol.into(),
            limit: Some(50),
            ..RelationshipOptions::default()
        })
        .await
        .expect("query callers");
    let actual = serde_json::to_value(result.matches).expect("serialize matches");
    engine.close();
    edges(&actual)
}

fn edges(matches: &Value) -> Vec<String> {
    matches
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|matched| matched.get("edges"))
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|edge| edge.get("symbol"))
        .filter_map(|symbol| symbol.get("name"))
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn python_files() -> Vec<(&'static str, &'static str)> {
    vec![(
        "svc.py",
        "class DocumentService:\n    def get_by_ids(self, ids):\n        return ids\n\ndef run():\n    svc = DocumentService()\n    return svc.get_by_ids([1])\n",
    )]
}

fn go_files() -> Vec<(&'static str, &'static str)> {
    vec![(
        "model.go",
        "package model\n\
         type Model struct{}\n\
         func (m *Model) Forward(s string) string { return s }\n\
         func Run(m *Model) string { return m.Forward(\"x\") }\n",
    )]
}

/// Control: the `::` spelling resolves and carries the caller edge.
#[tokio::test]
async fn double_colon_input_control_resolves() {
    let found = caller_names(&python_files(), "DocumentService::get_by_ids").await;
    assert!(
        found.iter().any(|name| name.contains("run")),
        "expected run among callers, got {found:?}"
    );
}

/// Expected: Python `Class.method` input resolves like `Class::method`.
#[tokio::test]
async fn dotted_python_input_resolves() {
    let found = caller_names(&python_files(), "DocumentService.get_by_ids").await;
    assert!(
        found.iter().any(|name| name.contains("run")),
        "expected run among callers, got {found:?}"
    );
}

/// Expected: Go dotted input is accepted instead of turning into an ambiguity.
#[tokio::test]
async fn dotted_go_input_resolves() {
    let found = caller_names(&go_files(), "Model.Forward").await;
    assert!(
        found.iter().any(|name| name.contains("Run")),
        "expected Run among callers, got {found:?}"
    );
}
