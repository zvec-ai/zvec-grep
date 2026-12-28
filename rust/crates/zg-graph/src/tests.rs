use std::path::Path;
use zg_code::domain::{
    EdgeProvenance, FileEdge, FileGraphNode, FileGraphResult, GraphEdgeKind, PendingRef,
    PendingRefStatus, SymbolType,
};

use super::{
    Direction, Error, Metadata, OpenMode, Resolution, ResolutionStats, SqliteGraphStorage,
    pending::MAX_PENDING_PAGE_SIZE,
};
use rusqlite::Connection;
use serde_json::json;

fn edge(kind: GraphEdgeKind, source: &str, target: &str, line: usize) -> FileEdge {
    FileEdge {
        kind,
        source: source.into(),
        target: target.into(),
        line: Some(line),
        column: Some(0),
        provenance: EdgeProvenance::FileLocal,
        metadata: Metadata::from_iter([("nested".into(), json!({"evidence": [true, "中文", 7]}))]),
    }
}

fn reference(owner: &str, name: &str) -> PendingRef {
    PendingRef {
        owner_id: owner.into(),
        ref_name: name.into(),
        receiver_name: Some("module".into()),
        ref_kind: GraphEdgeKind::Calls,
        arity: Some(2),
        line: 3,
        column: 4,
        status: PendingRefStatus::Pending,
        metadata: Metadata::from_iter([("raw".into(), json!("module.target(x, y)"))]),
    }
}

fn node(id: &str) -> FileGraphNode {
    FileGraphNode {
        id: id.to_owned(),
        kind: SymbolType::Function,
        name: Some(id.to_owned()),
        qualified_name: id.to_owned(),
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

fn graph(ids: &[&str], edges: Vec<FileEdge>, refs: Vec<PendingRef>) -> FileGraphResult {
    FileGraphResult {
        nodes: ids.iter().map(|id| node(id)).collect(),
        edges,
        pending_refs: refs,
        directives: Vec::new(),
    }
}

fn proposal(storage: &SqliteGraphStorage, target: &str) -> Resolution {
    let pending = storage.list_pending_refs(100, 0).expect("read refs");
    let stored = &pending.refs[0];
    Resolution {
        ref_id: stored.id,
        target_id: target.into(),
        provenance: EdgeProvenance::ImportScoped,
    }
}

/// The proposal a hierarchy rule writes: `bind_nearest_member` stamps every
/// receiver call it binds through extends/implements `file_scoped`.
fn hierarchy_proposal(storage: &SqliteGraphStorage, target: &str) -> Resolution {
    let pending = storage.list_pending_refs(100, 0).expect("read refs");
    let stored = &pending.refs[0];
    Resolution {
        ref_id: stored.id,
        target_id: target.into(),
        provenance: EdgeProvenance::FileScoped,
    }
}

/// One inheritance clause as extraction leaves it for the resolver: the
/// owner's entity ID, the qualified name assembly records beside it, and the
/// base the clause spells.
fn inheritance_reference(owner_id: &str, owner: &str, base: &str) -> PendingRef {
    PendingRef {
        owner_id: owner_id.into(),
        ref_name: base.into(),
        receiver_name: None,
        ref_kind: GraphEdgeKind::Extends,
        arity: None,
        line: 2,
        column: 0,
        status: PendingRefStatus::Pending,
        metadata: Metadata::from_iter([("owner".into(), json!(owner))]),
    }
}

/// The same clause for a file whose entity IDs still match their spellings.
fn hierarchy_reference(owner: &str, base: &str) -> PendingRef {
    inheritance_reference(owner, owner, base)
}

/// One import statement as extraction leaves it: the specifier the file spells,
/// owned by the file node so a rewrite can compare it across writes.
fn import_reference(owner: &str, specifier: &str) -> PendingRef {
    PendingRef {
        owner_id: owner.into(),
        ref_name: specifier.into(),
        receiver_name: None,
        ref_kind: GraphEdgeKind::Imports,
        arity: None,
        line: 1,
        column: 0,
        status: PendingRefStatus::Pending,
        metadata: Metadata::default(),
    }
}

/// Resolves everything the queue holds so the next write starts clean: the
/// inheriting file's own clause binds as an import, the replayed member call as
/// the hierarchy rule writes it.
fn settle_queue(db: &mut SqliteGraphStorage) {
    let pending = db.list_pending_refs(100, 0).expect("refs");
    let resolutions: Vec<Resolution> = pending
        .refs
        .iter()
        .map(|stored| Resolution {
            ref_id: stored.id,
            target_id: "b".into(),
            provenance: if stored.reference.ref_kind == GraphEdgeKind::Extends {
                EdgeProvenance::ImportScoped
            } else {
                EdgeProvenance::FileScoped
            },
        })
        .collect();
    db.apply_resolutions(&resolutions).expect("resolve");
    assert_eq!(db.list_pending_refs(100, 0).expect("queue").refs.len(), 0);
}

fn create(path: &Path) -> SqliteGraphStorage {
    SqliteGraphStorage::open(path, OpenMode::Create).expect("create graph")
}

#[test]
fn declared_bindings_tolerate_legacy_scope_end_metadata() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    for (value, expected) in [
        (None, None),
        (Some(json!(null)), None),
        (Some(json!("legacy")), None),
        (Some(json!({"line": 8, "column": 3})), None),
        (Some(json!([-1, 0])), None),
        (Some(json!([8])), None),
        (Some(json!([8, 3])), Some((8, 3))),
    ] {
        let mut binding = reference("owner", "receiver");
        binding.ref_kind = GraphEdgeKind::Declares;
        binding.receiver_name = None;
        binding.metadata.insert("type".into(), json!("Widget"));
        if let Some(value) = value {
            binding.metadata.insert("scope_end".into(), value);
        }
        db.write_file_graph(
            1,
            None,
            &graph(&["owner"], vec![], vec![binding]),
            &[],
            false,
        )
        .expect("write");
        let bindings = db.declared_bindings("owner").expect("read declarations");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].bound_type, "Widget");
        assert_eq!(bindings[0].scope_end, expected);
    }
}

