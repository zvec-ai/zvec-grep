use super::*;
use crate::domain::model::{EmbeddingMetric, ModelInfo};
use crate::domain::resolution::ResolutionSnapshot;
use crate::domain::{
    Content, ContentKind, EntityFragment, EntityId, FileSnapshot, FragmentId, Range, SourcePath,
};
use crate::domain::{
    EdgeProvenance, FileEdge, FileGraphNode, FileGraphResult, GraphEdgeKind, PendingRef,
    PendingRefStatus, SymbolType,
};
use crate::storage::graph::{
    Direction, Metadata, Resolution, SqliteGraphStorage, StoredPendingRef,
};
use rusqlite::Connection;
use std::{
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Snapshot {
    file: FileRecord,
    entities: Vec<Entity>,
    fragments: Vec<IndexedFragment>,
    graph: FileGraphResult,
}

fn open(path: &Path, read_only: bool) -> IndexStore {
    IndexStore::open(options(path, read_only, true)).expect("open combined storage")
}

fn options(path: &Path, read_only: bool, graph_enabled: bool) -> WorkspaceIndexStorageOptions {
    if read_only {
        WorkspaceIndexStorageOptions::ReadOnly {
            graph_enabled,
            storage_path: path.to_owned(),
        }
    } else {
        WorkspaceIndexStorageOptions::ReadWrite {
            fts: crate::domain::FtsConfig::default(),
            graph_enabled,
            storage_path: path.to_owned(),
            indexes: vec![ContentIndex::text(
                EmbeddingModelInfo::new(
                    ModelInfo::new(
                        "fixture",
                        "graph",
                        [ContentKind::Text, ContentKind::Code],
                        32,
                    )
                    .expect("model"),
                    3,
                    EmbeddingMetric::Cosine,
                    None,
                    None,
                )
                .expect("embedding model"),
            )],
        }
    }
}

fn snapshot(store: &IndexStore, path: impl Into<PathBuf>, symbols: &[&str]) -> Snapshot {
    let relative_path = SourcePath::new(path).expect("source path");
    let id = store
        .resolve_file_ids(&[relative_path.to_path_buf()])
        .expect("reserve file ID")[0];
    let text = symbols.join("\n");
    let file = FileRecord::new(
        id,
        relative_path,
        FileSnapshot {
            size_bytes: text.len() as u64,
            modified_epoch_ms: Some(1),
            content_hash: Some(crate::utils::sha256_hex(text.as_bytes())),
        },
        FileIndexStatus::NotIndexed,
    )
    .expect("fixture file");
    let entities = symbols
        .iter()
        .map(|symbol| {
            let content = Content::Text((*symbol).into());
            let entity_id = EntityId::new(id, &content, &Range::Full).expect("entity identity");
            Entity::new(
                entity_id.clone(),
                id,
                Range::Full,
                content,
                None,
                vec![EntityFragment {
                    id: FragmentId::new(&entity_id, 0),
                    range: Range::Full,
                }],
            )
            .expect("fixture entity")
        })
        .collect::<Vec<_>>();
    let fragments = entities
        .iter()
        .zip(symbols)
        .map(|(entity, symbol)| IndexedFragment {
            entity_id: entity.id().clone(),
            fragment_id: entity.fragments()[0].id.clone(),
            model: "fixture/graph".into(),
            vector: vec![1.0, 0.0, 0.0],
            fts_text: (*symbol).into(),
        })
        .collect();
    let graph = FileGraphResult {
        nodes: entities
            .iter()
            .map(|entity| node(entity.id().as_str()))
            .collect(),
        ..FileGraphResult::default()
    };
    Snapshot {
        file,
        entities,
        fragments,
        graph,
    }
}

fn node(id: &str) -> FileGraphNode {
    FileGraphNode {
        id: id.into(),
        kind: SymbolType::Function,
        name: Some(id.into()),
        qualified_name: id.into(),
        language: "rust".into(),
        range: None,
        signature: None,
        doc: None,
        arity: None,
        visibility: None,
        is_exported: false,
        is_declaration: false,
    }
}

fn write(store: &IndexStore, snapshot: &Snapshot) {
    store
        .replace_file_with_graph(
            &snapshot.file,
            &snapshot.entities,
            &snapshot.fragments,
            &snapshot.graph,
        )
        .expect("replace canonical and graph records");
}

fn local_call(source: &Entity, target: &Entity) -> FileEdge {
    FileEdge {
        kind: GraphEdgeKind::Calls,
        source: source.id().as_str().into(),
        target: target.id().as_str().into(),
        line: Some(1),
        column: Some(0),
        provenance: EdgeProvenance::FileLocal,
        metadata: Metadata::new(),
    }
}

fn reference(source: &Entity) -> PendingRef {
    PendingRef {
        owner_id: source.id().as_str().into(),
        ref_name: "module::target".into(),
        receiver_name: Some("module".into()),
        ref_kind: GraphEdgeKind::Calls,
        arity: Some(0),
        line: 1,
        column: 0,
        status: PendingRefStatus::Pending,
        metadata: Metadata::new(),
    }
}

fn read_graph<T>(store: &IndexStore, read: impl FnOnce(&SqliteGraphStorage) -> T) -> T {
    store
        .read(|state| Ok(read(state.graph.as_ref().expect("graph is open"))))
        .expect("read graph under storage lock")
}

fn pending(store: &IndexStore) -> Vec<StoredPendingRef> {
    read_graph(store, |graph| {
        graph.list_pending_refs(100, 0).expect("pending refs").refs
    })
}

fn callers(store: &IndexStore, target: &Entity) -> Vec<FileEdge> {
    read_graph(store, |graph| {
        graph
            .neighborhood(
                target.id().as_str(),
                Direction::In,
                Some(&[GraphEdgeKind::Calls]),
            )
            .expect("callers")
    })
}

fn resolve(store: &IndexStore, target: &Entity) -> i64 {
    let snapshot = store
        .resolution_snapshot(None)
        .expect("resolution snapshot");
    let refs = store
        .list_pending_refs(100, 0, &snapshot)
        .expect("visible pending refs");
    assert_eq!(refs.refs.len(), 1);
    let id = refs.refs[0].id;
    let stats = store
        .apply_resolutions(
            &[Resolution {
                ref_id: id,
                target_id: target.id().as_str().into(),
                provenance: EdgeProvenance::ImportScoped,
            }],
            &snapshot,
        )
        .expect("resolve reference through IndexStore");
    assert_eq!(stats.resolved, 1);
    id
}

fn stored_entities(
    store: &IndexStore,
    entities: &[Entity],
) -> HashMap<EntityId, crate::domain::IndexedEntity> {
    let ids = entities
        .iter()
        .map(|entity| entity.id().clone())
        .collect::<Vec<_>>();
    store
        .read(|state| state.entities.fetch(&ids))
        .expect("fetch canonical entities")
}

#[test]
fn default_storage_skips_graph_io_and_preserves_existing_database() {
    let temporary = tempfile::tempdir().expect("workspace");
    let home = temporary.path();
    let store = IndexStore::open(options(home, false, false)).expect("default writer");
    let source = snapshot(&store, "source.rs", &["orchard"]);
    store
        .replace_file(&source.file, &source.entities, &source.fragments)
        .expect("write without graph");
    store.finalize_writes().expect("finalize without graph");
    store.close().expect("close writer");
    assert!(!home.join("graph").exists());

    // A foreign database would fail if ordinary indexing tried to open it.
    let graph_dir = home.join("graph");
    fs::create_dir(&graph_dir).expect("existing graph directory");
    let graph_path = graph_dir.join("graph.sqlite");
    let existing = b"preserve this database without opening it";
    fs::write(&graph_path, existing).expect("existing graph database");

    let store = IndexStore::open(options(home, false, false)).expect("ignore existing graph");
    let replacement = snapshot(&store, "source.rs", &["vineyard"]);
    store
        .replace_file(
            &replacement.file,
            &replacement.entities,
            &replacement.fragments,
        )
        .expect("update without graph");
    store.finalize_writes().expect("finalize update");
    assert!(
        store
            .search_fts("orchard", 10, None)
            .expect("old text")
            .is_empty()
    );
    assert_eq!(
        store
            .search_fts("vineyard", 10, None)
            .expect("new text")
            .len(),
        1
    );
    assert_eq!(
        store
            .search_vector(CollectionKind::Text, &[1.0, 0.0, 0.0], 10, None)
            .expect("vector search")
            .len(),
        1
    );
    store
        .delete_file(source.file.id())
        .expect("delete without graph");
    store.close().expect("close update");

    let reader = IndexStore::open(options(home, true, true)).expect("reopen reader");
    assert!(reader.list_files().expect("deleted file").is_empty());
    assert!(
        reader
            .search_fts("vineyard", 10, None)
            .expect("deleted text")
            .is_empty()
    );
    reader.close().expect("close reader");
    assert_eq!(fs::read(graph_path).expect("preserved database"), existing);
    assert_eq!(
        fs::read_dir(graph_dir).expect("no SQLite sidecars").count(),
        1
    );
}

#[test]
fn disabled_graph_rejects_data_and_resolution_without_changing_files() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = IndexStore::open(options(temporary.path(), false, false)).expect("default writer");
    let original = snapshot(&store, "source.rs", &["orchard"]);
    store
        .replace_file(&original.file, &original.entities, &original.fragments)
        .expect("original file");
    let before = store.list_files().expect("original status");
    let replacement = snapshot(&store, "source.rs", &["vineyard"]);
    let file_id = format!("f{}", replacement.file.id().get());
    let mut edge = local_call(&replacement.entities[0], &replacement.entities[0]);
    edge.source = file_id.clone();
    edge.target = file_id.clone();
    let mut pending_ref = reference(&replacement.entities[0]);
    pending_ref.owner_id = file_id;
    for graph in [
        replacement.graph.clone(),
        FileGraphResult {
            edges: vec![edge],
            ..FileGraphResult::default()
        },
        FileGraphResult {
            pending_refs: vec![pending_ref],
            ..FileGraphResult::default()
        },
    ] {
        let error = store
            .replace_file_with_graph(
                &replacement.file,
                &replacement.entities,
                &replacement.fragments,
                &graph,
            )
            .expect_err("nonempty graph must not be discarded");
        assert_eq!(error.code(), EngineError::UNSUPPORTED);
        assert!(error.message().contains("graph support is disabled"));
    }
    assert_eq!(
        store
            .list_pending_refs(10, 0, &ResolutionSnapshot::default())
            .expect_err("disabled resolver")
            .code(),
        EngineError::UNSUPPORTED
    );
    assert_eq!(
        store
            .apply_resolutions(&[], &ResolutionSnapshot::default())
            .expect_err("disabled resolver")
            .code(),
        EngineError::UNSUPPORTED
    );
    assert_eq!(store.list_files().expect("unchanged status"), before);
    assert_eq!(stored_entities(&store, &original.entities).len(), 1);
    assert!(stored_entities(&store, &replacement.entities).is_empty());
    assert_eq!(
        store
            .search_fts("orchard", 10, None)
            .expect("original text")
            .len(),
        1
    );
    store.close().expect("close writer");
    assert!(!temporary.path().join("graph").exists());
}

