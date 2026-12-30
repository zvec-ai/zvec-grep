mod support;

use std::{
    collections::BTreeSet,
    fmt::Write,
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
            result::{ContextItem, ContextItemStatus, EntityMetadata},
        },
        definitions::{DefinitionOptions, DefinitionPreview, DefinitionSource},
        index::{
            FtsConfigUpdate, IndexOptions,
            options::{ImageIndexing, WorkspaceChange},
        },
        info::InfoOptions,
        relationships::RelationshipOptions,
    },
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn grouped_fts(root: &Path, queries: [&str; 2], limit: usize) -> ContextOptions {
    ContextOptions {
        root: Some(root.to_path_buf()),
        routes: queries
            .map(|query| ContextRoute {
                mode: ContextRouteMode::Fts,
                query: query.into(),
            })
            .into(),
        limit: Some(limit),
        trace: true,
        auto_update: false,
        allow_remote: true,
        ..ContextOptions::default()
    }
}

fn symbol_names(items: &[ContextItem]) -> Vec<&str> {
    items
        .iter()
        .map(|item| match &item.metadata {
            Some(EntityMetadata::Code(code)) => code.symbol_name.as_deref().expect("symbol"),
            _ => panic!("expected a code symbol"),
        })
        .collect()
}

#[tokio::test]
async fn auto_code_filter_splits_identifiers_after_reopening_the_index() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(root.join("camel.rs"), "fn getUserName() {}\n")?;
    fs::write(root.join("snake.rs"), "fn get_user_name() {}\n")?;
    let engine = ZvecGrep::new();
    let mut options = index_options(root);
    options.rebuild = true;
    options.fts = Some(FtsConfigUpdate::new(
        Some("standard".into()),
        Some(vec!["lowercase".into()]),
        None,
    )?);
    let result = engine.index(options).await?;
    assert_eq!(result.warnings.len(), 1);
    assert!(result.warnings[0].contains("[code, lowercase]"));
    engine.close();

    let reopened = ZvecGrep::new();
    for query in ["user", "getusername"] {
        assert_eq!(
            fts_paths(&reopened, root, query).await?,
            [PathBuf::from("camel.rs"), PathBuf::from("snake.rs")],
            "{query}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn merged_query_groups_recover_a_covered_sibling() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(
        root.join("storage.py"),
        "class Cache:\n    def get(self):\n        return self.value\n\n    def put(self, writebeacon):\n        self.value = writebeacon\n",
    )?;
    let engine = ZvecGrep::new();
    engine.index(index_options(root)).await?;
    for (queries, groups, merged) in [
        (
            ["get", "writebeacon"],
            ["get", "Cache"],
            &["get", "put"][..],
        ),
        (["writebeacon", "get"], ["Cache", "get"], &["Cache"][..]),
    ] {
        let result = engine.context(grouped_fts(root, queries, 2)).await?;
        assert_eq!(result.group_results.len(), groups.len());
        for (group, expected) in result.group_results.iter().zip(groups) {
            assert_eq!(symbol_names(&group.items), [expected]);
        }
        assert_eq!(symbol_names(&result.items), merged);
        if let Some(put) = result.items.get(1) {
            let trace = put.trace.as_ref().expect("recovered method trace");
            let ranking = trace.ranking.as_ref().expect("recovered method ranking");
            assert!(!trace.final_selection.returned_by_limit);
            assert_eq!(trace.final_selection.cutoff_rank, 2);
            assert_eq!(put.query_groups.len(), 1);
            assert_eq!(put.query_groups[0].query, "writebeacon");
            assert_eq!(put.query_groups[0].rank, ranking.rank);
            assert_eq!(put.score, Some(ranking.score));
        }
    }
    let primary = engine
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            queries: vec!["get".into(), "writebeacon".into()],
            limit: Some(2),
            auto_update: false,
            allow_remote: true,
            ..ContextOptions::default()
        })
        .await?;
    assert_eq!(symbol_names(&primary.group_results[1].items), ["Cache"]);
    assert_eq!(symbol_names(&primary.items), ["get", "put"]);
    assert_eq!(primary.items[0].coverage_group.as_deref(), Some("Q1"));
    assert_eq!(primary.items[1].coverage_group.as_deref(), Some("Q2"));
    Ok(())
}