#[test]
fn local_queries_preserve_direction_kinds_order_metadata_and_call_sites() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let edges = vec![
        edge(GraphEdgeKind::Calls, "a", "b", 1),
        edge(GraphEdgeKind::Calls, "a", "b", 2),
        edge(GraphEdgeKind::Calls, "b", "b", 3),
        edge(GraphEdgeKind::Contains, "f1", "a", 1),
        edge(GraphEdgeKind::Imports, "a", "b", 4),
        edge(GraphEdgeKind::Extends, "a", "b", 5),
        edge(GraphEdgeKind::Implements, "a", "b", 6),
    ];
    db.write_file_graph(
        1,
        None,
        &graph(&["a", "b"], edges.clone(), vec![reference("a", "external")]),
        &[],
        false,
    )
    .expect("write");
    assert_eq!(
        db.neighborhood("b", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .expect("callers"),
        edges[..3]
    );
    assert_eq!(
        db.neighborhood("a", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("callees"),
        edges[..2]
    );
    assert!(
        db.neighborhood("a", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .expect("no incoming")
            .is_empty()
    );
    assert!(
        db.neighborhood("missing", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("unknown")
            .is_empty()
    );
    assert!(
        db.neighborhood(" ", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .is_err()
    );
}

#[test]
fn replacement_and_repeated_deletion_remove_only_owned_rows() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    db.write_file_graph(
        2,
        None,
        &graph(
            &["a", "b"],
            vec![edge(GraphEdgeKind::Calls, "a", "b", 1)],
            vec![reference("a", "x")],
        ),
        &[],
        false,
    )
    .expect("first");
    let other = edge(GraphEdgeKind::Calls, "x", "y", 2);
    db.write_file_graph(
        3,
        None,
        &graph(&["x", "y"], vec![other.clone()], vec![]),
        &[],
        false,
    )
    .expect("second");
    let new = edge(GraphEdgeKind::Calls, "c", "d", 3);
    db.write_file_graph(
        2,
        None,
        &graph(&["c", "d"], vec![new.clone()], vec![]),
        &["a".into(), "b".into()],
        false,
    )
    .expect("replace");
    assert!(
        db.neighborhood("b", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .expect("old edge gone")
            .is_empty()
    );
    assert!(
        db.list_pending_refs(100, 0)
            .expect("old ref gone")
            .refs
            .is_empty()
    );
    assert_eq!(
        db.neighborhood("c", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("new edge"),
        vec![new]
    );
    for _ in 0..2 {
        db.delete_file_graph(2, &["c".into(), "d".into(), "c".into()])
            .expect("delete");
    }
    assert_eq!(
        db.neighborhood("x", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("other file unchanged"),
        vec![other]
    );
    assert!(
        db.neighborhood("c", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("deleted")
            .is_empty()
    );
}

#[test]
fn cross_file_resolution_is_idempotent_and_invalidation_requeues_refs() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let local = edge(GraphEdgeKind::Calls, "a", "b", 1);
    db.write_file_graph(
        4,
        None,
        &graph(
            &["a", "b"],
            vec![local.clone()],
            vec![reference("a", "remote")],
        ),
        &[],
        false,
    )
    .expect("caller");
    db.write_file_graph(5, None, &graph(&["remote"], vec![], vec![]), &[], false)
        .expect("target");
    assert!(
        !db.has_completed_references()
            .expect("local and pending only")
    );
    let resolution = proposal(&db, "remote");
    assert_eq!(
        db.apply_resolutions(std::slice::from_ref(&resolution))
            .expect("resolve"),
        ResolutionStats {
            resolved: 1,
            stale: 0
        }
    );
    assert_eq!(
        db.apply_resolutions(std::slice::from_ref(&resolution))
            .expect("repeat"),
        ResolutionStats {
            resolved: 0,
            stale: 1
        }
    );
    assert!(db.has_completed_references().expect("resolved reference"));
    let incoming = db
        .neighborhood("remote", Direction::In, Some(&[GraphEdgeKind::Calls]))
        .expect("cross edge");
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].metadata, reference("a", "remote").metadata);
    assert_eq!(incoming[0].line, Some(3));
    db.delete_file_graph(5, &["remote".into()])
        .expect("invalidate");
    assert!(
        db.neighborhood("remote", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .expect("removed")
            .is_empty()
    );
    assert_eq!(
        db.neighborhood("a", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("local retained"),
        vec![local]
    );
    let renewed = proposal(&db, "replacement");
    assert_eq!(renewed.ref_id, resolution.ref_id);
    assert_eq!(
        db.apply_resolutions(&[renewed])
            .expect("resolve again")
            .resolved,
        1
    );
    db.delete_file_graph(4, &["a".into(), "b".into()])
        .expect("delete owner");
    assert!(
        db.neighborhood("replacement", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .expect("cascade")
            .is_empty()
    );
}

#[test]
fn replacing_a_target_with_the_same_id_invalidates_resolutions() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    db.write_file_graph(
        4,
        None,
        &graph(&["a"], vec![], vec![reference("a", "b")]),
        &[],
        false,
    )
    .expect("caller");
    db.write_file_graph(5, None, &graph(&["b"], vec![], vec![]), &[], false)
        .expect("target");
    let resolution = proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("resolve");
    db.write_file_graph(
        5,
        None,
        &graph(&["b"], vec![], vec![]),
        &["b".into()],
        false,
    )
    .expect("replace");
    assert!(
        db.neighborhood("b", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .expect("invalidated")
            .is_empty()
    );
    assert_eq!(
        db.list_pending_refs(100, 0)
            .expect("pending again")
            .refs
            .len(),
        1
    );
}

#[test]
fn file_level_import_targets_are_invalidated_without_entity_ids() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    let mut db = create(&path);
    let raw = Connection::open(&path).expect("inspect persisted edges");
    let import_count = || {
        raw.query_row(
            "SELECT count(*) FROM edges WHERE kind = 'imports' AND target IS NOT NULL AND file_id = 6",
            [],
            |row| row.get::<_, i64>(0),
        )
        .expect("import count")
    };
    let mut import = reference("f6", "module");
    import.ref_kind = GraphEdgeKind::Imports;
    db.write_file_graph(6, None, &graph(&[], vec![], vec![import]), &[], false)
        .expect("import");
    let resolution = proposal(&db, "f7");
    db.apply_resolutions(&[resolution]).expect("resolve");
    assert_eq!(import_count(), 1);
    db.delete_file_graph(7, &[]).expect("delete empty target");
    assert_eq!(import_count(), 0);
    assert_eq!(db.list_pending_refs(100, 0).expect("pending").refs.len(), 1);
}

#[test]
fn writable_open_adds_indexes_and_invalidation_storage_a_database_was_built_without() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    let mut db = create(&path);
    db.write_file_graph(
        1,
        None,
        &graph(&["a"], vec![], vec![reference("a", "target")]),
        &[],
        false,
    )
    .expect("write");
    drop(db);

    let raw = Connection::open(&path).expect("inspect");
    raw.execute_batch("DROP INDEX edges_name_tail; DROP TABLE zg_stale_names;")
        .expect("drop additive schema");
    let index_sql = |raw: &Connection| {
        raw.query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'index' AND name = 'edges_name_tail'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
    };
    assert!(index_sql(&raw).is_none());
    let reader = SqliteGraphStorage::open(&path, OpenMode::ReadOnly).expect("read older graph");
    assert_eq!(
        reader.list_pending_refs(100, 0).expect("refs").refs.len(),
        1
    );
    reader.close().expect("close reader");
    assert!(index_sql(&raw).is_none());
    drop(raw);

    let _db = SqliteGraphStorage::open(&path, OpenMode::ReadWrite).expect("reopen writer");
    let raw = Connection::open(&path).expect("inspect");
    let sql = index_sql(&raw).expect("index restored by a writable open");
    assert!(sql.contains("name_tail"), "index covers name_tail: {sql}");
    assert!(
        sql.contains("reference_name IS NOT NULL"),
        "index stays partial on the probe predicate: {sql}"
    );
    assert_eq!(
        raw.query_row("SELECT count(*) FROM edges", [], |row| row.get::<_, i64>(0))
            .expect("rows survive"),
        1
    );
    assert_eq!(
        raw.query_row("SELECT count(*) FROM zg_stale_names", [], |row| row
            .get::<_, i64>(0))
            .expect("invalidation storage restored"),
        0
    );
}

#[test]
fn writable_open_replaces_indexes_an_earlier_binary_defined_differently() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    let mut db = create(&path);
    db.write_file_graph(
        1,
        None,
        &graph(&["a"], vec![], vec![reference("a", "target")]),
        &[],
        false,
    )
    .expect("write");
    drop(db);

    let index_sql = |raw: &Connection, name: &str| {
        raw.query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'index' AND name = ?1",
            [name],
            |row| row.get::<_, String>(0),
        )
        .expect("index exists")
    };
    let rows = |raw: &Connection| {
        raw.query_row("SELECT count(*) FROM edges", [], |row| row.get::<_, i64>(0))
            .expect("count edges")
    };
    let raw = Connection::open(&path).expect("inspect");
    // A fresh database is built with the current definitions, so the
    // replacement below must leave them alone.
    assert!(
        index_sql(&raw, "edges_target_kind").contains("target IS NOT NULL"),
        "fresh index covers non-NULL targets only"
    );
    assert!(
        index_sql(&raw, "edges_name_tail").contains("status IN"),
        "fresh index covers completed references only"
    );
    // The definitions before the partial predicates: same names, broader
    // indexes. `CREATE INDEX IF NOT EXISTS` takes an existing index as done.
    raw.execute_batch(
        "DROP INDEX edges_target_kind;
         DROP INDEX edges_name_tail;
         CREATE INDEX edges_target_kind ON edges(target, kind);
         CREATE INDEX edges_name_tail ON edges(name_tail);",
    )
    .expect("rewrite as the older definitions");
    let edges = rows(&raw);
    drop(raw);

    let reader = SqliteGraphStorage::open(&path, OpenMode::ReadOnly).expect("read older graph");
    assert_eq!(
        reader.list_pending_refs(100, 0).expect("refs").refs.len(),
        1
    );
    reader.close().expect("close reader");
    let raw = Connection::open(&path).expect("inspect");
    assert!(
        !index_sql(&raw, "edges_name_tail").contains("WHERE"),
        "a read-only open writes nothing"
    );
    drop(raw);

    let db = SqliteGraphStorage::open(&path, OpenMode::ReadWrite).expect("reopen writer");
    let raw = Connection::open(&path).expect("inspect");
    let target_kind = index_sql(&raw, "edges_target_kind");
    assert!(
        target_kind.contains("target IS NOT NULL"),
        "the narrower index replaces the one of the same name: {target_kind}"
    );
    let name_tail = index_sql(&raw, "edges_name_tail");
    assert!(
        name_tail.contains("reference_name IS NOT NULL")
            && name_tail.contains("status IN ('resolved', 'failed')"),
        "the completed-reference index replaces the broader one: {name_tail}"
    );
    assert_eq!(rows(&raw), edges, "replacing an index keeps the rows");
    drop(raw);
    drop(db);

    // A later open finds the definitions already current and rewrites nothing.
    let _db = SqliteGraphStorage::open(&path, OpenMode::ReadWrite).expect("reopen writer");
    let raw = Connection::open(&path).expect("inspect");
    assert!(
        index_sql(&raw, "edges_name_tail").contains("status IN ('resolved', 'failed')"),
        "the replacement is stable"
    );
    assert_eq!(rows(&raw), edges, "rows survive every open");
}

#[test]
fn requeue_matches_a_name_that_only_appears_as_the_receiver() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    db.write_file_graph(
        1,
        None,
        &graph(&["a"], vec![], vec![reference("a", "target")]),
        &[],
        false,
    )
    .expect("write");
    let resolution = proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("resolve");
    assert_eq!(db.list_pending_refs(100, 0).expect("pending").refs.len(), 0);

    // `reference` stores the receiver `module` and the name tail `target`, so
    // only the receiver arm can match `module`. A later write that records the
    // name is exactly the evidence a pass leaves behind.
    db.write_file_graph(2, None, &graph(&["module"], vec![], vec![]), &[], false)
        .expect("name evidence");
    assert_eq!(db.requeue_stale_resolutions().expect("requeue"), 1);
    assert_eq!(db.list_pending_refs(100, 0).expect("pending").refs.len(), 1);
    assert_eq!(
        db.requeue_stale_resolutions().expect("consumed"),
        0,
        "the requeue clears the evidence it consumed"
    );
}

#[test]
fn stale_evidence_survives_a_reopen_until_the_requeue_consumes_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    {
        let mut db = create(&path);
        db.write_file_graph(
            1,
            None,
            &graph(&["a"], vec![], vec![reference("a", "target")]),
            &[],
            false,
        )
        .expect("write");
        let resolution = proposal(&db, "b");
        db.apply_resolutions(&[resolution]).expect("resolve");
        assert_eq!(db.list_pending_refs(100, 0).expect("pending").refs.len(), 0);
        // A pass that stops before its sweep leaves the evidence in the
        // database rather than in memory.
        db.write_file_graph(2, None, &graph(&["module"], vec![], vec![]), &[], false)
            .expect("later write");
        db.close().expect("close");
    }
    let mut db = SqliteGraphStorage::open(&path, OpenMode::ReadWrite).expect("reopen writer");
    assert_eq!(
        db.requeue_stale_resolutions()
            .expect("requeue after reopen"),
        1,
        "the recorded evidence outlives the connection"
    );
    assert_eq!(db.list_pending_refs(100, 0).expect("pending").refs.len(), 1);
    assert_eq!(
        db.requeue_stale_resolutions().expect("consumed"),
        0,
        "a second requeue has nothing left to replay"
    );
}

#[test]
fn hierarchy_change_requeues_member_calls_bound_through_the_chain() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    db.write_file_graph(
        1,
        None,
        &graph(&["a"], vec![], vec![reference("a", "target")]),
        &[],
        false,
    )
    .expect("write");
    let resolution = hierarchy_proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("resolve");
    assert_eq!(db.list_pending_refs(100, 0).expect("pending").refs.len(), 0);

    // The base swap spells `Mid` and its new base, neither of which the call
    // or its target names: only the inheritance evidence reaches the call.
    db.write_file_graph(
        2,
        None,
        &graph(&["Mid"], vec![], vec![hierarchy_reference("Mid", "B")]),
        &[],
        false,
    )
    .expect("hierarchy evidence");
    assert_eq!(db.requeue_stale_resolutions().expect("requeue"), 1);
    // The write also queued its own inheritance clause; only the earlier
    // member call is the requeue's evidence.
    let pending = db.list_pending_refs(100, 0).expect("pending");
    assert!(
        pending
            .refs
            .iter()
            .any(|stored| stored.reference.ref_name == "target"),
        "the hierarchy-bound member call returns to the queue"
    );
    assert_eq!(
        db.requeue_stale_resolutions().expect("consumed"),
        0,
        "the hierarchy evidence is consumed with the requeue"
    );
}