#[test]
fn replacement_reads_old_ids_and_invalidates_cross_file_references() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = open(temporary.path(), false);
    let target = snapshot(&store, "target.rs", &["old first", "old second"]);
    let mut source = snapshot(&store, "source.rs", &["caller"]);
    source
        .graph
        .pending_refs
        .push(reference(&source.entities[0]));
    write(&store, &target);
    write(&store, &source);
    let ref_id = resolve(&store, &target.entities[1]);
    let mut replacement = snapshot(&store, "target.rs", &["new first", "new second"]);
    replacement.graph.edges.push(local_call(
        &replacement.entities[0],
        &replacement.entities[1],
    ));
    write(&store, &replacement);

    assert!(stored_entities(&store, &target.entities).is_empty());
    assert_eq!(stored_entities(&store, &replacement.entities).len(), 2);
    assert!(callers(&store, &target.entities[1]).is_empty());
    assert_eq!(
        callers(&store, &replacement.entities[1]),
        replacement.graph.edges
    );
    let refs = pending(&store);
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].id, ref_id);
    assert_eq!(refs[0].file_id, source.file.id().get());
    assert_eq!(refs[0].reference, source.graph.pending_refs[0]);
}

#[test]
fn unchanged_ids_and_deletion_both_invalidate_incoming_edges() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = open(temporary.path(), false);
    let target = snapshot(&store, "target.rs", &["target"]);
    let mut source = snapshot(&store, "source.rs", &["caller"]);
    source
        .graph
        .pending_refs
        .push(reference(&source.entities[0]));
    write(&store, &target);
    write(&store, &source);
    let ref_id = resolve(&store, &target.entities[0]);

    write(&store, &target);
    assert!(callers(&store, &target.entities[0]).is_empty());
    assert_eq!(pending(&store)[0].id, ref_id);
    resolve(&store, &target.entities[0]);
    store.delete_file(target.file.id()).expect("delete target");
    assert!(stored_entities(&store, &target.entities).is_empty());
    assert!(callers(&store, &target.entities[0]).is_empty());
    assert_eq!(pending(&store)[0].id, ref_id);
    assert_eq!(
        store.list_files().expect("remaining file")[0].id(),
        source.file.id()
    );

    store
        .delete_file(source.file.id())
        .expect("delete reference owner");
    store
        .delete_file(source.file.id())
        .expect("repeat deletion");
    assert!(pending(&store).is_empty());
    assert!(store.list_files().expect("files removed").is_empty());
}

