mod support;

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use support::{
    EmbeddingServer, configure_remote_model, index_options, info_options, native_documents,
    native_file_records, set_native_file_status,
};

use serde_json::{Value, json};
use tempfile::tempdir;
use zg_engine::{
    EngineError, ZvecGrep,
    api::{
        context::{
            ContextOptions,
            options::{ContextRoute, ContextRouteMode, QueryFilter, RefreshPolicy, SymbolType},
            result::{ContextItemStatus, EntityMetadata},
        },
        index::{IndexOptions, options::WorkspaceChange},
        info::InfoOptions,
        relationships::RelationshipOptions,
    },
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn unowned_callback_content_survives_reopen_for_fts_and_vector_search() -> TestResult {
    let server = EmbeddingServer::start()?;
    for extension in ["js", "ts"] {
        for graph_enabled in [false, true] {
            let temporary = tempdir()?;
            let root = temporary.path();
            configure_remote_model(root, server.address)?;
            let path = root.join(format!("callbacks.{extension}"));
            fs::write(
                &path,
                "function helper() {}\n\
                 suite('case', () => { const expected = 'callbackneedle'; });\n\
                 function run() { helper(); }\n",
            )?;
            let engine = ZvecGrep::new();
            let indexed = engine
                .index(IndexOptions {
                    graph_indexing: Some(graph_enabled),
                    rebuild: true,
                    ..index_options(root)
                })
                .await?;
            assert_eq!((indexed.files_added, indexed.files_failed), (1, 0));
            engine.close();
            fs::remove_file(&path)?;
            let engine = ZvecGrep::new();
            for mode in [ContextRouteMode::Fts, ContextRouteMode::Vector] {
                let result = engine
                    .context(ContextOptions {
                        root: Some(root.to_path_buf()),
                        routes: vec![ContextRoute {
                            mode,
                            query: "callbackneedle".into(),
                        }],
                        auto_update: false,
                        allow_remote: true,
                        limit: Some(20),
                        ..ContextOptions::default()
                    })
                    .await?;
                assert!(
                    result.items.iter().any(|item| {
                        item.content.contains("callbackneedle") && item.metadata.is_none()
                    }),
                    "{extension} graph={graph_enabled} {mode:?}: {result:?}"
                );
            }
            if graph_enabled {
                let relationships = engine
                    .callees(RelationshipOptions {
                        root: Some(root.to_path_buf()),
                        symbol: "run".into(),
                        ..RelationshipOptions::default()
                    })
                    .await?;
                assert_eq!(relationships.matches.len(), 1);
                assert_eq!(relationships.matches[0].edges.len(), 1);
                assert_eq!(
                    relationships.matches[0].edges[0]
                        .symbol
                        .as_ref()
                        .map(|s| s.name.as_str()),
                    Some("helper")
                );
            }
            engine.close();
        }
    }
    Ok(())
}

#[tokio::test]
async fn indexed_calls_preserve_distinct_source_positions() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(
        root.join("calls.rs"),
        "fn target() {}\nfn caller() {\n    target(); target();\n    target();\n}\n",
    )?;
    let engine = ZvecGrep::new();
    let indexed = engine
        .index(IndexOptions {
            graph_indexing: Some(true),
            rebuild: true,
            ..index_options(root)
        })
        .await?;
    assert_eq!((indexed.files_added, indexed.files_failed), (1, 0));
    engine.close();
    let engine = ZvecGrep::new();
    let options = RelationshipOptions {
        root: Some(root.to_path_buf()),
        symbol: "caller".into(),
        limit: Some(3),
        ..RelationshipOptions::default()
    };
    let result = engine.callees(options.clone()).await?;
    assert_eq!(result.matches.len(), 1);
    let matched = &result.matches[0];
    assert_eq!(matched.edges.len(), 3);
    assert!(!matched.truncated);
    let positions = matched
        .edges
        .iter()
        .map(|edge| (edge.line, edge.column))
        .collect::<BTreeSet<_>>();
    assert_eq!(
        positions,
        BTreeSet::from([(Some(3), Some(4)), (Some(3), Some(14)), (Some(4), Some(4))])
    );
    let limited = engine
        .callees(RelationshipOptions {
            limit: Some(1),
            ..options
        })
        .await?;
    assert_eq!(limited.matches[0].edges.len(), 1);
    assert!(limited.matches[0].truncated);
    engine.close();
    Ok(())
}

#[tokio::test]
async fn missing_graph_requires_rebuild_and_restores_unchanged_relationships() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    for (path, source) in [
        (
            "changed.rs",
            "fn changed_target() {}\nfn changed_caller() { changed_target(); }\n",
        ),
        (
            "stable.rs",
            "fn stable_target() {}\nfn stable_caller() { stable_target(); }\n",
        ),
    ] {
        fs::write(root.join(path), source)?;
    }
    let options = |symbol: &str| RelationshipOptions {
        root: Some(root.to_path_buf()),
        symbol: symbol.into(),
        ..RelationshipOptions::default()
    };
    let rebuild_options = IndexOptions {
        graph_indexing: Some(true),
        rebuild: true,
        ..index_options(root)
    };
    let engine = ZvecGrep::new();
    let indexed = engine.index(rebuild_options.clone()).await?;
    assert_eq!((indexed.files_added, indexed.files_failed), (2, 0));
    let outgoing = engine.callees(options("stable_caller")).await?;
    let callers = engine.callers(options("stable_target")).await?;
    assert_eq!(outgoing.matches[0].edges.len(), 1);
    assert_eq!(callers.matches[0].edges.len(), 1);
    engine.close();

    let graph_path = root.join(".zvec-grep/index/graph/graph.sqlite");
    fs::remove_file(&graph_path)?;
    fs::write(
        root.join("changed.rs"),
        "fn changed_target() {}\nfn changed_caller() { changed_target(); changed_target(); }\n",
    )?;
    let manifest_path = root.join(".zvec-grep/manifest.json");
    let manifest = fs::read(&manifest_path)?;
    let embedded = server.inputs.load(Ordering::Acquire);
    let nested = root.join("nested");
    fs::create_dir(&nested)?;
    let workspace_root = fs::canonicalize(root)?;
    let engine = ZvecGrep::new();
    engine.enable_read_session_cache()?;
    let search = ContextOptions {
        root: Some(root.to_path_buf()),
        routes: vec![ContextRoute {
            mode: ContextRouteMode::Fts,
            query: "stable_caller".into(),
        }],
        refresh: Some(RefreshPolicy::Off),
        ..ContextOptions::default()
    };
    assert!(!engine.context(search.clone()).await?.items.is_empty());
    for error in [
        engine
            .callers(options("stable_target"))
            .await
            .expect_err("missing graph"),
        engine
            .callees(options("stable_caller"))
            .await
            .expect_err("missing graph"),
        engine
            .index(index_options(root))
            .await
            .expect_err("incremental indexing cannot recreate a graph"),
        engine
            .context(ContextOptions {
                root: Some(nested.clone()),
                refresh: Some(RefreshPolicy::Wait),
                allow_remote: true,
                ..search.clone()
            })
            .await
            .expect_err("nested refresh must report the parent workspace's missing graph"),
    ] {
        assert_missing_graph_error(&error, &workspace_root);
        assert!(!nested.join(".zvec-grep").exists());
        assert!(!graph_path.exists());
        assert_eq!(fs::read(&manifest_path)?, manifest);
    }
    assert_eq!(server.inputs.load(Ordering::Acquire), embedded);
    assert!(!engine.context(search).await?.items.is_empty());

    let rebuilt = engine.index(rebuild_options).await?;
    assert_eq!((rebuilt.files_added, rebuilt.files_failed), (2, 0));
    assert_eq!(engine.callees(options("stable_caller")).await?, outgoing);
    assert_eq!(engine.callers(options("stable_target")).await?, callers);
    let changed = engine.callees(options("changed_caller")).await?;
    assert_eq!(changed.matches[0].edges.len(), 2);
    assert!(graph_path.is_file());
    engine.close();
    Ok(())
}

fn assert_missing_graph_error(error: &EngineError, root: &Path) {
    assert_eq!(error.code(), EngineError::NOT_FOUND);
    let help = error.help().expect("rebuild guidance");
    assert!(help.contains("zg --index --rebuild --graph"));
    assert!(help.contains(root.to_string_lossy().as_ref()));
    assert_eq!(error.report().workspace_root.as_deref(), Some(root));
}