#[test]
fn a_write_without_inheritance_keeps_hierarchy_bindings() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    db.write_file_graph(
        1,
        None,
        &graph(&["a"], vec![], vec![reference("a", "target")]),
        &[],
        false,
    )
    .expect("write");
    let resolution = hierarchy_proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("resolve");

    // Rewriting an unrelated file records its names but no inheritance
    // evidence, so the bound member call stays out of the sweep.
    db.write_file_graph(2, None, &graph(&["unrelated"], vec![], vec![]), &[], false)
        .expect("write");
    assert_eq!(db.requeue_stale_resolutions().expect("requeue"), 0);
    assert_eq!(db.list_pending_refs(100, 0).expect("pending").refs.len(), 0);
}

#[test]
fn a_rewrite_that_restates_the_same_inheritance_keeps_hierarchy_bindings() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    db.write_file_graph(
        1,
        None,
        &graph(&["a"], vec![], vec![reference("a", "target")]),
        &[],
        false,
    )
    .expect("write");
    let resolution = hierarchy_proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("resolve");

    // Joining a base stales every call bound through the chain.
    let clause = inheritance_reference("Mid", "Mid", "B");
    db.write_file_graph(2, None, &graph(&["Mid"], vec![], vec![clause]), &[], false)
        .expect("first inheritance write");
    assert_eq!(db.requeue_stale_resolutions().expect("requeue"), 1);
    settle_queue(&mut db);

    // Editing a method body re-mints the class ID: extraction keeps the class's
    // full text and hashes it into the ID. The clause's owner spelling and base
    // are what the rewrite repeats, so the bindings survive the new ID.
    let entities = ["Mid".to_owned()];
    db.write_file_graph(
        2,
        None,
        &graph(
            &["Mid@rewritten"],
            vec![],
            vec![inheritance_reference("Mid@rewritten", "Mid", "B")],
        ),
        &entities,
        false,
    )
    .expect("second write");
    assert_eq!(
        db.requeue_stale_resolutions().expect("requeue"),
        0,
        "an unchanged base stales no binding"
    );
    let pending = db.list_pending_refs(100, 0).expect("queue");
    assert_eq!(
        pending.refs.len(),
        1,
        "only the rewritten file's own clause is queued: {pending:?}"
    );
    assert_eq!(pending.refs[0].reference.ref_name, "B");
}

#[test]
fn a_renamed_base_stales_the_bindings_the_chain_fed() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    db.write_file_graph(
        1,
        None,
        &graph(&["a"], vec![], vec![reference("a", "target")]),
        &[],
        false,
    )
    .expect("write");
    let resolution = hierarchy_proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("resolve");
    db.write_file_graph(
        2,
        None,
        &graph(
            &["Mid"],
            vec![],
            vec![inheritance_reference("Mid", "Mid", "B")],
        ),
        &[],
        false,
    )
    .expect("first inheritance write");
    assert_eq!(db.requeue_stale_resolutions().expect("requeue"), 1);
    settle_queue(&mut db);

    // The method body moved again, but this rewrite also swaps the base: the
    // spelling is the evidence, so the new one still stales the chain.
    db.write_file_graph(
        2,
        None,
        &graph(
            &["Mid@rewritten"],
            vec![],
            vec![inheritance_reference("Mid@rewritten", "Mid", "C")],
        ),
        &["Mid".to_owned()],
        false,
    )
    .expect("second write");
    assert_eq!(
        db.requeue_stale_resolutions().expect("requeue"),
        1,
        "a changed base stales the chain"
    );
}

#[test]
fn a_moved_import_stales_the_bindings_the_base_chain_fed() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    db.write_file_graph(
        1,
        None,
        &graph(&["a"], vec![], vec![reference("a", "target")]),
        &[],
        false,
    )
    .expect("write");
    let resolution = hierarchy_proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("resolve");

    // The header joins its base through `left`.
    let header = |specifier: &str| {
        graph(
            &["Mid"],
            vec![],
            vec![
                inheritance_reference("Mid", "Mid", "Base"),
                import_reference("f2", specifier),
            ],
        )
    };
    db.write_file_graph(2, None, &header("./left.hpp"), &[], false)
        .expect("joining write");
    assert_eq!(db.requeue_stale_resolutions().expect("requeue"), 1);
    settle_queue(&mut db);

    // The clause still spells (extends, Mid, Base); only the include moved, so
    // the base name now reads a different declaration.
    db.write_file_graph(2, None, &header("./right.hpp"), &[], false)
        .expect("moving write");
    assert_eq!(
        db.requeue_stale_resolutions().expect("requeue"),
        1,
        "a moved import stales the chain"
    );
    settle_queue(&mut db);

    // Restating the same output is not a change.
    db.write_file_graph(2, None, &header("./right.hpp"), &[], false)
        .expect("repeated write");
    assert_eq!(db.requeue_stale_resolutions().expect("requeue"), 0);
}

#[test]
fn hierarchy_change_keeps_bindings_that_never_read_the_chain() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    db.write_file_graph(
        1,
        None,
        &graph(
            &["a"],
            vec![],
            vec![reference("a", "first"), reference("a", "second")],
        ),
        &[],
        false,
    )
    .expect("write");
    let pending = db.list_pending_refs(100, 0).expect("refs");
    db.apply_resolutions(&[
        Resolution {
            ref_id: pending.refs[0].id,
            target_id: "b".into(),
            provenance: EdgeProvenance::FileScoped,
        },
        Resolution {
            ref_id: pending.refs[1].id,
            target_id: "b".into(),
            provenance: EdgeProvenance::WorkspaceUnique,
        },
    ])
    .expect("resolve");

    db.write_file_graph(
        2,
        None,
        &graph(&["Mid"], vec![], vec![hierarchy_reference("Mid", "B")]),
        &[],
        false,
    )
    .expect("hierarchy evidence");
    assert_eq!(
        db.requeue_stale_resolutions().expect("requeue"),
        1,
        "only the hierarchy-bound call returns to the queue"
    );
}