#[test]
fn empty_relationships_clear_previous_local_edges_and_pending_refs() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = open(temporary.path(), false);
    let mut source = snapshot(&store, "source.rs", &["first", "second"]);
    source
        .graph
        .edges
        .push(local_call(&source.entities[0], &source.entities[1]));
    source
        .graph
        .pending_refs
        .push(reference(&source.entities[0]));
    write(&store, &source);
    store
        .replace_file_with_graph(
            &source.file,
            &source.entities,
            &source.fragments,
            &FileGraphResult::default(),
        )
        .expect("replace with empty relationships");
    assert!(callers(&store, &source.entities[1]).is_empty());
    assert!(pending(&store).is_empty());
    assert_eq!(stored_entities(&store, &source.entities).len(), 2);
}

#[test]
fn failed_files_clear_their_graph_and_invalidate_incoming_references() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = open(temporary.path(), false);
    let mut target = snapshot(&store, "target.rs", &["first", "second"]);
    target
        .graph
        .edges
        .push(local_call(&target.entities[0], &target.entities[1]));
    let mut source = snapshot(&store, "source.rs", &["caller"]);
    source
        .graph
        .pending_refs
        .push(reference(&source.entities[0]));
    write(&store, &target);
    write(&store, &source);
    let ref_id = resolve(&store, &target.entities[1]);

    store
        .mark_file_failed(&target.file, "extraction failed")
        .expect("mark failed file");
    assert!(stored_entities(&store, &target.entities).is_empty());
    assert!(callers(&store, &target.entities[1]).is_empty());
    assert_eq!(pending(&store)[0].id, ref_id);
    let files = store.list_files().expect("file states");
    assert!(matches!(
        &files.iter().find(|file| file.id() == target.file.id()).expect("failed file").index_status(),
        FileIndexStatus::Failed { error } if error == "extraction failed"
    ));
}