#[tokio::test]
async fn recovered_siblings_share_the_remaining_group_slots() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    fs::write(
        root.join("storage.py"),
        "class WritebeaconPulseCache:
    def get(self):
        return pulse(pulse(self.value))

    def writebeacon_first(self, value):
        self.value = pulse(pulse(pulse(value)))

    def writebeacon_second(self):
        self.value = None

def ancillary_one(value):
    return writebeacon(pulse(value))

def ancillary_two(value):
    return writebeacon(pulse(value))
",
    )?;
    let engine = ZvecGrep::new();
    engine.index(index_options(root)).await?;
    for (limit, expected_siblings) in [(3, 1), (4, 2)] {
        let result = engine
            .context(grouped_fts(root, ["get", "writebeacon"], limit))
            .await?;
        assert_eq!(
            BTreeSet::from_iter(symbol_names(&result.group_results[1].items)),
            ["WritebeaconPulseCache", "ancillary_one", "ancillary_two"].into()
        );
        let merged = BTreeSet::from_iter(symbol_names(&result.items));
        assert!(
            merged.contains("get") && !merged.contains("WritebeaconPulseCache"),
            "{merged:?}"
        );
        assert!(
            merged.contains("ancillary_one") && merged.contains("ancillary_two"),
            "{merged:?}"
        );
        assert_eq!(
            merged
                .iter()
                .filter(|name| name.starts_with("writebeacon_"))
                .count(),
            expected_siblings,
            "{merged:?}"
        );
    }
    // Both get and writebeacon_first match the second query. Its last slot
    // can add new source even though the already returned get ranks higher.
    let result = engine
        .context(grouped_fts(root, ["get", "get pulse"], 3))
        .await?;
    assert_eq!(symbol_names(&result.group_results[0].items), ["get"]);
    assert_eq!(
        BTreeSet::from_iter(symbol_names(&result.group_results[1].items)),
        ["WritebeaconPulseCache", "ancillary_one", "ancillary_two"].into()
    );
    let merged = BTreeSet::from_iter(symbol_names(&result.items));
    assert_eq!(
        merged,
        ["get", "writebeacon_first", "ancillary_one", "ancillary_two"].into()
    );
    Ok(())
}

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
async fn find_definition_ranks_bodies_and_types_before_truncating() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    fs::write(root.join("a.h"), "int compute(int x);\n")?;
    fs::write(root.join("z.c"), "int compute(int x) { return x; }\n")?;
    let mut source = String::from(
        "impl<T> From<Vec<T>> for Client { fn from(_: Vec<T>) -> Self { Client } }\npub struct Client;\n",
    );
    source.push_str(&"impl Client {}\n".repeat(20));
    fs::write(root.join("client.rs"), source)?;
    let engine = ZvecGrep::new();
    let request = |symbol: &str| DefinitionOptions {
        root: Some(root.into()),
        symbol: symbol.into(),
        limit: Some(1),
        ..DefinitionOptions::default()
    };
    for graph in [None, Some(false), Some(true)] {
        if graph == Some(false) {
            configure_remote_model(root, server.address)?;
        }
        if graph.is_some() {
            engine
                .index(IndexOptions {
                    graph_indexing: graph,
                    rebuild: true,
                    ..index_options(root)
                })
                .await?;
        }
        let function = engine.find_definition(request("compute")).await?;
        assert!(function.truncated);
        assert_eq!(function.matches[0].symbol.file_path, Path::new("z.c"));
        let both = engine
            .find_definition(DefinitionOptions {
                limit: Some(2),
                ..request("compute")
            })
            .await?;
        assert!(!both.truncated);
        assert!(!both.matches[0].declaration);
        assert!(both.matches[1].declaration);
        assert_eq!(both.indexed, graph.is_some());
        assert_eq!(
            both.matches[0].source,
            Some(DefinitionSource::Complete(
                "int compute(int x) { return x; }".into()
            ))
        );
        assert_eq!(both.matches[1].source, None);
        let prototype = engine
            .find_definition(DefinitionOptions {
                globs: vec!["*.h".into()],
                ..request("compute")
            })
            .await?;
        assert!(!prototype.truncated);
        assert!(prototype.matches[0].declaration);
        let full = engine
            .find_definition(DefinitionOptions {
                preview: DefinitionPreview::Full,
                limit: Some(2),
                ..request("compute")
            })
            .await?;
        assert_eq!(
            full.matches[1].source,
            Some(DefinitionSource::Complete("int compute(int x);".into()))
        );
        let client = engine
            .find_definition(DefinitionOptions {
                limit: None,
                ..request("Client")
            })
            .await?;
        assert!(client.truncated);
        let lines: Vec<_> = client.matches.iter().map(|m| m.symbol.start_line).collect();
        assert_eq!(lines, [2, 1, 3, 4, 5, 6, 7, 8, 9, 10]);
        assert!(client.matches[..2].iter().all(|item| item.source.is_some()));
        assert!(client.matches[2..].iter().all(|item| item.source.is_none()));
    }
    fs::write(root.join("z.c"), "int compute(int x) { return 0; }\n")?;
    let snapshot = engine.find_definition(request("compute")).await?;
    assert_eq!(
        snapshot.matches[0].source,
        Some(DefinitionSource::Complete(
            "int compute(int x) { return x; }".into()
        ))
    );
    Ok(())
}

#[tokio::test]
async fn find_definition_keeps_ruby_scopes_with_and_without_an_index() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    fs::write(
        root.join("jobs.rb"),
        r"module Jobs
  class Queue::Worker
    def self.run; end
  end
  module ::Root::Tools
    def build; end
  end
end
class << A
  def enqueue(job); end
end
class << B
  def enqueue(job); end
end
def A.flush; end
def B.flush; end
",
    )?;
    let engine = ZvecGrep::new();
    let server = EmbeddingServer::start()?;
    for indexed in [false, true] {
        if indexed {
            configure_remote_model(root, server.address)?;
            engine.index(index_options(root)).await?;
        }
        for (query, name, line) in [
            ("Worker", "Jobs::Queue::Worker", 2),
            ("Jobs::Queue::Worker", "Jobs::Queue::Worker", 2),
            ("Jobs::Queue::Worker::run", "Jobs::Queue::Worker::run", 3),
            ("Tools", "Root::Tools", 5),
            ("Root::Tools::build", "Root::Tools::build", 6),
            ("A::enqueue", "A::enqueue", 10),
            ("B::enqueue", "B::enqueue", 13),
            ("A::flush", "A::flush", 15),
            ("B::flush", "B::flush", 16),
        ] {
            let result = engine
                .find_definition(DefinitionOptions {
                    root: Some(root.into()),
                    symbol: query.into(),
                    ..DefinitionOptions::default()
                })
                .await?;
            assert_eq!(result.matches.len(), 1, "{query}, indexed={indexed}");
            let symbol = &result.matches[0].symbol;
            assert_eq!(symbol.name, name);
            assert_eq!(symbol.start_line, line);
        }
    }
    Ok(())
}

