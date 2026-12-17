//! Member-receiver call edges.
//!
//! AACR-Bench `zg-proxy3` run (`alibaba__spring-ai-alibaba@4bc7305`): the
//! reviewer queried `--callers AgentConfig::getSystemPrompt` and received
//! `No resolved call sites`, although `AgentServiceImpl` calls
//! `entity.getSystemPrompt()` on a field whose type is declared in the same
//! package. The fixture reproduces the two-file shape (entity + service holding
//! the entity as a field).
//!
//! The shape resolves on the current engine, so this file guards it as a
//! regression test instead of recording a gap.

#[allow(dead_code)]
mod support;

use std::fs;

use serde_json::Value;
use support::{EmbeddingServer, configure_remote_model, index_options};
use zg_engine::{ZvecGrep, api::relationships::RelationshipOptions};

const ENTITY: &str = "package agent;\n\
public class DynamicAgentEntity {\n\
    private String systemPrompt = \"seed\";\n\
    public String getSystemPrompt() { return systemPrompt; }\n\
}\n";

const SERVICE: &str = "package agent;\n\
public class AgentServiceImpl {\n\
    private DynamicAgentEntity entity;\n\
    public void configure() {\n\
        this.entity.getSystemPrompt();\n\
    }\n\
}\n";

/// Returns the matched definitions and their caller edges for `symbol`.
async fn matches(symbol: &str) -> Value {
    let temporary = tempfile::tempdir().expect("workspace");
    let root = temporary.path().canonicalize().expect("canonical root");
    fs::write(root.join("DynamicAgentEntity.java"), ENTITY).expect("entity");
    fs::write(root.join("AgentServiceImpl.java"), SERVICE).expect("service");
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
    actual
}

fn caller_names(matches: &Value) -> Vec<String> {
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

/// Control: the bare method name resolves to the definition.
#[tokio::test]
async fn bare_method_name_resolves_definition() {
    let found = matches("getSystemPrompt").await;
    assert!(
        found.as_array().is_some_and(|items| !items.is_empty()),
        "bare name must resolve at least one entity, got {found}"
    );
}

/// Expected: the field-typed receiver produces an edge from `configure`.
#[tokio::test]
async fn field_receiver_produces_caller_edge() {
    let found = caller_names(&matches("DynamicAgentEntity::getSystemPrompt").await);
    assert!(
        found.iter().any(|name| name.contains("configure")),
        "expected AgentServiceImpl::configure among callers, got {found:?}"
    );
}