#[tokio::test]
async fn extensionless_scripts_preserve_outline_language_across_reopen() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::create_dir(root.join("bin"))?;
    for (name, source) in [
        (
            "python-tool",
            "#!/usr/bin/env python3\nclass Probe:\n    def outline_probe(self):\n        return stored_call()\n",
        ),
        (
            "node-tool",
            "#!/usr/bin/env node\nclass Probe {\n    outline_probe() { return stored_call(); }\n}\n",
        ),
        (
            "uv-tool",
            "#!/usr/bin/env -S uv run --script\n# /// script\n# requires-python = \">=3.12\"\n# dependencies = []\n# ///\nclass Probe:\n    def outline_probe(self):\n        return stored_call()\n",
        ),
        (
            "uv-options-tool",
            "#!/usr/bin/env -S uv run --no-project --python 3.12 --with requests --script\nclass Probe:\n    def outline_probe(self):\n        return stored_call()\n",
        ),
    ] {
        fs::write(root.join("bin").join(name), source)?;
    }
    let engine = ZvecGrep::new();
    let indexed = engine.index(index_options(root)).await?;
    assert_eq!((indexed.files_added, indexed.files_failed), (4, 0));
    engine.close();

    // Both language and outline must describe stored source, not current files.
    for name in ["python-tool", "node-tool", "uv-tool", "uv-options-tool"] {
        fs::write(root.join("bin").join(name), "#!/bin/sh\necho changed\n")?;
    }
    let engine = ZvecGrep::new();
    let result = engine
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Fts,
                query: "outline_probe".into(),
            }],
            auto_update: false,
            allow_remote: true,
            limit: Some(20),
            ..ContextOptions::default()
        })
        .await?;
    for (name, language) in [
        ("python-tool", "python"),
        ("node-tool", "javascript"),
        ("uv-tool", "python"),
        ("uv-options-tool", "python"),
    ] {
        for (kind, symbol, summary) in [
            (SymbolType::Function, "outline_probe", "calls: stored_call"),
            (SymbolType::Class, "Probe", "members:"),
        ] {
            let item = result.items.iter().find(|item| {
                item.relative_path == Path::new("bin").join(name)
                    && matches!(&item.metadata, Some(EntityMetadata::Code(code))
                        if code.symbol_type == Some(kind) && code.symbol_name.as_deref() == Some(symbol))
            }).expect("stored script entity");
            assert_eq!(serde_json::to_value(&item.metadata)?["language"], language);
            assert!(
                item.outline
                    .as_deref()
                    .is_some_and(|outline| outline.contains(summary)),
                "{name}: {:?}",
                item.outline
            );
        }
    }
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
async fn unknown_extensions_are_indexed_and_searchable_as_text() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    let sources = [
        (
            "module.bsl",
            "Процедура ОбработатьЗаказ()\n    Сообщить(\"orchardguide\");\nКонецПроцедуры\n",
        ),
        (
            "bom.bsl",
            "\u{feff}Процедура Проверка()\n    Сообщить(\"orchardguide\");\nКонецПроцедуры\n",
        ),
        ("thing.custom", "orchardguide custom text"),
        ("settings.conf", "orchardguide configuration"),
        ("Caddyfile", "orchardguide server configuration"),
        ("noext", "orchardguide extensionless text"),
    ];
    for (name, content) in sources {
        fs::write(root.join(name), content)?;
    }
    fs::write(root.join("binary.bsl"), [0, 1, 2, 255])?;
    // NUL is a Windows device name even with a file extension.
    fs::write(root.join("embedded-nul.bsl"), b"orchardguide\0binary")?;
    fs::write(root.join("empty.bsl"), "")?;
    let expected = sources
        .map(|(name, _)| PathBuf::from(name))
        .into_iter()
        .collect::<BTreeSet<_>>();
    let engine = ZvecGrep::new();
    for rebuild in [false, true] {
        let indexed = engine
            .index(IndexOptions {
                rebuild,
                ..index_options(root)
            })
            .await?;
        assert_eq!(
            (indexed.files_added, indexed.files_failed),
            (6, 0),
            "{indexed:?}"
        );
        assert_eq!(indexed.skipped_counts["unsupported"], 2);
        assert_eq!(indexed.skipped_counts["empty"], 1);
        for mode in [ContextRouteMode::Fts, ContextRouteMode::Vector] {
            let result = engine
                .context(ContextOptions {
                    root: Some(root.to_path_buf()),
                    routes: vec![ContextRoute {
                        mode,
                        query: "orchardguide".into(),
                    }],
                    auto_update: false,
                    allow_remote: true,
                    limit: Some(20),
                    ..ContextOptions::default()
                })
                .await?;
            assert_eq!(
                result
                    .items
                    .iter()
                    .map(|item| item.relative_path.clone())
                    .collect::<BTreeSet<_>>(),
                expected
            );
            assert!(result.items.iter().all(|item| item.metadata.is_none()));
        }
    }
    let info = engine.info(info_options(root)).await?;
    let entities = native_documents(&info.index_path.join("entities"))?;
    assert_eq!(entities.len(), sources.len());
    for entity in entities {
        let payload: Value =
            serde_json::from_str(&entity.get_string("payload")?.expect("payload"))?;
        assert_eq!(payload["content"]["kind"], "text");
    }
    let inputs = server.inputs.load(Ordering::Acquire);
    let unchanged = engine.index(index_options(root)).await?;
    assert_eq!((unchanged.files_unchanged, unchanged.files_failed), (6, 0));
    assert_eq!(server.inputs.load(Ordering::Acquire), inputs);
    engine.close();

    let engine = ZvecGrep::new();
    fs::write(root.join("module.bsl"), "Сообщить(\"replacementguide\");\n")?;
    let updated = engine.index(index_options(root)).await?;
    assert_eq!(
        (
            updated.files_modified,
            updated.files_deleted,
            updated.files_failed
        ),
        (1, 0, 0)
    );
    assert_eq!(
        fts_paths(&engine, root, "replacementguide").await?,
        [PathBuf::from("module.bsl")]
    );
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
async fn text_and_code_share_one_model_and_support_incremental_search() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(root.join("note.txt"), "ordinary textual documentation")?;
    fs::write(
        root.join("code.rs"),
        "/// orchardguide\npub fn orchard() -> u32 { 1 }\n",
    )?;
    let engine = ZvecGrep::new();
    let indexed = engine.index(index_options(root)).await?;
    assert_eq!((indexed.files_added, indexed.files_failed), (2, 0));
    let info = engine.info(info_options(root)).await?;
    let records = native_documents(&info.index_path.join("entities"))?;
    let kinds = records
        .iter()
        .map(|record| -> Result<String, Box<dyn std::error::Error>> {
            let payload: Value =
                serde_json::from_str(&record.get_string("payload")?.expect("payload"))?;
            Ok(payload["content"]["kind"]
                .as_str()
                .expect("content kind")
                .to_owned())
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    assert_eq!(kinds, BTreeSet::from(["code".into(), "text".into()]));
    let schema_before = fs::read(info.index_path.join("schema.json"))?;
    let schema: Value = serde_json::from_slice(&schema_before)?;
    let tables = schema["indexes"].as_array().expect("kind collections");
    assert_eq!(tables.len(), 2);
    assert_eq!(tables[0]["kind"], "text");
    assert_eq!(tables[1]["kind"], "code");
    assert_eq!(tables[0]["embedding"], tables[1]["embedding"]);
    assert!(info.index_path.join("text").is_dir());
    assert!(info.index_path.join("code").is_dir());
    assert_eq!(
        fts_paths(&engine, root, "orchardguide").await?,
        [PathBuf::from("code.rs")]
    );
    let vector = engine
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Vector,
                query: "orchardguide".into(),
            }],
            auto_update: false,
            allow_remote: true,
            api_key: Some("local-test-key".into()),
            ..ContextOptions::default()
        })
        .await?;
    assert!(vector.items.iter().any(|item| {
        item.relative_path == Path::new("code.rs") && item.content.contains("fn orchard()")
    }));
    let calls = server.inputs.load(Ordering::Acquire);
    let unchanged = engine.index(index_options(root)).await?;
    assert_eq!((unchanged.files_unchanged, unchanged.files_failed), (2, 0));
    assert_eq!(server.inputs.load(Ordering::Acquire), calls);

    fs::write(
        root.join("code.rs"),
        "/// replacementguide\npub fn replacement() -> u32 { 42 }\n",
    )?;
    let updated = engine.index(index_options(root)).await?;
    assert_eq!((updated.files_modified, updated.files_failed), (1, 0));
    assert!(fts_paths(&engine, root, "orchardguide").await?.is_empty());
    assert_eq!(
        fts_paths(&engine, root, "replacementguide").await?,
        [PathBuf::from("code.rs")]
    );
    assert_eq!(
        fs::read(info.index_path.join("schema.json"))?,
        schema_before
    );
    assert_eq!(server.multimodal_inputs.load(Ordering::Acquire), 0);
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
async fn one_time_consent_covers_only_the_data_disclosed_before_a_workspace_change() -> TestResult {
    use zg_engine::authorization::query_authorizations;
    let directory = tempdir()?;
    let root = directory.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    let engine = ZvecGrep::new();
    engine.index(index_options(root)).await?;
    fs::write(root.join("guide.txt"), "Login guide.")?;

    let mut files_only = ContextOptions {
        root: Some(root.to_owned()),
        query: Some("login".into()),
        refresh: Some(RefreshPolicy::Background),
        ..ContextOptions::default()
    };
    let scopes = query_authorizations(&files_only)?;
    assert_eq!(scopes.len(), 1);
    assert!(scopes[0].workspace_content && !scopes[0].query_text);
    files_only.authorize_once(&scopes[0]);

    // Another operation publishes the first row after the user approves files only.
    engine.index(index_options(root)).await?;
    files_only.refresh = Some(RefreshPolicy::Off);
    let requests = server.requests.load(Ordering::Acquire);
    let scopes = query_authorizations(&files_only)?;
    assert_eq!(scopes.len(), 1);
    assert!(scopes[0].query_text && !scopes[0].workspace_content);
    let error = engine
        .context(files_only)
        .await
        .expect_err("query text needs consent");
    assert_eq!(error.code(), EngineError::PERMISSION_DENIED);
    assert_eq!(server.requests.load(Ordering::Acquire), requests);

    let mut query_only = ContextOptions {
        root: Some(root.to_owned()),
        query: Some("login".into()),
        refresh: Some(RefreshPolicy::Wait),
        ..ContextOptions::default()
    };
    query_only.authorize_once(&scopes[0]);
    assert!(query_authorizations(&query_only)?.is_empty());
    fs::write(root.join("new.txt"), "Private notes added after consent.")?;
    // Daemon requests serialize the distinction between an empty grant and an omitted field.
    let query_only = serde_json::from_value(serde_json::to_value(query_only)?)?;
    let scopes = query_authorizations(&query_only)?;
    assert_eq!(scopes.len(), 1);
    assert!(scopes[0].workspace_content && !scopes[0].query_text);
    let error = engine
        .context(query_only)
        .await
        .expect_err("new files need consent");
    assert_eq!(error.code(), EngineError::PERMISSION_DENIED);
    assert_eq!(server.requests.load(Ordering::Acquire), requests);
    engine.close();
    Ok(())
}