#[tokio::test]
async fn find_definition_ranks_cpp_bodies_before_forward_declarations() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    fs::write(
        root.join("range.h"),
        "namespace App {\nstruct CellAddress;\nstruct CellAddress { int row; };\n}\n",
    )?;
    fs::write(
        root.join("forward.h"),
        "namespace App { struct CellAddress; }\n",
    )?;
    let engine = ZvecGrep::new();
    let server = EmbeddingServer::start()?;
    let request = |pattern: &str, limit| DefinitionOptions {
        root: Some(root.into()),
        symbol: "App::CellAddress".into(),
        globs: vec![pattern.into()],
        limit: Some(limit),
        ..DefinitionOptions::default()
    };
    for graph in [None, Some(false), Some(true)] {
        if graph == Some(false) {
            configure_remote_model(root, server.address)?;
        }
        if graph.is_some() {
            engine
                .index(IndexOptions {
                    graph_indexing: graph,
                    rebuild: true,
                    ..index_options(root)
                })
                .await?;
        }
        let top = engine.find_definition(request("range.h", 1)).await?;
        assert_eq!(top.indexed, graph.is_some());
        assert!(top.truncated);
        assert_eq!(top.matches[0].symbol.start_line, 3, "graph={graph:?}");
        let all = engine.find_definition(request("*.h", 3)).await?;
        let locations: Vec<_> = all
            .matches
            .iter()
            .map(|m| {
                assert_eq!(m.symbol.name, "App::CellAddress");
                (
                    m.symbol.file_path.as_path(),
                    m.symbol.start_line,
                    m.declaration,
                )
            })
            .collect();
        assert_eq!(
            locations,
            [
                (Path::new("range.h"), 3, false),
                (Path::new("forward.h"), 1, true),
                (Path::new("range.h"), 2, true),
            ]
        );
        let lone = engine.find_definition(request("forward.h", 1)).await?;
        assert!(!lone.truncated);
        assert!(lone.matches[0].declaration);
    }
    Ok(())
}

#[tokio::test]
async fn find_definition_keeps_cpp_scopes_with_and_without_an_index() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let mut header = String::from(
        "namespace DB {\nclass ColumnConst final {\npublic:\n    int getDataAt(int) const { return 1; }\n",
    );
    // A series of alternative signatures with shared bodies makes the C++
    // grammar lose the enclosing class, including methods before the first #if.
    for suffix in ["A", "B", "C"] {
        writeln!(
            header,
            "#if !defined(DEBUG)\n    void insert{suffix}(int)\n#else\n    void doInsert{suffix}(int)\n#endif\n    {{ }}"
        )?;
    }
    header.push_str("};\nint other() { return 1; }\n}\n");
    header.push_str("void A::run() {}\nnamespace DB { void A::run() {} }\n");
    fs::write(root.join("column.h"), header)?;
    let engine = ZvecGrep::new();
    let server = EmbeddingServer::start()?;
    for indexed in [false, true] {
        if indexed {
            configure_remote_model(root, server.address)?;
            engine.index(index_options(root)).await?;
        }
        for (query, name, line) in [
            ("ColumnConst::getDataAt", "DB::ColumnConst::getDataAt", 4),
            ("ColumnConst.getDataAt", "DB::ColumnConst::getDataAt", 4),
            ("DB.ColumnConst.getDataAt", "DB::ColumnConst::getDataAt", 4),
            ("::ColumnConst.getDataAt", "", 0),
            ("wrong.ColumnConst.getDataAt", "", 0),
            ("A.run", "A::run", 26),
            (
                "DB::ColumnConst::getDataAt",
                "DB::ColumnConst::getDataAt",
                4,
            ),
            ("ColumnConst::insertA", "DB::ColumnConst::insertA", 6),
            ("ColumnConst::doInsertA", "DB::ColumnConst::doInsertA", 8),
            ("DB::other", "DB::other", 24),
            ("A::run", "A::run", 26),
            ("DB::A::run", "DB::A::run", 27),
            ("Const::getDataAt", "", 0),
            ("::ColumnConst::getDataAt", "", 0),
            ("wrong::ColumnConst::getDataAt", "", 0),
            ("ColumnConst::other", "", 0),
        ] {
            let result = engine
                .find_definition(DefinitionOptions {
                    root: Some(root.into()),
                    symbol: query.into(),
                    ..DefinitionOptions::default()
                })
                .await?;
            assert_eq!(
                result.matches.len(),
                usize::from(line != 0),
                "{query}, indexed={indexed}"
            );
            if let Some(hit) = result.matches.first() {
                assert_eq!(hit.symbol.name, name);
                assert_eq!(hit.symbol.start_line, line);
                if matches!(query, "ColumnConst::insertA" | "ColumnConst::doInsertA") {
                    assert_eq!(hit.symbol.end_line, 10, "{query}, indexed={indexed}");
                    assert!(!hit.declaration, "{query}, indexed={indexed}");
                }
                assert!(!hit.signature.as_deref().unwrap_or_default().contains('#'));
            }
        }
    }
    Ok(())
}

