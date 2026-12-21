//! Remote embedding consent uses the same workspace grants as the CLI.

mod continuation;
use continuation::ContinuationApproval;
pub(crate) use continuation::ContinuationState;

use rmcp::{
    RoleServer,
    model::{ElicitRequestParams, ElicitResult, ElicitationAction},
    service::RequestContext,
};
use tokio_util::sync::CancellationToken;
use zg_engine::{
    EngineError,
    api::{context::ContextOptions, index::IndexOptions},
    authorization::{self, IndexAuthorization, QueryAuthorization},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Decision {
    Once,
    Workspace,
    FtsOnly,
}

/// Discovering remote work can scan and extract changed files.
async fn preflight<T: Send + 'static>(
    signal: &CancellationToken,
    resolve: impl FnOnce(CancellationToken) -> Result<T, EngineError> + Send + 'static,
) -> Result<T, EngineError> {
    let child = signal.child_token();
    let _guard = child.clone().drop_guard();
    let worker = async move {
        tokio::task::spawn_blocking(move || resolve(child))
            .await
            .map_err(|error| {
                EngineError::internal(format!("Authorization worker failed: {error}"))
            })?
    };
    tokio::select! {
        biased;
        () = signal.cancelled() => Err(EngineError::cancelled("MCP authorization was cancelled")),
        result = worker => result,
    }
}

pub(crate) async fn index_targets(
    options: &IndexOptions,
    signal: &CancellationToken,
) -> Result<Vec<IndexAuthorization>, EngineError> {
    let mut options = options.clone();
    preflight(signal, move |child| {
        options.signal = Some(child);
        authorization::index_authorizations(&options)
    })
    .await
}

async fn query_targets(
    options: &ContextOptions,
    signal: &CancellationToken,
) -> Result<Vec<authorization::QueryAuthorization>, EngineError> {
    let mut options = options.clone();
    preflight(signal, move |child| {
        options.signal = Some(child);
        authorization::query_authorizations(&options)
    })
    .await
}

fn index_disclosure(target: IndexAuthorization) -> QueryAuthorization {
    QueryAuthorization {
        workspace_images: target.images,
        target,
        query_text: false,
        query_image: false,
        workspace_content: true,
    }
}

pub(crate) async fn index(
    options: &mut IndexOptions,
    context: &RequestContext<RoleServer>,
) -> Result<(), EngineError> {
    let targets = index_targets(options, &context.ct).await?;
    if targets.is_empty() {
        return Ok(());
    }
    let mut decisions = Vec::new();
    for target in &targets {
        decisions.push(ask(&index_disclosure(target.clone()), false, context).await?);
    }
    if index_targets(options, &context.ct).await? != targets {
        return Err(EngineError::permission_denied(
            "Workspace authorization scope changed while awaiting consent; retry to review all destinations",
        ));
    }
    for (target, decision) in targets.iter().zip(decisions) {
        apply(decision, target, &mut options.authorized_remote)?;
    }
    options.root = Some(targets[0].root.clone());
    Ok(())
}

pub(crate) async fn search(
    options: &mut ContextOptions,
    context: &RequestContext<RoleServer>,
) -> Result<(), EngineError> {
    let targets = query_targets(options, &context.ct).await?;
    if targets.is_empty() {
        return Ok(());
    }
    let mut decisions = Vec::new();
    for required in &targets {
        let decision = ask(required, options.can_use_fts_only(), context).await?;
        if decision == Decision::FtsOnly {
            zg_cli::use_fts_only(options);
            return Ok(());
        }
        decisions.push(decision);
    }
    if query_targets(options, &context.ct).await? != targets {
        return Err(EngineError::permission_denied(
            "Workspace authorization scope changed while awaiting consent; retry to review all destinations",
        ));
    }
    for (required, decision) in targets.iter().zip(decisions) {
        match decision {
            Decision::Once => options.authorize_once(required),
            Decision::Workspace => authorization::grant_index(&required.target)?,
            Decision::FtsOnly => unreachable!("FTS-only returns before applying grants"),
        }
    }
    Ok(())
}

fn apply(
    decision: Decision,
    target: &IndexAuthorization,
    authorized_remote: &mut Vec<IndexAuthorization>,
) -> Result<(), EngineError> {
    match decision {
        Decision::Once => authorized_remote.push(target.clone()),
        Decision::Workspace => authorization::grant_index(target)?,
        Decision::FtsOnly => {
            return Err(EngineError::permission_denied(
                "FTS-only consent cannot authorize indexing",
            ));
        }
    }
    Ok(())
}