#[test]
fn graph_and_entities_reopen_together_and_read_only_handles_reject_writes() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = open(temporary.path(), false);
    let mut source = snapshot(&store, "source.rs", &["first", "second"]);
    source
        .graph
        .edges
        .push(local_call(&source.entities[0], &source.entities[1]));
    write(&store, &source);
    store.close().expect("close writer");

    let reader = open(temporary.path(), true);
    assert_eq!(stored_entities(&reader, &source.entities).len(), 2);
    assert_eq!(callers(&reader, &source.entities[1]), source.graph.edges);
    assert!(
        reader
            .replace_file_with_graph(
                &source.file,
                &source.entities,
                &source.fragments,
                &source.graph
            )
            .is_err()
    );
    assert!(reader.delete_file(source.file.id()).is_err());
    assert_eq!(callers(&reader, &source.entities[1]), source.graph.edges);
    reader.close().expect("close reader");
    IndexStore::delete(temporary.path()).expect("delete combined storage");
    assert!(!temporary.path().join("graph/graph.sqlite").exists());
}

#[test]
fn unavailable_graph_preserves_canonical_reads_and_rejects_writes_without_recreating_it() {
    for corruption in ["missing", "invalid", "incompatible"] {
        let temporary = tempfile::tempdir().expect("workspace");
        let home = temporary.path();
        let store = open(home, false);
        let source = snapshot(&store, "source.rs", &["orchard"]);
        write(&store, &source);
        store.finalize_writes().expect("finalize canonical data");
        store.close().expect("close writer");
        let graph_dir = home.join("graph");
        let path = graph_dir.join("graph.sqlite");
        fs::remove_file(&path).expect("remove graph");
        match corruption {
            "missing" => {}
            "invalid" => fs::write(&path, b"not a SQLite database").expect("invalid graph"),
            "incompatible" => {
                let old = Connection::open(&path).expect("old graph");
                old.execute_batch(
                    "PRAGMA application_id = 1514623568; \
                     CREATE TABLE edges (id INTEGER PRIMARY KEY);",
                )
                .expect("incompatible edges schema");
                old.close().expect("close old graph");
            }
            _ => unreachable!(),
        }
        let original = fs::read(&path).ok();
        let schema = fs::read(home.join("schema.json")).expect("storage schema");

        let reader = open(home, true);
        assert!(!reader.graph_enabled());
        let error = reader
            .read_snapshot(|view: &ReadView<'_>| view.ensure_graph())
            .expect_err("graph operations require rebuild");
        assert!(
            error
                .help()
                .expect("rebuild guidance")
                .contains("zg --index --rebuild --graph")
        );
        if corruption == "missing" {
            assert_eq!(error.code(), EngineError::NOT_FOUND);
        }
        assert_eq!(stored_entities(&reader, &source.entities).len(), 1);
        assert_eq!(
            reader
                .search_fts("orchard", 10, None)
                .expect("text search")
                .len(),
            1
        );
        assert_eq!(
            reader
                .search_vector(CollectionKind::Text, &[1.0, 0.0, 0.0], 10, None)
                .expect("vector search")
                .len(),
            1
        );
        assert!(
            reader.list_files().expect("canonical records")[0]
                .index_status()
                .is_indexed()
        );
        reader.close().expect("close reader");

        let error = IndexStore::open(options(home, false, true))
            .err()
            .expect("existing graph writer requires rebuild");
        assert!(
            error
                .help()
                .expect("rebuild guidance")
                .contains("zg --index --rebuild --graph")
        );
        assert_eq!(fs::read(&path).ok(), original);
        assert_eq!(
            fs::read(home.join("schema.json")).expect("preserved schema"),
            schema
        );
        assert_eq!(
            fs::read_dir(&graph_dir)
                .expect("no new graph files")
                .count(),
            usize::from(original.is_some())
        );

        let writer =
            IndexStore::open(options(home, false, false)).expect("ignore unavailable graph");
        assert_eq!(stored_entities(&writer, &source.entities).len(), 1);
        let replacement = snapshot(&writer, "source.rs", &["vineyard"]);
        writer
            .replace_file(
                &replacement.file,
                &replacement.entities,
                &replacement.fragments,
            )
            .expect("write canonical data without graph");
        writer.close().expect("close writer without graph");
        assert_eq!(fs::read(&path).ok(), original);
    }
}

#[test]
fn valid_empty_graph_reopens_for_reads_and_incremental_writes() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = open(temporary.path(), false);
    let source = snapshot(&store, "source.rs", &["canonical record"]);
    write(&store, &source);
    store.close().expect("close writer");

    let reader = open(temporary.path(), true);
    assert!(reader.graph_enabled());
    assert!(read_graph(&reader, |graph| graph
        .is_empty()
        .expect("valid empty graph")));
    assert_eq!(stored_entities(&reader, &source.entities).len(), 1);
    reader.close().expect("close reader");

    let writer = open(temporary.path(), false);
    assert!(writer.graph_enabled());
    assert!(read_graph(&writer, |graph| graph
        .is_empty()
        .expect("valid empty graph")));
    let replacement = snapshot(&writer, "source.rs", &["updated record"]);
    write(&writer, &replacement);
    assert!(stored_entities(&writer, &source.entities).is_empty());
    assert_eq!(stored_entities(&writer, &replacement.entities).len(), 1);
    writer
        .delete_file(replacement.file.id())
        .expect("incremental deletion");
    assert!(writer.list_files().expect("deleted records").is_empty());
    writer.close().expect("close writer");
}