#[test]
fn pagination_is_pending_only_and_readers_do_not_truncate_edges() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let refs = (0..=MAX_PENDING_PAGE_SIZE)
        .map(|i| reference("a", &format!("target-{i}")))
        .collect();
    let edges = (1..=1100)
        .map(|i| edge(GraphEdgeKind::Calls, "a", "b", i))
        .collect();
    db.write_file_graph(1, None, &graph(&["a", "b"], edges, refs), &[], false)
        .expect("large graph");
    assert_eq!(
        db.neighborhood("a", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("all edges")
            .len(),
        1100
    );
    let page = db
        .list_pending_refs(MAX_PENDING_PAGE_SIZE, 0)
        .expect("page1");
    assert_eq!(page.refs.len(), MAX_PENDING_PAGE_SIZE);
    let last = db
        .list_pending_refs(MAX_PENDING_PAGE_SIZE, page.next_cursor.expect("cursor"))
        .expect("page2");
    assert_eq!(last.refs.len(), 1);
    assert_eq!(last.next_cursor, None);
    let resolution = proposal(&db, "external");
    db.apply_resolutions(&[resolution]).expect("resolve one");
    assert_eq!(
        db.list_pending_refs(MAX_PENDING_PAGE_SIZE, 0)
            .expect("pending only")
            .refs
            .len(),
        MAX_PENDING_PAGE_SIZE
    );
    assert!(db.list_pending_refs(0, 0).is_err());
    assert!(db.list_pending_refs(MAX_PENDING_PAGE_SIZE + 1, 0).is_err());
    assert!(db.list_pending_refs(1, -1).is_err());
}

#[test]
fn pending_declarations_preserve_writeback_boundaries() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let declarations = (0..999)
        .map(|i| PendingRef {
            ref_kind: GraphEdgeKind::Declares,
            ..reference("child", &format!("binding-{i}"))
        })
        .collect::<Vec<_>>();
    let mut refs = declarations.clone();
    refs.push(hierarchy_reference("child", "Base"));
    refs.push(reference("child", "save"));
    db.write_file_graph(1, None, &graph(&["child"], vec![], refs), &[], false)
        .expect("write queue");

    let page = db.list_pending_refs(1000, 0).expect("first page");
    assert_eq!(page.refs.len(), 1000);
    assert!(
        page.refs[..999]
            .iter()
            .all(|row| row.reference.ref_kind == GraphEdgeKind::Declares)
    );
    let inheritance = &page.refs[999];
    assert_eq!(inheritance.reference.ref_kind, GraphEdgeKind::Extends);
    let cursor = page.next_cursor.expect("call is on the next page");
    assert_eq!(cursor, inheritance.id);
    db.apply_resolutions(&[Resolution {
        ref_id: inheritance.id,
        target_id: "base".into(),
        provenance: EdgeProvenance::ImportBound,
    }])
    .expect("commit inheritance before reading the call");

    let next = db
        .list_pending_refs(1000, cursor)
        .expect("resume at cursor");
    assert_eq!(next.refs.len(), 1);
    assert_eq!(next.refs[0].reference.ref_name, "save");
    assert_eq!(next.next_cursor, None);
    assert_eq!(
        db.inheritance_bases("child").expect("committed base"),
        (vec!["base".into()], vec![])
    );

    // Declarations remain readable after writeback, including pages with no
    // actionable reference. Restarting pagination must not discard them.
    let first = db.list_pending_refs(1, 0).expect("declaration-only page");
    assert_eq!(first.refs[0].reference, declarations[0]);
    let second = db
        .list_pending_refs(1, first.next_cursor.expect("more declarations"))
        .expect("next declaration");
    assert_eq!(second.refs[0].reference, declarations[1]);
}

#[test]
fn deletion_chunks_large_entity_lists() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    db.write_file_graph(
        8,
        None,
        &graph(&["owner"], vec![], vec![reference("owner", "last")]),
        &[],
        false,
    )
    .expect("source");
    let ids: Vec<String> = (0..1600).map(|i| format!("entity-{i}")).collect();
    db.write_file_graph(
        5,
        None,
        &FileGraphResult {
            nodes: ids.iter().map(|id| node(id)).collect(),
            ..FileGraphResult::default()
        },
        &[],
        false,
    )
    .expect("target");
    db.apply_resolutions(&[proposal(&db, "entity-1599")])
        .expect("resolve");
    db.delete_file_graph(5, &ids).expect("delete all chunks");
    assert!(
        db.neighborhood("entity-1599", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .expect("last chunk removed")
            .is_empty()
    );
    assert_eq!(db.list_pending_refs(1, 0).expect("requeued").refs.len(), 1);
}

#[test]
fn ownership_validation_prevents_cross_file_snapshot_writes() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let original = edge(GraphEdgeKind::Calls, "a", "b", 1);
    db.write_file_graph(
        1,
        None,
        &graph(&["a", "b"], vec![original.clone()], vec![]),
        &[],
        false,
    )
    .expect("write");
    let mut nonlocal = original.clone();
    nonlocal.provenance = EdgeProvenance::WorkspaceUnique;
    for invalid in [
        graph(&["a", "a"], vec![], vec![]),
        graph(&["f1"], vec![], vec![]),
        graph(&[" "], vec![], vec![]),
        graph(
            &["a"],
            vec![edge(GraphEdgeKind::Calls, "a", "external", 1)],
            vec![],
        ),
        graph(&["a", "b"], vec![nonlocal], vec![]),
        graph(
            &["a", "b"],
            vec![edge(GraphEdgeKind::Calls, "a", "b", 0)],
            vec![],
        ),
        graph(&[], vec![], vec![reference("external", "b")]),
    ] {
        assert!(
            db.write_file_graph(1, None, &invalid, &["a".into(), "b".into()], false)
                .is_err()
        );
        assert_eq!(
            db.neighborhood("a", Direction::Out, Some(&[GraphEdgeKind::Calls]))
                .expect("original intact"),
            vec![original.clone()]
        );
    }
    assert!(db.delete_file_graph(1, &[String::new()]).is_err());
}

#[test]
fn non_pending_reference_status_preserves_the_previous_snapshot() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let original = reference("a", "target");
    db.write_file_graph(
        1,
        None,
        &graph(&["a"], vec![], vec![original.clone()]),
        &[],
        false,
    )
    .expect("write");
    let before = db.list_pending_refs(100, 0).expect("pending refs");

    for status in [PendingRefStatus::Resolved, PendingRefStatus::Failed] {
        let mut invalid = original.clone();
        invalid.status = status;
        assert!(matches!(
            db.write_file_graph(
                1,
                None,
                &graph(&["a"], vec![], vec![invalid]),
                &["a".into()],
                false,
            ),
            Err(Error::InvalidInput(_))
        ));
        assert_eq!(db.list_pending_refs(100, 0).expect("unchanged"), before);
    }
}

#[test]
fn a_reference_without_a_name_leaves_the_snapshot_and_keeps_the_file() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let nameless = reference("a", " \t");
    let snapshot = graph(&["a"], vec![], vec![reference("a", "kept"), nameless]);

    db.write_file_graph(1, None, &snapshot, &[], false)
        .expect("a nameless reference is not a file failure");

    let pending = db.list_pending_refs(100, 0).expect("pending refs");
    assert_eq!(pending.refs.len(), 1);
    assert_eq!(pending.refs[0].reference.ref_name, "kept");
}

#[test]
fn a_nameless_reference_still_answers_for_its_owner_and_line() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let original = reference("a", "target");
    db.write_file_graph(
        1,
        None,
        &graph(&["a"], vec![], vec![original.clone()]),
        &[],
        false,
    )
    .expect("write");
    let before = db.list_pending_refs(100, 0).expect("pending refs");

    // Leaving the row out of the snapshot is not a waiver of the contract: an
    // owner in another file or a line no source has is the same corruption on a
    // nameless reference as on a named one.
    let mut foreign = original.clone();
    foreign.ref_name = " \t".into();
    foreign.owner_id = "elsewhere".into();
    let mut unnumbered = original;
    unnumbered.ref_name.clear();
    unnumbered.line = 0;
    for invalid in [foreign, unnumbered] {
        assert!(matches!(
            db.write_file_graph(
                1,
                None,
                &graph(&["a"], vec![], vec![invalid]),
                &["a".into()],
                false,
            ),
            Err(Error::InvalidInput(
                "pending refs require local ownership and one-based lines"
            ))
        ));
        assert_eq!(db.list_pending_refs(100, 0).expect("unchanged"), before);
    }
}

#[test]
fn sql_failure_rolls_back_replacement_and_invalidation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    let mut db = create(&path);
    db.write_file_graph(
        8,
        None,
        &graph(&["a"], vec![], vec![reference("a", "b")]),
        &[],
        false,
    )
    .expect("source");
    db.write_file_graph(5, None, &graph(&["b"], vec![], vec![]), &[], false)
        .expect("target");
    db.apply_resolutions(&[proposal(&db, "b")])
        .expect("resolve");
    let raw = Connection::open(&path).expect("raw");
    raw.execute_batch("CREATE TRIGGER fail_insert BEFORE INSERT ON edges BEGIN SELECT RAISE(ABORT, 'injected'); END;").expect("trigger");
    assert!(
        db.write_file_graph(
            5,
            None,
            &graph(
                &["b"],
                vec![edge(GraphEdgeKind::Calls, "b", "b", 1)],
                vec![]
            ),
            &["b".into()],
            false,
        )
        .is_err()
    );
    assert_eq!(
        db.neighborhood("b", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .expect("incoming restored")
            .len(),
        1
    );
    assert!(
        db.list_pending_refs(100, 0)
            .expect("status restored")
            .refs
            .is_empty()
    );
}

