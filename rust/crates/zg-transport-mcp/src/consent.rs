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

pub(crate) const WORKSPACE_SCOPE: &str = "Workspace approval allows any remote embedding model at any endpoint to receive text, code, images and queries from this workspace, including future watcher updates. MCP can only use services configured locally.";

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
    provider: &dyn crate::IndexOperationProvider,
) -> Result<Vec<QueryAuthorization>, EngineError> {
    let mut options = options.clone();
    options.signal = Some(signal.clone());
    provider.query_authorizations(options).await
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
    let disclosures = targets
        .iter()
        .cloned()
        .map(index_disclosure)
        .collect::<Vec<_>>();
    let decision = ask(&disclosures, false, "", context).await?;
    if index_targets(options, &context.ct).await? != targets {
        return Err(EngineError::permission_denied(
            "Workspace authorization scope changed while awaiting consent; retry to review all destinations",
        ));
    }
    options.root = Some(targets[0].root.clone());
    apply(decision, &targets, options)
}

pub(crate) async fn search(
    options: &mut ContextOptions,
    image_path: Option<&std::path::Path>,
    context: &RequestContext<RoleServer>,
    provider: &dyn crate::IndexOperationProvider,
) -> Result<(), EngineError> {
    let targets = query_targets(options, &context.ct, provider).await?;
    if targets.is_empty() {
        return Ok(());
    }
    let image = image_disclosure(&targets, options, image_path);
    let decision = ask(&targets, options.can_use_fts_only(), &image, context).await?;
    if decision == Decision::FtsOnly {
        zg_app::use_fts_only(options);
        return Ok(());
    }
    if query_targets(options, &context.ct, provider).await? != targets {
        return Err(EngineError::permission_denied(
            "Workspace authorization scope changed while awaiting consent; retry to review all destinations",
        ));
    }
    if decision == Decision::Workspace {
        authorization::grant_index(&targets[0].target)?;
    } else {
        for required in &targets {
            options.authorize_once(required);
        }
    }
    Ok(())
}

fn apply(
    decision: Decision,
    targets: &[IndexAuthorization],
    options: &mut IndexOptions,
) -> Result<(), EngineError> {
    match decision {
        Decision::Workspace if options.index_dir.is_none() => {
            authorization::grant_index(&targets[0])?;
        }
        Decision::Once | Decision::Workspace => {
            options.save_workspace_grant = decision == Decision::Workspace;
            options.authorized_remote.extend_from_slice(targets);
        }
        Decision::FtsOnly => {
            return Err(EngineError::permission_denied(
                "FTS-only consent cannot authorize indexing",
            ));
        }
    }
    Ok(())
}

fn image_disclosure(
    targets: &[QueryAuthorization],
    options: &ContextOptions,
    path: Option<&std::path::Path>,
) -> String {
    let Some(crate::QueryImage::Bytes { data, .. }) = &options.query_image else {
        return String::new();
    };
    if !targets.iter().any(|target| target.query_image) {
        return String::new();
    }
    let source = match path {
        Some(relative) => format!(
            "workspace path \"{}\"",
            relative.to_string_lossy().escape_debug()
        ),
        None => "inline data".to_owned(),
    };
    format!("Query image source: {source} ({} bytes). ", data.len())
}

fn disclosure(required: &QueryAuthorization) -> String {
    let QueryAuthorization {
        target,
        query_text,
        query_image,
        workspace_content,
        workspace_images,
    } = required;
    let data_scope_note = if target
        .data_scopes
        .contains(&authorization::AuthorizationDataScope::DocumentMedia)
    {
        " Data categories: text/code and embedded document images/formulas (document_media)."
    } else {
        " Data categories: text/code."
    };
    format!(
        "Destination: {} (host: {}). Model: {}. Workspace: {}. Source roots: {}. Query text sent: {query_text}. Query image sent: {query_image}. Workspace content sent for indexing/refresh: {workspace_content}. Workspace images sent: {workspace_images}.{data_scope_note}",
        target.endpoint,
        target.endpoint_host,
        target.model,
        zg_app::output_path(&target.root).display(),
        target
            .workspace_roots
            .iter()
            .map(|root| zg_app::output_path(root).display().to_string())
            .collect::<Vec<_>>()
            .join(", "),
    )
}