#[test]
fn old_entity_ids_are_only_loaded_when_graph_relationships_exist() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = open(temporary.path(), false);
    let mut source = snapshot(&store, "source.rs", &["first", "second"]);
    write(&store, &source);
    let old_ids = || {
        store
            .read(|state| invalidation_entity_ids(state, source.file.id()))
            .expect("invalidation IDs")
    };
    assert!(old_ids().is_empty());
    source
        .graph
        .edges
        .push(local_call(&source.entities[0], &source.entities[1]));
    write(&store, &source);
    let ids = old_ids();
    assert_eq!(ids.len(), source.entities.len());
    assert!(
        source
            .entities
            .iter()
            .all(|entity| ids.iter().any(|id| id == entity.id().as_str()))
    );
    source.graph.edges.clear();
    write(&store, &source);
    assert!(old_ids().is_empty());
    store.close().expect("close writer");
}

#[test]
fn graph_ownership_is_validated_against_entities_before_either_store_changes() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = open(temporary.path(), false);
    let mut source = snapshot(&store, "source.rs", &["first", "second"]);
    source
        .graph
        .edges
        .push(local_call(&source.entities[0], &source.entities[1]));
    write(&store, &source);
    let files_before = store.list_files().expect("indexed state");
    let mut invalid = source.graph.clone();
    invalid.nodes.push(node("absent canonical entity"));
    let error = store
        .replace_file_with_graph(&source.file, &source.entities, &source.fragments, &invalid)
        .expect_err("reject graph nodes absent from canonical content");
    assert!(
        error
            .message()
            .contains("graph entity is absent from canonical file entities")
    );
    invalid = source.graph.clone();
    invalid.edges[0].target = "not a canonical entity".into();
    assert!(
        store
            .replace_file_with_graph(&source.file, &source.entities, &source.fragments, &invalid)
            .is_err()
    );
    invalid = source.graph.clone();
    invalid.edges[0].source = "foreign source".into();
    assert!(
        store
            .replace_file_with_graph(&source.file, &source.entities, &source.fragments, &invalid)
            .is_err()
    );
    invalid = source.graph.clone();
    let mut foreign_ref = reference(&source.entities[0]);
    foreign_ref.owner_id = "foreign owner".into();
    invalid.pending_refs.push(foreign_ref);
    assert!(
        store
            .replace_file_with_graph(&source.file, &source.entities, &source.fragments, &invalid)
            .is_err()
    );

    assert_eq!(store.list_files().expect("unchanged status"), files_before);
    assert_eq!(stored_entities(&store, &source.entities).len(), 2);
    assert_eq!(callers(&store, &source.entities[1]), source.graph.edges);
}