async fn ask(
    required: &QueryAuthorization,
    allow_fts: bool,
    context: &RequestContext<RoleServer>,
) -> Result<Decision, EngineError> {
    if context.ct.is_cancelled() {
        return Err(EngineError::cancelled("MCP authorization was cancelled"));
    }
    if let Some(approval) = context.extensions.get::<ContinuationApproval>() {
        if approval.targets.contains(required) {
            return Ok(approval.decision);
        }
        return Err(EngineError::permission_denied(
            "Remote authorization scope changed; retry consent",
        ));
    }
    let QueryAuthorization {
        target,
        query_text,
        query_image,
        workspace_content,
        workspace_images,
    } = required;
    let scope = format!(
        "Destination: {} (host: {}). Model: {}. Workspace: {}. Source roots: {}. Query text sent: {query_text}. Query image sent: {query_image}. Workspace content sent for indexing/refresh: {workspace_content}. Workspace images sent: {workspace_images}.",
        target.endpoint,
        target.endpoint_host,
        target.model,
        zg_cli::output_path(&target.root).display(),
        target
            .workspace_roots
            .iter()
            .map(|root| zg_cli::output_path(root).display().to_string())
            .collect::<Vec<_>>()
            .join(", "),
    );
    let supported = context
        .client_capabilities()
        .and_then(|caps| caps.elicitation)
        .is_some_and(|cap| cap.form.is_some() || cap.url.is_none());
    if !supported {
        return Err(EngineError::permission_denied(format!(
            "{scope} {}",
            unsupported_elicitation_message(target, allow_fts)?
        )));
    }
    let mut choices = vec!["once", "workspace", "cancel"];
    if allow_fts {
        choices.insert(2, "fts_only");
    }
    let fallback = if allow_fts {
        " fts_only: lexical query without refresh."
    } else {
        ""
    };
    let requested_schema = serde_json::json!({
        "type": "object", "properties": {"choice": {
            "type": "string", "enum": choices,
            "description": format!("once: this operation only. workspace: persist consent for this root/model/endpoint and future watcher updates.{fallback} cancel: send nothing.")
        }}, "required": ["choice"]
    });
    let message = format!(
        "Allow remote embedding? {scope} Only explicit acceptance permits transmission. Do not enter credentials in this form."
    );
    let result = elicit_form(message, requested_schema, context).await?;
    decision(&result, allow_fts)
}

fn unsupported_elicitation_message(
    target: &IndexAuthorization,
    allow_fts: bool,
) -> Result<String, EngineError> {
    if allow_fts {
        return Ok(format_unsupported_elicitation_message(target, true, true));
    }
    let grant_targets_root = if target.index_dir.is_some() {
        zg_engine::workspace_location::is_registered(&target.root)?
    } else {
        zg_engine::authorization::status_snapshot(&target.root)?.root == target.root
    };
    Ok(format_unsupported_elicitation_message(
        target,
        false,
        grant_targets_root,
    ))
}

fn format_unsupported_elicitation_message(
    target: &IndexAuthorization,
    allow_fts: bool,
    grant_targets_root: bool,
) -> String {
    let model = if target.images {
        format!("image={}", target.model)
    } else {
        target.model.clone()
    };
    if !allow_fts && !grant_targets_root {
        if let Some(index_dir) = target.index_dir.as_deref() {
            return format!(
                "Remote embedding requires consent. This MCP client does not support form elicitation; run `zg --index \"{}\" --index-dir \"{}\" --embedding {} --endpoint \"{}\"` (preserving any scan/index options) interactively in a terminal or pass `--allow-remote` for the initial external build.",
                zg_cli::output_path(&target.root).display(),
                zg_cli::output_path(index_dir).display(),
                model,
                target.endpoint,
            );
        }
        return format!(
            "Remote embedding requires consent. This MCP client does not support form elicitation; run `zg --index \"{}\" --embedding {} --endpoint \"{}\"` (preserving any scan/index options) interactively in a terminal or pass `--allow-remote` for the initial nested build.",
            zg_cli::output_path(&target.root).display(),
            model,
            target.endpoint,
        );
    }
    let fallback = if allow_fts {
        " Alternatively, use FTS with autoUpdate: false."
    } else {
        ""
    };
    format!(
        "Remote embedding requires consent. This MCP client does not support form elicitation; run `zg --auth grant \"{}\" --capability embedding --scope workspace --embedding {} --endpoint \"{}\"` in a terminal.{fallback}",
        zg_cli::output_path(&target.root).display(),
        model,
        target.endpoint,
    )
}

