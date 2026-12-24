//! HTTP wire commands, replies, and index progress shared by the daemon and its clients.
//!
//! These transport-only DTOs are intentionally separate from the in-process
//! `ZvecGrep` API.

use serde::{Deserialize, Serialize};
use zg_engine::ErrorReport;
use zg_engine::api::{
    context::{ContextOptions, ContextResult},
    definitions::{DefinitionOptions, DefinitionResult},
    index::{IndexOptions, IndexResult, progress::IndexProgress},
    info::{DropResult, InfoOptions, InfoResult},
    media::{ReadMediaOptions, ReadMediaResult},
    relationships::{RelationshipOptions, RelationshipResult},
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "request")]
pub enum DaemonCommand {
    IndexSetup(zg_engine::api::index::setup::IndexSetupOptions),
    Context(ContextOptions),
    FindDefinition(DefinitionOptions),
    Callers(RelationshipOptions),
    Callees(RelationshipOptions),
    Index(IndexOptions),
    IndexAuthorization(IndexOptions),
    QueryAuthorization(ContextOptions),
    GrantIndexAuthorization(zg_engine::authorization::IndexAuthorization),
    DropIndex(InfoOptions),
    Info(InfoOptions),
    ReadMedia(ReadMediaOptions),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "status", content = "value")]
pub enum ExecutionResult {
    Success(DaemonReply),
    Failure(ErrorReply),
}

/// Bounded, newline-delimited events returned by the streaming index endpoint.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum IndexStreamEvent {
    Progress(IndexProgress),
    Finished(ExecutionResult),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "reply")]