#[test]
fn sql_failure_rolls_back_an_entire_resolution_batch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    let mut db = create(&path);
    db.write_file_graph(
        1,
        None,
        &graph(
            &["a"],
            vec![],
            vec![reference("a", "one"), reference("a", "two")],
        ),
        &[],
        false,
    )
    .expect("write");
    let refs = db.list_pending_refs(100, 0).expect("refs").refs;
    let proposals: Vec<_> = refs
        .iter()
        .enumerate()
        .map(|(i, stored)| Resolution {
            ref_id: stored.id,
            target_id: format!("target-{i}"),
            provenance: EdgeProvenance::WorkspaceUnique,
        })
        .collect();
    Connection::open(&path).expect("raw").execute_batch(
        "CREATE TRIGGER fail_second BEFORE UPDATE OF target ON edges WHEN NEW.target = 'target-1' BEGIN SELECT RAISE(ABORT, 'injected'); END;"
    ).expect("trigger");
    assert!(db.apply_resolutions(&proposals).is_err());
    assert!(
        db.neighborhood("a", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("no partial edge")
            .is_empty()
    );
    assert_eq!(
        db.list_pending_refs(100, 0).expect("pending retained").refs,
        refs
    );
}

#[test]
fn existing_open_modes_never_create_a_missing_database_or_parent() {
    let dir = tempfile::tempdir().expect("tempdir");
    for relative in ["graph.sqlite", "nested/graph.sqlite"] {
        let path = dir.path().join(relative);
        for mode in [OpenMode::ReadOnly, OpenMode::ReadWrite] {
            assert!(SqliteGraphStorage::open(&path, mode).is_err());
            assert!(!path.exists());
        }
    }
    assert!(!dir.path().join("nested").exists());
}

#[test]
fn existing_open_modes_accept_a_valid_empty_graph() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("nested/graph.sqlite");
    create(&path).close().expect("create empty graph");
    for mode in [OpenMode::ReadOnly, OpenMode::ReadWrite] {
        let db = SqliteGraphStorage::open(&path, mode).expect("open empty graph");
        assert!(db.is_empty().expect("empty"));
        assert!(
            db.list_pending_refs(100, 0)
                .expect("pending")
                .refs
                .is_empty()
        );
        assert!(
            db.neighborhood("missing", Direction::Both, None)
                .expect("no edges")
                .is_empty()
        );
        db.close().expect("close");
    }
}

#[test]
fn existing_open_modes_reject_uninitialized_and_corrupt_files_without_mutation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    for bytes in [b"".as_slice(), b"this is not a SQLite database".as_slice()] {
        std::fs::write(&path, bytes).expect("write invalid database");
        for mode in [OpenMode::ReadOnly, OpenMode::ReadWrite] {
            assert!(SqliteGraphStorage::open(&path, mode).is_err());
            assert_eq!(std::fs::read(&path).expect("unchanged file"), bytes);
        }
    }
}

#[test]
fn readonly_connections_reopen_data_and_never_create_or_write() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("nested/graph.sqlite");
    let mut db = create(&path);
    let expected = edge(GraphEdgeKind::Calls, "a'\"\\", "b", 1);
    db.write_file_graph(
        1,
        None,
        &graph(&["a'\"\\", "b"], vec![expected.clone()], vec![]),
        &[],
        false,
    )
    .expect("escaped ids");
    db.close().expect("close writer");
    let mut reader = SqliteGraphStorage::open(&path, OpenMode::ReadOnly).expect("read-only");
    assert_eq!(
        reader
            .neighborhood("b", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .expect("persisted"),
        vec![expected]
    );
    assert!(
        reader
            .neighborhood("' OR 1=1 --", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .expect("bound parameter")
            .is_empty()
    );
    assert!(reader.delete_file_graph(1, &["b".into()]).is_err());
    assert_eq!(
        reader
            .neighborhood("b", Direction::In, Some(&[GraphEdgeKind::Calls]))
            .expect("unchanged")
            .len(),
        1
    );
    reader.close().expect("close reader");
}

#[test]
fn schemas_reject_foreign_databases_and_other_owners_without_rewriting_identity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let foreign = dir.path().join("foreign.sqlite");
    Connection::open(&foreign)
        .expect("foreign")
        .execute_batch("CREATE TABLE unrelated (id INTEGER);")
        .expect("table");
    assert!(matches!(
        SqliteGraphStorage::open(&foreign, OpenMode::Create),
        Err(Error::ForeignDatabase)
    ));
    let path = dir.path().join("unrelated.sqlite");
    create(&path).close().expect("init");
    let raw = Connection::open(&path).expect("raw");
    // Graph compatibility checks ownership and columns, so the SQLite user version
    // stays untouched and never gates opening the database.
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .expect("version"),
        0
    );
    raw.pragma_update(None, "application_id", 1_514_623_569)
        .expect("other application");
    for mode in [OpenMode::ReadOnly, OpenMode::ReadWrite] {
        assert!(matches!(
            SqliteGraphStorage::open(&path, mode),
            Err(Error::UnsupportedSchema {
                application_id: 1_514_623_569
            })
        ));
    }
    assert_eq!(
        raw.query_row("PRAGMA application_id", [], |row| row.get::<_, i64>(0))
            .expect("application"),
        1_514_623_569
    );
}

#[test]
fn schema_keeps_edges_and_the_stale_evidence_and_enforces_json_objects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    create(&path).close().expect("init");
    let raw = Connection::open(&path).expect("raw");
    let mut statement = raw
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .expect("tables");
    let names: Vec<String> = statement
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("rows");
    // Names, ownership and paths stay canonical in zvec; the graph holds the
    // edges, the evidence a pass recorded but has not requeued yet, and the
    // preprocessor timeline and resolver fingerprints the resolver replays.
    assert_eq!(
        names,
        [
            "edges",
            "sqlite_sequence",
            "zg_csharp_dependencies",
            "zg_file_preprocessor",
            "zg_kotlin_dependencies",
            "zg_resolver_state",
            "zg_stale_names"
        ]
    );
    assert!(raw.execute("INSERT INTO edges (file_id, kind, source, target, provenance, status, metadata) VALUES (1, 'calls', 'a', 'b', 'file_local', 'resolved', '[]')", []).is_err());
    assert!(raw.execute("INSERT INTO edges (file_id, kind, source, target, provenance, status, line) VALUES (1, 'calls', 'a', 'b', 'file_local', 'resolved', 0)", []).is_err());
}

#[test]
fn invalid_and_stale_resolution_proposals_do_not_mutate_pending_refs() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    db.write_file_graph(
        9,
        None,
        &graph(&["a"], vec![], vec![reference("a", "b")]),
        &[],
        false,
    )
    .expect("write");
    let valid = proposal(&db, "b");
    for invalid in [
        Resolution {
            ref_id: 0,
            ..valid.clone()
        },
        Resolution {
            target_id: " ".into(),
            ..valid.clone()
        },
        Resolution {
            provenance: EdgeProvenance::FileLocal,
            ..valid.clone()
        },
    ] {
        assert!(db.apply_resolutions(&[valid.clone(), invalid]).is_err());
        assert_eq!(
            db.list_pending_refs(100, 0)
                .expect("not resolved")
                .refs
                .len(),
            1
        );
        assert!(
            db.neighborhood("a", Direction::Out, Some(&[GraphEdgeKind::Calls]))
                .expect("no edge")
                .is_empty()
        );
    }
    let stale = Resolution {
        ref_id: i64::MAX,
        ..valid.clone()
    };
    assert_eq!(
        db.apply_resolutions(&[stale, valid]).expect("mixed batch"),
        ResolutionStats {
            stale: 1,
            resolved: 1
        }
    );
}

#[test]
fn independent_connections_observe_commits_and_skip_deleted_refs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    let mut writer = create(&path);
    writer
        .write_file_graph(
            9,
            None,
            &graph(&["a"], vec![], vec![reference("a", "b")]),
            &[],
            false,
        )
        .expect("write");
    let mut resolver = SqliteGraphStorage::open(&path, OpenMode::ReadWrite).expect("resolver");
    let reader = SqliteGraphStorage::open(&path, OpenMode::ReadOnly).expect("reader");
    let old = proposal(&resolver, "b");
    writer.delete_file_graph(9, &["a".into()]).expect("delete");
    assert_eq!(resolver.apply_resolutions(&[old]).expect("stale").stale, 1);
    assert!(
        reader
            .list_pending_refs(100, 0)
            .expect("committed delete")
            .refs
            .is_empty()
    );
}