fn write_rust_module_fixture(root: &Path) -> std::io::Result<()> {
    let src = root.join("crates/demo/src");
    for dir in ["api/store", "inline", "moved", "inner", "elsewhere"] {
        fs::create_dir_all(src.join(dir))?;
    }
    fs::write(
        src.join("lib.rs"),
        r#"
#[cfg_attr(docsrs, doc(cfg(feature = "parsing")))]
pub mod api;
#[path = "actual.rs"]
// A comment does not detach the attribute.
pub mod redirected;
#[ /* ownership */ path = "actual.rs"]
mod commented;
#[r#path = "actual.rs"]
mod raw;
#[cfg_attr(all(), r#path = "actual.rs")]
mod raw_conditional;
#[cfg_attr(test, cfg_attr(unix, path = "other.rs"))]
mod conditional;
#[path = "elsewhere"]
mod moved { mod leaf; }
mod inner {
    #![allow(dead_code)]
    // The path applies to the parent, not just its first item.
    #![path = "elsewhere"]
    fn unrelated() {}
    mod leaf;
}
mod inline { #![allow(dead_code)] mod leaf; }
mod orphan {}
pub fn open() {}
"#,
    )?;
    for file in [
        "actual.rs",
        "redirected.rs",
        "commented.rs",
        "raw.rs",
        "raw_conditional.rs",
        "conditional.rs",
        "moved/leaf.rs",
        "inner/leaf.rs",
        "elsewhere/leaf.rs",
        "other.rs",
        "inline/leaf.rs",
        "orphan.rs",
        "missing.rs",
    ] {
        fs::write(src.join(file), "pub fn build() {}")?;
    }
    fs::write(src.join("api.rs"), "pub fn build() {}\nmod store;\n")?;
    fs::write(
        src.join("api/store/mod.rs"),
        "pub struct Client;\nimpl Client { pub fn build() {} }\n",
    )
}

#[tokio::test]
async fn find_definition_resolves_declared_rust_modules_with_and_without_an_index() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    write_rust_module_fixture(root)?;
    let engine = ZvecGrep::new();
    let server = EmbeddingServer::start()?;
    for graph in [None, Some(false), Some(true)] {
        if graph == Some(false) {
            configure_remote_model(root, server.address)?;
        }
        if graph.is_some() {
            engine
                .index(IndexOptions {
                    graph_indexing: graph,
                    rebuild: true,
                    ..index_options(root)
                })
                .await?;
        }
        for (symbol, expected) in [
            ("api::build", Some("api.rs")),
            ("crate::api::build", Some("api.rs")),
            ("crate::open", Some("lib.rs")),
            ("crate::api::store::Client::build", Some("api/store/mod.rs")),
            ("inline.leaf.build", Some("inline/leaf.rs")),
            ("redirected", Some("lib.rs")),
            ("crate::redirected::build", None),
            ("crate::commented::build", None),
            ("crate::raw::build", None),
            ("crate::raw_conditional::build", None),
            ("crate::inner::leaf::build", None),
            ("conditional::build", None),
            ("moved::leaf::build", None),
            ("orphan::build", None),
            ("missing::build", None),
            ("wrong::api::build", None),
        ] {
            let result = engine
                .find_definition(DefinitionOptions {
                    root: Some(root.into()),
                    symbol: symbol.into(),
                    globs: if symbol == "api::build" {
                        vec!["**/api.rs".into()]
                    } else {
                        Vec::new()
                    },
                    ..DefinitionOptions::default()
                })
                .await?;
            let paths: Vec<_> = result
                .matches
                .into_iter()
                .map(|m| m.symbol.file_path)
                .collect();
            let wanted: Vec<_> = expected
                .map(|file| Path::new("crates/demo/src").join(file))
                .into_iter()
                .collect();
            assert_eq!(paths, wanted, "{symbol}, graph={graph:?}");
            assert!(!result.scan_incomplete);
        }
    }
    Ok(())
}