#[tokio::test]
async fn per_kind_models_select_the_destination_and_rank_groups_after_reopen() -> TestResult {
    use zg_engine::api::index::options::{ContentKind, Device, EmbeddingModelSpec};
    let directory = tempdir()?;
    let root = directory.path();
    let code = EmbeddingServer::start()?;
    let docs = EmbeddingServer::start()?;
    fs::write(root.join("guide.txt"), "Login checks the password.")?;
    fs::write(
        root.join("login"),
        "#!/usr/bin/env python3\ndef login(): pass\n",
    )?;
    configure_remote_model(root, code.address)?;
    let engine = ZvecGrep::new();
    engine.index(index_options(root)).await?;
    let spec = |name: &str, server: &EmbeddingServer| EmbeddingModelSpec {
        reference: name.to_owned(),
        endpoint: Some(format!("http://{}/embeddings", server.address)),
        revision: None,
        cache_dir: None,
        device: Device::Auto,
    };
    let mut rebuild = index_options(root);
    rebuild.rebuild = true;
    rebuild.embedding = Some(spec("qwen/qwen3.7-text-embedding", &docs));
    rebuild
        .embedding_routes
        .insert(ContentKind::Code, spec("qwen/text-embedding-v4", &code));
    let built = engine.index(rebuild).await?;
    assert_eq!(built.files_failed, 0);
    engine.close();

    let engine = ZvecGrep::new();
    let query = ContextOptions {
        root: Some(root.to_owned()),
        routes: vec![ContextRoute {
            mode: ContextRouteMode::Vector,
            query: "login".into(),
        }],
        refresh: Some(RefreshPolicy::Off),
        ..Default::default()
    };
    for (kind, path, target, other) in [
        (ContentKind::Code, "login", &code, &docs),
        (ContentKind::Text, "guide.txt", &docs, &code),
    ] {
        let before = target.requests.load(Ordering::Acquire);
        let other_before = other.requests.load(Ordering::Acquire);
        let mut request = ContextOptions {
            target_kinds: vec![kind],
            ..query.clone()
        };
        let grants = zg_engine::authorization::query_authorizations(&request)?;
        assert_eq!(grants.len(), 1);
        assert!(grants[0].query_text);
        assert!(!grants[0].workspace_content);
        assert!(
            grants[0]
                .target
                .endpoint
                .contains(&target.address.to_string())
        );
        request.authorized_remote = vec![grants[0].target.clone()];
        let found = engine.context(request).await?;
        assert!(!found.items.is_empty());
        assert!(
            found
                .items
                .iter()
                .all(|item| item.relative_path == Path::new(path))
        );
        assert_eq!(target.requests.load(Ordering::Acquire), before + 1);
        assert_eq!(other.requests.load(Ordering::Acquire), other_before);
    }
    let mut combined = query;
    combined.allow_remote = true;
    combined.limit = Some(2);
    let result = engine.context(combined.clone()).await?;
    let groups = result
        .diagnostics
        .index
        .expect("index diagnostics")
        .result_groups;
    assert_eq!(groups.len(), 2);
    assert_eq!(result.items.len(), 2);
    assert_eq!(groups[0].kinds, [ContentKind::Text]);
    assert_eq!(groups[1].kinds, [ContentKind::Code]);
    let schema_path = engine
        .info(info_options(root))
        .await?
        .index_path
        .join("schema.json");
    engine.close();

    verify_reclassified_code_consent(root, &combined)?;
    assert_mismatched_text_collection_rejected(root, &schema_path, combined, [&docs, &code]).await
}

fn verify_reclassified_code_consent(root: &Path, combined: &ContextOptions) -> TestResult {
    use zg_engine::{api::index::options::ContentKind, authorization::query_authorizations};
    let mut waiting_code = ContextOptions {
        refresh: Some(RefreshPolicy::Wait),
        target_kinds: vec![ContentKind::Code],
        allow_remote: false,
        ..combined.clone()
    };
    fs::write(root.join("login"), "Plain text instructions for login.")?;
    let scopes = query_authorizations(&waiting_code)?;
    assert_eq!(scopes.len(), 1);
    assert_eq!(scopes[0].target.model, "qwen/qwen3.7-text-embedding");
    assert!(scopes[0].workspace_content && !scopes[0].query_text);
    waiting_code.authorize_once(&scopes[0]);
    assert!(query_authorizations(&waiting_code)?.is_empty());
    fs::remove_file(root.join("login"))?;
    assert!(query_authorizations(&waiting_code)?.is_empty());
    Ok(())
}

async fn assert_mismatched_text_collection_rejected(
    root: &Path,
    schema_path: &Path,
    mut query: ContextOptions,
    servers: [&EmbeddingServer; 2],
) -> TestResult {
    use zg_engine::api::index::options::ContentKind;

    // A restored collection can belong to another model with the same dimension.
    let mut schema: Value = serde_json::from_slice(&fs::read(schema_path)?)?;
    let text = &mut schema["indexes"][0];
    assert_eq!(text["kind"], "text");
    text["embedding"]["model"]["name"] = json!("other-embedding-model");
    fs::write(schema_path, serde_json::to_vec(&schema)?)?;
    let engine = ZvecGrep::new();
    let requests = || servers.map(|server| server.requests.load(Ordering::Acquire));
    let before = requests();
    assert_eq!(
        fts_paths(&engine, root, "password").await?,
        [PathBuf::from("guide.txt")]
    );
    let error = engine
        .context(query.clone())
        .await
        .expect_err("incompatible text collection");
    assert_eq!(
        error.message(),
        "embedding model would change from qwen/other-embedding-model to qwen/qwen3.7-text-embedding",
    );
    assert_eq!(requests(), before);
    query.target_kinds = vec![ContentKind::Code];
    assert_eq!(
        engine.context(query).await?.items[0].relative_path,
        Path::new("login")
    );
    engine.close();
    Ok(())
}