async fn ask(
    targets: &[QueryAuthorization],
    allow_fts: bool,
    image: &str,
    context: &RequestContext<RoleServer>,
) -> Result<Decision, EngineError> {
    if context.ct.is_cancelled() {
        return Err(EngineError::cancelled("MCP authorization was cancelled"));
    }
    if let Some(approval) = context.extensions.get::<ContinuationApproval>() {
        if approval.targets == targets {
            return Ok(approval.decision);
        }
        return Err(EngineError::permission_denied(
            "Remote authorization scope changed; retry consent",
        ));
    }
    let scope = targets
        .iter()
        .map(disclosure)
        .collect::<Vec<_>>()
        .join("\n");
    let supported = context
        .client_capabilities()
        .and_then(|caps| caps.elicitation)
        .is_some_and(|cap| cap.form.is_some() || cap.url.is_none());
    if !supported {
        return Err(EngineError::permission_denied(format!(
            "{image}{scope} {}",
            unsupported_elicitation_message(&targets[0].target, allow_fts)?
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
            "description": format!("Allow once covers this operation only. {WORKSPACE_SCOPE}{fallback} Cancel to send nothing.")
        }}, "required": ["choice"]
    });
    let message = format!(
        "Allow remote embedding?\n{image}{scope}\n{WORKSPACE_SCOPE} Do not enter credentials in this form."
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
    if !allow_fts && !grant_targets_root {
        let storage = target
            .index_dir
            .as_deref()
            .map_or_else(String::new, |path| {
                format!(" --index-dir \"{}\"", zg_app::output_path(path).display())
            });
        return format!(
            "This MCP client cannot request consent. Run `zg --index \"{}\"{storage}` in a terminal with the same model and endpoint settings, preserving any scan/index options. Use `--allow-remote` for one build.",
            zg_app::output_path(&target.root).display(),
        );
    }
    let fallback = if allow_fts {
        " Alternatively, use FTS with autoUpdate: false."
    } else {
        ""
    };
    format!(
        "This MCP client cannot request consent. {WORKSPACE_SCOPE} To approve, run `zg --auth grant \"{}\" --capability embedding --scope workspace` in a terminal.{fallback}",
        zg_app::output_path(&target.root).display(),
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
                data_scopes: vec![authorization::AuthorizationDataScope::TextCode],
            };
            let disclosure = QueryAuthorization {
                target,
                query_text: true,
                query_image: false,
                workspace_images: false,
                workspace_content: true,
            };
            let mut vision = disclosure.clone();
            vision.target.model = "remote/vision".into();
            vision.target.endpoint = "https://vision.example.test/v2".into();
            vision.target.endpoint_host = "vision.example.test".into();
            vision.target.images = true;
            vision.workspace_images = true;
            vision.query_image = true;
            let targets = [disclosure, vision];
            let options = ContextOptions {
                query_image: Some(crate::QueryImage::Bytes {
                    format: crate::FileFormat::Png,
                    data: b"secret".to_vec(),
                }),
                ..ContextOptions::default()
            };
            let image = image_disclosure(&targets, &options, None);
            Ok(match ask(&targets, true, &image, &context).await {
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
            assert!(message.contains("https://vision.example.test/v2"));
            assert!(message.contains("remote/vision"));
            assert!(message.contains("Workspace images sent: true"));
            assert!(message.contains("Query image source: inline data (6 bytes)"));
            assert!(!message.contains("secret") && !message.contains("c2VjcmV0"));
            assert!(message.contains("any remote embedding model at any endpoint"));
            assert!(message.contains("future watcher updates"));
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
    fn once_consent_records_only_the_disclosed_destinations() {
        let target = IndexAuthorization {
            images: false,
            index_dir: None,
            root: std::env::temp_dir().join("consent-workspace"),
            workspace_roots: vec![std::env::temp_dir().join("consent-workspace")],
            model: "qwen/text-embedding-v4".into(),
            endpoint: "https://embedding.example.test/v1".into(),
            endpoint_host: "embedding.example.test".into(),
            data_scopes: vec![authorization::AuthorizationDataScope::TextCode],
        };
        let mut approved = IndexOptions::default();
        let targets = [
            target.clone(),
            IndexAuthorization {
                model: "qwen/qwen3-vl-embedding".into(),
                images: true,
                ..target
            },
        ];
        apply(Decision::Once, &targets, &mut approved).expect("once");
        assert_eq!(approved.authorized_remote, targets);
        assert!(!approved.save_workspace_grant);
    }

    #[test]
    fn unsupported_elicitation_guidance_matches_operation_and_storage_state() {
        let external = IndexAuthorization {
            data_scopes: vec![authorization::AuthorizationDataScope::TextCode],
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
        assert_eq!(image_msg, registered_external_msg);
        assert!(!image_msg.contains("--embedding"));
        assert!(!image_msg.contains("--endpoint"));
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

    #[tokio::test]
    async fn t24_wire_consent_discloses_document_media_scope() {
        struct MediaConsentServer;
        impl ServerHandler for MediaConsentServer {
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
                    root: std::env::temp_dir().join("media-consent-ws"),
                    workspace_roots: vec![std::env::temp_dir().join("media-consent-ws")],
                    model: "qwen/qwen3-vl-embedding".into(),
                    endpoint: "https://embedding.example.test/v1".into(),
                    endpoint_host: "embedding.example.test".into(),
                    data_scopes: vec![
                        authorization::AuthorizationDataScope::TextCode,
                        authorization::AuthorizationDataScope::DocumentMedia,
                    ],
                };
                let scope = QueryAuthorization {
                    target,
                    query_text: false,
                    query_image: false,
                    workspace_content: true,
                    workspace_images: false,
                };
                Ok(match ask(&[scope], false, "", &context).await {
                    Ok(choice) => {
                        CallToolResult::success(vec![ContentBlock::text(format!("{choice:?}"))])
                    }
                    Err(error) => super::super::error_result(&error),
                }
                .into())
            }
        }
        struct CapturingClient(Arc<std::sync::Mutex<String>>);
        impl ClientHandler for CapturingClient {
            fn get_info(&self) -> ClientInfo {
                let mut caps = ClientCapabilities::default();
                caps.elicitation =
                    Some(ElicitationCapability::new().with_form(FormElicitationCapability::new()));
                ClientInfo::new(caps, Implementation::new("media-client", "1"))
            }
            fn create_elicitation(
                &self,
                request: ElicitRequestParams,
                _context: RequestContext<RoleClient>,
            ) -> impl Future<Output = Result<ElicitResult, rmcp::ErrorData>> {
                if let ElicitRequestParams::FormElicitationParams { message, .. } = request {
                    *self.0.lock().expect("msg") = message;
                }
                std::future::ready(Ok(ElicitResult::new(ElicitationAction::Accept)
                    .with_content(serde_json::json!({"choice": "once"}))))
            }
        }

        let captured = Arc::new(std::sync::Mutex::new(String::new()));
        let (server_io, client_io) = tokio::io::duplex(8192);
        let task = tokio::spawn(async move {
            MediaConsentServer
                .serve(server_io)
                .await
                .expect("server")
                .waiting()
                .await
        });
        let client = CapturingClient(Arc::clone(&captured))
            .serve(client_io)
            .await
            .expect("client");
        let reply = client
            .call_tool(CallToolRequestParams::new("consent"))
            .await
            .expect("call");
        assert!(!reply.is_error.unwrap_or(false));
        let msg = captured.lock().expect("msg").clone();
        assert!(
            msg.contains("document_media"),
            "must disclose document_media: {msg}"
        );
        client.cancel().await.expect("close");
        task.await.expect("task").expect("stop");
    }
}