#[test]
fn neighborhood_filters_direction_and_kinds() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let edges = vec![
        edge(GraphEdgeKind::Calls, "a", "b", 1),
        // Equal payloads are distinct rows; Both only deduplicates by row ID.
        edge(GraphEdgeKind::Calls, "a", "b", 1),
        edge(GraphEdgeKind::Calls, "b", "b", 3),
        edge(GraphEdgeKind::Imports, "b", "a", 4),
        edge(GraphEdgeKind::Contains, "f1", "b", 5),
        edge(GraphEdgeKind::Extends, "a", "c", 6),
    ];
    db.write_file_graph(
        1,
        None,
        &graph(
            &["a", "b", "c"],
            edges.clone(),
            vec![reference("b", "pending")],
        ),
        &[],
        false,
    )
    .expect("write");
    for (direction, kinds, expected) in [
        (Direction::Both, None, edges[..5].to_vec()),
        (
            Direction::In,
            None,
            vec![
                edges[0].clone(),
                edges[1].clone(),
                edges[2].clone(),
                edges[4].clone(),
            ],
        ),
        (Direction::Out, None, edges[2..4].to_vec()),
        (
            Direction::Both,
            Some(
                [
                    GraphEdgeKind::Imports,
                    GraphEdgeKind::Calls,
                    GraphEdgeKind::Calls,
                ]
                .as_slice(),
            ),
            edges[..4].to_vec(),
        ),
    ] {
        let mut actual = db
            .neighborhood("b", direction, kinds)
            .expect("neighborhood");
        // Compare every stored row, including duplicates, without requiring query order.
        actual.sort_by_key(|edge| edge.line);
        assert_eq!(actual, expected);
    }
    assert!(
        db.neighborhood("b", Direction::Both, Some(&[]))
            .expect("empty kinds")
            .is_empty()
    );
    assert!(
        db.neighborhood("missing", Direction::Both, None)
            .expect("missing")
            .is_empty()
    );
    assert!(db.neighborhood(" ", Direction::Both, None).is_err());
    assert_eq!(
        db.neighborhood("f1", Direction::Out, None)
            .expect("file endpoint"),
        vec![edges[4].clone()]
    );
}

#[test]
fn neighborhood_returns_all_edges_without_a_limit() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let edges: Vec<_> = (1..=1100)
        .map(|line| edge(GraphEdgeKind::Calls, "a", "b", line))
        .collect();
    db.write_file_graph(
        1,
        None,
        &graph(&["a", "b"], edges.clone(), vec![]),
        &[],
        false,
    )
    .expect("write");
    let mut actual = db
        .neighborhood("a", Direction::Both, None)
        .expect("all edges");
    actual.sort_by_key(|edge| edge.line);
    assert_eq!(actual, edges);
}

#[test]
fn graph_queries_skip_unrelated_resolved_edges() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let expected = edge(GraphEdgeKind::Calls, "needle", "needle", 1);
    db.write_file_graph(
        1,
        None,
        &graph(&["needle"], vec![expected.clone()], vec![]),
        &[],
        false,
    )
    .expect("write one relevant edge");
    let steps = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&steps);
    db.connection.progress_handler(
        100,
        Some(move || {
            counter.fetch_add(100, Ordering::Relaxed);
            false
        }),
    );
    let mut previous = 0;
    for unrelated in [10_000, 100_000] {
        db.connection
            .execute(
                "WITH RECURSIVE n(x) AS (
                    VALUES(?1) UNION ALL SELECT x + 1 FROM n WHERE x < ?2
                 )
                 INSERT INTO edges (file_id, source, target, kind, status, provenance)
                 SELECT 2, 'source-' || x, 'target-' || x, 'calls', 'resolved', 'file_local'
                 FROM n",
                [previous + 1, unrelated],
            )
            .expect("populate unrelated edges");
        previous = unrelated;
        // Place the pending row after the unrelated resolved rows: a missing
        // pending index would make even this one-row queue scan through them.
        db.write_file_graph(
            3,
            None,
            &graph(&["waiting"], vec![], vec![reference("waiting", "external")]),
            &[],
            false,
        )
        .expect("write pending reference");
        steps.store(0, Ordering::Relaxed);
        let pending = db.list_pending_refs(1, 0).expect("read pending queue");
        assert_eq!(pending.refs.len(), 1);
        assert_eq!(pending.refs[0].reference.ref_name, "external");
        assert!(pending.next_cursor.is_none());
        let executed = steps.load(Ordering::Relaxed);
        assert!(
            executed < 1_000,
            "pending, unrelated={unrelated}: {executed} steps"
        );
        for direction in [Direction::In, Direction::Out, Direction::Both] {
            for kinds in [
                None,
                Some([GraphEdgeKind::Calls].as_slice()),
                Some([GraphEdgeKind::Calls, GraphEdgeKind::Imports].as_slice()),
            ] {
                steps.store(0, Ordering::Relaxed);
                assert_eq!(
                    db.neighborhood("needle", direction, kinds)
                        .expect("query sparse neighborhood"),
                    std::slice::from_ref(&expected)
                );
                // Count VM instructions, not elapsed time. The old status-index
                // scan needs over 50,000 steps even with only 10,000 unrelated edges.
                let executed = steps.load(Ordering::Relaxed);
                assert!(
                    executed < 1_000,
                    "{direction:?}, kinds={kinds:?}, unrelated={unrelated}: {executed} steps"
                );
            }
        }
    }
}

#[test]
fn previous_development_schema_fails_the_structure_check_without_mutation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("old.sqlite");
    let raw = Connection::open(&path).expect("raw");
    // Owned by this application, but carrying the pre-release table layout: the
    // identity check passes and the structure check is what refuses the database.
    raw.execute_batch("PRAGMA application_id = 1514623568; PRAGMA user_version = 10; CREATE TABLE pending_refs (id INTEGER PRIMARY KEY);").expect("old schema");
    for mode in [OpenMode::ReadOnly, OpenMode::ReadWrite] {
        assert!(matches!(
            SqliteGraphStorage::open(&path, mode),
            Err(Error::IncompleteSchema)
        ));
    }
    // Neither the user version nor the foreign schema is rewritten on rejection.
    assert_eq!(
        raw.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .expect("version"),
        10
    );
    assert_eq!(
        raw.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = 'pending_refs'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .expect("old table"),
        1
    );
}

#[test]
fn incompatible_edges_columns_are_rejected_before_additive_schema_changes() {
    for wrong_type in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("graph.sqlite");
        create(&path).close().expect("create");
        let raw = Connection::open(&path).expect("raw");
        raw.execute_batch("DROP INDEX edges_name_tail; DROP TABLE zg_stale_names;")
            .expect("remove additive schema");
        // `language` is required by the resolver but absent from every index.
        // Checking the table's identity or initializing indexes would miss it.
        if wrong_type {
            let sql: String = raw
                .query_row(
                    "SELECT sql FROM sqlite_schema WHERE name = 'edges'",
                    [],
                    |row| row.get(0),
                )
                .expect("edges definition");
            raw.execute_batch("DROP TABLE edges;")
                .expect("remove edges");
            raw.execute_batch(&sql.replace("language TEXT", "language INTEGER"))
                .expect("incompatible language type");
        } else {
            raw.execute_batch("ALTER TABLE edges DROP COLUMN language;")
                .expect("older edges columns");
        }
        raw.close().expect("close fixture");
        let before = std::fs::read(&path).expect("database bytes");
        for mode in [OpenMode::ReadOnly, OpenMode::ReadWrite, OpenMode::Create] {
            assert!(matches!(
                SqliteGraphStorage::open(&path, mode),
                Err(Error::IncompleteSchema)
            ));
            assert_eq!(std::fs::read(&path).expect("unchanged database"), before);
        }
        let raw = Connection::open(&path).expect("inspect rejected schema");
        assert_eq!(
            raw.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name IN ('edges_name_tail', 'zg_stale_names')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .expect("additions remain absent"),
            0
        );
    }
}