#[tokio::test]
async fn one_text_model_indexes_text_and_skips_images_without_embedding_them() -> TestResult {
    use zg_engine::api::index::result::SkippedFileReason;

    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(root.join("note.txt"), "Orchard textual documentation.")?;
    fs::write(root.join("diagram.png"), [137, 80, 78, 71, 13, 10, 26, 10])?;
    fs::write(
        root.join("diagram.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
    )?;
    let engine = ZvecGrep::new();
    let indexed = engine
        .index(IndexOptions {
            // Exercise unsupported-content handling even for files normally ignored.
            scan: zg_engine::api::index::options::ScanRulesUpdate {
                globs: Some(vec!["*.txt".into(), "*.png".into(), "*.svg".into()]),
                ..Default::default()
            },
            ..index_options(root)
        })
        .await?;
    assert_eq!((indexed.files_added, indexed.files_failed), (1, 0));
    assert_eq!(indexed.skipped.len(), 2);
    assert!(
        indexed
            .skipped
            .iter()
            .all(|file| file.reason == SkippedFileReason::Unsupported)
    );
    assert_eq!(server.inputs.load(Ordering::Acquire), 1);
    assert_eq!(server.multimodal_inputs.load(Ordering::Acquire), 0);

    let info = engine.info(info_options(root)).await?;
    assert_eq!(
        info.workspace_index
            .as_ref()
            .expect("workspace")
            .index_version,
        Some(3)
    );
    assert_vector_indexes_complete(&info.index_path)?;
    assert_eq!(native_documents(&info.index_path.join("text"))?.len(), 1);
    assert_eq!(
        native_documents(&info.index_path.join("entities"))?.len(),
        1
    );
    let manifest: Value =
        serde_json::from_slice(&fs::read(root.join(".zvec-grep/manifest.json"))?)?;
    assert!(manifest.get("manifestVersion").is_none());
    assert_eq!(manifest["indexVersion"], 3);
    assert_eq!(
        manifest["index"]["descriptor"]["defaultEmbeddingModel"]["model"]["name"],
        "text-embedding-v4"
    );
    assert_eq!(
        manifest["index"]["descriptor"]["embeddingRoutes"],
        json!({})
    );
    assert_eq!(
        fts_paths(&engine, root, "orchard").await?,
        [PathBuf::from("note.txt")]
    );

    let result = engine
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Vector,
                query: "orchard".into(),
            }],
            auto_update: false,
            allow_remote: true,
            api_key: Some("local-test-key".into()),
            ..ContextOptions::default()
        })
        .await?;
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].relative_path, Path::new("note.txt"));
    assert_eq!(server.inputs.load(Ordering::Acquire), 2);
    let unchanged = engine.index(index_options(root)).await?;
    assert_eq!((unchanged.files_unchanged, unchanged.files_failed), (1, 0));
    assert_eq!(server.inputs.load(Ordering::Acquire), 2);
    assert_eq!(server.multimodal_inputs.load(Ordering::Acquire), 0);
    assert_vector_indexes_complete(&info.index_path)?;
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
async fn standalone_images_follow_the_configured_model_and_remote_consent() -> TestResult {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use zg_engine::api::index::{
        options::{ContentKind, Device, EmbeddingModelSpec},
        result::SkippedFileReason,
    };

    let png = STANDARD.decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC",
    )?;
    let server = EmbeddingServer::start()?;
    for (reference, supports_images) in [
        ("qwen/text-embedding-v4", false),
        ("qwen/qwen3-vl-embedding", true),
    ] {
        let temporary = tempdir()?;
        let root = temporary.path();
        fs::write(root.join("diagram.png"), &png)?;
        let engine = ZvecGrep::new();
        let mut options = IndexOptions {
            embedding: Some(EmbeddingModelSpec {
                reference: reference.to_owned(),
                endpoint: Some(format!("http://{}/embeddings", server.address)),
                revision: None,
                cache_dir: None,
                device: Device::Auto,
            }),
            allow_remote: false,
            ..index_options(root)
        };
        options.scan.globs = (!supports_images).then(|| vec!["*.png".into()]);
        assert_eq!(
            zg_engine::authorization::index_authorizations(&options)?.len(),
            usize::from(supports_images)
        );
        options.allow_remote = true;
        let indexed = engine.index(options.clone()).await?;
        assert_eq!(indexed.files_failed, 0, "{indexed:?}");
        if supports_images {
            assert_eq!(indexed.entities_created, 1);
            assert!(indexed.skipped.is_empty());
            options.allow_remote = false;
            assert!(zg_engine::authorization::index_authorizations(&options)?.is_empty());
            let unchanged = engine.index(options).await?;
            assert_eq!(unchanged.files_unchanged, 1);
        } else {
            assert_eq!(indexed.skipped.len(), 1);
            assert_eq!(indexed.skipped[0].reason, SkippedFileReason::Unsupported);
        }

        let info = engine.info(info_options(root)).await?;
        let collections = info.workspace_index.expect("workspace").content_indexes;
        let image = collections
            .iter()
            .find(|table| table.kind == ContentKind::Image);
        assert_eq!(
            image.map(|table| table.inherited),
            supports_images.then_some(true)
        );
        let path = info.index_path.join("image");
        let error = engine
            .context(ContextOptions {
                root: Some(root.to_owned()),
                target_kinds: vec![ContentKind::Image],
                routes: vec![ContextRoute {
                    mode: ContextRouteMode::Fts,
                    query: "diagram".into(),
                }],
                refresh: Some(RefreshPolicy::Off),
                ..Default::default()
            })
            .await
            .expect_err("image-only full-text search");
        assert_eq!(error.code(), EngineError::UNSUPPORTED);
        if supports_images {
            assert_eq!(native_documents(&path)?.len(), 1);
            assert_eq!(error.message(), "Image search requires a vector query.");
            fs::write(root.join("diagram.png"), b"truncated image")?;
            let refresh = IndexOptions {
                allow_remote: false,
                ..index_options(root)
            };
            assert!(zg_engine::authorization::index_authorizations(&refresh)?.is_empty());
            let invalid = engine.index(refresh).await?;
            assert_eq!(invalid.files_failed, 1);
            assert!(
                native_documents(&path)?.is_empty(),
                "stale image must be removed"
            );
        } else {
            assert!(!path.exists());
            assert_eq!(
                error.message(),
                "This index is not configured to search images."
            );
        }
        engine.close();
    }
    assert_eq!(server.multimodal_inputs.load(Ordering::Acquire), 1);
    Ok(())
}