pub enum DaemonReply {
    IndexSetup(zg_engine::api::index::setup::IndexSetup),
    Context(Box<DaemonContextReply>),
    FindDefinition(DefinitionResult),
    Callers(RelationshipResult),
    Callees(RelationshipResult),
    Index(Box<IndexResult>),
    IndexAuthorization(Vec<zg_engine::authorization::IndexAuthorization>),
    QueryAuthorization(Vec<zg_engine::authorization::QueryAuthorization>),
    GrantIndexAuthorization,
    DropIndex(DropResult),
    Info(Box<InfoResult>),
    ReadMedia(Box<ReadMediaResult>),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct DaemonContextReply {
    #[serde(flatten)]
    pub result: ContextResult,
    /// The queried index had continuous, reconciled watcher coverage during the read.
    #[serde(default)]
    pub watcher_reconciled: bool,
}

impl DaemonContextReply {
    #[must_use]
    pub fn checked_workspace_status(&self) -> &'static str {
        if self.watcher_reconciled
            && self.result.freshness.as_deref() == Some("fresh")
            && self.result.indexing.is_none()
        {
            "fresh"
        } else {
            "possibly_stale"
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ErrorReply {
    #[serde(flatten)]
    pub report: ErrorReport,
    pub retryable: bool,
}

#[cfg(test)]
mod tests {
    use zg_engine::EngineError;
    use zg_engine::api::{
        context::ContextOptions,
        index::progress::{
            IndexEmbeddingProgress, IndexEmbeddingStage, IndexProgress, IndexProgressPhase,
        },
    };

    use super::{DaemonCommand, ErrorReply, ExecutionResult, IndexStreamEvent};

    #[test]
    fn drop_replies_preserve_cleanup_details() {
        for result in [
            super::DropResult::from(false),
            super::DropResult::from(true),
            super::DropResult {
                removed: true,
                removed_data: false,
                removed_mapping: true,
                missing_source: true,
                root: Some("/work/app".into()),
                storage_dir: Some("/cache/app".into()),
            },
        ] {
            let reply = super::DaemonReply::DropIndex(result.clone());
            let wire = serde_json::to_value(&reply).expect("encode drop result");
            assert_eq!(wire["reply"]["removed"], result.removed);
            assert_eq!(
                serde_json::from_value::<super::DaemonReply>(wire).expect("decode drop result"),
                reply
            );
        }
    }

    #[test]
    fn embedding_setup_keeps_the_v2_request_shape() {
        use zg_engine::api::index::setup::{IndexSetup, IndexSetupOptions};

        let options = IndexSetupOptions {
            root: Some("workspace".into()),
            scan: zg_engine::api::index::options::ScanRulesUpdate {
                include_hidden: Some(true),
                ..Default::default()
            },
            preferred_model: Some("local/bekko-256-int8".into()),
            ..Default::default()
        };
        let wire = serde_json::to_value(DaemonCommand::IndexSetup(options)).expect("request");
        assert_eq!(
            wire,
            serde_json::json!({
                "kind": "index_setup",
                "request": {
                    "model_cache": null,
                    "preferred_model": "local/bekko-256-int8",
                    "credential_available": false
                }
            })
        );
        let DaemonCommand::IndexSetup(decoded) = serde_json::from_value(wire).expect("v2 request")
        else {
            panic!("setup request")
        };
        assert!(decoded.root.is_none());
        assert_eq!(
            decoded.scan,
            zg_engine::api::index::options::ScanRulesUpdate::default()
        );
        let reply: IndexSetup = serde_json::from_value(serde_json::json!({
            "models": [], "default_model": "local/bekko-256-int8"
        }))
        .expect("v2 reply without selection metadata");
        assert!(reply.selection.is_none());
        assert!(!reply.supports_embedding_defaults);
    }

    #[test]
    fn indexing_and_authorization_keep_the_v2_request_shape() {
        let options = zg_engine::api::index::IndexOptions::default();
        let expected = serde_json::json!({
            "root": null, "rebuild": false, "reset_paths": false,
            "changes": [], "scan": {}, "embedding": null,
            "embedding_concurrency": null, "allow_remote": false,
            "api_key": null, "endpoint": null, "device": null, "model_cache": null
        });
        for command in [
            DaemonCommand::Index(options.clone()),
            DaemonCommand::IndexAuthorization(options),
        ] {
            let wire = serde_json::to_value(command).expect("request");
            assert_eq!(wire["request"], expected);
            serde_json::from_value::<DaemonCommand>(wire).expect("v2 request");
        }
    }

    #[test]
    fn negotiated_caller_defaults_remain_distinct_from_explicit_models() {
        use zg_engine::api::index::embedding::{EmbeddingSelection, EmbeddingSelectionSource};

        let options = zg_engine::api::index::IndexOptions {
            text_embedding: Some("qwen/qwen3-vl-embedding".into()),
            image_embedding: Some("default".into()),
            image_indexing: Some(zg_engine::api::index::options::ImageIndexing::Disabled),
            embedding_default: Some(EmbeddingSelection {
                model: "local/bekko-256-int8".into(),
                source: EmbeddingSelectionSource::Automatic,
                analysis: None,
            }),
            ..Default::default()
        };
        let wire = serde_json::to_value(DaemonCommand::Index(options.clone())).expect("request");
        assert!(wire["request"]["embedding"].is_null());
        assert_eq!(wire["request"]["text_embedding"], "qwen/qwen3-vl-embedding");
        assert_eq!(wire["request"]["image_embedding"], "default");
        assert_eq!(wire["request"]["image_indexing"], "disabled");
        assert_eq!(wire["request"]["embedding_default"]["source"], "automatic");
        assert_eq!(
            serde_json::from_value::<DaemonCommand>(wire).expect("request roundtrip"),
            DaemonCommand::Index(options)
        );
    }

    #[test]
    fn relationship_commands_and_replies_preserve_compact_payloads() {
        use zg_engine::api::relationships::{
            RelationshipEdge, RelationshipOptions, SymbolDefinition, SymbolRelationships,
        };
        let options = RelationshipOptions {
            root: Some("/workspace".into()),
            symbol: "Module::run".into(),
            kinds: Some(vec![
                zg_engine::api::relationships::GraphEdgeKind::Calls,
                zg_engine::api::relationships::GraphEdgeKind::Imports,
            ]),
            globs: vec!["src/main.rs".into()],
            limit: Some(2),
            ..RelationshipOptions::default()
        };
        for command in [
            DaemonCommand::Callers(options.clone()),
            DaemonCommand::Callees(options),
        ] {
            let encoded = serde_json::to_value(&command).expect("relationship command");
            assert!(encoded["request"].get("signal").is_none());
            assert_eq!(encoded["request"]["symbol"], "Module::run");
            assert_eq!(
                encoded["request"]["kinds"],
                serde_json::json!(["calls", "imports"])
            );
            assert_eq!(encoded["request"]["globs"][0]["pattern"], "src/main.rs");
            assert_eq!(
                serde_json::from_value::<DaemonCommand>(encoded).expect("decode command"),
                command
            );
        }
        let matches = vec![SymbolRelationships {
            symbol: SymbolDefinition {
                name: "Module::run".into(),
                file_path: "src/main.rs".into(),
                start_line: 3,
                end_line: 8,
            },
            truncated: true,
            edges: vec![RelationshipEdge {
                kind: zg_engine::api::relationships::GraphEdgeKind::Calls,
                direction: zg_engine::api::relationships::Direction::Out,
                file_path: "src/caller.rs".into(),
                symbol: None,
                line: Some(5),
                column: Some(0),
            }],
        }];
        let result = zg_engine::api::relationships::RelationshipResult {
            matches,
            suggestions: Vec::new(),
        };
        for reply in [
            super::DaemonReply::Callers(result.clone()),
            super::DaemonReply::Callees(result),
        ] {
            let encoded = serde_json::to_value(&reply).expect("relationship reply");
            assert_eq!(encoded["reply"]["matches"][0]["name"], "Module::run");
            assert_eq!(encoded["reply"]["matches"][0]["filePath"], "src/main.rs");
            assert_eq!(encoded["reply"]["matches"][0]["truncated"], true);
            assert_eq!(encoded["reply"]["matches"][0]["edges"][0]["kind"], "calls");
            assert_eq!(
                encoded["reply"]["matches"][0]["edges"][0]["direction"],
                "out"
            );
            assert!(encoded["reply"]["matches"][0]["edges"][0]["symbol"].is_null());
            assert_eq!(
                encoded["reply"]["matches"][0]["edges"][0]["filePath"],
                "src/caller.rs"
            );
            assert_eq!(
                serde_json::from_value::<super::DaemonReply>(encoded).expect("decode reply"),
                reply
            );
        }
    }

    #[test]
    fn relationship_replies_preserve_non_unicode_paths() {
        use std::{ffi::OsString, path::PathBuf};
        use zg_engine::api::relationships::{
            RelationshipEdge, RelationshipResult, SymbolDefinition, SymbolRelationships,
        };
        #[cfg(unix)]
        let path = {
            use std::os::unix::ffi::OsStringExt;
            PathBuf::from(OsString::from_vec(b"src/calls-\xff.rs".to_vec()))
        };
        #[cfg(windows)]
        let path = {
            use std::os::windows::ffi::OsStringExt;
            PathBuf::from(OsString::from_wide(&[0xd800, 0x2e, 0x72, 0x73]))
        };
        let symbol = SymbolDefinition {
            name: "run".into(),
            file_path: path.clone(),
            start_line: 1,
            end_line: 3,
        };
        let result = RelationshipResult {
            matches: vec![SymbolRelationships {
                symbol: symbol.clone(),
                truncated: false,
                edges: vec![RelationshipEdge {
                    kind: zg_engine::api::relationships::GraphEdgeKind::Calls,
                    direction: zg_engine::api::relationships::Direction::Out,
                    file_path: path,
                    symbol: Some(symbol.clone()),
                    line: Some(2),
                    column: Some(0),
                }],
            }],
            suggestions: vec![symbol],
        };
        for reply in [
            super::DaemonReply::Callers(result.clone()),
            super::DaemonReply::Callees(result),
        ] {
            let bytes = serde_json::to_vec(&reply).expect("encode native paths");
            assert_eq!(
                serde_json::from_slice::<super::DaemonReply>(&bytes).expect("decode native paths"),
                reply
            );
        }
    }

    #[test]
    fn index_round_trips_by_root_without_a_name() {
        use zg_engine::api::index::IndexOptions;
        let command = DaemonCommand::Index(IndexOptions {
            root: Some("/workspace".into()),
            runtime_api_key: Some("temporary-key".into()),
            ..IndexOptions::default()
        });
        let mut encoded = serde_json::to_value(&command).expect("serialize command");
        assert!(encoded["request"].get("name").is_none());
        assert_eq!(encoded["request"]["root"], "/workspace");
        assert_eq!(encoded["request"]["runtime_api_key"], "temporary-key");
        let decoded: DaemonCommand =
            serde_json::from_value(encoded.clone()).expect("deserialize command");
        assert_eq!(decoded, command);
        encoded["request"]["name"] = serde_json::json!("obsolete");
        assert!(serde_json::from_value::<DaemonCommand>(encoded).is_err());
    }

    #[test]
    fn checked_workspace_requires_watcher_coverage_and_healthy_indexing() {
        let mut wire = serde_json::json!({
            "query": "needle", "root": "/workspace", "source": "index",
            "coverage": "ranked_sample", "items": [], "group_results": [],
            "diagnostics": { "timings": [] }, "freshness": "fresh"
        });
        let status = |wire: &serde_json::Value| {
            serde_json::from_value::<super::DaemonContextReply>(wire.clone())
                .expect("context reply")
                .checked_workspace_status()
        };
        assert_eq!(
            status(&wire),
            "possibly_stale",
            "older daemon without watcher evidence"
        );
        wire["watcher_reconciled"] = true.into();
        assert_eq!(status(&wire), "fresh");
        wire["indexing"] = serde_json::json!({"state": "failed"});
        assert_eq!(status(&wire), "possibly_stale");
        wire["indexing"] = serde_json::Value::Null;
        wire["freshness"] = "possibly_stale".into();
        assert_eq!(status(&wire), "possibly_stale");
        serde_json::from_value::<super::ContextResult>(wire)
            .expect("older client can decode the extended reply");
    }

    #[test]
    fn context_command_round_trips() {
        use zg_engine::api::context::options::QueryImage;
        for query_image in [
            None,
            Some(QueryImage::Path {
                path: "/caller/bike.png".into(),
            }),
        ] {
            let request = ContextOptions {
                root: Some("/workspace".into()),
                query_image: query_image.clone(),
                ..ContextOptions::default()
            };
            let command = DaemonCommand::Context(request);
            let encoded = serde_json::to_value(&command).expect("serialize command");
            assert_eq!(encoded["kind"], "context");
            assert_eq!(encoded["request"]["root"], "/workspace");
            assert_eq!(
                encoded["request"].get("query_image").is_some(),
                query_image.is_some()
            );
            let decoded: DaemonCommand = serde_json::from_value(encoded).expect("read command");
            assert_eq!(decoded, command);
        }
    }

    #[test]
    fn indexed_source_bytes_and_entity_counts_round_trip_without_truncation_fields() {
        use zg_engine::api::index::options::ScanRules;
        use zg_engine::api::info::{
            InfoResult,
            result::{
                IndexCompatibility, IndexStats, InfoSource, WorkspaceIndexInfo,
                WorkspaceIndexPolicy,
            },
        };

        let count = u64::from(u32::MAX) + 1;
        let reply = super::DaemonReply::Info(Box::new(InfoResult {
            root: "/workspace".into(),
            indexed: true,
            compatibility: IndexCompatibility::Compatible { version: 2 },
            index_policy: WorkspaceIndexPolicy::Enabled,
            home: "/workspace/.zvec-grep".into(),
            index_path: "/workspace/.zvec-grep/index".into(),
            source: InfoSource::Index,
            workspace_index: Some(WorkspaceIndexInfo {
                image_embedding: None,
                image_indexing: zg_engine::api::index::options::ImageIndexing::Disabled,
                path: "/workspace/.zvec-grep".into(),
                root: "/workspace".into(),
                scan: ScanRules::default(),
                policy: WorkspaceIndexPolicy::Enabled,
                embedding: None,
                fts: Some(zg_engine::api::info::result::WorkspaceIndexFts {
                    extra_params: serde_json::Map::new(),
                    tokenizer: "jieba".into(),
                    filters: vec!["lowercase".into()],
                }),
                index_version: Some(2),

                created_epoch_ms: 1,
                updated_epoch_ms: 2,
            }),
            status: Some(IndexStats {
                entities_indexed: count,
                indexed_size_bytes: count + 3,
                ..IndexStats::default()
            }),
            suggestion: None,
        }));

        let encoded = serde_json::to_value(&reply).expect("info reply should serialize");
        assert_eq!(
            encoded["reply"]["compatibility"],
            serde_json::json!({"status": "compatible", "version": 2})
        );
        assert!(encoded["reply"]["workspace_index"].get("name").is_none());
        assert_eq!(encoded["reply"]["workspace_index"]["root"], "/workspace");
        assert_eq!(
            encoded["reply"]["workspace_index"]["image_indexing"],
            "disabled"
        );
        assert!(encoded["reply"]["workspace_index"].get("id").is_none());
        assert_eq!(
            encoded["reply"]["workspace_index"]["fts"]["tokenizer"],
            "jieba"
        );
        assert_eq!(
            encoded["reply"]["workspace_index"]["fts"]["filters"],
            serde_json::json!(["lowercase"])
        );
        let status = &encoded["reply"]["status"];
        assert_eq!(status["entities_indexed"], count);
        assert_eq!(status["indexed_size_bytes"], count + 3);
        assert!(status.get("fragments_truncated").is_none());
        let decoded: super::DaemonReply =
            serde_json::from_value(encoded).expect("info reply should deserialize");
        assert_eq!(decoded, reply);
    }

    #[test]
    fn detailed_index_progress_round_trips() {
        let event = IndexStreamEvent::Progress(IndexProgress {
            phase: IndexProgressPhase::Indexing,
            setup_warning: Some("test setup warning".into()),
            files_total: Some(10),
            files_indexed: Some(3),
            files_failed: Some(1),
            detail: Some("downloading local/fixture".to_owned()),
            embedding: Some(IndexEmbeddingProgress {
                stage: Some(IndexEmbeddingStage::Downloading),
                model: Some("local/fixture".to_owned()),
                downloaded_bytes: Some(4),
                total_bytes: Some(8),
                ..IndexEmbeddingProgress::default()
            }),
        });

        let encoded = serde_json::to_value(&event).expect("progress should serialize");
        assert_eq!(encoded["kind"], "progress");
        assert_eq!(encoded["value"]["files_indexed"], 3);
        let decoded: IndexStreamEvent =
            serde_json::from_value(encoded).expect("progress should deserialize");
        assert_eq!(decoded, event);
    }

    #[test]
    fn complete_error_report_round_trips() {
        let result = ExecutionResult::Failure(ErrorReply {
            report: EngineError::resource_busy("workspace index is locked")
                .with_help("Retry after the active indexing operation finishes.")
                .report(),
            retryable: true,
        });

        let value = serde_json::to_value(&result).expect("error reply should serialize");
        assert_eq!(value["value"]["code"], EngineError::RESOURCE_BUSY);
        assert!(value["value"].get("origin").is_some());
        assert!(value["value"].get("help").is_some());

        let decoded: ExecutionResult =
            serde_json::from_value(value).expect("error reply should deserialize");
        assert_eq!(decoded, result);
    }

    #[test]
    fn t18_read_media_command_and_reply_round_trip() {
        use zg_engine::api::{
            context::result::{LocalPageLocation, WordMediaKind, WordPageLocatorMethod},
            media::{MediaRendition, ReadMediaOptions, ReadMediaResult},
        };

        let command = DaemonCommand::ReadMedia(ReadMediaOptions {
            root: Some("/workspace".into()),
            handle: "zgmv1.payload.sig".into(),
            rendition: MediaRendition::Preview,
            max_bytes: Some(524_288),
            max_dimension: Some(1_280),
        });
        let encoded_cmd = serde_json::to_value(&command).expect("serialize read_media cmd");
        assert_eq!(encoded_cmd["kind"], "read_media");
        let decoded_cmd: DaemonCommand =
            serde_json::from_value(encoded_cmd).expect("deserialize read_media cmd");
        assert_eq!(decoded_cmd, command);

        let reply = super::DaemonReply::ReadMedia(Box::new(ReadMediaResult {
            relative_path: "spec.docx".into(),
            occurrence_id: "occ-1".into(),
            kind: WordMediaKind::Formula,
            blob_sha256: "a".repeat(64),
            mime: "image/png".into(),
            width: 320,
            height: 80,
            byte_size: 4,
            rendition: MediaRendition::Preview,
            resized: true,
            bytes: vec![0x89, b'P', b'N', b'G'],
            alt_text: None,
            title: None,
            caption: Some("Equation (1)".into()),
            formula_linear: Some("E = mc^2".into()),
            formula_label: Some("(1)".into()),
            section_path: Some("Physics → Energy".into()),
            nearby_context: Some("Energy equivalence derivation:".into()),
            location: zg_engine::api::context::result::MediaLocation::Word(
                LocalPageLocation::VerifiedSpan {
                    pages: vec![8],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            ),
        }));
        let encoded_reply = serde_json::to_value(&reply).expect("serialize read_media reply");
        assert_eq!(encoded_reply["kind"], "read_media");
        let decoded_reply: super::DaemonReply =
            serde_json::from_value(encoded_reply).expect("deserialize read_media reply");
        assert_eq!(decoded_reply, reply);
    }
}