#[tokio::test]
async fn find_definition_disambiguates_java_packages() -> TestResult {
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    for package in ["alpha", "beta"] {
        fs::create_dir(root.join(package))?;
        fs::write(
            root.join(package).join("Handler.java"),
            format!(
                "package org.example.{package};\npublic class Handler {{\n    public void parse() {{}}\n}}\n"
            ),
        )?;
    }
    let engine = ZvecGrep::new();
    for graph in [None, Some(false), Some(true)] {
        if graph == Some(false) {
            configure_remote_model(root, server.address)?;
        }
        if graph.is_some() {
            engine
                .index(IndexOptions {
                    graph_indexing: graph,
                    rebuild: true,
                    ..index_options(root)
                })
                .await?;
        }
        for (symbol, expected) in [
            ("org.example.alpha.Handler", &["alpha/Handler.java"][..]),
            ("org.example.alpha.Handler.parse", &["alpha/Handler.java"]),
            ("org::example::beta::Handler::parse", &["beta/Handler.java"]),
            ("org.example.beta.Handler::parse", &["beta/Handler.java"]),
            ("org.example.unknown.Handler.parse", &[]),
            ("org.example.alpha.parse", &[]),
            (
                "Handler.parse",
                &["alpha/Handler.java", "beta/Handler.java"],
            ),
            ("::Handler", &["alpha/Handler.java", "beta/Handler.java"]),
            ("::parse", &[]),
        ] {
            let result = engine
                .find_definition(DefinitionOptions {
                    root: Some(root.into()),
                    symbol: symbol.into(),
                    ..DefinitionOptions::default()
                })
                .await?;
            let paths: Vec<_> = result
                .matches
                .iter()
                .map(|m| m.symbol.file_path.as_path())
                .collect();
            assert_eq!(
                paths,
                expected.iter().map(Path::new).collect::<Vec<_>>(),
                "{symbol}"
            );
        }
    }
    // Relationship roots use lexical scope only, even in the same graph-enabled index.
    for (symbol, expected) in [("Handler.parse", 2), ("org.example.alpha.Handler.parse", 0)] {
        let request = RelationshipOptions {
            root: Some(root.into()),
            symbol: symbol.into(),
            ..RelationshipOptions::default()
        };
        assert_eq!(
            engine.callers(request.clone()).await?.matches.len(),
            expected,
            "{symbol}"
        );
        assert_eq!(
            engine.callees(request).await?.matches.len(),
            expected,
            "{symbol}"
        );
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
    for (kind, symbol, summary) in [
        (SymbolType::Function, "outline_probe", "calls: stored_call"),
        (SymbolType::Class, "Probe", "members:"),
    ] {
        let result = engine
            .context(ContextOptions {
                root: Some(root.to_path_buf()),
                routes: vec![ContextRoute {
                    mode: ContextRouteMode::Fts,
                    query: symbol.into(),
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
    assert_eq!(schema["indexes"].as_array().expect("models").len(), 1);
    assert!(schema.get("tables").is_none());
    assert_eq!(
        fs::read_dir(&info.index_path)?
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy() == "text")
            .count(),
        1,
    );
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
    let collections = model_collections(&info.index_path)?;
    assert_eq!(collections.len(), 1);
    assert_vector_indexes_complete(&info.index_path)?;
    assert_eq!(native_documents(&collections[0])?.len(), 1);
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

fn qwen_index_options(root: &Path, server: &EmbeddingServer, model: &str) -> IndexOptions {
    use zg_engine::api::index::options::{Device, EmbeddingModelSpec};

    IndexOptions {
        embedding: Some(EmbeddingModelSpec {
            reference: model.to_owned(),
            revision: None,
            cache_dir: None,
            endpoint: None,
            device: Device::Auto,
        }),
        endpoint: Some(format!("http://{}/embeddings", server.address)),
        ..index_options(root)
    }
}

#[tokio::test]
async fn disabled_image_indexing_keeps_explicit_image_queries_separate_from_refresh() -> TestResult
{
    use zg_engine::{
        api::context::options::{CollectionKind, QueryImage},
        authorization::{index_authorizations, query_authorizations},
    };

    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    let photo = root.join("photo.png");
    image::RgbImage::new(2, 2).save(&photo)?;
    fs::write(root.join("lib.rs"), "pub fn image() {}")?;
    let engine = ZvecGrep::new();
    let mut index = IndexOptions {
        image_indexing: Some(ImageIndexing::Disabled),
        allow_remote: false,
        ..qwen_index_options(root, &server, "qwen/qwen3-vl-embedding")
    };
    index.authorized_remote = index_authorizations(&index)?;
    assert_eq!(index.authorized_remote.len(), 1);
    assert!(!index.authorized_remote[0].images);
    let built = engine.index(index).await?;
    assert_eq!((built.files_added, built.files_failed), (1, 0));
    let text_inputs = server.inputs.load(Ordering::Acquire);
    assert!(text_inputs > 0);
    engine.close();

    let engine = ZvecGrep::new();
    let info = engine.info(info_options(root)).await?;
    let workspace = info.workspace_index.expect("workspace");
    assert_eq!(workspace.image_indexing, ImageIndexing::Disabled);
    assert!(workspace.image_embedding.is_none());
    assert!(!info.index_path.join("image").exists());
    image::RgbImage::new(8, 8).save(&photo)?;
    let refresh = IndexOptions {
        root: Some(root.to_owned()),
        changes: vec![WorkspaceChange::Upsert("photo.png".into())],
        ..IndexOptions::default()
    };
    assert!(index_authorizations(&refresh)?.is_empty());
    assert_eq!(engine.index(refresh).await?.files_failed, 0);
    assert_eq!(server.inputs.load(Ordering::Acquire), text_inputs);

    let mut query = ContextOptions {
        root: Some(root.to_owned()),
        query_image: Some(QueryImage::Path { path: photo }),
        target_kinds: vec![CollectionKind::Text],
        refresh: Some(RefreshPolicy::Wait),
        ..ContextOptions::default()
    };
    let targets = query_authorizations(&query)?;
    assert_eq!(targets.len(), 1);
    assert!(targets[0].query_image && !targets[0].workspace_images);
    query.authorize_once(&targets[0]);
    let result = engine.context(query).await?;
    assert_eq!(result.items[0].relative_path, Path::new("lib.rs"));
    assert_eq!(server.inputs.load(Ordering::Acquire), text_inputs + 1);
    engine.close();
    Ok(())
}

#[tokio::test]
async fn image_policy_changes_require_rebuild_only_for_effective_collection_changes() -> TestResult
{
    use zg_engine::authorization::index_authorizations;

    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    image::RgbImage::new(2, 2).save(root.join("diagram.png"))?;
    let engine = ZvecGrep::new();
    let with_image = IndexOptions {
        image_embedding: Some("qwen/qwen3-vl-embedding".into()),
        ..qwen_index_options(root, &server, "local/potion-code-16m-v2")
    };
    assert_eq!(engine.index(with_image.clone()).await?.files_added, 1);
    let update = |policy| IndexOptions {
        root: Some(root.to_owned()),
        image_indexing: Some(policy),
        ..IndexOptions::default()
    };
    for policy in [ImageIndexing::Enabled, ImageIndexing::Auto] {
        let request = update(policy);
        assert!(index_authorizations(&request)?.is_empty());
        assert_eq!(engine.index(request).await?.files_unchanged, 1);
        let info = engine.info(info_options(root)).await?;
        let workspace = info.workspace_index.expect("workspace");
        assert_eq!(workspace.image_indexing, policy);
        assert!(workspace.image_embedding.is_some());
    }
    assert_eq!(server.inputs.load(Ordering::Acquire), 1);

    let mut disable = update(ImageIndexing::Disabled);
    let early = index_authorizations(&disable).expect_err("detect removal before consent");
    let error = engine
        .index(disable.clone())
        .await
        .expect_err("removing the image collection requires a rebuild");
    assert_eq!(early.message(), error.message());
    assert!(error.help().is_some_and(|help| help.contains("--rebuild")));
    disable.rebuild = true;
    engine.index(disable).await?;
    engine.close();

    let engine = ZvecGrep::new();
    let info = engine.info(info_options(root)).await?;
    let workspace = info.workspace_index.expect("workspace");
    assert_eq!(workspace.image_indexing, ImageIndexing::Disabled);
    assert!(workspace.image_embedding.is_none());
    assert!(!info.index_path.join("image").exists());
    let error = index_authorizations(&with_image)
        .expect_err("a model override alone cannot undo a saved opt-out");
    assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);

    // Returning to Auto must not silently restore the discarded remote image route.
    let inherit = update(ImageIndexing::Auto);
    assert!(index_authorizations(&inherit)?.is_empty());
    assert_eq!(engine.index(inherit).await?.files_added, 0);
    let early = index_authorizations(&with_image).expect_err("detect addition before consent");
    let error = engine
        .index(with_image.clone())
        .await
        .expect_err("adding the image collection requires a rebuild");
    assert_eq!(early.message(), error.message());
    assert!(error.help().is_some_and(|help| help.contains("--rebuild")));
    assert_eq!(server.inputs.load(Ordering::Acquire), 1);
    let restored = engine
        .index(IndexOptions {
            rebuild: true,
            image_indexing: Some(ImageIndexing::Enabled),
            ..with_image
        })
        .await?;
    assert_eq!((restored.files_added, restored.files_failed), (1, 0));
    assert_eq!(server.inputs.load(Ordering::Acquire), 2);
    engine.close();
    Ok(())
}

#[tokio::test]
async fn remote_consent_tracks_pending_text_and_image_inputs() -> TestResult {
    use zg_engine::authorization::index_authorizations;

    for (model, image) in [
        ("qwen/text-embedding-v4", false),
        ("qwen/qwen3-vl-embedding", true),
    ] {
        let temporary = tempdir()?;
        let root = temporary.path();
        let server = EmbeddingServer::start()?;
        let engine = ZvecGrep::new();
        let empty = IndexOptions {
            allow_remote: false,
            ..qwen_index_options(root, &server, model)
        };
        assert!(index_authorizations(&empty)?.is_empty());
        assert_eq!(engine.index(empty).await?.files_added, 0);
        assert_eq!(server.requests.load(Ordering::Acquire), 0);

        let refresh = IndexOptions {
            root: Some(root.to_owned()),
            ..IndexOptions::default()
        };
        if image {
            image::RgbImage::new(1, 1).save(root.join("diagram.png"))?;
        } else {
            fs::write(root.join("guide.txt"), "Orchard guide.")?;
        }
        let targets = index_authorizations(&refresh)?;
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].model, model);
        assert_eq!(targets[0].images, image);
        assert_eq!(server.requests.load(Ordering::Acquire), 0);
        let indexed = engine
            .index(IndexOptions {
                authorized_remote: targets,
                ..refresh.clone()
            })
            .await?;
        assert_eq!((indexed.files_added, indexed.files_failed), (1, 0));
        assert_eq!(server.inputs.load(Ordering::Acquire), 1);

        assert!(index_authorizations(&refresh)?.is_empty());
        assert_eq!(engine.index(refresh.clone()).await?.files_unchanged, 1);
        assert_eq!(server.requests.load(Ordering::Acquire), 1);

        if image {
            image::RgbImage::new(16, 16).save(root.join("diagram.png"))?;
        } else {
            fs::write(root.join("guide.txt"), "Updated orchard guide.")?;
        }
        let targets = index_authorizations(&refresh)?;
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].model, model);
        assert_eq!(targets[0].images, image);
        let error = engine
            .index(refresh)
            .await
            .expect_err("the previous one-time grant cannot authorize a changed file");
        assert_eq!(error.code(), EngineError::PERMISSION_DENIED);
        assert_eq!(server.requests.load(Ordering::Acquire), 1);
        engine.close();
    }
    Ok(())
}

#[tokio::test]
async fn waited_search_keeps_the_query_image_read_before_refresh() -> TestResult {
    use zg_engine::api::context::options::QueryImage;

    let workspace = tempdir()?;
    let root = workspace.path();
    let inputs = tempdir()?;
    let reference = inputs.path().join("example.png");
    image::RgbImage::new(2, 2).save(&reference)?;
    let server = EmbeddingServer::start()?;
    let engine = ZvecGrep::new();
    let index = qwen_index_options(root, &server, "qwen/qwen3-vl-embedding");
    engine.index(index.clone()).await?;
    let prepared = ContextOptions {
        root: Some(root.to_owned()),
        query_image: Some(QueryImage::Path {
            path: reference.clone(),
        }),
        refresh: Some(RefreshPolicy::Wait),
        allow_remote: true,
        ..ContextOptions::default()
    }
    .prepare_for_refresh()
    .await?;

    fs::copy(&reference, root.join("diagram.png"))?;
    fs::write(&reference, b"replaced during refresh")?;
    engine.index(index).await?;
    let result = engine.prepared_context_after_refresh(prepared).await?;
    assert_eq!(result.query, format!("image:{}", reference.display()));
    assert_eq!(result.items[0].relative_path, Path::new("diagram.png"));
    assert_eq!(server.multimodal_inputs.load(Ordering::Acquire), 2);
    engine.close();
    Ok(())
}

#[tokio::test]
async fn text_override_can_rejoin_the_vision_default_after_reopening() -> TestResult {
    use zg_engine::api::context::options::{CollectionKind, QueryImage};

    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    let diagram = root.join("diagram.png");
    image::RgbImage::new(2, 2).save(&diagram)?;
    let engine = ZvecGrep::new();
    let vision = "qwen/qwen3-vl-embedding";
    // No text yet, so the local override needs no artifact download.
    let built = engine
        .index(IndexOptions {
            text_embedding: Some("local/potion-code-16m-v2".into()),
            ..qwen_index_options(root, &server, vision)
        })
        .await?;
    assert_eq!((built.files_added, built.files_failed), (1, 0));
    assert_eq!(server.multimodal_inputs.load(Ordering::Acquire), 1);
    engine.close();

    let engine = ZvecGrep::new();
    let info = engine.info(info_options(root)).await?;
    let workspace = info.workspace_index.expect("workspace");
    assert_eq!(
        workspace.embedding.expect("text").model,
        "potion-code-16m-v2"
    );
    assert_eq!(
        workspace.image_embedding.expect("image").model,
        "qwen3-vl-embedding"
    );
    let query = ContextOptions {
        root: Some(root.to_owned()),
        query_image: Some(QueryImage::Path { path: diagram }),
        refresh: Some(RefreshPolicy::Off),
        allow_remote: true,
        ..ContextOptions::default()
    };
    let result = engine.context(query.clone()).await?;
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].relative_path, Path::new("diagram.png"));
    let groups = result.diagnostics.index.expect("index").result_groups;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].kinds, [CollectionKind::Image]);
    assert_eq!(groups[0].models, [vision]);

    fs::write(root.join("guide.txt"), "Orchard notes.")?;
    fs::write(root.join("lib.rs"), "pub fn orchard() {}")?;
    let restored = engine
        .index(IndexOptions {
            text_embedding: Some("default".into()),
            rebuild: true,
            ..index_options(root)
        })
        .await?;
    assert_eq!(restored.files_failed, 0);
    let info = engine.info(info_options(root)).await?;
    let workspace = info.workspace_index.expect("workspace");
    assert_eq!(
        workspace.embedding.expect("text").model,
        "qwen3-vl-embedding"
    );
    assert_eq!(model_collections(&info.index_path)?.len(), 2);
    assert_vector_indexes_complete(&info.index_path)?;
    assert_eq!(
        fts_paths(&engine, root, "orchard").await?,
        [PathBuf::from("guide.txt"), PathBuf::from("lib.rs")]
    );
    let before = server.requests.load(Ordering::Acquire);
    let result = engine.context(query).await?;
    let groups = result.diagnostics.index.expect("index").result_groups;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].models, [vision]);
    assert_eq!(
        groups[0].kinds,
        [CollectionKind::Text, CollectionKind::Image]
    );
    assert_eq!(server.requests.load(Ordering::Acquire), before + 1);
    engine.close();
    Ok(())
}