pub(crate) async fn elicit_form(
    message: String,
    requested_schema: serde_json::Value,
    context: &RequestContext<RoleServer>,
) -> Result<ElicitResult, EngineError> {
    let mut handle = context
        .peer
        .send_cancellable_request(
            rmcp::model::ServerRequest::ElicitRequest(rmcp::model::Request::new(
                ElicitRequestParams::FormElicitationParams {
                    meta: None,
                    message,
                    requested_schema: serde_json::from_value(requested_schema).map_err(
                        |error| {
                            EngineError::internal(format!("Invalid interaction schema: {error}"))
                        },
                    )?,
                },
            )),
            rmcp::service::PeerRequestOptions::no_options(),
        )
        .await
        .map_err(|_| EngineError::permission_denied("Remote consent could not be requested"))?;
    let result = tokio::select! {
        biased;
        () = context.ct.cancelled() => {
            let _ = handle.cancel(Some("Originating MCP request cancelled".into())).await;
            return Err(EngineError::cancelled("MCP authorization was cancelled"));
        },
        () = tokio::time::sleep(std::time::Duration::from_secs(300)) => {
            let _ = handle.cancel(Some("Remote consent timed out".into())).await;
            return Err(EngineError::permission_denied("Remote consent timed out; no authorization was granted"));
        },
        result = &mut handle.rx => match result {
            Ok(Ok(rmcp::model::ClientResult::ElicitResult(result))) => result,
            _ => return Err(EngineError::permission_denied("Remote consent could not be obtained; no authorization was granted")),
        },
    };
    if context.ct.is_cancelled() {
        return Err(EngineError::cancelled("MCP authorization was cancelled"));
    }
    Ok(result)
}