#[test]
fn resolution_and_invalidation_preserve_reference_evidence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    let mut db = create(&path);
    let original = reference("source", "module::target");
    db.write_file_graph(
        6,
        None,
        &graph(&["source"], vec![], vec![original.clone()]),
        &[],
        false,
    )
    .expect("write");
    let stored = db.list_pending_refs(100, 0).expect("refs").refs.remove(0);
    assert_eq!(stored.reference, original);
    assert!(
        db.neighborhood("source", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("pending excluded")
            .is_empty()
    );
    db.apply_resolutions(&[proposal(&db, "target")])
        .expect("resolve");
    let raw = Connection::open(&path).expect("raw");
    let status: String = raw
        .query_row("SELECT status FROM edges WHERE id = ?", [stored.id], |r| {
            r.get(0)
        })
        .expect("retained ref");
    assert_eq!(status, "resolved");
    assert_eq!(
        raw.query_row("SELECT count(*) FROM edges", [], |r| r.get::<_, i64>(0))
            .expect("one row"),
        1
    );
    let (source, target, ref_id): (String, String, i64) = raw
        .query_row("SELECT source, target, id FROM edges", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .expect("edge");
    assert_eq!(
        (source.as_str(), target.as_str(), ref_id),
        ("source", "target", stored.id)
    );
    db.delete_file_graph(7, &["target".into()])
        .expect("invalidate");
    let requeued = db
        .list_pending_refs(100, 0)
        .expect("requeued")
        .refs
        .remove(0);
    assert_eq!(requeued.id, stored.id);
    assert_eq!(requeued.reference, original);
    assert!(
        db.neighborhood("source", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("edge removed")
            .is_empty()
    );
    db.apply_resolutions(&[proposal(&db, "new-target")])
        .expect("resolve again");
    db.delete_file_graph(6, &["source".into()])
        .expect("delete source");
    assert_eq!(
        raw.query_row("SELECT count(*) FROM edges", [], |r| r.get::<_, i64>(0))
            .expect("count"),
        0
    );
}

#[test]
fn reference_schema_defaults_and_state_constraints() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    create(&path).close().expect("init");
    let raw = Connection::open(&path).expect("raw");
    raw.execute("INSERT INTO edges (source, file_id, reference_name, kind, line, col) VALUES ('a', 1, 'b', 'calls', 1, 0)", []).expect("defaults");
    let status: String = raw
        .query_row("SELECT status FROM edges", [], |r| r.get(0))
        .expect("default status");
    assert_eq!(status, "pending");
    for update in [
        "status = 'invalid'",
        "status = 'resolved'",
        "target = 'b'",
        "provenance = 'import_scoped'",
        "reference_name = NULL",
    ] {
        assert!(
            raw.execute(&format!("UPDATE edges SET {update}"), [])
                .is_err(),
            "{update}"
        );
    }
    raw.execute(
        "UPDATE edges SET status = 'resolved', target = 'b', provenance = 'import_scoped'",
        [],
    )
    .expect("resolved");
    assert!(
        raw.execute("UPDATE edges SET status = 'pending'", [])
            .is_err()
    );
    raw.execute(
        "UPDATE edges SET status = 'failed', target = NULL, provenance = NULL",
        [],
    )
    .expect("failed");
    let db = SqliteGraphStorage::open(&path, OpenMode::ReadOnly).expect("reader");
    assert!(
        db.list_pending_refs(100, 0)
            .expect("failed excluded")
            .refs
            .is_empty()
    );
    assert!(
        db.neighborhood("a", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("failed excluded")
            .is_empty()
    );
    raw.execute("UPDATE edges SET status = 'pending'", [])
        .expect("retry");
    assert_eq!(db.list_pending_refs(100, 0).expect("pending").refs.len(), 1);
}

#[test]
fn replaced_reference_ids_are_not_reused() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let snapshot = graph(&["a"], vec![], vec![reference("a", "b")]);
    db.write_file_graph(1, None, &snapshot, &[], false)
        .expect("write");
    let old = proposal(&db, "b");
    db.write_file_graph(1, None, &snapshot, &["a".into()], false)
        .expect("replace");
    let new = proposal(&db, "b");
    assert!(new.ref_id > old.ref_id);
    assert_eq!(db.apply_resolutions(&[old]).expect("deleted ref").stale, 1);
    assert_eq!(
        db.apply_resolutions(&[new]).expect("current ref").resolved,
        1
    );
}

#[test]
fn file_ids_round_trip_as_u32_and_sqlite_rejects_out_of_range_values() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    let mut db = create(&path);
    for id in [0, u32::MAX] {
        let key = format!("f{id}");
        db.write_file_graph(
            id,
            None,
            &graph(&[], vec![], vec![reference(&key, "external")]),
            &[],
            false,
        )
        .expect("write boundary");
    }
    let refs = db.list_pending_refs(100, 0).expect("read").refs;
    assert_eq!(
        refs.iter().map(|r| r.file_id).collect::<Vec<_>>(),
        vec![0, u32::MAX]
    );
    let raw = Connection::open(&path).expect("raw");
    assert_eq!(
        raw.query_row(
            "SELECT count(*) FROM edges WHERE typeof(file_id) = 'integer'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .expect("integer storage"),
        2
    );
    for invalid in [-1_i64, i64::from(u32::MAX) + 1] {
        assert!(
            raw.execute("UPDATE edges SET file_id = ?", [invalid])
                .is_err()
        );
    }
    db.close().expect("close");
    let mut db = SqliteGraphStorage::open(&path, OpenMode::ReadWrite).expect("reopen writer");
    assert_eq!(db.list_pending_refs(100, 0).expect("reopen").refs, refs);
    db.delete_file_graph(u32::MAX, &[]).expect("delete max");
    assert_eq!(
        db.list_pending_refs(100, 0).expect("remaining").refs[0].file_id,
        0
    );
}

#[test]
fn contains_references_use_the_same_kinds_as_resolved_edges() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let mut pending = reference("owner", "member");
    pending.ref_kind = GraphEdgeKind::Contains;
    db.write_file_graph(
        1,
        None,
        &graph(&["owner"], vec![], vec![pending.clone()]),
        &[],
        false,
    )
    .expect("write contains ref");
    assert_eq!(
        db.list_pending_refs(100, 0).expect("pending").refs[0].reference,
        pending
    );
    db.apply_resolutions(&[proposal(&db, "member")])
        .expect("resolve contains");
    let edges = db
        .neighborhood("owner", Direction::Out, Some(&[GraphEdgeKind::Contains]))
        .expect("contains edges");
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].target, "member");
    assert!(
        db.neighborhood("owner", Direction::Out, Some(&[GraphEdgeKind::Calls]))
            .expect("calls only")
            .is_empty()
    );
    db.delete_file_graph(2, &["member".into()])
        .expect("invalidate");
    assert_eq!(
        db.list_pending_refs(100, 0).expect("requeued").refs[0].reference,
        pending
    );
}

/// The timeline follows the file it describes: a rewrite that no longer spells
/// directives drops the previous ones, so the resolver never replays a shape
/// the file has left behind.
#[test]
fn preprocessor_directives_follow_the_file_and_clear_on_rewrite() {
    use zg_code::domain::PreprocessorKind;
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let directives = vec![
        zg_code::domain::PreprocessorDirective {
            kind: PreprocessorKind::Define,
            name: Some("TRACE".into()),
            value: Some("1".into()),
            line: 1,
        },
        zg_code::domain::PreprocessorDirective {
            kind: PreprocessorKind::Endif,
            name: None,
            value: None,
            line: 3,
        },
    ];
    let mut written = graph(&["a"], vec![], vec![]);
    written.directives = directives.clone();
    db.write_file_graph(4, None, &written, &[], false)
        .expect("write");
    assert_eq!(
        db.preprocessor_directives(4).expect("read"),
        directives,
        "a file keeps the timeline it was indexed with"
    );
    db.write_file_graph(4, None, &graph(&["a"], vec![], vec![]), &[], false)
        .expect("rewrite");
    assert!(
        db.preprocessor_directives(4).expect("read").is_empty(),
        "a rewrite without directives clears the old timeline"
    );
}

/// Only a bare call still pending is a macro candidate: a receiver call is
/// always a member access, and a name the file itself declares never queued.
#[test]
fn pending_call_names_lists_only_bare_pending_calls() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    let mut bare = reference("a", "TRACE");
    bare.receiver_name = None;
    let qualified = reference("a", "member");
    db.write_file_graph(
        3,
        None,
        &graph(&["a"], vec![], vec![bare, qualified]),
        &[],
        false,
    )
    .expect("write");
    assert_eq!(
        db.pending_call_names(3).expect("names"),
        vec!["TRACE".to_owned()]
    );
}

#[test]
fn clear_stale_resolutions_empties_table_without_requeuing_resolved_edges() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    let mut db = create(&path);
    db.write_file_graph(
        1,
        None,
        &graph(&["foo", "bar"], vec![], vec![reference("foo", "target")]),
        &[],
        true,
    )
    .expect("write");
    let resolution = proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("resolve");

    let raw = Connection::open(&path).expect("inspect");
    let stale_before: i64 = raw
        .query_row("SELECT count(*) FROM zg_stale_names", [], |row| row.get(0))
        .expect("count before clear");
    assert!(stale_before > 0, "writes record stale names before clear");

    db.clear_stale_resolutions().expect("clear stale names");
    let stale_after: i64 = raw
        .query_row("SELECT count(*) FROM zg_stale_names", [], |row| row.get(0))
        .expect("count after clear");
    assert_eq!(stale_after, 0);
    assert_eq!(
        db.requeue_stale_resolutions().expect("requeue after clear"),
        0
    );
    assert_eq!(
        db.list_pending_refs(100, 0).expect("pending").refs.len(),
        0,
        "resolved edge stays resolved"
    );
}