#[tokio::test]
async fn declared_python_encodings_and_invalid_utf_eight_css_are_indexed() -> TestResult {
    use zg_engine::api::info::result::IndexStatus;

    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(
        root.join("latin.py"),
        b"# coding: latin_1\nTOTO = ('Caf\xe9', 'Caf\xe9')\n",
    )?;
    fs::write(
        root.join("legacy.css"),
        b"/* \xe9viter \xe9crasement */\n.test { margin: 1rem; }\n",
    )?;
    fs::write(
        root.join("blank-first.py"),
        b"\n# coding: latin_1\nname = 'Cr\xe8me'\n",
    )?;
    fs::write(
        root.join("utf8-first.py"),
        "# coding: utf-8\n# coding: latin1\nname = 'Résumé'\n",
    )?;

    let engine = ZvecGrep::new();
    let indexed = engine.index(index_options(root)).await?;
    assert_eq!(
        (
            indexed.files_added,
            indexed.files_failed,
            indexed.files_pending
        ),
        (4, 0, 0)
    );
    let info = engine.info(info_options(root)).await?;
    assert_eq!(info.index_status(), IndexStatus::Ready);
    let entities = native_documents(&info.index_path.join("entities"))?;
    assert!(entities.iter().any(|doc| {
        doc.get_string("payload")
            .ok()
            .flatten()
            .is_some_and(|value| value.contains("Café"))
    }));
    assert!(entities.iter().any(|doc| {
        doc.get_string("payload")
            .ok()
            .flatten()
            .is_some_and(|value| value.contains("Crème"))
    }));
    assert!(entities.iter().any(|doc| {
        doc.get_string("payload")
            .ok()
            .flatten()
            .is_some_and(|value| value.contains("Résumé"))
    }));
    assert!(entities.iter().any(|doc| {
        doc.get_string("payload")
            .ok()
            .flatten()
            .is_some_and(|value| value.contains("�viter"))
    }));
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
async fn whitespace_only_ranges_do_not_fail_complete_file_indexing() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    let preamble = format!(
        "intro 中文\r\n{}tail punctuation!\r",
        " \t\r\n".repeat(5_000)
    );
    fs::write(
        root.join("README.md"),
        format!("{preamble}\n# Heading\r\nbody"),
    )?;
    let engine = ZvecGrep::new();
    let indexed = engine.index(index_options(root)).await?;
    assert_eq!((indexed.files_added, indexed.files_failed), (1, 0));
    let info = engine.info(info_options(root)).await?;
    let entities = native_documents(&info.index_path.join("entities"))?;
    let payloads = entities
        .iter()
        .map(|doc| {
            serde_json::from_str::<Value>(
                &doc.get_string("payload")
                    .expect("payload field")
                    .expect("payload"),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let entity = payloads
        .iter()
        .find(|entity| entity["content"]["value"] == preamble)
        .expect("canonical content preserves every whitespace byte");
    let mut covered = vec![false; preamble.len()];
    for fragment in entity["fragments"].as_array().expect("fragments") {
        let selected = &fragment["range"];
        let start = usize::try_from(selected["start_offset"].as_u64().expect("start"))?;
        let end = usize::try_from(selected["end_offset"].as_u64().expect("end"))?;
        assert!(!preamble[start..end].trim().is_empty());
        covered[start..end].fill(true);
    }
    for (offset, character) in preamble.char_indices() {
        if !character.is_whitespace() {
            assert!(
                covered[offset..offset + character.len_utf8()]
                    .iter()
                    .all(|value| *value)
            );
        }
    }
    assert!(covered.iter().any(|value| !value));
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn long_entities_store_original_content_once_and_project_fragment_metadata() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    let source = format!(
        "pub fn orchard_process() {{\r\n{}\r\n}}",
        "    let _ = \"果园 orchard 😀\";\r\n".repeat(700)
    );
    let bytes = [0xff, 0xfe]
        .into_iter()
        .chain(source.encode_utf16().flat_map(u16::to_le_bytes))
        .collect::<Vec<_>>();
    fs::write(root.join("orchard.rs"), bytes)?;
    let engine = ZvecGrep::new();
    let indexed = engine.index(index_options(root)).await?;
    assert_eq!(
        (
            indexed.files_added,
            indexed.files_failed,
            indexed.entities_created
        ),
        (1, 0, 1)
    );
    let info = engine.info(info_options(root)).await?;
    let entities = native_documents(&info.index_path.join("entities"))?;
    assert_eq!(entities.len(), 1);
    let payload: Value = serde_json::from_str(
        &entities[0]
            .get_string("payload")?
            .expect("canonical entity"),
    )?;
    let entity = &payload;
    let entity_id = entity["id"].as_str().expect("entity ID");
    assert_eq!(entity_id.len(), 32);
    assert_eq!(entities[0].get_pk(), Some(entity_id));
    assert_eq!(
        entities[0].get_string("entity_id")?.as_deref(),
        Some(entity_id)
    );
    assert_eq!(entity["content"], json!({"kind": "code", "value": source}));
    assert_eq!(entity["source_range"]["kind"], "text");
    assert!(entity.get("range").is_none());
    let metadata: Value = serde_json::from_str(
        &entities[0]
            .get_string("metadata")?
            .expect("entity metadata"),
    )?;
    assert_eq!(metadata["symbol_name"], "orchard_process");
    let fragments = entity["fragments"]
        .as_array()
        .expect("fragment definitions");
    assert!(fragments.len() > 1);
    let mut coverage = vec![false; source.len()];
    let mut ids = BTreeSet::new();
    for (ordinal, fragment) in fragments.iter().enumerate() {
        let id = fragment["id"].as_str().expect("fragment ID");
        assert_eq!(id, format!("{entity_id}{ordinal:08x}"));
        assert_eq!(id.len(), 40);
        assert!(ids.insert(id.to_owned()));
        assert!(fragment.get("content").is_none());
        assert!(fragment.get("metadata").is_none());
        assert_eq!(fragment.as_object().expect("fragment object").len(), 2);
        assert!(fragment.get("content_range").is_none());
        let selected = &fragment["range"];
        assert_eq!(selected["kind"], "byte");
        assert_eq!(selected.as_object().expect("range object").len(), 3);
        let start = usize::try_from(selected["start_offset"].as_u64().expect("start"))?;
        let end = usize::try_from(selected["end_offset"].as_u64().expect("end"))?;
        assert!(source.get(start..end).is_some());
        coverage[start..end].fill(true);
    }
    assert!(coverage.into_iter().all(|covered| covered));
    assert_eq!(server.inputs.load(Ordering::Acquire), fragments.len());
    assert!(native_documents(&info.index_path.join("text"))?.is_empty());
    let projected = native_documents(&info.index_path.join("code"))?;
    assert_eq!(projected.len(), fragments.len());
    let mut projected_ids = BTreeSet::new();
    for doc in projected {
        let document_id = doc.get_string("document_id")?.expect("fragment ID");
        assert_eq!(doc.get_pk(), Some(document_id.as_str()));
        assert_eq!(doc.get_string("entity_id")?.as_deref(), Some(entity_id));
        projected_ids.insert(document_id);
        assert_eq!(doc.get_string("symbol_type")?.as_deref(), Some("function"));
        assert!(doc.get_string("symbol_name")?.is_some());
        assert!(
            doc.get_string("text")?
                .expect("FTS projection")
                .contains("orchard_process")
        );
        assert!(!doc.has_field("metadata"));
        assert!(!doc.has_field("payload"));
    }
    assert_eq!(projected_ids, ids);
    engine.close();
    fs::remove_file(root.join("orchard.rs"))?;
    let engine = ZvecGrep::new();
    for mode in [ContextRouteMode::Fts, ContextRouteMode::Vector] {
        let result = engine
            .context(ContextOptions {
                root: Some(root.to_path_buf()),
                routes: vec![ContextRoute {
                    mode,
                    query: "orchard".into(),
                }],
                filter: QueryFilter {
                    symbol_types: vec![zg_engine::api::context::options::SymbolType::Function],
                    ..Default::default()
                },
                auto_update: false,
                allow_remote: true,
                ..Default::default()
            })
            .await?;
        assert_eq!(result.items.len(), 1);
        let item = &result.items[0];
        let zg_engine::api::context::result::ContentRange::Text {
            start_byte_offset,
            end_byte_offset,
            ..
        } = &item.content_range
        else {
            panic!("text source content");
        };
        assert_eq!(
            source.get(*start_byte_offset..*end_byte_offset),
            Some(item.content.as_str())
        );
        assert!(*start_byte_offset == 0 || source.as_bytes()[start_byte_offset - 1] == b'\n');
        assert!(
            *end_byte_offset == source.len() || source.as_bytes()[end_byte_offset - 1] == b'\n'
        );
        for range in [
            &item.content_range,
            item.excerpt_range.as_ref().expect("matched fragment"),
        ] {
            let zg_engine::api::context::result::ContentRange::Text {
                start_line,
                end_line,
                start_byte_offset: matched_start,
                end_byte_offset: matched_end,
                start_byte_column,
                end_byte_column,
            } = range
            else {
                panic!("text source range");
            };
            assert!(start_byte_offset <= matched_start && matched_end <= end_byte_offset);
            for (offset, line, column) in [
                (*matched_start, *start_line, *start_byte_column),
                (*matched_end, *end_line, *end_byte_column),
            ] {
                let prefix = &source[..offset];
                assert_eq!(
                    line,
                    prefix.bytes().filter(|byte| *byte == b'\n').count() + 1
                );
                assert_eq!(
                    column,
                    prefix.rfind('\n').map_or(offset, |last| offset - last - 1)
                );
            }
        }
        assert_eq!(
            item.content_role,
            Some(zg_engine::api::context::result::ContextContentRole::Source)
        );
        assert!(serde_json::to_value(item)?.get("outline").is_none());
    }
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
async fn public_symbol_filters_distinguish_all_categories_and_implementation_blocks() -> TestResult
{
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(
        root.join("symbols.rs"),
        r"/// orchard module
pub mod catalog {
    /// orchard class
    pub struct Model { pub count: u32 }
    /// orchard enum
    pub enum Status { Ready, Waiting }
    /// orchard interface
    pub trait Contract { fn execute(&self); }
    /// orchard alias
    pub type Handle = Model;
    /// orchard value
    pub const LIMIT: u32 = 10;
    /// orchard implementation
    impl Model {
        /// orchard function
        pub fn execute(&self) {}
    }
}
",
    )?;
    let engine = ZvecGrep::new();
    assert_eq!(engine.index(index_options(root)).await?.files_failed, 0);
    for mode in [ContextRouteMode::Fts, ContextRouteMode::Vector] {
        for symbol_type in [
            SymbolType::Alias,
            SymbolType::Class,
            SymbolType::Enum,
            SymbolType::Function,
            SymbolType::Interface,
            SymbolType::Module,
            SymbolType::Value,
        ] {
            let result = engine
                .context(ContextOptions {
                    root: Some(root.to_path_buf()),
                    routes: vec![ContextRoute {
                        mode,
                        query: "orchard".into(),
                    }],
                    filter: QueryFilter {
                        symbol_types: vec![symbol_type],
                        ..QueryFilter::default()
                    },
                    limit: Some(30),
                    auto_update: false,
                    allow_remote: true,
                    ..ContextOptions::default()
                })
                .await?;
            assert!(!result.items.is_empty(), "{mode:?}: {symbol_type:?}");
            assert!(result.items.iter().all(|item| matches!(
                &item.metadata,
                Some(EntityMetadata::Code(metadata)) if metadata.symbol_type == Some(symbol_type)
            )));
            if symbol_type == SymbolType::Class {
                for signature in ["pub struct Model", "impl Model"] {
                    assert!(
                        result.items.iter().any(|item| matches!(
                            &item.metadata,
                            Some(EntityMetadata::Code(metadata))
                                if metadata.signature.as_deref() == Some(signature)
                        )),
                        "{mode:?}: {signature}"
                    );
                }
            }
        }
    }
    let unfiltered = engine
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Fts,
                query: "orchard".into(),
            }],
            limit: Some(30),
            auto_update: false,
            allow_remote: true,
            ..ContextOptions::default()
        })
        .await?;
    assert!(unfiltered.items.iter().any(|item| matches!(
        &item.metadata,
        Some(EntityMetadata::Code(metadata))
            if metadata.signature.as_deref() == Some("impl Model")
                && metadata.symbol_type == Some(SymbolType::Class)
    )));
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn public_engine_persists_searches_updates_and_drops_real_storage() -> TestResult {
    let temporary = tempfile::Builder::new()
        .prefix("engine storage ")
        .tempdir()?;
    // Windows canonical paths have a verbatim prefix; the native boundary must handle it.
    let canonical_root = fs::canonicalize(temporary.path())?;
    let root = canonical_root.as_path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(
        root.join("auth.rs"),
        "/// Orchard authentication policy.\npub fn authenticate() -> bool { true }\n",
    )?;
    fs::write(
        root.join("billing.md"),
        "# Billing\n\nInvoices and monthly payments.\n",
    )?;
    fs::write(
        root.join("tmp"),
        "A readable extensionless office memorandum.\n",
    )?;
    fs::write(root.join("opaque"), [0_u8, 255, 0, 128])?;
    fs::write(root.join("state.sqlite"), b"SQLite format 3\0")?;
    fs::create_dir(root.join("nested"))?;

    let engine = ZvecGrep::new();
    let initial = engine.index(index_options(root)).await?;
    assert_eq!(initial.files_added, 3, "{initial:?}");
    assert_eq!(
        fts_paths(&engine, root, "memorandum").await?,
        [PathBuf::from("tmp")]
    );
    assert_eq!(initial.files_failed, 0);
    let info = engine.info(info_options(root)).await?;
    assert!(info.indexed);
    assert!(info.index_path.exists());
    let fts = info
        .workspace_index
        .as_ref()
        .expect("workspace info")
        .fts
        .as_ref()
        .expect("FTS info");
    assert_eq!(fts.tokenizer, "jieba");
    assert_eq!(fts.filters, ["lowercase"]);
    assert_eq!(info.status.as_ref().expect("status").files_indexed, 3);
    assert_eq!(
        fts_paths(&engine, root, "orchard").await?,
        [PathBuf::from("auth.rs")]
    );
    assert_eq!(
        fts_paths(&engine, &root.join("nested"), "invoices").await?,
        [PathBuf::from("billing.md")]
    );

    let hybrid = engine
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            query: Some("orchard authentication".to_owned()),
            auto_update: false,
            allow_remote: true,
            ..ContextOptions::default()
        })
        .await?;
    assert!(
        hybrid
            .items
            .iter()
            .any(|item| item.relative_path == Path::new("auth.rs"))
    );
    let calls = server.requests.load(Ordering::Acquire);
    let unchanged = engine.index(index_options(root)).await?;
    assert_eq!(unchanged.files_unchanged, 3);
    assert_eq!(server.requests.load(Ordering::Acquire), calls);
    engine.close();
    assert_eq!(
        engine
            .info(info_options(root))
            .await
            .expect_err("closed engine")
            .code(),
        EngineError::RESOURCE_CLOSED
    );
    drop(engine);

    let engine = ZvecGrep::new();
    assert!(engine.info(info_options(root)).await?.indexed);
    assert_eq!(
        fts_paths(&engine, root, "orchard").await?,
        [PathBuf::from("auth.rs")]
    );
    let vector = engine
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Vector,
                query: "orchard authentication".to_owned(),
            }],
            auto_update: false,
            allow_remote: true,
            ..ContextOptions::default()
        })
        .await?;
    assert!(
        vector
            .items
            .iter()
            .any(|item| item.relative_path == Path::new("auth.rs"))
    );

    fs::write(
        root.join("auth.rs"),
        "/// Vineyard session renewal policy.\npub fn renew_session() -> bool { false }\n",
    )?;
    fs::remove_file(root.join("billing.md"))?;
    fs::write(
        root.join("support.txt"),
        "Customer support handles delivery inquiries.\n",
    )?;
    let updated = engine.index(index_options(root)).await?;
    assert_eq!(
        (
            updated.files_added,
            updated.files_modified,
            updated.files_deleted
        ),
        (1, 1, 1)
    );
    assert!(fts_paths(&engine, root, "orchard").await?.is_empty());
    assert!(fts_paths(&engine, root, "invoices").await?.is_empty());
    assert_eq!(
        fts_paths(&engine, root, "vineyard").await?,
        [PathBuf::from("auth.rs")]
    );
    assert_eq!(
        fts_paths(&engine, root, "delivery").await?,
        [PathBuf::from("support.txt")]
    );

    let before_rebuild = engine.info(info_options(root)).await?;
    let rebuilt = engine
        .index(IndexOptions {
            rebuild: true,
            ..index_options(root)
        })
        .await?;
    assert_eq!(rebuilt.files_added, 3);
    let after_rebuild = engine.info(info_options(root)).await?;
    assert_eq!(
        after_rebuild
            .workspace_index
            .as_ref()
            .expect("rebuilt workspace")
            .root,
        before_rebuild
            .workspace_index
            .as_ref()
            .expect("original workspace")
            .root,
    );
    assert_eq!(after_rebuild.index_path, before_rebuild.index_path);
    assert_eq!(after_rebuild.index_path, root.join(".zvec-grep/index"));
    assert!(after_rebuild.index_path.is_dir());
    let rebuilt_query = engine
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Vector,
                query: "vineyard session renewal".to_owned(),
            }],
            auto_update: false,
            allow_remote: true,
            ..ContextOptions::default()
        })
        .await?;
    assert!(
        rebuilt_query
            .items
            .iter()
            .any(|item| item.relative_path == Path::new("auth.rs"))
    );

    assert!(engine.drop_index(info_options(root)).await?);
    assert!(!engine.drop_index(info_options(root)).await?);
    assert!(!info.index_path.exists());
    assert!(!after_rebuild.index_path.exists());
    assert!(!engine.info(info_options(root)).await?.indexed);
    assert!(root.join("auth.rs").is_file());

    configure_remote_model(root, server.address)?;
    engine.index(index_options(root)).await?;
    let orphaned_index_path = engine.info(info_options(root)).await?.index_path;
    assert!(orphaned_index_path.is_dir());
    fs::remove_file(root.join(".zvec-grep/manifest.json"))?;
    assert!(
        engine.drop_index(info_options(root)).await?,
        "orphaned backend can be removed"
    );
    assert!(!orphaned_index_path.exists());
    assert!(!info.index_path.exists());
    engine.close();
    Ok(())
}