#[tokio::test]
async fn multimodal_text_override_indexes_images_only_after_becoming_default() -> TestResult {
    use zg_engine::authorization::index_authorizations;

    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    image::RgbImage::new(2, 2).save(root.join("diagram.png"))?;
    let engine = ZvecGrep::new();
    let vision = "qwen/qwen3-vl-embedding";
    let text_only = IndexOptions {
        text_embedding: Some(vision.into()),
        allow_remote: false,
        ..qwen_index_options(root, &server, "local/potion-code-16m-v2")
    };
    assert!(index_authorizations(&text_only)?.is_empty());
    let indexed = engine.index(text_only).await?;
    assert_eq!((indexed.files_added, indexed.files_failed), (0, 0));
    engine.close();

    let engine = ZvecGrep::new();
    let refresh = IndexOptions {
        root: Some(root.to_owned()),
        ..IndexOptions::default()
    };
    assert!(index_authorizations(&refresh)?.is_empty());
    assert_eq!(engine.index(refresh.clone()).await?.files_added, 0);
    let info = engine.info(info_options(root)).await?;
    assert!(
        info.workspace_index
            .expect("workspace")
            .image_embedding
            .is_none()
    );
    let path = info.index_path.join("image");
    assert!(!path.exists());
    assert_eq!(server.requests.load(Ordering::Acquire), 0);

    let mut shared = IndexOptions {
        embedding: qwen_index_options(root, &server, vision).embedding,
        rebuild: true,
        ..refresh.clone()
    };
    shared.authorized_remote = index_authorizations(&shared)?;
    assert_eq!(shared.authorized_remote.len(), 1);
    assert!(shared.authorized_remote[0].images);
    let rebuilt = engine.index(shared).await?;
    assert_eq!((rebuilt.files_added, rebuilt.files_failed), (1, 0));
    assert_eq!(native_documents(&path)?.len(), 1);
    assert_eq!(server.multimodal_inputs.load(Ordering::Acquire), 1);

    fs::write(root.join("diagram.png"), b"truncated image")?;
    assert!(index_authorizations(&refresh)?.is_empty());
    assert_eq!(engine.index(refresh).await?.files_failed, 1);
    assert!(native_documents(&path)?.is_empty(), "stale image hit");
    assert_eq!(server.requests.load(Ordering::Acquire), 1);
    engine.close();
    Ok(())
}