fn decision(result: &ElicitResult, allow_fts: bool) -> Result<Decision, EngineError> {
    if result.action == ElicitationAction::Accept {
        match result
            .content
            .as_ref()
            .and_then(|value| value.get("choice"))
            .and_then(serde_json::Value::as_str)
        {
            Some("once") => return Ok(Decision::Once),
            Some("workspace") => return Ok(Decision::Workspace),
            Some("fts_only") if allow_fts => return Ok(Decision::FtsOnly),
            _ => {}
        }
    }
    Err(EngineError::permission_denied(
        "Remote embedding consent was declined, cancelled, or invalid; no authorization was granted",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::{ClientHandler, RoleClient, ServerHandler, ServiceExt, model::*};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct ConsentServer;

    impl ServerHandler for ConsentServer {
        fn get_info(&self) -> ServerInfo {
            ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
        }

        async fn call_tool(
            &self,
            _request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, rmcp::ErrorData> {
            let target = IndexAuthorization {
                images: false,
                index_dir: None,
                root: std::env::temp_dir().join("consent-workspace"),
                workspace_roots: vec![std::env::temp_dir().join("consent-source")],
                model: "remote/test-model".into(),
                endpoint: "https://embedding.example.test/v1".into(),
                endpoint_host: "embedding.example.test".into(),
            };
            let disclosure = QueryAuthorization {
                target,
                query_text: true,
                query_image: false,
                workspace_images: false,
                workspace_content: true,
            };
            Ok(match ask(&disclosure, true, &context).await {
                Ok(choice) => {
                    CallToolResult::success(vec![ContentBlock::text(format!("{choice:?}"))])
                }
                Err(error) => super::super::error_result(&error),
            }
            .into())
        }
    }

    struct ConsentClient {
        capability: Option<ElicitationCapability>,
        result: ElicitResult,
        calls: Arc<AtomicUsize>,
    }

    struct WaitingClient {
        prompted: Arc<tokio::sync::Notify>,
        cancelled: Arc<tokio::sync::Notify>,
        signal: tokio_util::sync::CancellationToken,
        request_id: std::sync::Mutex<Option<RequestId>>,
    }

    impl ClientHandler for WaitingClient {
        fn get_info(&self) -> ClientInfo {
            let mut capabilities = ClientCapabilities::default();
            capabilities.elicitation =
                Some(ElicitationCapability::new().with_form(FormElicitationCapability::new()));
            ClientInfo::new(capabilities, Implementation::new("waiting-client", "1"))
        }

        async fn create_elicitation(
            &self,
            _request: ElicitRequestParams,
            context: RequestContext<RoleClient>,
        ) -> Result<ElicitResult, rmcp::ErrorData> {
            *self.request_id.lock().expect("request id") = Some(context.id);
            self.prompted.notify_one();
            self.signal.cancelled().await;
            Ok(ElicitResult::new(ElicitationAction::Cancel))
        }

        fn on_cancelled(
            &self,
            params: CancelledNotificationParam,
            _context: rmcp::service::NotificationContext<RoleClient>,
        ) -> impl Future<Output = ()> {
            assert_eq!(
                params.request_id,
                *self.request_id.lock().expect("request id")
            );
            self.signal.cancel();
            self.cancelled.notify_one();
            std::future::ready(())
        }
    }

    #[tokio::test]
    async fn cancelling_the_tool_also_cancels_the_pending_consent_form() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let prompted = Arc::new(tokio::sync::Notify::new());
            let cancelled = Arc::new(tokio::sync::Notify::new());
            let (server_io, client_io) = tokio::io::duplex(8192);
            let task = tokio::spawn(async move {
                ConsentServer
                    .serve(server_io)
                    .await
                    .expect("server")
                    .waiting()
                    .await
            });
            let client = WaitingClient {
                prompted: prompted.clone(),
                cancelled: cancelled.clone(),
                signal: tokio_util::sync::CancellationToken::new(),
                request_id: std::sync::Mutex::new(None),
            }
            .serve(client_io)
            .await
            .expect("client");
            let handle = client
                .send_cancellable_request(
                    ClientRequest::CallToolRequest(Request::new(CallToolRequestParams::new(
                        "consent",
                    ))),
                    rmcp::service::PeerRequestOptions::no_options(),
                )
                .await
                .expect("request");
            prompted.notified().await;
            handle
                .cancel(Some("cancel tool".into()))
                .await
                .expect("cancel");
            cancelled.notified().await;
            client.cancel().await.expect("close client");
            task.await.expect("server task").expect("server stop");
        })
        .await
        .expect("consent cancellation must terminate");
    }

    impl ClientHandler for ConsentClient {
        fn get_info(&self) -> ClientInfo {
            let mut capabilities = ClientCapabilities::default();
            capabilities.elicitation = self.capability.clone();
            ClientInfo::new(capabilities, Implementation::new("test-client", "1"))
        }

        fn create_elicitation(
            &self,
            request: ElicitRequestParams,
            _context: RequestContext<RoleClient>,
        ) -> impl Future<Output = Result<ElicitResult, rmcp::ErrorData>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let ElicitRequestParams::FormElicitationParams {
                message,
                requested_schema,
                ..
            } = request
            else {
                panic!("form expected");
            };
            assert!(message.contains("https://embedding.example.test/v1"));
            assert!(message.contains("remote/test-model"));
            assert!(message.contains("consent-source"));
            assert!(message.contains("Query text sent: true"));
            assert!(message.contains("indexing/refresh: true"));
            let schema = serde_json::json!(requested_schema);
            assert_eq!(schema["required"], serde_json::json!(["choice"]));
            assert_eq!(
                schema["properties"]["choice"]["enum"],
                serde_json::json!(["once", "workspace", "fts_only", "cancel"])
            );
            std::future::ready(Ok(self.result.clone()))
        }
    }

    #[tokio::test]
    async fn wire_consent_checks_capability_and_discloses_scope() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            for capability in [
                None,
                Some(ElicitationCapability::new().with_url(UrlElicitationCapability::new())),
                Some(ElicitationCapability::new()),
                Some(ElicitationCapability::new().with_form(FormElicitationCapability::new())),
            ] {
                for choice in ["once", "workspace", "fts_only", "cancel"] {
                    let supported = capability
                        .as_ref()
                        .is_some_and(|cap| cap.form.is_some() || cap.url.is_none());
                    let calls = Arc::new(AtomicUsize::new(0));
                    let (server_io, client_io) = tokio::io::duplex(8192);
                    let task = tokio::spawn(async move {
                        ConsentServer
                            .serve(server_io)
                            .await
                            .expect("server")
                            .waiting()
                            .await
                    });
                    let client = ConsentClient {
                        capability: capability.clone(),
                        result: ElicitResult::new(ElicitationAction::Accept)
                            .with_content(serde_json::json!({"choice": choice})),
                        calls: calls.clone(),
                    }
                    .serve(client_io)
                    .await
                    .expect("client");
                    let result = client
                        .call_tool(CallToolRequestParams::new("consent"))
                        .await
                        .expect("call");
                    assert_eq!(
                        result.is_error.unwrap_or(false),
                        !supported || choice == "cancel"
                    );
                    assert_eq!(calls.load(Ordering::SeqCst), usize::from(supported));
                    client.cancel().await.expect("close client");
                    task.await.expect("server task").expect("server stop");
                }
            }
        })
        .await
        .expect("protocol tests must terminate");
    }

    #[test]
    fn once_consent_records_only_the_disclosed_destination() {
        let target = IndexAuthorization {
            images: false,
            index_dir: None,
            root: std::env::temp_dir().join("consent-workspace"),
            workspace_roots: vec![std::env::temp_dir().join("consent-workspace")],
            model: "qwen/text-embedding-v4".into(),
            endpoint: "https://embedding.example.test/v1".into(),
            endpoint_host: "embedding.example.test".into(),
        };
        let mut approved = Vec::new();
        apply(Decision::Once, &target, &mut approved).expect("once");
        assert_eq!(approved, vec![target]);
    }

    #[test]
    fn unsupported_elicitation_guidance_matches_operation_and_storage_state() {
        let external = IndexAuthorization {
            images: false,
            index_dir: Some(std::env::temp_dir().join("external-index")),
            root: std::env::temp_dir().join("external-root"),
            workspace_roots: vec![std::env::temp_dir().join("external-root")],
            model: "qwen/text-embedding-v4".into(),
            endpoint: "https://embedding.example.test/v1".into(),
            endpoint_host: "embedding.example.test".into(),
        };
        let search_msg = format_unsupported_elicitation_message(&external, true, false);
        assert!(search_msg.contains("autoUpdate: false"), "{search_msg}");

        let unregistered_external_msg =
            format_unsupported_elicitation_message(&external, false, false);
        assert!(
            unregistered_external_msg.contains("--index-dir")
                && unregistered_external_msg.contains("--allow-remote")
                && unregistered_external_msg.contains("preserving any scan/index options"),
            "{unregistered_external_msg}"
        );
        assert!(
            !unregistered_external_msg.contains("zg --auth grant")
                && !unregistered_external_msg.contains("autoUpdate: false"),
            "{unregistered_external_msg}"
        );

        let registered_external_msg =
            format_unsupported_elicitation_message(&external, false, true);
        assert!(
            registered_external_msg.contains("zg --auth grant")
                && registered_external_msg.contains("--capability embedding --scope workspace")
                && !registered_external_msg.contains("--index-dir")
                && !registered_external_msg.contains("autoUpdate: false"),
            "{registered_external_msg}"
        );

        let image_target = IndexAuthorization {
            images: true,
            model: "qwen/qwen3-vl-embedding".into(),
            ..external.clone()
        };
        let image_msg = format_unsupported_elicitation_message(&image_target, false, true);
        assert!(image_msg.contains("--embedding image=qwen/qwen3-vl-embedding"));
        assert!(!image_msg.contains("FTS"));
        let default_index = IndexAuthorization {
            index_dir: None,
            ..external
        };
        let nested_default_msg =
            format_unsupported_elicitation_message(&default_index, false, false);
        assert!(
            nested_default_msg.contains("zg --index")
                && nested_default_msg.contains("--allow-remote")
                && nested_default_msg.contains("preserving any scan/index options")
                && !nested_default_msg.contains("--index-dir")
                && !nested_default_msg.contains("zg --auth grant"),
            "{nested_default_msg}"
        );

        let default_index_msg = format_unsupported_elicitation_message(&default_index, false, true);
        assert!(
            default_index_msg.contains("zg --auth grant")
                && default_index_msg.contains("--capability embedding --scope workspace")
                && !default_index_msg.contains("autoUpdate: false"),
            "{default_index_msg}"
        );
    }

    #[test]
    fn only_explicit_valid_acceptance_grants_consent() {
        for action in [
            ElicitationAction::Accept,
            ElicitationAction::Decline,
            ElicitationAction::Cancel,
        ] {
            for choice in ["once", "workspace", "fts_only", "cancel", "unexpected"] {
                let result = ElicitResult::new(action.clone())
                    .with_content(serde_json::json!({"choice": choice}));
                assert_eq!(
                    decision(&result, true).is_ok(),
                    action == ElicitationAction::Accept
                        && matches!(choice, "once" | "workspace" | "fts_only")
                );
                assert_eq!(
                    decision(&result, false).is_ok(),
                    action == ElicitationAction::Accept && matches!(choice, "once" | "workspace")
                );
            }
        }
        assert!(decision(&ElicitResult::new(ElicitationAction::Accept), true).is_err());
        assert!(
            decision(
                &ElicitResult::new(ElicitationAction::Accept)
                    .with_content(serde_json::json!({"choice": true})),
                true
            )
            .is_err()
        );
    }
}