#[test]
fn sqlite_insert_failure_preserves_entities_and_retries_after_reopen() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = open(temporary.path(), false);
    let mut original = snapshot(&store, "source.rs", &["old first", "old second"]);
    original
        .graph
        .edges
        .push(local_call(&original.entities[0], &original.entities[1]));
    write(&store, &original);
    let mut replacement = snapshot(&store, "source.rs", &["new first", "new second"]);
    replacement.graph.edges.push(local_call(
        &replacement.entities[0],
        &replacement.entities[1],
    ));
    let path = temporary.path().join("graph/graph.sqlite");
    let database = Connection::open(&path).expect("inject SQLite failure");
    database.execute_batch(
        "CREATE TRIGGER reject_insert BEFORE INSERT ON edges BEGIN SELECT RAISE(ABORT, 'test insert failure'); END;",
    ).expect("create failure trigger");

    assert!(
        store
            .replace_file_with_graph(
                &replacement.file,
                &replacement.entities,
                &replacement.fragments,
                &replacement.graph
            )
            .is_err()
    );
    assert_eq!(stored_entities(&store, &original.entities).len(), 2);
    assert!(stored_entities(&store, &replacement.entities).is_empty());
    assert_eq!(callers(&store, &original.entities[1]), original.graph.edges);
    store.close().expect("persist retry state");
    drop(database);

    let reopened = open(temporary.path(), false);
    assert_eq!(
        reopened.list_files().expect("interrupted file")[0].index_status(),
        &FileIndexStatus::NotIndexed
    );
    Connection::open(&path)
        .expect("remove failure")
        .execute_batch("DROP TRIGGER reject_insert;")
        .expect("drop trigger");
    write(&reopened, &replacement);
    assert!(stored_entities(&reopened, &original.entities).is_empty());
    assert!(callers(&reopened, &original.entities[1]).is_empty());
    assert_eq!(
        callers(&reopened, &replacement.entities[1]),
        replacement.graph.edges
    );
    assert!(
        reopened.list_files().expect("completed retry")[0]
            .index_status()
            .is_indexed()
    );
}

#[test]
fn sqlite_invalidation_failure_keeps_old_ids_available_for_delete_retry() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = open(temporary.path(), false);
    let target = snapshot(&store, "target.rs", &["target"]);
    let mut source = snapshot(&store, "source.rs", &["caller"]);
    source
        .graph
        .pending_refs
        .push(reference(&source.entities[0]));
    write(&store, &target);
    write(&store, &source);
    let ref_id = resolve(&store, &target.entities[0]);
    let path = temporary.path().join("graph/graph.sqlite");
    let database = Connection::open(&path).expect("inject SQLite failure");
    database.execute_batch(
        "CREATE TRIGGER reject_invalidation BEFORE UPDATE OF target ON edges BEGIN SELECT RAISE(ABORT, 'test update failure'); END;",
    ).expect("create failure trigger");

    assert!(store.delete_file(target.file.id()).is_err());
    assert_eq!(stored_entities(&store, &target.entities).len(), 1);
    assert_eq!(callers(&store, &target.entities[0]).len(), 1);
    assert!(pending(&store).is_empty());
    store.close().expect("persist deletion retry");
    drop(database);

    let reopened = open(temporary.path(), false);
    let files = reopened.list_files().expect("interrupted deletion");
    assert_eq!(
        files
            .iter()
            .find(|file| file.id() == target.file.id())
            .expect("target retained")
            .index_status(),
        &FileIndexStatus::Deleting
    );
    Connection::open(&path)
        .expect("remove failure")
        .execute_batch("DROP TRIGGER reject_invalidation;")
        .expect("drop trigger");
    reopened
        .delete_file(target.file.id())
        .expect("retry deletion");
    assert!(stored_entities(&reopened, &target.entities).is_empty());
    assert!(callers(&reopened, &target.entities[0]).is_empty());
    assert_eq!(pending(&reopened)[0].id, ref_id);
}