#[tokio::test]
async fn oversized_image_is_skipped_until_replaced_with_a_mislabeled_png() -> TestResult {
    use zg_engine::{
        api::{context::options::QueryImage, info::result::IndexStatus},
        authorization::index_authorizations,
    };

    let temporary = tempdir()?;
    let root = temporary.path();
    let path = root.join("photo.jpg");
    let server = EmbeddingServer::start()?;
    let engine = ZvecGrep::new();
    image::RgbImage::new(16_385, 1).save(&path)?;
    let mut index = qwen_index_options(root, &server, "qwen/qwen3-vl-embedding");
    index.allow_remote = false;
    assert!(index_authorizations(&index)?.is_empty());
    let result = engine.index(index).await?;
    assert_eq!(result.skipped.len(), 1);
    assert_eq!((result.files_failed, result.files_pending), (0, 0));
    assert_eq!(
        engine.info(info_options(root)).await?.index_status(),
        IndexStatus::Ready
    );
    let mut refresh = IndexOptions {
        root: Some(root.to_owned()),
        ..IndexOptions::default()
    };
    assert_eq!(engine.index(refresh.clone()).await?.files_unchanged, 1);
    let query = ContextOptions {
        root: Some(root.to_owned()),
        query_image: Some(QueryImage::Path { path: path.clone() }),
        refresh: Some(RefreshPolicy::Off),
        allow_remote: true,
        ..ContextOptions::default()
    };
    let error = engine
        .context(query.clone())
        .await
        .expect_err("oversized image query");
    assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
    assert_eq!(server.requests.load(Ordering::Acquire), 0);

    image::RgbImage::new(2, 2).save_with_format(&path, image::ImageFormat::Png)?;
    refresh.authorized_remote = index_authorizations(&refresh)?;
    assert_eq!(refresh.authorized_remote.len(), 1);
    assert!(refresh.authorized_remote[0].images);
    let result = engine.index(refresh).await?;
    assert_eq!((result.files_modified, result.files_failed), (1, 0));
    let result = engine.context(query).await?;
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].relative_path, Path::new("photo.jpg"));
    assert_eq!(
        result.items[0].content,
        format!("[image:png bytes={}]", fs::metadata(path)?.len())
    );
    assert_eq!(server.multimodal_inputs.load(Ordering::Acquire), 2);
    engine.close();
    Ok(())
}