#[tokio::test]
async fn initial_build_publishes_successes_and_incrementally_retries_failed_files() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let home = root.join(".zvec-grep");
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(root.join("broken.txt"), [255_u8, 254, 255])?;
    fs::write(root.join("stable.txt"), "Stable orchard baseline.\n")?;
    let engine = ZvecGrep::new();
    let initial = engine.index(index_options(root)).await?;
    assert_eq!(initial.files_failed, 1);
    assert_eq!(initial.failed_files.len(), 1);
    assert_eq!(initial.failed_files[0].path, Path::new("broken.txt"));
    assert!(!initial.failed_files[0].reason.is_empty());
    let info = engine.info(info_options(root)).await?;
    assert!(info.indexed);
    let status = info.status.expect("published status");
    assert_eq!((status.files_failed, status.files_indexed), (1, 1));
    assert_eq!(status.failed_files[0].path, Path::new("broken.txt"));
    assert!(!home.join("temp/build.json").exists());
    assert!(home.join("index").is_dir());
    assert!(!home.join("temp/new").exists());
    assert!(!home.join("temp/old").exists());
    assert_eq!(
        fts_paths(&engine, root, "orchard").await?,
        [PathBuf::from("stable.txt")]
    );
    let inputs = server.inputs.load(Ordering::Acquire);
    fs::write(
        root.join("broken.txt"),
        "Recovered readable nebula documentation.\n",
    )?;
    engine.close();
    drop(engine);

    let engine = ZvecGrep::new();
    let resumed = engine.index(index_options(root)).await?;
    assert_eq!((resumed.files_unchanged, resumed.files_failed), (1, 0));
    assert!(resumed.failed_files.is_empty());
    assert_eq!(server.inputs.load(Ordering::Acquire), inputs + 1);
    let after = engine.info(info_options(root)).await?;
    assert_eq!(after.index_path, info.index_path);
    let status = after.status.expect("published status");
    assert_eq!((status.files_failed, status.files_indexed), (0, 2));
    assert!(status.failed_files.is_empty());
    let records = native_file_records(&after.index_path)?;
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|record| record["index_status"]["kind"] == "indexed")
    );
    assert_eq!(
        fts_paths(&engine, root, "nebula").await?,
        [PathBuf::from("broken.txt")]
    );
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
async fn rebuild_publishes_successful_files_and_records_failures_for_incremental_retry()
-> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let home = root.join(".zvec-grep");
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(
        root.join("note.txt"),
        "Orchard documentation remains available.\n",
    )?;
    fs::write(
        root.join("stable.txt"),
        "Stable baseline that must be embedded again.\n",
    )?;
    let engine = ZvecGrep::new();
    engine.index(index_options(root)).await?;
    let original_path = engine.info(info_options(root)).await?.index_path;
    let original_inputs = server.inputs.load(Ordering::Acquire);
    fs::write(root.join("note.txt"), [255_u8, 254, 255])?;
    let rebuilt = engine
        .index(IndexOptions {
            rebuild: true,
            ..index_options(root)
        })
        .await?;
    assert_eq!(rebuilt.files_failed, 1);
    assert_eq!(rebuilt.failed_files[0].path, Path::new("note.txt"));
    assert_eq!(server.inputs.load(Ordering::Acquire), original_inputs + 1);
    let published = engine.info(info_options(root)).await?;
    assert_eq!(published.index_path, original_path);
    assert!(original_path.is_dir());
    let status = published.status.expect("published status");
    assert_eq!((status.files_indexed, status.files_failed), (1, 1));
    assert_eq!(status.failed_files[0].path, Path::new("note.txt"));
    assert!(!home.join("temp/build.json").exists());
    assert!(home.join("index").is_dir());
    assert!(!home.join("temp/new").exists());
    assert!(!home.join("temp/old").exists());
    assert!(fts_paths(&engine, root, "orchard").await?.is_empty());
    assert_eq!(
        fts_paths(&engine, root, "baseline").await?,
        [PathBuf::from("stable.txt")]
    );
    fs::write(
        root.join("note.txt"),
        "Vineyard replacement documentation.\n",
    )?;
    engine.close();
    drop(engine);

    let engine = ZvecGrep::new();
    let inputs = server.inputs.load(Ordering::Acquire);
    let resumed = engine.index(index_options(root)).await?;
    assert_eq!((resumed.files_unchanged, resumed.files_failed), (1, 0));
    assert_eq!(server.inputs.load(Ordering::Acquire), inputs + 1);
    assert_eq!(
        engine.info(info_options(root)).await?.index_path,
        published.index_path
    );
    assert_eq!(
        fts_paths(&engine, root, "vineyard").await?,
        [PathBuf::from("note.txt")]
    );
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
async fn incremental_failure_removes_all_old_searchable_content_for_the_file() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(root.join("note.txt"), "Orchard original documentation.\n")?;
    fs::write(root.join("stable.txt"), "Unchanged vineyard baseline.\n")?;
    let engine = ZvecGrep::new();
    engine.index(index_options(root)).await?;
    let index_path = engine.info(info_options(root)).await?.index_path;
    let inputs = server.inputs.load(Ordering::Acquire);
    fs::write(root.join("note.txt"), [255_u8, 254, 255])?;
    let updated = engine.index(index_options(root)).await?;
    assert_eq!((updated.files_unchanged, updated.files_failed), (1, 1));
    assert_eq!(updated.failed_files[0].path, Path::new("note.txt"));
    assert_eq!(server.inputs.load(Ordering::Acquire), inputs);
    assert!(fts_paths(&engine, root, "orchard").await?.is_empty());
    assert_eq!(
        fts_paths(&engine, root, "vineyard").await?,
        [PathBuf::from("stable.txt")]
    );
    assert_single_text_projection(&index_path, "stable.txt")?;
    let status = engine
        .info(info_options(root))
        .await?
        .status
        .expect("status");
    assert_eq!((status.files_indexed, status.files_failed), (1, 1));
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn public_engine_recovers_pending_files_without_skipping_unchanged_sources() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    let source_path = root.join("note.txt");
    let contents = "Orchard documentation survives interrupted indexing.\n";
    fs::write(&source_path, contents)?;
    let modified = fs::metadata(&source_path)?.modified()?;

    let engine = ZvecGrep::new();
    let initial = engine.index(index_options(root)).await?;
    assert_eq!((initial.files_added, initial.files_failed), (1, 0));
    assert_eq!(
        fts_paths(&engine, root, "orchard").await?,
        [PathBuf::from("note.txt")]
    );
    let index_path = engine.info(info_options(root)).await?.index_path;
    let requests = server.requests.load(Ordering::Acquire);
    assert!(requests > 0);
    assert_eq!(server.inputs.load(Ordering::Acquire), 1);
    engine.close();
    drop(engine);

    let files_path = index_path.join("files");
    let source = {
        let files = native_documents(&files_path)?;
        assert_eq!(files.len(), 1);
        files[0].get_string("payload")?.expect("source payload")
    };
    // Simulate interruption after recording NotIndexed. Opening the store must
    // preserve this state and any remaining search documents until indexing retries.
    let original: Value = serde_json::from_str(&source)?;
    let id = u32::try_from(original["id"].as_u64().expect("file ID"))?;
    set_native_file_status(&index_path, id, "not_indexed")?;

    let engine = ZvecGrep::new();
    let status = engine
        .info(info_options(root))
        .await?
        .status
        .expect("status");
    assert_eq!(
        (
            status.files_pending,
            status.files_indexed,
            status.files_failed
        ),
        (1, 0, 0)
    );
    assert!(!index_path.join("pending.json").exists());
    assert_eq!(
        fts_paths(&engine, root, "orchard").await?,
        [PathBuf::from("note.txt")]
    );
    assert_eq!(server.requests.load(Ordering::Acquire), requests);
    engine.close();
    drop(engine);

    let files = native_documents(&files_path)?;
    assert_eq!(
        files.len(),
        1,
        "recovery preserves the source for reindexing"
    );
    let original: Value = serde_json::from_str(&source)?;
    assert_eq!(original["index_status"]["kind"], "indexed");
    let recovered: Value = serde_json::from_str(
        &files[0]
            .get_string("payload")?
            .expect("recovered file payload"),
    )?;
    assert!(recovered.get("formats").is_none());
    for field in ["id", "relative_path", "snapshot"] {
        assert_eq!(
            recovered[field], original[field],
            "recovery preserves {field}"
        );
    }
    assert_eq!(recovered["index_status"], json!({"kind": "not_indexed"}));
    assert_single_text_projection(&index_path, "note.txt")?;
    assert_eq!(fs::read_to_string(&source_path)?, contents);
    assert_eq!(fs::metadata(&source_path)?.modified()?, modified);
    assert_eq!(server.requests.load(Ordering::Acquire), requests);

    let engine = ZvecGrep::new();
    let recovered = engine.index(index_options(root)).await?;
    assert_eq!((recovered.files_unchanged, recovered.files_failed), (0, 0));
    let after_reindex = server.requests.load(Ordering::Acquire);
    assert!(
        after_reindex > requests,
        "pending sources must be embedded again"
    );
    assert_eq!(
        fts_paths(&engine, root, "orchard").await?,
        [PathBuf::from("note.txt")]
    );
    let status = engine
        .info(info_options(root))
        .await?
        .status
        .expect("status");
    assert_eq!((status.files_pending, status.files_indexed), (0, 1));
    let vector = engine
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Vector,
                query: "orchard documentation".to_owned(),
            }],
            auto_update: false,
            allow_remote: true,
            ..ContextOptions::default()
        })
        .await?;
    assert!(
        vector
            .items
            .iter()
            .any(|item| item.relative_path == Path::new("note.txt"))
    );
    let after_search = server.requests.load(Ordering::Acquire);
    let unchanged = engine.index(index_options(root)).await?;
    assert_eq!(unchanged.files_unchanged, 1);
    assert_eq!(server.requests.load(Ordering::Acquire), after_search);
    engine.drop_index(info_options(root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
async fn missing_ignore_files_are_skipped_and_restored_rules_apply() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path().join("source");
    fs::create_dir(&root)?;
    let root = fs::canonicalize(root)?;
    let ignored = temporary.path().join("external.ignore");
    fs::write(&ignored, "*.log\n")?;
    fs::write(
        root.join("note.txt"),
        "Orchard search survives missing scan dependencies.\n",
    )?;
    let server = EmbeddingServer::start()?;
    configure_remote_model(&root, server.address)?;
    let engine = ZvecGrep::new();
    engine
        .index(IndexOptions {
            scan: zg_engine::api::index::options::ScanRulesUpdate {
                ignore_files: Some(vec![ignored.clone()]),
                ..Default::default()
            },
            ..index_options(&root)
        })
        .await?;
    let manifest_path = root.join(".zvec-grep/manifest.json");
    let before = fs::read(&manifest_path)?;
    fs::remove_file(&ignored)?;

    assert!(
        engine
            .info(InfoOptions {
                include_status: false,
                ..info_options(&root)
            })
            .await?
            .indexed
    );
    let results = engine
        .context(ContextOptions {
            root: Some(root.clone()),
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Fts,
                query: "orchard".into(),
            }],
            auto_update: false,
            ..ContextOptions::default()
        })
        .await?;
    assert_eq!(results.items.len(), 1);
    assert_eq!(fs::read(&manifest_path)?, before);

    let unchanged = engine.index(index_options(&root)).await?;
    assert_eq!(unchanged.files_unchanged, 1);
    let saved: Value = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    let original: Value = serde_json::from_slice(&before)?;
    assert_eq!(saved["scan"], original["scan"]);

    fs::write(&ignored, "note.txt\n")?;
    let restored = engine.index(index_options(&root)).await?;
    assert_eq!(restored.files_deleted, 1);
    assert!(fts_paths(&engine, &root, "orchard").await?.is_empty());

    engine
        .index(IndexOptions {
            scan: zg_engine::api::index::options::ScanRulesUpdate {
                ignore_files: Some(Vec::new()),
                ..Default::default()
            },
            ..index_options(&root)
        })
        .await?;
    assert_eq!(
        fts_paths(&engine, &root, "orchard").await?,
        [PathBuf::from("note.txt")]
    );
    engine.close();
    Ok(())
}