#[test]
fn retry_replaces_a_committed_graph_when_canonical_entities_are_still_old() {
    let temporary = tempfile::tempdir().expect("workspace");
    let store = open(temporary.path(), false);
    let original = snapshot(&store, "target.rs", &["old first", "old second"]);
    let mut source = snapshot(&store, "source.rs", &["caller"]);
    source
        .graph
        .pending_refs
        .push(reference(&source.entities[0]));
    write(&store, &original);
    write(&store, &source);
    let ref_id = resolve(&store, &original.entities[1]);
    let mut interrupted = snapshot(
        &store,
        "target.rs",
        &["interrupted first", "interrupted second"],
    );
    interrupted.graph.edges.push(local_call(
        &interrupted.entities[0],
        &interrupted.entities[1],
    ));

    // Persist exactly the state before zvec replacement, then release every handle.
    store
        .write(|state| {
            let directories = state.directories.ensure(interrupted.file.relative_path())?;
            state.files.put(&interrupted.file, &directories)?;
            state.files.flush()?;
            state
                .graph
                .as_mut()
                .expect("graph is open")
                .write_file_graph(
                    original.file.id().get(),
                    None,
                    &interrupted.graph,
                    &state.entities.list_ids_for_file(original.file.id())?,
                    false,
                )
                .map_err(graph_error)
        })
        .expect("commit graph with durable unfinished status");
    store.close().expect("close interrupted write");

    let reopened = open(temporary.path(), false);
    assert_eq!(stored_entities(&reopened, &original.entities).len(), 2);
    assert!(stored_entities(&reopened, &interrupted.entities).is_empty());
    assert_eq!(
        callers(&reopened, &interrupted.entities[1]),
        interrupted.graph.edges
    );
    let mut replacement = snapshot(&reopened, "target.rs", &["final first", "final second"]);
    replacement.graph.edges.push(local_call(
        &replacement.entities[0],
        &replacement.entities[1],
    ));
    write(&reopened, &replacement);

    assert!(stored_entities(&reopened, &original.entities).is_empty());
    assert!(callers(&reopened, &interrupted.entities[1]).is_empty());
    assert_eq!(stored_entities(&reopened, &replacement.entities).len(), 2);
    assert_eq!(
        callers(&reopened, &replacement.entities[1]),
        replacement.graph.edges
    );
    assert_eq!(pending(&reopened)[0].id, ref_id);
}

struct CrashWriter(Child);