#[test]
fn sweep_completion_marker_clears_on_graph_writes_and_requeues() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    assert!(!db.has_completed_sweep().expect("initial"));

    db.write_file_graph(
        1,
        Some("csharp"),
        &graph(&["a"], vec![], vec![reference("a", "target")]),
        &[],
        false,
    )
    .expect("write");
    let resolution = proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("resolve");
    db.clear_stale_resolutions().expect("clear stale");
    db.mark_sweep_complete().expect("mark complete");
    assert!(db.has_completed_sweep().expect("marked complete"));

    // An empty requeue keeps the completed marker intact.
    assert_eq!(db.requeue_stale_resolutions().expect("empty requeue"), 0);
    assert!(db.has_completed_sweep().expect("still complete"));

    // Writing any file invalidates the marker atomically.
    db.write_file_graph(2, None, &graph(&["module"], vec![], vec![]), &[], false)
        .expect("second write");
    assert!(!db.has_completed_sweep().expect("cleared by write"));

    // Requeuing edges also clears a previously marked sweep.
    db.mark_sweep_complete().expect("mark before requeue");
    assert_eq!(db.requeue_stale_resolutions().expect("requeue"), 1);
    assert!(!db.has_completed_sweep().expect("cleared by requeue"));

    // Re-resolve and verify atomic layout update requeues resolved language
    // references (`requeued > 0`) and clears the completion marker.
    let resolution = proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("re-resolve");
    db.mark_sweep_complete()
        .expect("mark before layout requeue");
    assert_eq!(
        db.update_language_layout_state("csharp", "csharp_projects", r#"{"App":"v1"}"#, true)
            .expect("layout requeue"),
        1
    );
    assert!(!db.has_completed_sweep().expect("cleared by layout requeue"));
    assert_eq!(
        db.resolver_state("csharp_projects")
            .expect("layout value")
            .as_deref(),
        Some(r#"{"App":"v1"}"#)
    );

    // Re-resolve and verify direct language-wide requeue clears the marker too.
    let resolution = proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("re-resolve");
    db.mark_sweep_complete()
        .expect("mark before language requeue");
    assert_eq!(
        db.requeue_language_resolutions("csharp")
            .expect("language requeue"),
        1
    );
    assert!(
        !db.has_completed_sweep()
            .expect("cleared by language requeue")
    );

    // Deleting a file clears the marker too.
    db.mark_sweep_complete().expect("mark before delete");
    db.delete_file_graph(2, &["module".into()]).expect("delete");
    assert!(!db.has_completed_sweep().expect("cleared by delete"));
}

#[test]
fn sweep_completion_watermark_detects_older_binary_writes_and_zero_requeue_updates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    let mut db = create(&path);
    db.write_file_graph(
        1,
        Some("csharp"),
        &graph(&["a"], vec![], vec![reference("a", "target")]),
        &[],
        false,
    )
    .expect("write");
    db.clear_stale_resolutions().expect("clear stale");
    db.mark_sweep_complete().expect("mark complete");
    assert!(db.has_completed_sweep().expect("marked"));

    // Updating a language layout atomically clears `sweep_complete` even when
    // every reference is still pending (`requeued == 0`).
    let requeued = db
        .update_language_layout_state("csharp", "csharp_projects", r#"{"App":"v2"}"#, true)
        .expect("update layout");
    assert_eq!(requeued, 0);
    assert_eq!(
        db.resolver_state("csharp_projects")
            .expect("layout persisted")
            .as_deref(),
        Some(r#"{"App":"v2"}"#)
    );
    assert!(
        !db.has_completed_sweep().expect("marker invalidated"),
        "layout update must invalidate sweep_complete even when requeued == 0"
    );

    // Simulate an older binary writing a new pending edge directly without
    // touching `zg_resolver_state`: the edge watermark must reject the stale marker.
    db.mark_sweep_complete().expect("re-mark complete");
    assert!(db.has_completed_sweep().expect("re-marked"));
    let raw = Connection::open(&path).expect("raw sqlite");
    raw.execute(
        "INSERT INTO edges (file_id, source, reference_name, kind, line, col, language, name_tail, status, metadata)
         VALUES (2, 'caller', 'target', 'calls', 1, 0, 'rust', 'target', 'pending', '{}')",
        [],
    )
    .expect("legacy insert");
    assert!(
        !db.has_completed_sweep().expect("watermark mismatch"),
        "older-binary pending insert must invalidate cached completion watermark"
    );

    // Re-marking and then simulating an older binary leaving stale-name rows
    // (e.g. deleting a 0-edge candidate file) and consuming them before cancel
    // must still leave `sweep_complete` cleared via SQLite trigger.
    db.mark_sweep_complete().expect("mark before stale");
    raw.execute("INSERT INTO zg_stale_names (kind, name) VALUES (1, '')", [])
        .expect("legacy stale path");
    raw.execute("DELETE FROM zg_stale_names", [])
        .expect("legacy consume stale before cancel");
    assert!(
        !db.has_completed_sweep()
            .expect("cleared by trigger on stale insert"),
        "older-binary stale insert must clear sweep_complete even after stale rows are consumed"
    );

    // Simulating an older binary updating `csharp_projects` directly (with 0
    // edge changes) must also invalidate `sweep_complete` via SQLite trigger.
    db.mark_sweep_complete().expect("mark before legacy csproj");
    raw.execute(
        "INSERT INTO zg_resolver_state (key, value) VALUES ('csharp_projects', '{\"App\":\"v3\"}')
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [],
    )
    .expect("legacy csproj update");
    assert!(
        !db.has_completed_sweep()
            .expect("cleared by trigger on csproj update"),
        "older-binary csharp_projects update must invalidate sweep_complete"
    );

    // Changing the canonical file-store digest must also invalidate the watermark
    // even when SQLite edges and `zg_stale_names` did not change at all.
    db.mark_sweep_complete_with_state("digest-v1", None)
        .expect("mark with digest");
    assert!(
        db.has_completed_sweep_with_files_digest("digest-v1")
            .expect("matching digest")
    );
    assert!(
        !db.has_completed_sweep_with_files_digest("digest-v2")
            .expect("mismatched digest"),
        "canonical file-store change must invalidate sweep_complete watermark"
    );
}

#[test]
fn clear_stale_resolutions_handles_overflow_sized_rebuild_evidence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("graph.sqlite");
    let mut db = create(&path);
    let names: Vec<String> = (0..4_097).map(|index| format!("sym_{index}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    db.write_file_graph(
        1,
        Some("rust"),
        &graph(&refs, vec![], vec![reference("sym_0", "target")]),
        &[],
        true,
    )
    .expect("write 4097 names");
    let resolution = proposal(&db, "b");
    db.apply_resolutions(&[resolution]).expect("resolve");

    db.clear_stale_resolutions().expect("clear 4097+ stale");
    assert_eq!(
        db.requeue_stale_resolutions().expect("post-clear requeue"),
        0
    );
    assert_eq!(
        db.list_pending_refs(100, 0).expect("pending").refs.len(),
        0,
        "resolved edges stay resolved after clearing >4096 rebuild stale names"
    );
}

#[test]
fn requeue_languages_and_update_state_targets_selected_languages_atomically() {
    let mut db = SqliteGraphStorage::in_memory().expect("open");
    for (file_id, lang, owner, target) in [
        (1, "typescript", "ts_fn", "ts_target"),
        (2, "javascript", "js_fn", "js_target"),
        (3, "go", "go_fn", "go_target"),
        (4, "python", "py_fn", "py_target"),
    ] {
        db.write_file_graph(
            file_id,
            Some(lang),
            &graph(&[owner], vec![], vec![reference(owner, target)]),
            &[],
            false,
        )
        .expect("write");
    }

    let pending = db.list_pending_refs(100, 0).expect("list pending").refs;
    assert_eq!(pending.len(), 4);
    let ref_id = |lang: &str| pending.iter().find(|r| r.language == lang).expect(lang).id;
    db.apply_failures(&[ref_id("javascript")]).expect("fail js");
    assert!(db.has_completed_references().expect("failed reference"));
    db.apply_resolutions(&[
        Resolution {
            ref_id: ref_id("typescript"),
            target_id: "target_ts".into(),
            provenance: EdgeProvenance::WorkspaceUnique,
        },
        Resolution {
            ref_id: ref_id("go"),
            target_id: "target_go".into(),
            provenance: EdgeProvenance::WorkspaceUnique,
        },
        Resolution {
            ref_id: ref_id("python"),
            target_id: "target_py".into(),
            provenance: EdgeProvenance::WorkspaceUnique,
        },
    ])
    .expect("resolve ts/go/py");
    db.clear_stale_resolutions().expect("clear stale");
    db.mark_sweep_complete().expect("mark complete");
    assert!(db.has_completed_sweep().expect("marked complete"));

    let requeued = db
        .requeue_languages_and_update_state(
            &["typescript", "javascript"],
            "config_dependencies",
            Some(r#"{"js_ts":"dirty"}"#),
        )
        .expect("requeue js_ts");
    assert_eq!(requeued, 2, "must requeue both resolved TS and failed JS");
    assert!(!db.has_completed_sweep().expect("cleared sweep_complete"));
    assert_eq!(
        db.resolver_state("config_dependencies")
            .expect("read state")
            .as_deref(),
        Some(r#"{"js_ts":"dirty"}"#)
    );
    let remaining_pending: Vec<String> = db
        .list_pending_refs(100, 0)
        .expect("list pending")
        .refs
        .into_iter()
        .map(|r| r.language)
        .collect();
    assert_eq!(
        remaining_pending,
        vec!["typescript".to_owned(), "javascript".to_owned()],
        "unrelated go/python edges must stay resolved"
    );

    // Passing `None` deletes the state key atomically and clears `sweep_complete`.
    db.mark_sweep_complete().expect("re-mark");
    assert_eq!(
        db.requeue_languages_and_update_state(&[], "config_dependencies", None)
            .expect("delete state"),
        0
    );
    assert!(!db.has_completed_sweep().expect("cleared again"));
    assert_eq!(
        db.resolver_state("config_dependencies")
            .expect("deleted state"),
        None
    );
}