#[tokio::test]
async fn case_distinct_stored_paths_allow_queries_updates_and_rebuilds() -> TestResult {
    let server = EmbeddingServer::start()?;
    for rebuild in [false, true] {
        let temporary = tempdir()?;
        let root = temporary.path();
        configure_remote_model(root, server.address)?;
        fs::write(root.join("Room.txt"), "Orchard original documentation.\n")?;
        let engine = ZvecGrep::new();
        let initial = engine.index(index_options(root)).await?;
        assert_eq!((initial.files_added, initial.files_failed), (1, 0));

        // A scoped update preserves the old spelling outside its exact path scope.
        // Both records then resolve to one source on case-insensitive filesystems.
        fs::rename(root.join("Room.txt"), root.join("temporary.tmp"))?;
        fs::rename(root.join("temporary.tmp"), root.join("room.txt"))?;
        let renamed = engine
            .index(IndexOptions {
                changes: vec![WorkspaceChange::Upsert(PathBuf::from("room.txt"))],
                ..index_options(root)
            })
            .await?;
        assert_eq!(
            (
                renamed.files_added,
                renamed.files_deleted,
                renamed.files_failed
            ),
            (1, 0, 0)
        );
        engine.close();
        drop(engine);

        let index_path = root.join(".zvec-grep/index");
        let records = native_file_records(&index_path)?;
        assert_eq!(records.len(), 2);
        let paths = records
            .iter()
            .map(|record| {
                record["relative_path"]["components"][0]
                    .as_str()
                    .expect("stored source name")
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(paths, BTreeSet::from(["Room.txt", "room.txt"]));

        let engine = ZvecGrep::new();
        assert!(
            fts_paths(&engine, root, "orchard")
                .await?
                .contains(&PathBuf::from("room.txt"))
        );
        let info = engine.info(info_options(root)).await?;
        assert!(info.indexed);
        assert_eq!(info.status.expect("index status").files_failed, 0);

        fs::write(
            root.join("room.txt"),
            "Vineyard replacement documentation with current content.\n",
        )?;
        let updated = engine
            .index(IndexOptions {
                rebuild,
                ..index_options(root)
            })
            .await?;
        assert_eq!((updated.files_failed, updated.files_pending), (0, 0));
        let records = native_file_records(&index_path)?;
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0]["relative_path"],
            json!({"components": ["room.txt"]})
        );
        assert_eq!(
            fts_paths(&engine, root, "vineyard").await?,
            [PathBuf::from("room.txt")]
        );
        assert!(fts_paths(&engine, root, "orchard").await?.is_empty());
        engine.drop_index(info_options(root)).await?;
        engine.close();
    }
    Ok(())
}