impl CrashWriter {
    fn wait_until_ready(&mut self, ready: &Path, log_path: &Path) {
        let started = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().expect("poll interrupted writer") {
                panic!(
                    "interrupted writer exited before termination: {status}\n{}",
                    fs::read_to_string(log_path).unwrap_or_default()
                );
            }
            if ready.is_file() {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "timed out waiting for durable crash state\n{}",
                fs::read_to_string(log_path).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for CrashWriter {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn process_exit_during_canonical_replacement_recovers_from_durable_status() {
    const CHILD_ROOT: &str = "ZG_TEST_GRAPH_CRASH_ROOT";
    const CHILD_READY: &str = "writer-ready";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = Path::new(&root);
        let store = open(root, false);
        let original = snapshot(&store, "target.rs", &["old first", "old second"]);
        let mut source = snapshot(&store, "source.rs", &["caller"]);
        source
            .graph
            .pending_refs
            .push(reference(&source.entities[0]));
        write(&store, &original);
        write(&store, &source);
        resolve(&store, &original.entities[1]);
        let mut interrupted = snapshot(&store, "target.rs", &["partial first", "partial second"]);
        interrupted.graph.edges.push(local_call(
            &interrupted.entities[0],
            &interrupted.entities[1],
        ));
        store
            .write(|state| {
                let directories = state.directories.ensure(interrupted.file.relative_path())?;
                state.files.put(&interrupted.file, &directories)?;
                state.directories.flush()?;
                state.files.flush()?;
                let old_ids = state
                    .entities
                    .list_ids_for_file(original.file.id())?
                    .into_iter()
                    .map(|id| id.as_str().to_owned())
                    .collect::<Vec<_>>();
                state
                    .graph
                    .as_mut()
                    .expect("test state")
                    .write_file_graph(
                        original.file.id().get(),
                        None,
                        &interrupted.graph,
                        &old_ids,
                        false,
                    )
                    .map_err(graph_error)?;
                state.entities.delete_file(original.file.id())?;
                state
                    .entities
                    .write(&Entities::prepare(&interrupted.entities[..1])?)?;
                state.entities.flush()
            })
            .expect("persist graph and only part of the canonical replacement");
        // Skip IndexStore::close and all Rust destructors, leaving SQLite's WAL
        // and zvec's partially replaced content for a fresh process to reopen.
        // Let the parent kill this process: process::exit can deadlock during
        // Windows DLL cleanup while native storage threads still hold locks.
        fs::write(root.join(CHILD_READY), b"ready").expect("signal durable crash state");
        loop {
            thread::park();
        }
    }
    let temporary = tempfile::tempdir().expect("workspace");
    let root = temporary.path().join("w");
    let log_path = temporary.path().join("child.log");
    let output = File::create(&log_path).expect("create child log");
    let errors = output.try_clone().expect("clone child log");
    let mut child = CrashWriter(
        Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", "storage::store::graph_tests::process_exit_during_canonical_replacement_recovers_from_durable_status", "--nocapture", "--test-threads=1"])
            .env(CHILD_ROOT, &root)
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(errors)
            .spawn().expect("run interrupted writer"),
    );
    child.wait_until_ready(&root.join(CHILD_READY), &log_path);
    child.0.kill().expect("terminate interrupted writer");
    assert!(
        !child.0.wait().expect("reap interrupted writer").success(),
        "interrupted writer must be terminated\n{}",
        fs::read_to_string(&log_path).unwrap_or_default()
    );
    drop(child);
    let store = open(&root, false);
    let target = store
        .list_files()
        .expect("durable status")
        .into_iter()
        .find(|file| file.relative_path().as_path() == Path::new("target.rs"))
        .expect("test state");
    assert_eq!(target.index_status(), &FileIndexStatus::NotIndexed);
    let interrupted = snapshot(&store, "target.rs", &["partial first", "partial second"]);
    assert_eq!(stored_entities(&store, &interrupted.entities).len(), 1);
    let replacement = snapshot(&store, "target.rs", &["final target"]);
    write(&store, &replacement);
    assert!(stored_entities(&store, &interrupted.entities).is_empty());
    assert_eq!(stored_entities(&store, &replacement.entities).len(), 1);
    assert_eq!(
        pending(&store).len(),
        1,
        "incoming reference survives for re-resolution"
    );
}

mod resolution_tests;

#[test]
fn consent_inspection_never_borrows_a_writer() {
    use crate::workspace::lock::{LockMode, acquire_workspace_lock};

    let temporary = tempfile::tempdir().expect("workspace");
    let layout = WorkspaceLayout::new(temporary.path()).expect("layout");
    let admission = acquire_workspace_lock(&layout, LockMode::Exclusive, "index").expect("lock");
    let writer = open(layout.index_dir(), false);
    let inspect =
        || IndexStore::inspect_published(&layout, IndexStore::list_files).expect("inspect");
    assert!(inspect().is_none(), "writer holds workspace admission");
    drop(admission);
    assert!(
        inspect().is_none(),
        "a writer is still open in the registry"
    );
    writer.close().expect("retire writer");
    assert!(inspect().is_some(), "published data can now be inspected");
    let _lock = acquire_workspace_lock(&layout, LockMode::Exclusive, "delete").expect("lock");
    IndexStore::delete(layout.index_dir()).expect("no stale writer or inspector");
}

#[test]
fn consent_inspection_leaves_graph_mode_to_the_first_reader() {
    use crate::workspace::lock::{LockMode, acquire_workspace_lock};

    let temporary = tempfile::tempdir().expect("workspace");
    let layout = WorkspaceLayout::new(temporary.path()).expect("layout");
    let admission = acquire_workspace_lock(&layout, LockMode::Exclusive, "index").expect("lock");
    open(layout.index_dir(), false).close().expect("seed graph");
    drop(admission);
    for enabled in [true, false] {
        let reader = IndexStore::inspect_published(&layout, |inspection| {
            assert!(
                !inspection.graph_enabled(),
                "preflight does not open SQLite"
            );
            let reader = IndexStore::open(options(layout.index_dir(), true, enabled))?;
            assert_eq!(reader.graph_enabled(), enabled);
            Ok(reader)
        })
        .expect("inspect before first reader")
        .expect("published snapshot");
        assert!(
            IndexStore::inspect_published(&layout, IndexStore::list_files)
                .expect("inspect alongside an existing reader")
                .is_some()
        );
        assert_eq!(reader.graph_enabled(), enabled);
        reader.close().expect("close reader");
    }
}

#[test]
fn read_only_graph_enablement_is_preserved_when_sharing_handles() {
    let temporary = tempfile::tempdir().expect("workspace");
    open(temporary.path(), false).close().expect("seed graph");
    for enabled in [false, true] {
        let reader = IndexStore::open(options(temporary.path(), true, enabled))
            .expect("open reader with explicit graph capability");
        reader
            .read_snapshot(|view| {
                let result = view.ensure_graph();
                if enabled {
                    result?;
                } else {
                    assert_eq!(
                        result
                            .expect_err("graph disabled despite existing database")
                            .code(),
                        EngineError::UNSUPPORTED
                    );
                }
                Ok(())
            })
            .expect("check graph capability");
        let error = IndexStore::open(options(temporary.path(), true, !enabled))
            .err()
            .expect("do not reuse a handle with different graph options");
        assert_eq!(error.code(), EngineError::RESOURCE_BUSY);
        reader.close().expect("close reader");
    }
}