#[tokio::test]
async fn animated_images_are_skipped_without_retrying_or_uploading() -> TestResult {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use zg_engine::{
        api::{context::options::QueryImage, info::result::IndexStatus},
        authorization::index_authorizations,
    };

    // Two 1x1 frames, red then blue, in each container.
    let apng = STANDARD.decode(concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAACGFjVEwAAAACAAAAAPONk3AA",
        "AAAaZmNUTAAAAAAAAAABAAAAAQAAAAAAAAAAAAEACgAAWn8w0AAAAAxJREFUeJxj+M/AAAAD",
        "AQEAyf6S7wAAABpmY1RMAAAAAQAAAAEAAAABAAAAAAAAAAAAAQAKAADBDNoEAAAAEGZkQVQA",
        "AAACeJxjYGD4DwABAwEAaL/t9AAAAABJRU5ErkJggg==",
    ))?;
    let animated_webp = STANDARD.decode(concat!(
        "UklGRoQAAABXRUJQVlA4WAoAAAACAAAAAAAAAAAAQU5JTQYAAAD/////AABBTk1GKAAAAAAA",
        "AAAAAAAAAAAAAGQAAAJWUDhMDwAAAC8AAAAABxD9j/4HIqL/AQBBTk1GKAAAAAAAAAAAAAAA",
        "AAAAAGQAAABWUDhMDwAAAC8AAAAABxDR//4HIqL/AQA=",
    ))?;
    let temporary = tempdir()?;
    let root = temporary.path();
    let server = EmbeddingServer::start()?;
    let engine = ZvecGrep::new();
    let png = root.join("diagram.png");
    let webp = root.join("clip.webp");
    image::RgbImage::new(2, 2).save(&png)?;
    engine
        .index(qwen_index_options(root, &server, "qwen/qwen3-vl-embedding"))
        .await?;
    let path = engine
        .info(info_options(root))
        .await?
        .index_path
        .join("image");
    assert_eq!(native_documents(&path)?.len(), 1);

    fs::write(&png, apng)?;
    fs::write(&webp, animated_webp)?;
    let refresh = IndexOptions {
        root: Some(root.to_owned()),
        ..IndexOptions::default()
    };
    assert!(index_authorizations(&refresh)?.is_empty());
    let result = engine.index(refresh.clone()).await?;
    assert_eq!(result.skipped_counts["unsupported"], 2);
    assert_eq!((result.files_failed, result.files_pending), (0, 0));
    assert!(native_documents(&path)?.is_empty(), "stale image hit");
    assert_eq!(
        engine.info(info_options(root)).await?.index_status(),
        IndexStatus::Ready
    );
    assert_eq!(engine.index(refresh).await?.files_unchanged, 2);
    for path in [png, webp] {
        let error = engine
            .context(ContextOptions {
                root: Some(root.to_owned()),
                query_image: Some(QueryImage::Path { path }),
                refresh: Some(RefreshPolicy::Off),
                ..ContextOptions::default()
            })
            .await
            .expect_err("explicit image queries reject animations");
        assert_eq!(error.code(), EngineError::UNSUPPORTED);
    }
    assert_eq!(server.requests.load(Ordering::Acquire), 1);
    engine.close();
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
    let mut payloads = entities
        .iter()
        .map(|doc| {
            serde_json::from_str::<Value>(
                &doc.get_string("payload")
                    .expect("payload field")
                    .expect("payload"),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    payloads.sort_by_key(|entity| {
        entity["source_range"]["start_byte_offset"]
            .as_u64()
            .expect("source start")
    });
    let (heading, preamble_parts) = payloads.split_last().expect("Markdown entities");
    assert_eq!(heading["content"]["value"], "# Heading\r\nbody");
    assert!(preamble_parts.len() > 1);
    let mut covered = vec![false; preamble.len()];
    let mut covered_end = 0;
    for entity in preamble_parts {
        let content = entity["content"]["value"].as_str().expect("preamble text");
        let origin = usize::try_from(
            entity["source_range"]["start_byte_offset"]
                .as_u64()
                .expect("source start"),
        )?;
        let end = origin + content.len();
        assert!(origin <= covered_end && covered_end < end);
        assert!(preamble[origin..covered_end].encode_utf16().count() <= 540);
        assert_eq!(entity["source_range"]["end_byte_offset"], end);
        assert_eq!(preamble.get(origin..end), Some(content));
        for fragment in entity["fragments"].as_array().expect("fragments") {
            let range = &fragment["range"];
            let (start, stop) = match range["kind"].as_str() {
                Some("full") => (0, content.len()),
                Some("byte") => (
                    usize::try_from(range["start_offset"].as_u64().expect("start"))?,
                    usize::try_from(range["end_offset"].as_u64().expect("end"))?,
                ),
                other => panic!("unexpected fragment range {other:?}"),
            };
            assert!(!content[start..stop].trim().is_empty());
            covered[origin + start..origin + stop].fill(true);
        }
        covered_end = end;
    }
    assert_eq!(covered_end, preamble.len());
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
    let collections = model_collections(&info.index_path)?;
    assert_eq!(collections.len(), 1);
    let projected = native_documents(&collections[0])?;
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
                query: "Model".into(),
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

    assert!(engine.drop_index(info_options(root)).await?.removed);
    assert!(!engine.drop_index(info_options(root)).await?.removed);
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
        engine.drop_index(info_options(root)).await?.removed,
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
    assert_eq!(native_documents(&index_path.join("entities"))?.len(), 1);
    for collection in model_collections(&index_path)? {
        assert_eq!(native_documents(&collection)?.len(), 1);
    }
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
    let collections = fs::read_dir(&index_path)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name == "entities" || name == "text")
        })
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    assert_eq!(collections.len(), 2);
    for collection in collections {
        assert!(
            !native_documents(&collection)?.is_empty(),
            "opening storage preserves intermediate records in {}",
            collection.display()
        );
    }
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
    assert!(engine.drop_index(info_options(&copied)).await?.removed);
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

fn model_collections(index_path: &Path) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    Ok(fs::read_dir(index_path)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| matches!(name, "text" | "image"))
        })
        .map(|entry| entry.path())
        .collect())
}

fn assert_vector_indexes_complete(index_path: &Path) -> TestResult {
    for path in model_collections(index_path)? {
        #[cfg(windows)]
        let path = dunce::simplified(&path);
        let mut options = zvec_rust::CollectionOptions::new()?;
        options.set_read_only(true)?;
        let collection = zvec_rust::Collection::open(
            path.to_str().expect("UTF-8 collection path"),
            Some(&options),
        )?;
        let stats = collection.stats()?;
        assert!(stats.doc_count > 0);
        assert_eq!(stats.indexes.len(), 1);
        assert!(
            stats.indexes[0].completeness >= 1.0,
            "default indexing must finish the vector index: {stats:?}"
        );
        collection.close()?;
    }
    Ok(())
}