#[tokio::test]
async fn public_engine_reuses_relative_files_after_moving_workspace() -> TestResult {
    let temporary = tempdir()?;
    let original_root = temporary.path().join("original");
    fs::create_dir_all(original_root.join("src"))?;
    let original_root = fs::canonicalize(original_root)?;
    let server = EmbeddingServer::start()?;
    configure_remote_model(&original_root, server.address)?;
    fs::write(
        original_root.join("src/note.txt"),
        "Orchard relocation preserves workspace identity.\n",
    )?;
    let query = |root: &Path, term: &str| ContextOptions {
        root: Some(root.to_path_buf()),
        routes: vec![ContextRoute {
            mode: ContextRouteMode::Fts,
            query: term.to_owned(),
        }],
        auto_update: false,
        allow_remote: true,
        ..ContextOptions::default()
    };
    let engine = ZvecGrep::new();
    engine.index(index_options(&original_root)).await?;
    let before = engine.context(query(&original_root, "orchard")).await?;
    assert_eq!(before.items.len(), 1);
    let entity_id = before.items[0].entity_id.clone();
    assert!(entity_id.is_some());
    let manifest_bytes = fs::read(original_root.join(".zvec-grep/manifest.json"))?;
    let manifest: Value = serde_json::from_slice(&manifest_bytes)?;
    assert!(manifest["sourceRoot"].get("relative").is_none());
    assert_eq!(
        manifest["sourceRoot"]["recordedPath"],
        original_root.to_string_lossy().as_ref()
    );
    for field in ["root", "path", "name"] {
        assert!(manifest.get(field).is_none());
    }
    assert!(
        manifest["index"]["descriptor"]["embeddingConfigs"]["qwen/text-embedding-v4"]["apiKey"]
            .is_object()
    );
    assert!(!String::from_utf8_lossy(&manifest_bytes).contains("local-test-key"));
    engine.close();
    drop(engine);

    let relocated_root = temporary.path().join("relocated");
    fs::rename(&original_root, &relocated_root)?;
    let relocated_root = fs::canonicalize(relocated_root)?;
    let engine = ZvecGrep::new();
    let after = engine
        .context(query(&relocated_root.join("src"), "orchard"))
        .await?;
    assert_eq!(after.items.len(), 1);
    assert_eq!(after.items[0].entity_id, entity_id);
    assert_eq!(after.items[0].relative_path, Path::new("src/note.txt"));
    assert_eq!(
        after.items[0].absolute_path,
        relocated_root.join("src/note.txt")
    );
    assert_eq!(after.items[0].status, ContextItemStatus::Fresh);
    assert_eq!(
        fs::read(relocated_root.join(".zvec-grep/manifest.json"))?,
        manifest_bytes,
        "opening a relocated workspace must not rewrite its manifest"
    );

    let calls = server.requests.load(Ordering::Acquire);
    let unchanged = engine.index(index_options(&relocated_root)).await?;
    assert_eq!(unchanged.files_unchanged, 1);
    assert_eq!((unchanged.files_added, unchanged.files_deleted), (0, 0));
    assert_eq!(server.requests.load(Ordering::Acquire), calls);

    fs::write(
        relocated_root.join("src/note.txt"),
        "Vineyard updated content.\n",
    )?;
    let updated = engine
        .index(IndexOptions {
            changes: vec![WorkspaceChange::Upsert(PathBuf::from("src/note.txt"))],
            ..index_options(&relocated_root)
        })
        .await?;
    assert_eq!(updated.files_modified, 1);
    let result = engine.context(query(&relocated_root, "vineyard")).await?;
    assert_eq!(result.items.len(), 1);
    assert_ne!(result.items[0].entity_id, entity_id);
    assert!(
        engine
            .context(query(&relocated_root, "orchard"))
            .await?
            .items
            .is_empty()
    );
    engine.drop_index(info_options(&relocated_root)).await?;
    engine.close();
    Ok(())
}

#[tokio::test]
async fn copied_workspaces_keep_credentials_and_update_independently() -> TestResult {
    let temporary = tempdir()?;
    let original = temporary.path().join("original");
    let copied = temporary.path().join("copy");
    fs::create_dir_all(original.join("src"))?;
    fs::write(
        original.join("src/note.txt"),
        "Orchard original documentation.",
    )?;
    let server = EmbeddingServer::start()?;
    configure_remote_model(&original, server.address)?;
    let engine = ZvecGrep::new();
    engine.index(index_options(&original)).await?;
    let original_records = native_file_records(&original.join(".zvec-grep/index"))?;
    engine.close();
    drop(engine);
    copy_workspace(&original, &copied)?;

    let engine = ZvecGrep::new();
    let query = engine
        .context(ContextOptions {
            root: Some(copied.join("src")),
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Vector,
                query: "orchard".into(),
            }],
            auto_update: false,
            allow_remote: true,
            ..ContextOptions::default()
        })
        .await?;
    assert_eq!(query.items.len(), 1);
    assert_eq!(
        query.items[0].absolute_path,
        fs::canonicalize(copied.join("src/note.txt"))?
    );
    assert_eq!(
        native_file_records(&copied.join(".zvec-grep/index"))?,
        original_records
    );

    fs::write(
        copied.join("src/note.txt"),
        "Vineyard copied documentation.",
    )?;
    let updated = engine
        .index(IndexOptions {
            api_key: None,
            ..index_options(&copied)
        })
        .await?;
    assert_eq!(updated.files_modified, 1);
    assert_eq!(
        fts_paths(&engine, &copied, "vineyard").await?,
        [PathBuf::from("src/note.txt")]
    );
    assert!(fts_paths(&engine, &original, "vineyard").await?.is_empty());
    assert_eq!(
        fts_paths(&engine, &original, "orchard").await?,
        [PathBuf::from("src/note.txt")]
    );
    assert_eq!(
        native_file_records(&original.join(".zvec-grep/index"))?,
        original_records
    );

    fs::write(
        original.join("src/note.txt"),
        "Meadow independently updated original.",
    )?;
    assert_eq!(
        engine.index(index_options(&original)).await?.files_modified,
        1
    );
    assert!(fts_paths(&engine, &copied, "meadow").await?.is_empty());
    assert!(engine.drop_index(info_options(&copied)).await?);
    assert!(engine.info(info_options(&original)).await?.indexed);
    assert_eq!(
        fts_paths(&engine, &original, "meadow").await?,
        [PathBuf::from("src/note.txt")]
    );
    engine.drop_index(info_options(&original)).await?;
    engine.close();
    Ok(())
}

fn copy_workspace(source: &Path, destination: &Path) -> std::io::Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_workspace(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

async fn fts_paths(
    engine: &ZvecGrep,
    root: &Path,
    query: &str,
) -> Result<Vec<PathBuf>, EngineError> {
    let result = engine
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Fts,
                query: query.to_owned(),
            }],
            auto_update: false,
            allow_remote: true,
            ..ContextOptions::default()
        })
        .await?;
    let mut paths = result
        .items
        .into_iter()
        .map(|item| item.relative_path)
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn assert_single_text_projection(index_path: &Path, filename: &str) -> TestResult {
    let entities = native_documents(&index_path.join("entities"))?;
    let text = native_documents(&index_path.join("text"))?;
    assert_eq!(entities.len(), 1);
    assert_eq!(text.len(), 1);
    assert_eq!(text[0].get_string("file_name")?.as_deref(), Some(filename));
    let owner = text[0].get_string("entity_id")?.expect("fragment owner");
    assert_eq!(entities[0].get_pk(), Some(owner.as_str()));
    assert!(native_documents(&index_path.join("code"))?.is_empty());
    Ok(())
}

fn assert_vector_indexes_complete(index_path: &Path) -> TestResult {
    for kind in ["text", "code"] {
        let path = index_path.join(kind);
        #[cfg(windows)]
        let path = dunce::simplified(&path);
        let mut options = zvec_rust::CollectionOptions::new()?;
        options.set_read_only(true)?;
        let collection = zvec_rust::Collection::open(
            path.to_str().expect("UTF-8 collection path"),
            Some(&options),
        )?;
        let stats = collection.stats()?;
        if stats.doc_count == 0 {
            collection.close()?;
            continue;
        }
        assert_eq!(stats.indexes.len(), 1);
        assert!(
            stats.indexes[0].completeness >= 1.0,
            "default indexing must finish the vector index: {stats:?}"
        );
        collection.close()?;
    }
    Ok(())
}
