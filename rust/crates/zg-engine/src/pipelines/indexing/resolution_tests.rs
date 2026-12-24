//! End-to-end resolution over real extraction output.
//!
//! Each fixture is extracted by the real walk-time collector, assembled into a
//! `FileGraphResult` the way the pipeline does, persisted, and then handed to
//! one resolver sweep. The tests assert on the sweep outcome and on the pending
//! queue, so a change in either the stored shape or the rule chain surfaces
//! here rather than only in hand-built graph fixtures.

use crate::EngineError;
use crate::domain::model::{EmbeddingMetric, EmbeddingModelInfo, ModelInfo};
use crate::domain::{
    ContentKind, EntityId, FileId, FileIndexStatus, FileRecord, FileSnapshot, GraphEdgeKind,
    SourcePath, formats_for_path,
};
use crate::extraction::{ChunkOptions, TextSource, extract_for_indexing};
use crate::storage::IndexStore;
use crate::storage::graph::Direction;
use crate::storage::types::{IndexedFragment, WorkspaceIndexStorageOptions};
use tokio_util::sync::CancellationToken;

use super::graph_assembly::assemble_file_graph;
use super::graph_resolver::resolve_pending;
use super::pipeline::bind_entities;

const MODEL: &str = "fixture/fixture-model";

pub(super) fn open(path: &std::path::Path) -> IndexStore {
    IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        fts: crate::domain::FtsConfig::default(),
        storage_path: path.to_owned(),
        graph_enabled: true,
        indexes: vec![crate::domain::ContentIndex::text(
            EmbeddingModelInfo::new(
                ModelInfo::new(
                    "fixture".to_owned(),
                    "fixture-model".to_owned(),
                    [ContentKind::Text, ContentKind::Code, ContentKind::Image],
                    32,
                )
                .expect("valid model metadata"),
                3,
                EmbeddingMetric::Cosine,
                None,
                None,
            )
            .expect("valid embedding metadata"),
        )],
    })
    .expect("open storage")
}

/// Extracts, assembles, and stores one source file exactly as indexing does.
pub(super) fn index_source(store: &IndexStore, path: &str, text: &str) -> FileId {
    index_source_with_graph(store, path, text, |_| {})
}

/// Allows queue-shape fixtures to adjust graph evidence before publication.
fn index_source_with_graph(
    store: &IndexStore,
    path: &str,
    text: &str,
    adjust: impl FnOnce(&mut crate::domain::FileGraphResult),
) -> FileId {
    let relative_path = SourcePath::new(path).expect("source path");
    let id = store
        .resolve_file_ids(&[relative_path.to_path_buf()])
        .expect("reserve file ID")[0];
    let formats = formats_for_path(std::path::Path::new(path));
    let source = TextSource {
        relative_path: relative_path.as_path(),
        formats: &formats,
        text,
    };
    let extracted = extract_for_indexing(source, ChunkOptions::default()).expect("extraction");
    let bound = bind_entities(id, extracted.fragments).expect("bound entities");
    let mut graph = extracted
        .graph
        .as_ref()
        .map(|graph| {
            let language = formats.first().copied().expect("code format");
            assemble_file_graph(&id.get().to_string(), language, graph, &bound)
        })
        .unwrap_or_default();
    adjust(&mut graph);
    let entries: Vec<IndexedFragment> = bound
        .entities
        .iter()
        .flat_map(|entity| {
            entity.fragments().iter().map(|fragment| IndexedFragment {
                entity_id: entity.id().clone(),
                fragment_id: fragment.id.clone(),
                model: MODEL.to_owned(),
                vector: vec![1.0, 0.0, 0.0],
                fts_text: text.to_owned(),
            })
        })
        .collect();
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
    .expect("file record");
    store
        .replace_file_with_graph(&file, &bound.entities, &entries, &graph)
        .expect("store extraction output");
    id
}

/// Stores `path` as a `Failed` record, the way a pass that discovers a file but
/// cannot index it does: the record exists, while the path never enters the
/// snapshot's path lookup.
fn fail_source(store: &IndexStore, path: &str) {
    let relative_path = SourcePath::new(path).expect("source path");
    let id = store
        .resolve_file_ids(&[relative_path.to_path_buf()])
        .expect("reserve file ID")[0];
    let file = FileRecord::new(
        id,
        relative_path,
        FileSnapshot {
            size_bytes: 0,
            modified_epoch_ms: Some(1),
            content_hash: Some(crate::utils::sha256_hex(b"")),
        },
        FileIndexStatus::NotIndexed,
    )
    .expect("file record");
    store
        .mark_file_failed(&file, "embedding failed")
        .expect("failed record");
}

#[test]
fn sweep_resolves_relative_import_and_imported_call_from_real_extraction() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(&store, "src/utils.ts", "export function helper() {\n}\n");
    index_source(
        &store,
        "src/main.ts",
        "import { helper } from './utils';\n\nfunction run() {\n  helper();\n}\n",
    );
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert!(
        sweep.resolved >= 2,
        "the import and the imported call both bind: {sweep:?}"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .is_empty(),
        "the workspace leaves no reference pending"
    );
}

/// Files owning the targets of one owner entity's resolved call edges, read
/// back from the persisted graph.
fn call_target_files(store: &IndexStore, owner: &str) -> Vec<FileId> {
    store
        .read_snapshot(|view| {
            let targets: Vec<EntityId> = view.neighborhood(
                owner,
                Direction::Out,
                Some(&[GraphEdgeKind::Calls]),
                |rows| {
                    rows.map(|edge| edge.map(|edge| EntityId::from_string(edge.target)))
                        .collect()
                },
            )?;
            let metadata = view.fetch_code_metadata(&targets)?;
            Ok(targets
                .into_iter()
                .map(|target| {
                    metadata
                        .get(&target)
                        .expect("call target has entity metadata")
                        .0
                })
                .collect())
        })
        .expect("resolved call targets")
}

/// Owner entity of a file's queued call to `name`, captured before a sweep
/// resolves the row.
fn pending_call_owner(store: &IndexStore, file: FileId, name: &str) -> String {
    store
        .list_pending_refs(1000, 0, &store.resolution_snapshot(None).expect("snapshot"))
        .expect("queue")
        .refs
        .iter()
        .find(|reference| {
            reference.file_id == file.get()
                && reference.reference.ref_kind == GraphEdgeKind::Calls
                && reference.reference.ref_name == name
        })
        .expect("queued call")
        .reference
        .owner_id
        .clone()
}

/// Line and owner of every queued call to `name` in `file`, in call-site
/// order, captured before a sweep resolves the rows.
fn pending_call_owners(store: &IndexStore, file: FileId, name: &str) -> Vec<(usize, String)> {
    let mut calls: Vec<(usize, String)> = store
        .list_pending_refs(1000, 0, &store.resolution_snapshot(None).expect("snapshot"))
        .expect("queue")
        .refs
        .iter()
        .filter(|reference| {
            reference.file_id == file.get()
                && reference.reference.ref_kind == GraphEdgeKind::Calls
                && reference.reference.ref_name == name
        })
        .map(|reference| {
            (
                reference.reference.line,
                reference.reference.owner_id.clone(),
            )
        })
        .collect();
    calls.sort();
    calls
}

/// Owner entity of a file's queued call spelled with `receiver`, captured
/// before a sweep resolves the row.
fn pending_receiver_call_owner(store: &IndexStore, file: FileId, receiver: &str) -> String {
    store
        .list_pending_refs(1000, 0, &store.resolution_snapshot(None).expect("snapshot"))
        .expect("queue")
        .refs
        .iter()
        .find(|reference| {
            reference.file_id == file.get()
                && reference.reference.ref_kind == GraphEdgeKind::Calls
                && reference.reference.receiver_name.as_deref() == Some(receiver)
        })
        .expect("queued receiver call")
        .reference
        .owner_id
        .clone()
}

/// Files owning the targets of one file's resolved import edges, read back
/// from the persisted graph.
fn import_target_files(store: &IndexStore, file: FileId) -> Vec<FileId> {
    store
        .read_snapshot(|view| {
            let targets: Vec<EntityId> = view.neighborhood(
                &format!("f{}", file.get()),
                Direction::Out,
                Some(&[GraphEdgeKind::Imports]),
                |rows| {
                    rows.map(|edge| edge.map(|edge| EntityId::from_string(edge.target)))
                        .collect()
                },
            )?;
            let metadata = view.fetch_code_metadata(&targets)?;
            Ok(targets
                .into_iter()
                .map(|target| {
                    metadata.get(&target).map_or_else(
                        || panic!("import target {target:?} has no entity metadata"),
                        |entry| entry.0,
                    )
                })
                .collect())
        })
        .expect("resolved import targets")
}

#[test]
fn sweep_resolves_relative_alias_specifiers_per_importing_directory() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let left_util = index_source(&store, "a/util.ts", "export function work() {\n}\n");
    let left_main = index_source(
        &store,
        "a/main.ts",
        "import { work as run } from './util';\n\nexport function main() {\n  run();\n}\n",
    );
    let right_util = index_source(&store, "b/util.ts", "export function work() {\n}\n");
    let right_main = index_source(
        &store,
        "b/main.ts",
        "import { work as run } from './util';\n\nexport function main() {\n  run();\n}\n",
    );
    let left_owner = pending_call_owner(&store, left_main, "run");
    let right_owner = pending_call_owner(&store, right_main, "run");

    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .is_empty(),
        "both imports and both alias calls bind: {sweep:?}"
    );
    // Identical relative specifiers under the same alias in two directories:
    // each call must follow the directory of the file that spells it.
    assert_eq!(call_target_files(&store, &left_owner), vec![left_util]);
    assert_eq!(call_target_files(&store, &right_owner), vec![right_util]);
}

#[test]
fn sweep_fails_bare_package_import_from_real_extraction() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(
        &store,
        "src/app.ts",
        "import react from 'react';\n\nexport function mount() {\n  react();\n}\n",
    );
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 1, "the package import terminates: {sweep:?}");
    // The call through the imported binding has no workspace definition, so it
    // stays queued; only the import itself terminates.
    let page = store
        .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
        .expect("queue");
    assert!(
        page.refs
            .iter()
            .all(|reference| reference.reference.ref_kind != GraphEdgeKind::Imports),
        "failed references leave the queue"
    );
}

#[test]
fn sweep_binds_qualified_calls_only_when_the_receiver_spells_the_indexed_scope() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(
        &store,
        "src/lib.rs",
        concat!(
            "mod ns {\n",
            "    pub struct Waldo;\n\n",
            "    impl Waldo {\n",
            "        pub fn find() {}\n",
            "    }\n",
            "}\n\n",
            "pub struct Solo;\n\n",
            "impl Solo {\n",
            "    pub fn seek() {}\n",
            "}\n\n",
            "pub fn drive() {\n",
            "    Solo::seek();\n",
            "    crate::Solo::seek();\n",
            "    ns::Waldo::find();\n",
            "    crate::ns::Waldo::find();\n",
            "}\n",
        ),
    );

    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "no call terminates: {sweep:?}");
    // Extraction spells an entity's scope as the module/impl breadcrumb joined
    // with `::`, and a receiver keeps its `::` path minus the member name. One
    // spelling of `crate::ns::Waldo::find()` therefore cannot match: reducing
    // the receiver to its last segment yields `Waldo::find`, while the entity
    // is indexed as `ns::Waldo::find`.
    assert_eq!(
        sweep.qualified_name_match, 3,
        "only receivers the breadcrumb reproduces bind: {sweep:?}"
    );
    assert_eq!(sweep.resolved, 3, "three of the four calls bind: {sweep:?}");
    let page = store
        .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
        .expect("queue");
    assert_eq!(page.refs.len(), 1, "one call stays pending: {page:?}");
    assert_eq!(page.refs[0].reference.ref_name, "find");
    assert_eq!(
        page.refs[0].reference.receiver_name.as_deref(),
        Some("crate::ns::Waldo")
    );
}

#[test]
fn sweep_narrows_a_receiver_by_the_scope_its_whole_spelling_names() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // `ns::Waldo::find` and a crate-root `Waldo::find` share a name tail and
    // an argument count. Only the receiver's whole spelling names one of them:
    // filtering by its last segment would hand the call to the namesake.
    let nested = index_source(
        &store,
        "src/nested.rs",
        concat!(
            "pub mod ns {\n",
            "    pub struct Waldo;\n\n",
            "    impl Waldo {\n",
            "        pub fn find(value: i32) -> i32 {\n",
            "            value\n",
            "        }\n",
            "    }\n",
            "}\n",
        ),
    );
    index_source(
        &store,
        "src/top.rs",
        concat!(
            "pub struct Waldo;\n\n",
            "impl Waldo {\n",
            "    pub fn find(value: i32) -> i32 {\n",
            "        value\n",
            "    }\n",
            "}\n",
        ),
    );
    let caller = index_source(
        &store,
        "src/app.rs",
        "pub fn drive() {\n    ns::Waldo::find(1);\n}\n",
    );

    let owner = pending_call_owner(&store, caller, "find");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![nested],
        "arity narrows within the scope the receiver spells: {sweep:?}"
    );
}

#[test]
fn sweep_binds_python_cls_receiver_to_the_enclosing_class() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(
        &store,
        "pkg/widget.py",
        concat!(
            "class Widget:\n",
            "    def build(self):\n",
            "        return Widget()\n\n",
            "    @classmethod\n",
            "    def make(cls):\n",
            "        return cls.build()\n",
        ),
    );

    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "no call terminates: {sweep:?}");
    assert_eq!(
        sweep.file_scoped, 1,
        "cls.build() binds to the enclosing class's member: {sweep:?}"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .is_empty(),
        "the classmethod call leaves nothing pending"
    );
}

#[test]
fn sweep_keeps_python_module_import_pending_until_its_module_is_indexed() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(
        &store,
        "pkg/app.py",
        "import pkg.math\n\n\ndef run():\n  return 1\n",
    );
    let first = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(first.failed, 0, "an in-workspace module path stays queued");
    assert_eq!(first.resolved, 0, "the module is not indexed yet");
    assert_eq!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .len(),
        1
    );

    index_source(&store, "pkg/math.py", "def math():\n  return 1\n");
    let second = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(second.failed, 0, "indexing the module clears the queue");
    assert_eq!(second.resolved, 1, "the import binds to the module file");
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .is_empty(),
        "the import binds once its module exists"
    );
}

#[test]
fn sweep_prefers_the_nearest_override_over_the_base_declaration() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let base = index_source(
        &store,
        "base.py",
        "class Base:\n    def save(self):\n        pass\n",
    );
    let child = index_source(
        &store,
        "child.py",
        concat!(
            "from base import Base\n\n\n",
            "class Child(Base):\n",
            "    def save(self):\n",
            "        pass\n\n",
            "    def run(self):\n",
            "        self.save()\n\n",
            "    def run_super(self):\n",
            "        super().save()\n",
        ),
    );
    // One receiver per function: the call targets are read back per owner, so
    // the two receivers must not share an enclosing function.
    let own = pending_receiver_call_owner(&store, child, "self");
    let parent = pending_receiver_call_owner(&store, child, "super");

    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    // `Child::save` and `Base::save` share the short name, so the hierarchy
    // has to be walked nearest first: the override answers `self`, while
    // `super` skips it and reaches the base declaration.
    assert_eq!(
        call_target_files(&store, &own),
        vec![child],
        "the enclosing class's override shadows the base method it replaces"
    );
    assert_eq!(
        call_target_files(&store, &parent),
        vec![base],
        "super() still binds the base declaration"
    );
}

#[test]
fn sweep_preserves_declaration_padded_inheritance_writeback() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let base = index_source(&store, "base.ts", "export class Part { layout() {} }\n");
    index_source(&store, "other.ts", "export class Part {}\n");
    index_source_with_graph(
        &store,
        "child.ts",
        "import { Part } from './base';\nexport class Child extends Part {\n  run() { super.layout(); }\n}\n",
        |graph| {
            assert_eq!(graph.pending_refs.len(), 3, "import, base, and call");
            let reference = |kind| {
                graph
                    .pending_refs
                    .iter()
                    .find(|reference| reference.ref_kind == kind)
                    .expect("extracted reference")
                    .clone()
            };
            let import = reference(GraphEdgeKind::Imports);
            let inheritance = reference(GraphEdgeKind::Extends);
            let call = reference(GraphEdgeKind::Calls);
            // Import + 998 declarations + inheritance fills the first page.
            // Removing declarations puts the call before inheritance writeback,
            // where the two Part candidates prevent receiver resolution.
            let mut refs = vec![import];
            refs.extend((0..998).map(|i| crate::domain::PendingRef {
                ref_kind: GraphEdgeKind::Declares,
                ref_name: format!("binding-{i}"),
                ..inheritance.clone()
            }));
            refs.push(inheritance);
            refs.push(call);
            graph.pending_refs = refs;
        },
    );
    let snapshot = store.resolution_snapshot(None).expect("snapshot");
    let before = store.list_pending_refs(1024, 0, &snapshot).expect("queue");
    let call = before
        .refs
        .iter()
        .find(|row| row.reference.ref_kind == GraphEdgeKind::Calls)
        .expect("pending super call");
    let owner = call.reference.owner_id.clone();
    let signal = CancellationToken::new();
    signal.cancel();
    assert_eq!(
        resolve_pending(&store, None, Some(&signal))
            .expect_err("cancelled")
            .code(),
        EngineError::CANCELLED
    );
    assert_eq!(
        store
            .list_pending_refs(1024, 0, &snapshot)
            .expect("untouched queue"),
        before
    );

    let sweep = resolve_pending(&store, None, None).expect("single sweep after cancellation");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![base],
        "the imported base's member binds in one sweep: {sweep:?}"
    );
    assert_eq!(sweep.scanned, 1001);
    assert_eq!(sweep.resolved, 3);
    assert_eq!(sweep.file_scoped, 1);
    let remaining = store
        .list_pending_refs(1024, 0, &snapshot)
        .expect("binding evidence");
    assert_eq!(remaining.refs.len(), 998);
    assert!(
        remaining.refs.iter().all(
            |row| row.reference.ref_kind == GraphEdgeKind::Declares && row.candidates.is_none()
        )
    );
    assert_eq!(
        resolve_pending(&store, None, None)
            .expect("repeat sweep")
            .resolved,
        0
    );
    assert_eq!(call_target_files(&store, &owner), vec![base]);
}

#[test]
fn sweep_keeps_a_c_declaration_when_another_language_defines_the_name() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // The Python definition shares only the short name: preferring it would
    // empty the C reference's candidate set, because the language gate runs
    // after the preference and would then discard the Python candidate too.
    index_source(&store, "tool.py", "def compute(x):\n  return x\n");
    let header = index_source(&store, "include/api.h", "int compute(int x);\n");
    let caller = index_source(
        &store,
        "src/app.c",
        "int main(void) {\n  return compute(1);\n}\n",
    );
    let owner = pending_call_owner(&store, caller, "compute");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![header],
        "the C call binds the only C declaration of its symbol"
    );
}

#[test]
fn sweep_prefers_a_c_definition_over_the_declaration_of_the_same_symbol() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(&store, "include/api.h", "int compute(int x);\n");
    let definition = index_source(
        &store,
        "src/impl.c",
        "int compute(int x) {\n  return x;\n}\n",
    );
    let caller = index_source(
        &store,
        "src/app.c",
        "int main(void) {\n  return compute(1);\n}\n",
    );
    let owner = pending_call_owner(&store, caller, "compute");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![definition],
        "the definition stands for the symbol its prototype names"
    );
}

#[test]
fn sweep_keeps_a_cpp_overload_declaration_from_a_differently_shaped_definition() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // A two-parameter prototype and a one-parameter definition share the
    // qualified name `compute` but describe different overloads: letting the
    // definition hide the declaration would leave the caller a single
    // candidate, which the workspace-unique rule binds without checking the
    // argument count.
    let header = index_source(&store, "include/api.hpp", "void compute(int a, int b);\n");
    index_source(&store, "src/impl.cpp", "void compute(int a) {\n}\n");
    let caller = index_source(&store, "src/app.cpp", "void run() {\n  compute(1, 2);\n}\n");
    let owner = pending_call_owner(&store, caller, "compute");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![header],
        "arity evidence picks the two-argument declaration, not the definition"
    );
}

#[test]
fn sweep_keeps_an_equal_arity_overload_pending_when_the_parameter_types_differ() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // One argument on both sides, but `const char*` and `int` are different
    // overloads: an equal count does not establish identity, so the
    // declaration must not give way to the definition.
    index_source(
        &store,
        "include/api.hpp",
        "void compute(const char* path);\n",
    );
    index_source(&store, "src/impl.cpp", "void compute(int value) {\n}\n");
    let caller = index_source(
        &store,
        "src/app.cpp",
        "void run() {\n  compute(\"x\");\n}\n",
    );
    let owner = pending_call_owner(&store, caller, "compute");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        sweep.arity_bound, 0,
        "a count must not decide between two one-argument overloads: {sweep:?}"
    );
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "the call names no single overload: {sweep:?}"
    );
    assert!(
        sweep.candidates_recorded >= 1,
        "the surviving candidates are recorded: {sweep:?}"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .iter()
            .any(|queued| queued.file_id == caller.get() && queued.reference.ref_name == "compute"),
        "the equally shaped overloads stay queued"
    );
}

#[test]
fn sweep_pairs_a_declaration_with_the_definition_naming_the_same_parameters() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // The definition names the parameter the declaration leaves out; the types
    // agree, so both describe one overload and the definition stands for it.
    index_source(
        &store,
        "include/api.hpp",
        "void compute(const char* path);\n",
    );
    let definition = index_source(
        &store,
        "src/impl.cpp",
        "void compute(const char* path) {\n}\n",
    );
    let caller = index_source(
        &store,
        "src/app.cpp",
        "void run() {\n  compute(\"x\");\n}\n",
    );
    let owner = pending_call_owner(&store, caller, "compute");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![definition],
        "the parameter names do not separate one overload: {sweep:?}"
    );
}

#[test]
fn sweep_pairs_a_declaration_with_the_default_argument_the_definition_omits() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // A header may state a default the definition is not allowed to repeat;
    // the default is no part of the parameter, so both name one overload.
    index_source(
        &store,
        "include/api.hpp",
        "void compute(int retries = 3);\n",
    );
    let definition = index_source(&store, "src/impl.cpp", "void compute(int retries) {\n}\n");
    let caller = index_source(&store, "src/app.cpp", "void run() {\n  compute(1);\n}\n");
    let owner = pending_call_owner(&store, caller, "compute");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![definition],
        "the default argument names no second overload: {sweep:?}"
    );
}

#[test]
fn sweep_keeps_a_qualifier_parenthesis_out_of_the_parameter_list() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // Both signatures end in `noexcept(true)`, whose parentheses sit where a
    // parameter list could be. Reading them as the parameters would give the
    // `const char*` override and the `int` one the same evidence, and the
    // equal count would let the definition stand for the declaration.
    index_source(
        &store,
        "include/api.hpp",
        "void compute(const char*) noexcept(true);\n",
    );
    index_source(
        &store,
        "src/impl.cpp",
        "void compute(int value) noexcept(true) {\n}\n",
    );
    let caller = index_source(
        &store,
        "src/app.cpp",
        "void run() {\n  compute(\"x\");\n}\n",
    );
    let owner = pending_call_owner(&store, caller, "compute");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "a trailing qualifier does not make two overloads one symbol: {sweep:?}"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .iter()
            .any(|queued| queued.file_id == caller.get() && queued.reference.ref_name == "compute"),
        "the two overloads stay queued: {sweep:?}"
    );
}

#[test]
fn sweep_pairs_an_unnamed_declaration_with_the_definition_that_names_its_parameters() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // A header states types only and may leave a pointer unnamed; the
    // definition names every parameter, and may name them differently. Names
    // are no part of a parameter, so both spell one overload.
    index_source(
        &store,
        "include/api.hpp",
        "void compute(const char*, int);\n",
    );
    let definition = index_source(
        &store,
        "src/impl.cpp",
        "void compute(const char* path, int retries) {\n}\n",
    );
    let caller = index_source(
        &store,
        "src/app.cpp",
        "void run() {\n  compute(\"x\", 1);\n}\n",
    );
    let owner = pending_call_owner(&store, caller, "compute");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![definition],
        "the parameter names do not separate one overload: {sweep:?}"
    );
}

#[test]
fn sweep_keeps_an_unnamed_user_defined_parameter_distinct() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // `const Foo` and `const Bar` are two complete types with no parameter
    // name, not one type named twice: reading the type word as a name would
    // pair the overloads by an equal count and hand the call to the one
    // definition present.
    index_source(&store, "include/api.hpp", "void compute(const Foo);\n");
    index_source(&store, "src/impl.cpp", "void compute(const Bar) {\n}\n");
    let caller = index_source(
        &store,
        "src/app.cpp",
        "void run() {\n  compute(Foo{});\n}\n",
    );
    let owner = pending_call_owner(&store, caller, "compute");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "the two unnamed types name different overloads: {sweep:?}"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .iter()
            .any(|queued| queued.file_id == caller.get() && queued.reference.ref_name == "compute"),
        "the call stays queued for the declaration: {sweep:?}"
    );
}

#[test]
fn sweep_pairs_an_unnamed_typedef_parameter_with_the_definition_that_names_it() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // `Token` and `Token value` state one parameter type: only the definition
    // spells its name, so the declaration still gives way to the definition.
    index_source(&store, "include/api.hpp", "void consume(Token);\n");
    let implementation = index_source(&store, "src/impl.cpp", "void consume(Token value) {\n}\n");
    let caller = index_source(
        &store,
        "src/app.cpp",
        "void run() {\n    Token token;\n    consume(token);\n}\n",
    );
    let owner = pending_call_owner(&store, caller, "consume");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![implementation],
        "the declaration pairs with the definition: {sweep:?}"
    );
}

#[test]
fn sweep_binds_an_overload_by_the_scope_the_receiver_spells() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // Two overloads of one class spell one qualified name, so the receiver
    // alone cannot pick between them; the argument count can, because the
    // candidates all belong to the scope the receiver names.
    let header = index_source(
        &store,
        "include/api.hpp",
        concat!(
            "class Api {\n",
            "public:\n",
            "    void run(int value);\n",
            "    void run(int value, int extra);\n",
            "};\n",
        ),
    );
    let caller = index_source(&store, "src/app.cpp", "void drive() {\n  Api::run(1);\n}\n");
    let owner = pending_call_owner(&store, caller, "run");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![header],
        "the count separates the receiver's own overloads: {sweep:?}"
    );
}

#[test]
fn sweep_stops_before_writing_back_when_the_pass_is_cancelled() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let util = index_source(&store, "src/utils.ts", "export function helper() {\n}\n");
    let main = index_source(
        &store,
        "src/main.ts",
        "import { helper } from './utils';\n\nfunction run() {\n  helper();\n}\n",
    );
    let owner = pending_call_owner(&store, main, "helper");
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = resolve_pending(&store, None, Some(&cancelled))
        .expect_err("a cancelled pass must not drain the queue");
    assert_eq!(error.code(), EngineError::CANCELLED);
    assert_eq!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .len(),
        2,
        "the import and its call stay queued for a later pass"
    );
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "a cancelled sweep writes nothing back"
    );

    // The same sweep under a live token still resolves both references: the
    // boundary check must not change what an uncancelled pass does.
    let signal = CancellationToken::new();
    let sweep = resolve_pending(&store, None, Some(&signal)).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(call_target_files(&store, &owner), vec![util]);
}

#[test]
fn sweep_resolves_java_static_import_through_the_member_path() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let util = index_source(
        &store,
        "com/acme/Util.java",
        "package com.acme;\n\npublic class Util {\n  public static void work() {\n  }\n}\n",
    );
    index_source(
        &store,
        "com/acme/Helper.java",
        "package com.acme;\n\npublic class Helper {\n  public static void work() {\n  }\n}\n",
    );
    let app = index_source(
        &store,
        "com/acme/App.java",
        "package com.acme;\n\nimport static com.acme.Util.work;\n\nclass App {\n  void run() {\n    work();\n  }\n}\n",
    );
    let owner = pending_call_owner(&store, app, "work");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        import_target_files(&store, app),
        vec![util],
        "the specifier's member path picks Util over Helper's same-named `work`"
    );

    // The resolved import edge feeds this file's import scope on the next
    // pass, which pins the bare call that the shared name left ambiguous.
    let sweep = resolve_pending(&store, None, None).expect("second sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![util],
        "the imported member's module decides the bare call"
    );
}

#[test]
fn sweep_resolves_java_type_import_to_its_class() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let widget = index_source(
        &store,
        "com/acme/Widget.java",
        "package com.acme;\n\npublic class Widget {\n}\n",
    );
    let app = index_source(
        &store,
        "com/acme/App.java",
        "package com.acme;\n\nimport com.acme.Widget;\n\nclass App {\n  Widget make() {\n    return null;\n  }\n}\n",
    );
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        import_target_files(&store, app),
        vec![widget],
        "the package prefix is no obstruction to a type import"
    );
}

#[test]
fn sweep_resolves_java_nested_type_import() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let outer = index_source(
        &store,
        "com/acme/Outer.java",
        "package com.acme;\n\npublic class Outer {\n  public static class Inner {\n  }\n}\n",
    );
    let app = index_source(
        &store,
        "com/acme/App.java",
        "package com.acme;\n\nimport com.acme.Outer.Inner;\n\nclass App {\n  Inner make() {\n    return null;\n  }\n}\n",
    );
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        import_target_files(&store, app),
        vec![outer],
        "the specifier's declaring breadcrumb spells the nested class"
    );
}

#[test]
fn sweep_keeps_java_on_demand_import_pending() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(
        &store,
        "com/acme/Widget.java",
        "package com.acme;\n\npublic class Widget {\n}\n",
    );
    let app = index_source(
        &store,
        "com/acme/App.java",
        "package com.acme;\n\nimport com.acme.*;\n\nclass App {\n}\n",
    );
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert!(
        import_target_files(&store, app).is_empty(),
        "an on-demand import names no single target"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .iter()
            .any(|reference| reference.file_id == app.get()
                && reference.reference.ref_kind == GraphEdgeKind::Imports),
        "the on-demand import stays queued"
    );
}

#[test]
fn sweep_keeps_a_java_import_of_another_package_pending() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // The workspace's only `List` belongs to package `my`. The indexed name
    // carries no package, so the specifier's tail alone would match it and
    // pull an unrelated file into `app`'s import scope.
    index_source(
        &store,
        "my/List.java",
        "package my;\n\npublic class List {\n}\n",
    );
    let app = index_source(
        &store,
        "app/Use.java",
        "package app;\n\nimport java.util.List;\n\nclass Use {\n  List make() {\n    return null;\n  }\n}\n",
    );
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert!(
        import_target_files(&store, app).is_empty(),
        "another package's type is not the workspace's List"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .iter()
            .any(|reference| reference.file_id == app.get()
                && reference.reference.ref_kind == GraphEdgeKind::Imports),
        "the import stays queued until its package is confirmed"
    );
}

#[test]
fn sweep_resolves_a_java_import_below_its_source_root() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // The workspace root sits above the Java source root, so the package names
    // only a trailing run of the class's directory.
    let widget = index_source(
        &store,
        "src/main/java/com/acme/Widget.java",
        "package com.acme;\n\npublic class Widget {\n}\n",
    );
    let app = index_source(
        &store,
        "src/main/java/com/acme/App.java",
        "package com.acme;\n\nimport com.acme.Widget;\n\nclass App {\n  Widget make() {\n    return null;\n  }\n}\n",
    );
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        import_target_files(&store, app),
        vec![widget],
        "a source root above the workspace root still spells the package"
    );
}

#[test]
fn sweep_keeps_a_java_import_pending_when_the_directory_looks_like_the_package() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // The path ends in `java/util`, but the class declares
    // `example.java.util`: the directory spell is not package identity, and
    // `import java.util.List` must not bind an unrelated workspace class.
    index_source(
        &store,
        "src/main/java/example/java/util/List.java",
        "package example.java.util;\n\npublic class List {\n}\n",
    );
    let app = index_source(
        &store,
        "src/main/java/app/Use.java",
        "package app;\n\nimport java.util.List;\n\nclass Use {\n}\n",
    );
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert!(
        import_target_files(&store, app).is_empty(),
        "the declared package, not the directory tail, establishes the identity"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .iter()
            .any(|reference| reference.file_id == app.get()
                && reference.reference.ref_kind == GraphEdgeKind::Imports),
        "the import stays queued until its package is confirmed"
    );
}

/// Persisted targets of one file's resolved import edges. A relative
/// specifier binds to the module's file endpoint (`f{file_id}`), so the raw
/// target is the assertion, not an entity file lookup.
fn import_target_ids(store: &IndexStore, file: FileId) -> Vec<String> {
    store
        .read_snapshot(|view| {
            view.neighborhood(
                &format!("f{}", file.get()),
                Direction::Out,
                Some(&[GraphEdgeKind::Imports]),
                |rows| rows.map(|edge| edge.map(|edge| edge.target)).collect(),
            )
        })
        .expect("resolved import targets")
}

#[test]
fn incremental_added_module_requeues_import_preference() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let nested = index_source(&store, "src/lib/index.ts", "export function work() {\n}\n");
    let main = index_source(
        &store,
        "src/main.ts",
        "import { work } from './lib';\n\nexport function run() {\n  work();\n}\n",
    );
    let owner = pending_call_owner(&store, main, "work");
    // The first pass has no resolved rows to revisit; it only clears what it
    // accumulated while writing.
    assert_eq!(
        store.requeue_stale_resolutions().expect("requeue"),
        0,
        "a fresh graph holds no resolved references"
    );
    resolve_pending(&store, None, None).expect("first sweep");
    assert_eq!(
        import_target_ids(&store, main),
        vec![format!("f{}", nested.get())]
    );
    assert_eq!(call_target_files(&store, &owner), vec![nested]);

    // Creating the sibling module makes `./lib` prefer `src/lib.ts`. Neither
    // file that already resolved is rewritten, so only the pass-level requeue
    // can reach those rows.
    let sibling = index_source(&store, "src/lib.ts", "export function work() {\n}\n");
    let requeued = store.requeue_stale_resolutions().expect("requeue");
    assert!(
        requeued >= 2,
        "the import and its scoped call return to the queue: {requeued}"
    );
    resolve_pending(&store, None, None).expect("second sweep");
    assert_eq!(
        import_target_ids(&store, main),
        vec![format!("f{}", sibling.get())],
        "the shorter module wins once it exists"
    );
    assert_eq!(
        call_target_files(&store, &owner),
        vec![sibling],
        "the call follows the re-resolved import"
    );
}

#[test]
fn incremental_added_duplicate_name_requeues_unique_resolution() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let first = index_source(&store, "src/a.ts", "export function work() {\n}\n");
    let caller = index_source(
        &store,
        "src/b.ts",
        "export function run() {\n  work();\n}\n",
    );
    let owner = pending_call_owner(&store, caller, "work");
    store.requeue_stale_resolutions().expect("requeue");
    resolve_pending(&store, None, None).expect("first sweep");
    assert_eq!(call_target_files(&store, &owner), vec![first]);

    // A second definition of the same name breaks the former unique match
    // without touching any endpoint the first resolution stored.
    index_source(&store, "src/c.ts", "export function work() {\n}\n");
    let requeued = store.requeue_stale_resolutions().expect("requeue");
    assert!(
        requeued >= 1,
        "the unique call returns to the queue: {requeued}"
    );
    let sweep = resolve_pending(&store, None, None).expect("second sweep");
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "the call no longer binds one workspace-wide definition"
    );
    assert!(
        sweep.candidates_recorded >= 1,
        "the second definition is recorded as ambiguity: {sweep:?}"
    );
}

#[test]
fn incremental_requeue_revives_failed_import() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let app = index_source(
        &store,
        "src/app.ts",
        "import react from 'react';\n\nexport function mount() {\n}\n",
    );
    store.requeue_stale_resolutions().expect("requeue");
    let sweep = resolve_pending(&store, None, None).expect("first sweep");
    assert_eq!(
        sweep.failed, 1,
        "the bare package import terminates: {sweep:?}"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .iter()
            .all(|reference| reference.reference.ref_kind != GraphEdgeKind::Imports),
        "a failed reference leaves the queue"
    );

    // A pass that changes the module path set requeues failed rows as well:
    // "no workspace module" was only true at the time it was recorded.
    index_source(&store, "src/extra.ts", "export function extra() {\n}\n");
    let requeued = store.requeue_stale_resolutions().expect("requeue");
    assert!(
        requeued >= 1,
        "the failed import returns to the queue: {requeued}"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .iter()
            .any(|reference| reference.file_id == app.get()
                && reference.reference.ref_kind == GraphEdgeKind::Imports),
        "the terminated import is pending again"
    );
}

#[test]
fn sweep_keeps_an_untyped_receiver_call_pending_when_the_member_name_is_unique() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let caller = index_source(
        &store,
        "caller.py",
        "def probe(expr):\n    return expr.match(1)\n",
    );
    index_source(
        &store,
        "unrelated.py",
        concat!(
            "class Other:\n",
            "    def outer(self):\n",
            "        def match(arg):\n",
            "            return arg\n",
            "        return match(0)\n",
        ),
    );

    let receiver_owner = pending_receiver_call_owner(&store, caller, "expr");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    // `match` is the only definition of that name in the workspace, but the
    // sweep cannot type `expr`: workspace uniqueness answers a bare name, so
    // the member call must stay pending instead of binding a guess. The
    // same-file bare call in `unrelated.py` bound during partitioning and
    // never reached the queue.
    assert_eq!(
        sweep.resolved, 0,
        "the untyped receiver call must not bind: {sweep:?}"
    );
    assert!(
        call_target_files(&store, &receiver_owner).is_empty(),
        "an untyped receiver call must not bind"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .iter()
            .any(|queued| queued.file_id == caller.get()
                && queued.reference.ref_name == "match"
                && queued.reference.receiver_name.as_deref() == Some("expr")),
        "the untyped receiver call stays queued"
    );
}

#[test]
fn sweep_binds_a_bare_call_to_its_import_over_a_same_named_member() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let json_module = index_source(
        &store,
        "pkg/json/__init__.py",
        "def loads(s, **kwargs):\n    return s\n",
    );
    let tag = index_source(
        &store,
        "pkg/json/tag.py",
        concat!(
            "from ..json import loads\n\n\n",
            "class TaggedJSONSerializer:\n",
            "    def loads(self, value):\n",
            "        return loads(value)\n",
        ),
    );

    let owner = pending_call_owner(&store, tag, "loads");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    // `loads` names both the imported module function and the enclosing
    // method. The bare call spells no receiver, so the same-file method is
    // not a shadowing definition and the import decides the target.
    assert_eq!(
        call_target_files(&store, &owner),
        vec![json_module],
        "the bare call binds the imported definition: {sweep:?}"
    );
}

#[test]
fn sweep_keeps_an_untyped_receiver_call_pending_when_several_definitions_exist() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let caller = index_source(
        &store,
        "caller.py",
        "def probe(expr):\n    return expr.match(1)\n",
    );
    index_source(
        &store,
        "unrelated.py",
        concat!(
            "class Other:\n",
            "    def outer(self):\n",
            "        def match(arg):\n",
            "            return arg\n",
            "        return match(0)\n",
        ),
    );
    // A second definition leaves the name ambiguous, so the single-hit guard
    // no longer covers the call and the fallbacks are asked to answer a
    // member name without any receiver evidence.
    index_source(&store, "extra.py", "def match(a, b):\n    return a\n");

    let receiver_owner = pending_receiver_call_owner(&store, caller, "expr");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(
        sweep.arity_bound, 0,
        "an argument count must not decide across scopes: {sweep:?}"
    );
    assert_eq!(
        sweep.resolved, 0,
        "the untyped receiver call must not bind: {sweep:?}"
    );
    assert!(
        call_target_files(&store, &receiver_owner).is_empty(),
        "an untyped receiver call must not bind"
    );
    assert!(
        store
            .list_pending_refs(10, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .iter()
            .any(|queued| queued.file_id == caller.get()
                && queued.reference.ref_name == "match"
                && queued.reference.receiver_name.as_deref() == Some("expr")),
        "the untyped receiver call stays queued"
    );
}

#[test]
fn sweep_binds_a_call_to_the_enclosing_binding_that_shadows_the_import() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let module = index_source(&store, "util.py", "def work(x):\n    return x\n");
    let caller = index_source(
        &store,
        "caller.py",
        concat!(
            "from util import work\n\n\n",
            "def outer():\n",
            "    def work(x):\n",
            "        return 2\n\n",
            "    def inner():\n",
            "        return work(0)\n\n",
            "    return inner()\n",
        ),
    );

    let owner = pending_call_owner(&store, caller, "work");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    // `outer::work` is a lexical binding of the enclosing function, not a
    // member reached through a receiver: the bare call inside `inner` reads
    // it, so the shadowed name is settled among this file's own candidates.
    assert_eq!(
        call_target_files(&store, &owner),
        vec![caller],
        "the enclosing binding wins over the import: {sweep:?}"
    );
    assert_eq!(
        sweep.import_bound, 0,
        "no import decision is taken: {sweep:?}"
    );
    assert_eq!(
        import_target_ids(&store, caller),
        vec![format!("f{}", module.get())],
        "the import itself still names the module: {sweep:?}"
    );
}

#[test]
fn sweep_keeps_a_bare_call_pending_when_the_imported_module_is_gone() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // What the import used to name now lives in another module, so the
    // statement names nothing and only the moved definition spells the name.
    index_source(&store, "moved.py", "def first():\n    return 1\n");
    let caller = index_source(
        &store,
        "caller.py",
        "from targets import first\n\n\ndef caller():\n    return first()\n",
    );

    let owner = pending_call_owner(&store, caller, "first");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "a stale import does not borrow the workspace's unique name: {sweep:?}"
    );
    assert_eq!(
        sweep.import_bound, 0,
        "no import decision is taken: {sweep:?}"
    );
}

#[test]
fn sweep_binds_an_imported_name_whose_module_root_the_paths_do_not_know() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    // `helpers` sits under a package root no import path rule knows, so the
    // name index is the only rule that can place it. The statement is live,
    // which is what tells it apart from the stale one above.
    let module = index_source(&store, "lib/helpers.py", "def value():\n    return 42\n");
    let caller = index_source(
        &store,
        "main.py",
        "from helpers import value\n\n\ndef main():\n    return value()\n",
    );

    let owner = pending_call_owner(&store, caller, "value");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![module],
        "a live import still binds through uniqueness: {sweep:?}"
    );
}

#[test]
fn sweep_keeps_an_argument_count_from_handing_a_shadowed_call_to_the_import() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let module = index_source(&store, "util.py", "def work(x):\n    return x\n");
    let caller = index_source(
        &store,
        "caller.py",
        concat!(
            "from util import work\n\n\n",
            "def outer():\n",
            "    def work(x, y=0):\n",
            "        return 2\n\n",
            "    def inner():\n",
            "        return work(0)\n\n",
            "    return inner()\n",
        ),
    );

    let owner = pending_call_owner(&store, caller, "work");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    // The call passes one argument while the enclosing binding declares two:
    // a count that describes the imported function must not reach past this
    // file's own binding to bind it.
    assert_eq!(
        call_target_files(&store, &owner),
        vec![caller],
        "the count does not move the call to the import: {sweep:?}"
    );
    assert_eq!(
        sweep.arity_bound, 0,
        "the count is no evidence across scopes: {sweep:?}"
    );
    assert_eq!(
        import_target_ids(&store, caller),
        vec![format!("f{}", module.get())],
        "the import itself still names the module: {sweep:?}"
    );
}

#[test]
fn sweep_does_not_hand_a_sibling_scope_to_the_nested_binding() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let module = index_source(&store, "util.py", "def work(x):\n    return x\n");
    let caller = index_source(
        &store,
        "caller.py",
        concat!(
            "from util import work\n\n\n",
            "def unrelated():\n",
            "    def work(x, y=0):\n",
            "        return 2\n",
            "    return work(0)\n\n\n",
            "def run():\n",
            "    return work(0)\n",
        ),
    );

    // The nested call inside `unrelated` binds during partitioning, where the
    // enclosing scope is still known; only `run`'s call is left to the sweep.
    let calls = pending_call_owners(&store, caller, "work");
    assert_eq!(
        calls.len(),
        1,
        "only the sibling call stays queued: {calls:?}"
    );
    let sibling = &calls[0].1;
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    // `unrelated`'s nested definition is a local of `unrelated`; `run` never
    // sees it, so its own call reads the imported name.
    assert_eq!(
        call_target_files(&store, sibling),
        vec![module],
        "a sibling scope does not shadow the import: {sweep:?}"
    );
    assert_eq!(
        sweep.import_bound, 1,
        "the import decides the call: {sweep:?}"
    );
}

#[test]
fn sweep_keeps_a_call_pending_when_the_only_candidate_is_out_of_scope() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let caller = index_source(
        &store,
        "caller.py",
        concat!(
            "def unrelated():\n",
            "    def work(x, y=0):\n",
            "        return 2\n",
            "    return work(0)\n\n\n",
            "def run():\n",
            "    return work(0)\n",
        ),
    );

    let calls = pending_call_owners(&store, caller, "work");
    assert_eq!(
        calls.len(),
        1,
        "only the sibling call stays queued: {calls:?}"
    );
    let sibling = &calls[0].1;
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    // Nothing in the workspace is named `work` outside `unrelated`, and `run`
    // cannot see that local: the call waits instead of taking the sole hit.
    assert!(
        call_target_files(&store, sibling).is_empty(),
        "an out-of-scope candidate is no binding: {sweep:?}"
    );
    assert_eq!(
        sweep.arity_bound, 0,
        "the count decides nothing either: {sweep:?}"
    );
    assert!(
        store
            .list_pending_refs(100, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .iter()
            .any(|queued| queued.file_id == caller.get()
                && queued.reference.ref_name == "work"
                && queued.reference.receiver_name.is_none()),
        "the call stays queued"
    );
}

#[test]
fn sweep_keeps_a_shadowed_call_pending_when_the_file_binds_the_name_twice() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(&store, "util.py", "def work(x):\n    return x\n");
    let caller = index_source(
        &store,
        "caller.py",
        concat!(
            "from util import work\n\n\n",
            "def work(x):\n",
            "    return 1\n\n\n",
            "def work(x, y):\n",
            "    return 2\n\n\n",
            "def run():\n",
            "    return work(0)\n",
        ),
    );

    let owner = pending_call_owner(&store, caller, "work");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    // Two bindings of the name in this file leave it ambiguous; the import's
    // namespace and the call's argument count answer other scopes.
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "no single lexical binding answers the call: {sweep:?}"
    );
    assert_eq!(
        sweep.import_bound + sweep.arity_bound,
        0,
        "no other rule decides a shadowed name: {sweep:?}"
    );
    assert!(
        sweep.candidates_recorded >= 1,
        "the lexical candidates are recorded: {sweep:?}"
    );
}

#[test]
fn sweep_prefers_a_python_package_over_a_same_named_module_file() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(&store, "pkg.py", "def work(x):\n    return x\n");
    let package = index_source(&store, "pkg/__init__.py", "def work(x):\n    return x\n");
    let caller = index_source(
        &store,
        "main.py",
        "from pkg import work\n\n\ndef run():\n    return work(1)\n",
    );

    let owner = pending_call_owner(&store, caller, "work");
    let sweep = resolve_pending(&store, None, None).expect("sweep");
    // Python checks the directory package's `__init__` before a same-named
    // module file, so the import and the call behind it both name `pkg`.
    assert_eq!(
        import_target_ids(&store, caller),
        vec![format!("f{}", package.get())],
        "the package entry wins over `pkg.py`: {sweep:?}"
    );
    assert_eq!(
        call_target_files(&store, &owner),
        vec![package],
        "the call follows the import into the package: {sweep:?}"
    );
}

#[test]
fn stale_evidence_requeues_after_a_pass_stops_before_its_sweep() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let nested = index_source(&store, "src/lib/index.ts", "export function work() {\n}\n");
    let main = index_source(
        &store,
        "src/main.ts",
        "import { work } from './lib';\n\nexport function run() {\n  work();\n}\n",
    );
    let owner = pending_call_owner(&store, main, "work");
    store.requeue_stale_resolutions().expect("requeue");
    resolve_pending(&store, None, None).expect("first sweep");
    assert_eq!(
        import_target_ids(&store, main),
        vec![format!("f{}", nested.get())]
    );

    // A pass publishes the sibling module and then fails or is cancelled
    // before its sweep. The earlier import and call keep their stale target,
    // and the file stays indexed, so no later pass rewrites it: only the
    // evidence recorded with that write can repair them.
    let sibling = index_source(&store, "src/lib.ts", "export function work() {\n}\n");
    store.close().expect("close");
    drop(store);

    // A fresh process opens the same index, as the next pass would.
    let store = open(home.path());
    let requeued = store
        .requeue_stale_resolutions()
        .expect("requeue after reopen");
    assert!(
        requeued >= 2,
        "the import and its scoped call return to the queue: {requeued}"
    );
    resolve_pending(&store, None, None).expect("second sweep");
    assert_eq!(
        import_target_ids(&store, main),
        vec![format!("f{}", sibling.get())],
        "the shorter module wins once it exists"
    );
    assert_eq!(call_target_files(&store, &owner), vec![sibling]);
}

#[test]
fn sweep_rebinds_an_import_after_a_failed_file_becomes_indexed() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let nested = index_source(&store, "lib/index.ts", "export function work() {\n}\n");
    let main = index_source(
        &store,
        "main.ts",
        "import { work } from './lib';\n\nexport function run() {\n  work();\n}\n",
    );
    let owner = pending_call_owner(&store, main, "work");
    let sweep = resolve_pending(&store, None, None).expect("first sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        import_target_ids(&store, main),
        vec![format!("f{}", nested.get())],
        "the directory entry is the only `./lib` module so far"
    );

    // The pass that discovers `lib.ts` cannot embed it: the record is stored as
    // `Failed`, which keeps the path out of the snapshot's path lookup while the
    // record itself already exists. Its requeue and sweep change nothing — the
    // specifier still names the directory entry.
    fail_source(&store, "lib.ts");
    store
        .requeue_stale_resolutions()
        .expect("requeue after the failure");
    resolve_pending(&store, None, None).expect("pass over the failed file");
    assert_eq!(
        import_target_ids(&store, main),
        vec![format!("f{}", nested.get())],
        "a failed file is no module path"
    );

    // Indexing it on a later pass enters the path set. `./lib` now names
    // `lib.ts` before `lib/index.ts`, so the import — and the call that bound
    // through its scope — must be resolved again instead of keeping the old
    // endpoints.
    let flat = index_source(&store, "lib.ts", "export function work() {\n}\n");
    let requeued = store
        .requeue_stale_resolutions()
        .expect("requeue after it is indexed");
    assert!(
        requeued >= 2,
        "the import and its scoped call return to the queue: {requeued}"
    );
    let sweep = resolve_pending(&store, None, None).expect("second sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        import_target_ids(&store, main),
        vec![format!("f{}", flat.get())],
        "the newly indexed sibling wins the specifier"
    );
    assert_eq!(
        call_target_files(&store, &owner),
        vec![flat],
        "the call follows the import's new target"
    );
}

#[test]
fn sweep_rebinds_a_member_call_after_its_intermediate_base_changes() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let base_a = index_source(
        &store,
        "a.py",
        "class A:\n    def save(self):\n        pass\n",
    );
    let base_b = index_source(
        &store,
        "b.py",
        "class B:\n    def save(self):\n        pass\n",
    );
    index_source(
        &store,
        "mid.py",
        "from a import A\n\n\nclass Mid(A):\n    pass\n",
    );
    let child = index_source(
        &store,
        "child.py",
        "from mid import Mid\n\n\nclass Child(Mid):\n    def run(self):\n        self.save()\n",
    );
    let owner = pending_receiver_call_owner(&store, child, "self");
    // Imports and inheritance clauses need their own passes before the call
    // can walk the chain.
    for _ in 0..3 {
        store.requeue_stale_resolutions().expect("requeue");
        resolve_pending(&store, None, None).expect("sweep");
    }
    assert_eq!(
        call_target_files(&store, &owner),
        vec![base_a],
        "the chain reaches A.save"
    );

    // Only the intermediate class moves to another base: neither `save` nor
    // `self` is written anywhere, and neither the call nor its obsolete target
    // belongs to the rewritten file, so only inheritance evidence can return
    // it to the queue.
    index_source(
        &store,
        "mid.py",
        "from b import B\n\n\nclass Mid(B):\n    pass\n",
    );
    let requeued = store
        .requeue_stale_resolutions()
        .expect("requeue after the base swap");
    assert!(
        requeued >= 1,
        "the member call returns to the queue: {requeued}"
    );
    for _ in 0..2 {
        resolve_pending(&store, None, None).expect("sweep after the base swap");
    }
    assert_eq!(
        call_target_files(&store, &owner),
        vec![base_b],
        "the call follows the replaced base"
    );
}

#[test]
fn sweep_keeps_a_python_member_pending_when_two_bases_declare_it() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(
        &store,
        "grand.py",
        "class Grand:\n    def save(self):\n        pass\n",
    );
    index_source(
        &store,
        "a.py",
        "from grand import Grand\n\n\nclass A(Grand):\n    pass\n",
    );
    index_source(
        &store,
        "b.py",
        "class B:\n    def save(self):\n        pass\n",
    );
    let child = index_source(
        &store,
        "child.py",
        "from a import A\nfrom b import B\n\n\nclass Child(A, B):\n    def run(self):\n        self.save()\n",
    );
    let owner = pending_receiver_call_owner(&store, child, "self");
    // Python linearizes the bases: `Child, A, Grand, B` reaches `Grand.save`
    // before `B.save`, while the walk offers `Child, A, B, Grand`. Both bases
    // declare the member, so the winner depends on that order and the call
    // stays pending rather than binding the base the walk reaches first.
    for _ in 0..3 {
        store.requeue_stale_resolutions().expect("requeue");
        resolve_pending(&store, None, None).expect("sweep");
    }
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "a branched hierarchy without its lookup order binds nothing"
    );
}

#[test]
fn sweep_binds_a_python_member_only_one_base_declares() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let base = index_source(
        &store,
        "b.py",
        "class B:\n    def save(self):\n        pass\n",
    );
    index_source(&store, "c.py", "class C:\n    pass\n");
    let child = index_source(
        &store,
        "child.py",
        "from b import B\nfrom c import C\n\n\nclass Child(B, C):\n    def run(self):\n        self.save()\n",
    );
    let owner = pending_receiver_call_owner(&store, child, "self");
    // Only one base declares `save`, so every linearization reaches it and the
    // walk may still bind without knowing the order.
    for _ in 0..3 {
        store.requeue_stale_resolutions().expect("requeue");
        resolve_pending(&store, None, None).expect("sweep");
    }
    assert_eq!(
        call_target_files(&store, &owner),
        vec![base],
        "the one declaring base wins without an ordering decision"
    );
}

#[test]
fn sweep_rebinds_a_hierarchy_call_after_the_base_import_moves() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    let left = index_source(
        &store,
        "left.hpp",
        "namespace left {\nstruct Base {\n    void work() {}\n};\n}\n",
    );
    let right = index_source(
        &store,
        "right.hpp",
        "namespace right {\nstruct Base {\n    void work() {}\n};\n}\n",
    );
    index_source(
        &store,
        "mid.hpp",
        "#include \"./left.hpp\"\nusing left::Base;\nstruct Mid : Base {};\n",
    );
    let caller = index_source(
        &store,
        "caller.cpp",
        "#include \"./mid.hpp\"\nvoid run(Mid &m) {\n    m.work();\n}\n",
    );
    let owner = pending_receiver_call_owner(&store, caller, "m");
    for _ in 0..3 {
        store.requeue_stale_resolutions().expect("requeue");
        resolve_pending(&store, None, None).expect("sweep");
    }
    assert_eq!(
        call_target_files(&store, &owner),
        vec![left],
        "the first pass reaches left::Base::work"
    );

    // Only the include and the using declaration move: the clause still spells
    // `(extends, Mid, Base)`, and neither the call nor its obsolete target
    // belongs to the rewritten file.
    index_source(
        &store,
        "mid.hpp",
        "#include \"./right.hpp\"\nusing right::Base;\nstruct Mid : Base {};\n",
    );
    let requeued = store
        .requeue_stale_resolutions()
        .expect("requeue after the import move");
    assert!(
        requeued >= 1,
        "the moved import returns the member call: {requeued}"
    );
    for _ in 0..2 {
        resolve_pending(&store, None, None).expect("sweep after the import move");
    }
    assert_eq!(
        call_target_files(&store, &owner),
        vec![right],
        "the call follows the rebound base"
    );
}

#[test]
fn sweep_suppresses_a_bare_call_the_unit_defines_as_a_macro() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(
        &store,
        "marker.h",
        "#define TRACE_POINT(value) ((void)(value))\n",
    );
    index_source(&store, "decoy.c", "void TRACE_POINT(int value) {\n}\n");
    // The header is not in the caller's directory, so only the include root
    // answers it: the replay has to search the same way an import does.
    let caller = index_source(
        &store,
        "src/app.c",
        "#include \"marker.h\"\nvoid exercise(void) {\n  TRACE_POINT(1);\n}\n",
    );
    let owner = pending_call_owner(&store, caller, "TRACE_POINT");

    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "the name is a macro at this line, so the site reaches nothing"
    );
    assert_eq!(
        store
            .list_pending_refs(100, 0, &store.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .len(),
        1,
        "the expanded site stays out of the graph instead of binding the decoy"
    );
}

#[test]
fn sweep_reads_macro_state_through_nested_includes_and_undef() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(
        &store,
        "inner.h",
        "#define TRACE_POINT(value) ((void)(value))\n",
    );
    index_source(&store, "outer.h", "#include \"inner.h\"\n");
    let decoy = index_source(&store, "decoy.c", "void TRACE_POINT(int value) {\n}\n");
    // Both calls share a file and a name; only their lines tell them apart, so
    // the timeline has to place the header's define and the later `#undef`.
    let caller = index_source(
        &store,
        "app.c",
        concat!(
            "#include \"outer.h\"\n",
            "void before_undef(void) {\n  TRACE_POINT(1);\n}\n",
            "#undef TRACE_POINT\n",
            "void after_undef(void) {\n  TRACE_POINT(1);\n}\n",
        ),
    );
    let calls = pending_call_owners(&store, caller, "TRACE_POINT");
    assert_eq!(calls.len(), 2, "two call sites queue: {calls:?}");

    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert!(
        call_target_files(&store, &calls[0].1).is_empty(),
        "the include brought the macro in, so the first site reaches nothing"
    );
    assert_eq!(
        call_target_files(&store, &calls[1].1),
        vec![decoy],
        "`#undef` ends the macro, so the later site is a real call"
    );
}

#[test]
fn sweep_keeps_an_unsettled_conditional_from_defining_a_macro() {
    let home = tempfile::tempdir().expect("workspace");
    let store = open(home.path());
    index_source(
        &store,
        "config.h",
        "#if FREE_THREADED == 0\n#undef FREE_THREADED\n#endif\n",
    );
    let definition = index_source(
        &store,
        "impl.c",
        "int world_stopped(void) {\n  return 0;\n}\n",
    );
    // The flag is never spelled, so the build may define it either way: both
    // branches stay live and the `#define` in them is only possibly reached.
    let caller = index_source(
        &store,
        "app.c",
        concat!(
            "#include \"config.h\"\n",
            "#ifdef FREE_THREADED\n",
            "#else\n",
            "#define world_stopped() 1\n",
            "#endif\n",
            "int check(void) { return world_stopped(); }\n",
        ),
    );
    let owner = pending_call_owner(&store, caller, "world_stopped");

    let sweep = resolve_pending(&store, None, None).expect("sweep");
    assert_eq!(sweep.failed, 0, "nothing terminates: {sweep:?}");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![definition],
        "a macro that is only possibly defined cannot suppress the call"
    );
}

#[test]
fn csharp_global_qualifiers_wait_for_hidden_parent_types() {
    let home = tempfile::tempdir().expect("workspace");
    for project in ["App", "Lib"] {
        std::fs::create_dir(home.path().join(project)).expect("project directory");
    }
    std::fs::write(home.path().join("App/App.csproj"), r#"<Project><ItemGroup><ProjectReference Include="../Lib/Lib.csproj"/></ItemGroup></Project>"#).expect("project reference");
    std::fs::write(home.path().join("Lib/Lib.csproj"), "<Project/>").expect("library project");
    let store = open(&home.path().join("index"));
    index_source(
        &store,
        "App/Base.cs",
        "class Base { public class Worker { public static void Run(){} } }",
    );
    let local = index_source(&store, "App/Local.cs", "class F : Base {}");
    let library = index_source(
        &store,
        "Lib/Types.cs",
        "class F { public class Worker { public static void Run(){} } }",
    );
    let caller = index_source(
        &store,
        "App/Caller.cs",
        "using W = global::F.Worker; class Caller { void Call(){ global::F.Worker.Run(); W.Run(); } }",
    );
    let owner = pending_call_owner(&store, caller, "Run");
    for status in [
        FileIndexStatus::NotIndexed,
        FileIndexStatus::Deleting,
        FileIndexStatus::Failed {
            error: "fixture".into(),
        },
    ] {
        store
            .set_test_file_status(local, status)
            .expect("hide parent namesake");
        assert!(
            store
                .resolution_snapshot(None)
                .expect("snapshot")
                .lookup_candidates("F")
                .is_none()
        );
        resolve_pending(&store, Some(home.path()), None).expect("hidden parent sweep");
        assert!(
            call_target_files(&store, &owner).is_empty(),
            "a visible tail cannot bypass a hidden parent name"
        );
    }
    store.delete_file(local).expect("remove hidden declaration");
    store.requeue_stale_resolutions().expect("requeue");
    resolve_pending(&store, Some(home.path()), None).expect("recovered sweep");
    assert_eq!(call_target_files(&store, &owner), vec![library, library]);
}

#[test]
fn needs_resolution_sweep_skips_completed_sweeps_and_recovers_after_cancel_or_csproj_change() {
    use super::graph_resolver::needs_resolution_sweep;

    let home = tempfile::tempdir().expect("workspace");
    for project in ["App", "Lib"] {
        std::fs::create_dir(home.path().join(project)).expect("project directory");
    }
    let app_csproj = home.path().join("App/App.csproj");
    std::fs::write(&app_csproj, "<Project/>").expect("app project");
    std::fs::write(home.path().join("Lib/Lib.csproj"), "<Project/>").expect("lib project");
    let store = open(&home.path().join("index"));
    index_source(
        &store,
        "Lib/Worker.cs",
        "class Worker { public static void Run() {} }",
    );
    let caller = index_source(
        &store,
        "App/Caller.cs",
        "class Caller { void Go() { Worker.Run(); } }",
    );
    let owner = pending_call_owner(&store, caller, "Run");
    store.clear_stale_resolutions().expect("clear build stale");

    assert!(
        needs_resolution_sweep(&store, Some(home.path()), None).expect("initial check"),
        "fresh index requires an initial resolution sweep"
    );

    // A cancelled sweep must not mark completion so the next 0-change pass finishes it.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error =
        resolve_pending(&store, Some(home.path()), Some(&cancelled)).expect_err("cancelled sweep");
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
    assert!(
        needs_resolution_sweep(&store, Some(home.path()), None).expect("post-cancel check"),
        "cancelled sweep must leave sweep pending"
    );

    // A completed sweep clears the requirement when nothing changes on disk.
    resolve_pending(&store, Some(home.path()), None).expect("complete sweep");
    assert!(
        !needs_resolution_sweep(&store, Some(home.path()), None).expect("post-sweep check"),
        "unchanged workspace skips redundant sweeps"
    );
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "without ProjectReference, cross-project call stays unresolved"
    );

    // Updating .csproj out of band (with 0 source edits) must trigger a new sweep.
    std::fs::write(
        &app_csproj,
        r#"<Project><ItemGroup><ProjectReference Include="../Lib/Lib.csproj"/></ItemGroup></Project>"#,
    )
    .expect("add project reference");
    assert!(
        needs_resolution_sweep(&store, Some(home.path()), None).expect("csproj change check"),
        "out-of-band .csproj edit must request a sweep"
    );
    resolve_pending(&store, Some(home.path()), None).expect("csproj recovery sweep");
    assert!(
        !needs_resolution_sweep(&store, Some(home.path()), None).expect("settled after csproj"),
        "settled again after updating project fingerprint"
    );
    assert_eq!(call_target_files(&store, &owner).len(), 1);
}

#[test]
fn single_sweep_converges_java_static_import_and_same_page_ts_inheritance() {
    use super::graph_resolver::needs_resolution_sweep;

    // 1. Java static import must disambiguate the bare call in a single sweep.
    let java_home = tempfile::tempdir().expect("java workspace");
    let java_store = open(java_home.path());
    let util = index_source(
        &java_store,
        "com/acme/Util.java",
        "package com.acme;\n\npublic class Util {\n  public static void work() {}\n}\n",
    );
    index_source(
        &java_store,
        "com/acme/Helper.java",
        "package com.acme;\n\npublic class Helper {\n  public static void work() {}\n}\n",
    );
    let app = index_source(
        &java_store,
        "com/acme/App.java",
        "package com.acme;\n\nimport static com.acme.Util.work;\n\nclass App {\n  void run() {\n    work();\n  }\n}\n",
    );
    let java_owner = pending_call_owner(&java_store, app, "work");
    resolve_pending(&java_store, None, None).expect("single java sweep");
    assert_eq!(
        call_target_files(&java_store, &java_owner),
        vec![util],
        "Java static import call must converge in one sweep before sweep_complete is set"
    );
    assert!(!needs_resolution_sweep(&java_store, None, None).expect("java settled"));

    // 2. TypeScript import + extends + super call on the SAME page (0 padding) must converge in one sweep.
    let ts_home = tempfile::tempdir().expect("ts workspace");
    let ts_store = open(ts_home.path());
    let base = index_source(&ts_store, "base.ts", "export class Part { layout() {} }\n");
    index_source(&ts_store, "other.ts", "export class Part {}\n");
    let child = index_source(
        &ts_store,
        "child.ts",
        "import { Part } from './base';\nexport class Child extends Part {\n  run() { super.layout(); }\n}\n",
    );
    let ts_owner = pending_call_owner(&ts_store, child, "layout");
    resolve_pending(&ts_store, None, None).expect("single ts sweep");
    assert_eq!(
        call_target_files(&ts_store, &ts_owner),
        vec![base],
        "same-page TS inheritance must converge in one sweep without declaration padding"
    );
    assert!(!needs_resolution_sweep(&ts_store, None, None).expect("ts settled"));
}

#[test]
fn single_sweep_converges_multilevel_inheritance_in_python_and_cpp() {
    // Python multi-level cross-file inheritance in one sweep.
    let py_home = tempfile::tempdir().expect("py workspace");
    let py_store = open(py_home.path());
    let py_base = index_source(
        &py_store,
        "base.py",
        "class Base:\n    def render(self):\n        pass\n",
    );
    index_source(
        &py_store,
        "mid.py",
        "from base import Base\n\nclass Mid(Base):\n    pass\n",
    );
    let py_child = index_source(
        &py_store,
        "child.py",
        "from mid import Mid\n\nclass Child(Mid):\n    def run(self):\n        self.render()\n",
    );
    let py_owner = pending_call_owner(&py_store, py_child, "render");
    resolve_pending(&py_store, None, None).expect("single py sweep");
    assert_eq!(call_target_files(&py_store, &py_owner), vec![py_base]);

    // C++ multi-level cross-file inheritance in one sweep.
    let cpp_home = tempfile::tempdir().expect("cpp workspace");
    let cpp_store = open(cpp_home.path());
    let cpp_base = index_source(
        &cpp_store,
        "base.hpp",
        "class Base { public: void render() {} };\n",
    );
    index_source(
        &cpp_store,
        "mid.hpp",
        "#include \"base.hpp\"\nclass Mid : public Base {};\n",
    );
    let cpp_child = index_source(
        &cpp_store,
        "child.cpp",
        "#include \"mid.hpp\"\nclass Child : public Mid { void run() { this->render(); } };\n",
    );
    let cpp_owner = pending_call_owner(&cpp_store, cpp_child, "render");
    resolve_pending(&cpp_store, None, None).expect("single cpp sweep");
    assert_eq!(call_target_files(&cpp_store, &cpp_owner), vec![cpp_base]);
}

#[test]
fn csharp_layout_change_recovers_after_mid_sweep_cancellation_with_zero_requeue() {
    use super::graph_resolver::needs_resolution_sweep;

    let home = tempfile::tempdir().expect("workspace");
    for project in ["App", "Lib"] {
        std::fs::create_dir(home.path().join(project)).expect("project directory");
    }
    let app_csproj = home.path().join("App/App.csproj");
    std::fs::write(&app_csproj, "<Project/>").expect("app project");
    std::fs::write(home.path().join("Lib/Lib.csproj"), "<Project/>").expect("lib project");
    let store = open(&home.path().join("index"));
    let lib = index_source(
        &store,
        "Lib/Worker.cs",
        "class Worker { public static void Run() {} }",
    );
    let caller = index_source(
        &store,
        "App/Caller.cs",
        "class Caller { void Go() { Worker.Run(); } }",
    );
    let owner = pending_call_owner(&store, caller, "Run");
    store.clear_stale_resolutions().expect("clear stale");

    // Complete first sweep while Worker.Run() stays pending (`sweep_complete` set).
    resolve_pending(&store, Some(home.path()), None).expect("initial sweep");
    assert!(!needs_resolution_sweep(&store, Some(home.path()), None).expect("settled"));
    assert!(call_target_files(&store, &owner).is_empty());

    // Add ProjectReference out of band and simulate committing the updated
    // project fingerprint right before cancellation (requeued == 0 because all
    // C# refs are still pending).
    std::fs::write(
        &app_csproj,
        r#"<Project><ItemGroup><ProjectReference Include="../Lib/Lib.csproj"/></ItemGroup></Project>"#,
    )
    .expect("add project reference");
    let updated_fp = serde_json::json!({
        "App": {"project": "single:App/App.csproj", "references": ["Lib/Lib.csproj"]},
        "Lib": {"project": "single:Lib/Lib.csproj", "references": []}
    })
    .to_string();
    let requeued = store
        .update_language_layout_state("csharp", "csharp_projects", &updated_fp, true)
        .expect("atomic layout update");
    assert_eq!(requeued, 0);

    // Next 0-change pass MUST still require a sweep despite matching fingerprint.
    assert!(
        needs_resolution_sweep(&store, Some(home.path()), None).expect("post-cancel check"),
        "cancelled C# layout sweep must recover even when requeued == 0"
    );
    resolve_pending(&store, Some(home.path()), None).expect("recovery sweep");
    assert_eq!(call_target_files(&store, &owner), vec![lib]);
    assert!(!needs_resolution_sweep(&store, Some(home.path()), None).expect("settled"));
}

#[test]
fn needs_resolution_sweep_detects_out_of_band_ts_go_and_rust_config_changes() {
    use super::graph_resolver::needs_resolution_sweep;

    // 1. TypeScript inherited tsconfig (`../configs/base.json`) edited out of band.
    let ts_root = tempfile::tempdir().expect("ts root");
    std::fs::create_dir_all(ts_root.path().join("app/src")).expect("app/src");
    std::fs::create_dir_all(ts_root.path().join("configs")).expect("configs");
    std::fs::write(
        ts_root.path().join("app/tsconfig.json"),
        r#"{"extends":"../configs/base.json"}"#,
    )
    .expect("tsconfig");
    let ts_base = ts_root.path().join("configs/base.json");
    std::fs::write(&ts_base, r#"{"compilerOptions":{}}"#).expect("broken base");
    let ts_store = open(&ts_root.path().join("index"));
    let foo = index_source(
        &ts_store,
        "app/src/foo.ts",
        "export class Foo { run() {} }\n",
    );
    index_source(
        &ts_store,
        "app/src/decoy.ts",
        "export class Decoy { run() {} }\n",
    );
    let user = index_source(
        &ts_store,
        "app/src/u.ts",
        "import { Foo } from '@/foo';\nexport function u(x: Foo) { x.run(); }\n",
    );
    let ts_owner = pending_call_owner(&ts_store, user, "run");
    resolve_pending(&ts_store, Some(ts_root.path()), None).expect("ts sweep 1");
    assert!(call_target_files(&ts_store, &ts_owner).is_empty());
    assert!(!needs_resolution_sweep(&ts_store, Some(ts_root.path()), None).expect("ts settled"));

    // Fix inherited base.json with 0 source file changes.
    std::fs::write(
        &ts_base,
        r#"{"compilerOptions":{"baseUrl":"../app","paths":{"@/*":["src/*"]}}}"#,
    )
    .expect("fix base");
    assert!(
        needs_resolution_sweep(&ts_store, Some(ts_root.path()), None).expect("ts config changed")
    );
    resolve_pending(&ts_store, Some(ts_root.path()), None).expect("ts sweep 2");
    assert_eq!(call_target_files(&ts_store, &ts_owner), vec![foo]);
    assert!(!needs_resolution_sweep(&ts_store, Some(ts_root.path()), None).expect("ts resettled"));

    // 2. Go `go.mod` edited out of band.
    let go_root = tempfile::tempdir().expect("go root");
    let go_mod = go_root.path().join("go.mod");
    std::fs::write(&go_mod, "module example.com/wrong\n").expect("wrong go.mod");
    let go_store = open(&go_root.path().join("index"));
    let lib = index_source(&go_store, "lib/lib.go", "package lib\nfunc Work() {}\n");
    index_source(
        &go_store,
        "other/other.go",
        "package other\nfunc Work() {}\n",
    );
    let main_go = index_source(
        &go_store,
        "cmd/main.go",
        "package main\nimport \"example.com/app/lib\"\nfunc run() { lib.Work() }\n",
    );
    let go_owner = pending_call_owner(&go_store, main_go, "Work");
    resolve_pending(&go_store, Some(go_root.path()), None).expect("go sweep 1");
    assert!(call_target_files(&go_store, &go_owner).is_empty());
    assert!(!needs_resolution_sweep(&go_store, Some(go_root.path()), None).expect("go settled"));

    std::fs::write(&go_mod, "module example.com/app\n").expect("fix go.mod");
    assert!(needs_resolution_sweep(&go_store, Some(go_root.path()), None).expect("go.mod changed"));
    resolve_pending(&go_store, Some(go_root.path()), None).expect("go sweep 2");
    assert_eq!(call_target_files(&go_store, &go_owner), vec![lib]);

    // 3. Rust nested `Cargo.toml` added out of band inside an existing workspace.
    let rs_root = tempfile::tempdir().expect("rs root");
    std::fs::write(rs_root.path().join("Cargo.toml"), "[workspace]\n").expect("root cargo");
    std::fs::create_dir_all(rs_root.path().join("crates/sub/src")).expect("sub crate");
    let rs_store = open(&rs_root.path().join("index"));
    let sub_helper = index_source(
        &rs_store,
        "crates/sub/src/helper.rs",
        "pub struct Worker;\nimpl Worker { pub fn run(&self) {} }\n",
    );
    index_source(
        &rs_store,
        "other/helper.rs",
        "pub struct Worker;\nimpl Worker { pub fn run(&self) {} }\n",
    );
    let sub_main = index_source(
        &rs_store,
        "crates/sub/src/extra.rs",
        "use crate::helper::Worker;\nimpl Worker { pub fn go(&self) { self.run(); } }\n",
    );
    let rs_owner = pending_call_owner(&rs_store, sub_main, "run");
    resolve_pending(&rs_store, Some(rs_root.path()), None).expect("rs sweep 1");
    assert!(call_target_files(&rs_store, &rs_owner).is_empty());
    assert!(!needs_resolution_sweep(&rs_store, Some(rs_root.path()), None).expect("rs settled"));

    std::fs::write(
        rs_root.path().join("crates/sub/Cargo.toml"),
        "[package]\nname = \"sub\"\n",
    )
    .expect("nested cargo");
    assert!(
        needs_resolution_sweep(&rs_store, Some(rs_root.path()), None).expect("Cargo.toml added")
    );
    resolve_pending(&rs_store, Some(rs_root.path()), None).expect("rs sweep 2");
    assert_eq!(call_target_files(&rs_store, &rs_owner), vec![sub_helper]);
    assert!(!needs_resolution_sweep(&rs_store, Some(rs_root.path()), None).expect("rs resettled"));
}

#[test]
fn entity_imports_do_not_expose_unrelated_file_siblings_in_java_or_rust() {
    // 1. Java: importing `p.B` must not expose `B.work(int)` for bare `work()`.
    let java_home = tempfile::tempdir().expect("java workspace");
    let java_store = open(java_home.path());
    let class_a = index_source(
        &java_store,
        "p/A.java",
        "package p;\npublic class A {\n  public static void work() {}\n  public static void work(int x, int y) {}\n}\n",
    );
    index_source(
        &java_store,
        "p/B.java",
        "package p;\npublic class B {\n  public static void work(int x) {}\n}\n",
    );
    let app = index_source(
        &java_store,
        "p/App.java",
        "package p;\nimport p.B;\nimport static p.A.work;\nclass App {\n  B b;\n  void run() { work(); }\n}\n",
    );
    let java_owner = pending_call_owner(&java_store, app, "work");
    resolve_pending(&java_store, None, None).expect("java sweep");
    assert_eq!(
        call_target_files(&java_store, &java_owner),
        vec![class_a],
        "importing unrelated class p.B must not hijack bare work() to B.work(int)"
    );

    // 2. Rust: importing `crate::b::Foo` must not expose `b::perform(i32)` for bare `perform()`.
    let rs_home = tempfile::tempdir().expect("rust workspace");
    let rs_store = open(rs_home.path());
    let mod_a = index_source(&rs_store, "src/a.rs", "pub fn perform() {}\n");
    index_source(
        &rs_store,
        "src/b.rs",
        "pub struct Foo;\npub fn perform(_x: i32) {}\n",
    );
    let caller = index_source(
        &rs_store,
        "src/main.rs",
        "use crate::a::perform;\nuse crate::b::Foo;\nfn run(_f: Foo) { perform(); }\n",
    );
    let rs_owner = pending_call_owner(&rs_store, caller, "perform");
    resolve_pending(&rs_store, None, None).expect("rust sweep");
    assert_eq!(
        call_target_files(&rs_store, &rs_owner),
        vec![mod_a],
        "importing unrelated crate::b::Foo must not hijack bare perform() to b::perform(i32)"
    );

    // 3. Java varargs static import: `work(String... xs)` called with 2 args
    // must still bind through `import static p.A.work` without being rejected
    // by strict arity equality.
    let varargs_home = tempfile::tempdir().expect("java varargs workspace");
    let varargs_store = open(varargs_home.path());
    let varargs_a = index_source(
        &varargs_store,
        "p/A.java",
        "package p;\npublic class A {\n  public static void work(String... xs) {}\n}\n",
    );
    index_source(
        &varargs_store,
        "p/B.java",
        "package p;\npublic class B {\n  public static void work(int i) {}\n}\n",
    );
    let varargs_app = index_source(
        &varargs_store,
        "p/App.java",
        "package p;\nimport static p.A.work;\nclass App {\n  void run() { work(\"a\", \"b\"); }\n}\n",
    );
    let varargs_owner = pending_call_owner(&varargs_store, varargs_app, "work");
    resolve_pending(&varargs_store, None, None).expect("java varargs sweep");
    assert_eq!(
        call_target_files(&varargs_store, &varargs_owner),
        vec![varargs_a],
        "varargs static import must resolve regardless of argument count"
    );
}

#[test]
fn rust_deep_reexport_chain_resolves_in_both_orders_without_poisoning_cache() {
    for a_first in [true, false] {
        let home = tempfile::tempdir().expect("rust chain workspace");
        let store = open(home.path());
        let helper = index_source(
            &store,
            "src/helper.rs",
            "pub struct Worker;\nimpl Worker { pub fn run(&self) {} }\n",
        );
        // Every intermediate module declares an indexable function so the code
        // extractor preserves its file graph and `pub use` import records.
        let intermediates = [
            ("src/d.rs", "pub use crate::e::Worker;\npub fn keep() {}\n"),
            ("src/e.rs", "pub use crate::f::Worker;\npub fn keep() {}\n"),
            ("src/f.rs", "pub use crate::g::Worker;\npub fn keep() {}\n"),
            ("src/g.rs", "pub use crate::h::Worker;\npub fn keep() {}\n"),
            ("src/h.rs", "pub use crate::i::Worker;\npub fn keep() {}\n"),
            ("src/i.rs", "pub use crate::j::Worker;\npub fn keep() {}\n"),
            ("src/j.rs", "pub use crate::z::Worker;\npub fn keep() {}\n"),
        ];
        let mut intermediate_ids = Vec::new();
        for (path, source) in intermediates {
            intermediate_ids.push(index_source(&store, path, source));
        }
        for id in &intermediate_ids {
            assert!(
                !store
                    .import_references(id.get())
                    .expect("import refs")
                    .is_empty(),
                "intermediate module {id:?} must retain its pub use import record"
            );
        }
        let a_src =
            "pub use crate::d::Worker;\nimpl Worker { pub fn start(&self) { self.local(); } }\n";
        let z_src = "pub use crate::helper::Worker;\nimpl Worker { pub fn local(&self) {} pub fn call(&self) { self.run(); } }\n";
        let (a_file, z_file) = if a_first {
            let a = index_source(&store, "src/a.rs", a_src);
            let z = index_source(&store, "src/z.rs", z_src);
            (a, z)
        } else {
            let z = index_source(&store, "src/z.rs", z_src);
            let a = index_source(&store, "src/a.rs", a_src);
            (a, z)
        };
        let a_owner = pending_call_owner(&store, a_file, "local");
        let z_owner = pending_call_owner(&store, z_file, "run");
        resolve_pending(&store, None, None).expect("single sweep");
        assert_eq!(
            call_target_files(&store, &a_owner),
            vec![z_file],
            "9-hop named re-export chain must resolve a::start -> z::local (a_first={a_first})"
        );
        assert_eq!(
            call_target_files(&store, &z_owner),
            vec![helper],
            "direct re-export z::call -> helper::run must resolve cleanly (a_first={a_first})"
        );
    }
}

#[test]
fn legacy_in_place_file_emptying_invalidates_sweep_watermark() {
    use super::graph_resolver::needs_resolution_sweep;

    let home = tempfile::tempdir().expect("legacy empty workspace");
    let store = open(home.path());
    let file_a = index_source(&store, "a.ts", "export function work() {}\n");
    index_source(&store, "b.ts", "export function work() {}\n");
    let caller = index_source(&store, "main.ts", "function run() { work(); }\n");
    let owner = pending_call_owner(&store, caller, "work");

    // Initial sweep leaves `work()` pending/ambiguous between a.ts and b.ts.
    store
        .clear_stale_resolutions()
        .expect("clear initial build stale names");
    resolve_pending(&store, None, None).expect("initial sweep");
    assert!(call_target_files(&store, &owner).is_empty());
    assert!(!needs_resolution_sweep(&store, None, None).expect("settled"));

    // Snapshot the persisted `sweep_complete` watermark, replace `b.ts` in place
    // with an empty comment-only file (0 entities, 0 graph nodes/edges, 0 stale
    // inserts, still Indexed), then restore the old `sweep_complete` value to
    // simulate a legacy binary that wrote zvec/SQLite and cancelled before sweep.
    let old_marker = store
        .resolver_state("sweep_complete")
        .expect("read marker")
        .expect("sweep_complete present");
    index_source(&store, "b.ts", "// reserve module\n");
    let graph_path = crate::domain::IndexLayout::new(home.path()).graph_db_path();
    let raw = rusqlite::Connection::open(&graph_path).expect("raw sqlite");
    let stale_rows: i64 = raw
        .query_row("SELECT COUNT(*) FROM zg_stale_names", [], |row| row.get(0))
        .expect("count stale names");
    assert_eq!(
        stale_rows, 0,
        "in-place file emptying emits no stale-name rows"
    );
    raw.execute(
        "INSERT INTO zg_resolver_state (key, value) VALUES ('sweep_complete', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [&old_marker],
    )
    .expect("restore legacy marker");
    drop(raw);

    assert_eq!(
        store.requeue_stale_resolutions().expect("requeue"),
        0,
        "stale table is empty as left by legacy binary"
    );
    assert!(
        needs_resolution_sweep(&store, None, None).expect("check sweep needed"),
        "canonical file-store digest must detect in-place emptied b.ts"
    );
    resolve_pending(&store, None, None).expect("recovery sweep");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![file_a],
        "recovery sweep must resolve work() to the lone remaining definition in a.ts"
    );
    assert!(!needs_resolution_sweep(&store, None, None).expect("resettled"));

    // Cancellation during canonical file-store digest computation must abort promptly.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let files = store.list_files().expect("list files");
    let err = crate::storage::files_watermark_digest(&files, Some(&cancelled))
        .expect_err("cancelled watermark digest");
    assert_eq!(err.code(), EngineError::CANCELLED);
}

#[test]
fn java_dual_static_import_respects_arity_and_overload_ambiguity() {
    // 1. F1e: dual static import (`p.A.work` has `work(int)`, `p.B.work` is overloaded
    // with `work()` and `work(int, int)`). Calling `work()` must bind to `B.work()`,
    // never to `A.work(int)` — even when an unimported `p.C.work()` decoy exists.
    let dual_home = tempfile::tempdir().expect("java dual static workspace");
    let dual_store = open(dual_home.path());
    index_source(
        &dual_store,
        "p/A.java",
        "package p;\npublic class A {\n  public static void work(int i) {}\n}\n",
    );
    let dual_b = index_source(
        &dual_store,
        "p/B.java",
        "package p;\npublic class B {\n  public static void work() {}\n  public static void work(int i, int j) {}\n}\n",
    );
    index_source(
        &dual_store,
        "p/C.java",
        "package p;\npublic class C {\n  public static void work() {}\n}\n",
    );
    let dual_app = index_source(
        &dual_store,
        "p/App.java",
        "package p;\nimport static p.A.work;\nimport static p.B.work;\npublic class App {\n  public static void run() { work(); }\n}\n",
    );
    let dual_owner = pending_call_owner(&dual_store, dual_app, "work");
    resolve_pending(&dual_store, None, None).expect("dual static sweep");
    assert_eq!(
        call_target_files(&dual_store, &dual_owner),
        vec![dual_b],
        "dual static import work() must resolve to B.work(), not A.work(int)"
    );

    // 2. Dual static import where both imported classes offer a 1-arg overload
    // (`A.work(int)` vs overloaded `B.work(String)` & `B.work(int, int)`) must
    // stay ambiguous instead of falsely picking A.work(int).
    let ambig_home = tempfile::tempdir().expect("java dual ambiguous workspace");
    let ambig_store = open(ambig_home.path());
    index_source(
        &ambig_store,
        "p/A.java",
        "package p;\npublic class A {\n  public static void work(int i) {}\n}\n",
    );
    index_source(
        &ambig_store,
        "p/B.java",
        "package p;\npublic class B {\n  public static void work(String s) {}\n  public static void work(int i, int j) {}\n}\n",
    );
    let ambig_app = index_source(
        &ambig_store,
        "p/App.java",
        "package p;\nimport static p.A.work;\nimport static p.B.work;\npublic class App {\n  public static void run() { work(\"hi\"); }\n}\n",
    );
    let ambig_owner = pending_call_owner(&ambig_store, ambig_app, "work");
    resolve_pending(&ambig_store, None, None).expect("ambiguous dual sweep");
    assert!(
        call_target_files(&ambig_store, &ambig_owner).is_empty(),
        "ambiguous 1-arg call across two static imports must not bind A.work(int)"
    );

    // 3. Dual static import with 0-arg fixed overload vs 0-min varargs overload:
    // JLS phase 1 selects fixed `B.work()` for `work()`, while `work("a", "b", "c")`
    // selects varargs `A.work(String...)`.
    let zero_pref_home = tempfile::tempdir().expect("java zero-arg varargs workspace");
    let zero_pref_store = open(zero_pref_home.path());
    let zero_pref_a = index_source(
        &zero_pref_store,
        "p/A.java",
        "package p;\npublic class A {\n  public static void work(String... xs) {}\n}\n",
    );
    let zero_pref_b = index_source(
        &zero_pref_store,
        "p/B.java",
        "package p;\npublic class B {\n  public static void work() {}\n  public static void work(int i, int j) {}\n}\n",
    );
    let zero_pref_app = index_source(
        &zero_pref_store,
        "p/App.java",
        "package p;\nimport static p.A.work;\nimport static p.B.work;\nclass App {\n  void run0() { work(); }\n  void run3() { work(\"a\", \"b\", \"c\"); }\n}\n",
    );
    let owners = pending_call_owners(&zero_pref_store, zero_pref_app, "work");
    assert_eq!(owners.len(), 2);
    resolve_pending(&zero_pref_store, None, None).expect("zero-arg preference sweep");
    assert_eq!(
        call_target_files(&zero_pref_store, &owners[0].1),
        vec![zero_pref_b],
        "0-arg call must prefer fixed B.work() over varargs A.work(String...)"
    );
    assert_eq!(
        call_target_files(&zero_pref_store, &owners[1].1),
        vec![zero_pref_a],
        "3-arg call must bind varargs A.work(String...)"
    );
}

#[test]
fn java_varargs_static_import_respects_minimum_arity() {
    // 1. Varargs static import (`work(String... xs)`) accepts 0, 1, and 2+ args.
    let varargs_home = tempfile::tempdir().expect("java varargs arity workspace");
    let varargs_store = open(varargs_home.path());
    let varargs_a = index_source(
        &varargs_store,
        "p/A.java",
        "package p;\npublic class A {\n  public static void work(String... xs) {}\n}\n",
    );
    index_source(
        &varargs_store,
        "p/B.java",
        "package p;\npublic class B {\n  public static void work(int i) {}\n}\n",
    );
    let varargs_app = index_source(
        &varargs_store,
        "p/App.java",
        "package p;\nimport static p.A.work;\nclass App {\n  void run0() { work(); }\n  void run1() { work(\"a\"); }\n  void run2() { work(\"a\", \"b\"); }\n}\n",
    );
    let owners = pending_call_owners(&varargs_store, varargs_app, "work");
    assert_eq!(owners.len(), 3);
    resolve_pending(&varargs_store, None, None).expect("varargs 0/1/2 sweep");
    for (idx, (_, owner)) in owners.iter().enumerate() {
        assert_eq!(
            call_target_files(&varargs_store, owner),
            vec![varargs_a],
            "varargs static import must resolve for {idx} arguments"
        );
    }

    // 2. Fixed + varargs (`work(int a, String... xs)` has min_arity = 1):
    // 0-arg `work()` binds to `B.work()`, while 1/2/3-arg calls bind to `A.work`.
    let fixed_varargs_home = tempfile::tempdir().expect("java fixed+varargs workspace");
    let fixed_varargs_store = open(fixed_varargs_home.path());
    let fixed_varargs_a = index_source(
        &fixed_varargs_store,
        "p/A.java",
        "package p;\npublic class A {\n  public static void work(int a, String... xs) {}\n}\n",
    );
    let fixed_varargs_b = index_source(
        &fixed_varargs_store,
        "p/B.java",
        "package p;\npublic class B {\n  public static void work() {}\n}\n",
    );
    let fixed_varargs_app = index_source(
        &fixed_varargs_store,
        "p/App.java",
        "package p;\nimport static p.A.work;\nimport static p.B.work;\nclass App {\n  void run0() { work(); }\n  void run1() { work(1); }\n  void run2() { work(1, \"a\"); }\n  void run3() { work(1, \"a\", \"b\"); }\n}\n",
    );
    let owners = pending_call_owners(&fixed_varargs_store, fixed_varargs_app, "work");
    assert_eq!(owners.len(), 4);
    resolve_pending(&fixed_varargs_store, None, None).expect("fixed+varargs sweep");
    assert_eq!(
        call_target_files(&fixed_varargs_store, &owners[0].1),
        vec![fixed_varargs_b],
        "0-arg call must reject min_arity=1 varargs A.work and bind B.work()"
    );
    for (idx, (_, owner)) in owners.iter().enumerate().skip(1) {
        assert_eq!(
            call_target_files(&fixed_varargs_store, owner),
            vec![fixed_varargs_a],
            "fixed+varargs static import must resolve for {idx} arguments"
        );
    }
}

#[test]
fn rust_local_type_declaration_survives_nested_scope_imports() {
    let cases = [
        (
            "cfg_test_mod",
            "pub struct Worker;\nimpl Worker {\n    pub fn local(&self) {}\n    pub fn start(&self) { self.local(); }\n}\n#[cfg(test)]\nmod tests {\n    use crate::worker::Worker;\n    #[test]\n    fn check() { Worker.start(); }\n}\n",
        ),
        (
            "nested_mod",
            "pub struct Worker;\nimpl Worker {\n    pub fn local(&self) {}\n    pub fn start(&self) { self.local(); }\n}\nmod inner {\n    use crate::worker::Worker;\n    pub fn check() { Worker.start(); }\n}\n",
        ),
        (
            "fn_local_use",
            "pub struct Worker;\nimpl Worker {\n    pub fn local(&self) {}\n    pub fn start(&self) { self.local(); }\n}\npub fn check() {\n    use crate::worker::Worker;\n    Worker.start();\n}\n",
        ),
    ];

    for (label, source) in cases {
        let home = tempfile::tempdir().expect("rust nested use workspace");
        let store = open(home.path());
        // Decoy same-named struct + method in another file ensures `self.local()`
        // requires canonical Rust type-identity matching.
        index_source(
            &store,
            "src/other.rs",
            "pub struct Worker;\nimpl Worker { pub fn local(&self) {} }\n",
        );
        let worker = index_source(&store, "src/worker.rs", source);
        let owner = pending_call_owner(&store, worker, "local");
        resolve_pending(&store, None, None).expect("rust nested use sweep");
        assert_eq!(
            call_target_files(&store, &owner),
            vec![worker],
            "nested-scope import ({label}) must not shadow local `pub struct Worker`"
        );
    }

    // Pure cross-file import cycle with no type declaration must still stay rejected.
    let cycle_home = tempfile::tempdir().expect("rust pure cycle workspace");
    let cycle_store = open(cycle_home.path());
    let cycle_a = index_source(
        &cycle_store,
        "src/a.rs",
        "pub use crate::b::Worker;\nimpl Worker { pub fn start(&self) { self.local(); } }\n",
    );
    index_source(
        &cycle_store,
        "src/b.rs",
        "pub use crate::a::Worker;\nimpl Worker { pub fn local(&self) {} }\n",
    );
    let cycle_owner = pending_call_owner(&cycle_store, cycle_a, "local");
    resolve_pending(&cycle_store, None, None).expect("rust pure cycle sweep");
    assert!(
        call_target_files(&cycle_store, &cycle_owner).is_empty(),
        "pure cycle with no type declaration must not match across files"
    );
}

#[test]
fn rust_cyclic_glob_reexports_resolve_unique_declaration_in_both_orders() {
    for a_first in [true, false] {
        let home = tempfile::tempdir().expect("rust cyclic glob workspace");
        let store = open(home.path());
        // Decoy `Worker` in another module ensures neither `local` nor `work`
        // can bind through workspace uniqueness.
        index_source(
            &store,
            "src/decoy.rs",
            "pub struct Worker;\nimpl Worker {\n    pub fn local(&self) {}\n    pub fn start(&self) {}\n    pub fn work(&self) {}\n}\n",
        );
        let types = index_source(
            &store,
            "src/types.rs",
            "pub struct Worker;\nimpl Worker { pub fn work(&self) {} }\n",
        );
        let a_src = "pub use crate::types::*;\npub use crate::b::*;\nimpl Worker {\n    pub fn start(&self) {\n        self.local();\n        self.work();\n    }\n}\n";
        let b_src = "pub use crate::a::*;\nimpl Worker {\n    pub fn local(&self) {}\n    pub fn go(&self) {\n        self.start();\n        self.work();\n    }\n}\n";
        let (a_file, b_file) = if a_first {
            let a = index_source(&store, "src/a.rs", a_src);
            let b = index_source(&store, "src/b.rs", b_src);
            (a, b)
        } else {
            let b = index_source(&store, "src/b.rs", b_src);
            let a = index_source(&store, "src/a.rs", a_src);
            (a, b)
        };
        let a_owner = pending_call_owner(&store, a_file, "local");
        let b_owner = pending_call_owner(&store, b_file, "start");
        resolve_pending(&store, None, None).expect("rust cyclic glob sweep");
        let mut a_targets = call_target_files(&store, &a_owner);
        a_targets.sort();
        let mut expected_a = vec![b_file, types];
        expected_a.sort();
        assert_eq!(
            a_targets, expected_a,
            "cyclic glob must resolve a::start -> b::local and types::work (a_first={a_first})"
        );
        let mut b_targets = call_target_files(&store, &b_owner);
        b_targets.sort();
        let mut expected_b = vec![a_file, types];
        expected_b.sort();
        assert_eq!(
            b_targets, expected_b,
            "cyclic glob must resolve b::go -> a::start and types::work (a_first={a_first})"
        );
    }

    // Conflicting cyclic globs reaching two distinct `Worker` declarations must
    // stay unresolved across files in both evaluation orders.
    for a_first in [true, false] {
        let home = tempfile::tempdir().expect("rust conflicting cyclic glob workspace");
        let store = open(home.path());
        index_source(
            &store,
            "src/types1.rs",
            "pub struct Worker;\nimpl Worker { pub fn work(&self) {} }\n",
        );
        index_source(
            &store,
            "src/types2.rs",
            "pub struct Worker;\nimpl Worker { pub fn work(&self) {} }\n",
        );
        let a_src = "pub use crate::types1::*;\npub use crate::b::*;\nimpl Worker { pub fn start(&self) { self.local(); } }\n";
        let b_src = "pub use crate::a::*;\npub use crate::types2::*;\nimpl Worker { pub fn local(&self) {} }\n";
        let a_file = if a_first {
            let a = index_source(&store, "src/a.rs", a_src);
            index_source(&store, "src/b.rs", b_src);
            a
        } else {
            index_source(&store, "src/b.rs", b_src);
            index_source(&store, "src/a.rs", a_src)
        };
        let owner = pending_call_owner(&store, a_file, "local");
        resolve_pending(&store, None, None).expect("conflicting cyclic glob sweep");
        assert!(
            call_target_files(&store, &owner).is_empty(),
            "conflicting cyclic globs must not bind across files (a_first={a_first})"
        );
    }
}

#[test]
fn rust_deep_glob_reexport_chain_resolves_in_both_orders() {
    for a_first in [true, false] {
        let home = tempfile::tempdir().expect("rust deep glob chain workspace");
        let store = open(home.path());
        // Decoy `Worker` prevents workspace-unique shortcuts.
        index_source(
            &store,
            "src/decoy.rs",
            "pub struct Worker;\nimpl Worker { pub fn local(&self) {} pub fn run(&self) {} }\n",
        );
        let types = index_source(
            &store,
            "src/types.rs",
            "pub struct Worker;\nimpl Worker { pub fn run(&self) {} }\n",
        );
        // Every intermediate module holds a distinct inherent method on `Worker`
        // so the crate compiles cleanly under `rustc` while exercising all 9 glob hops.
        for (path, next) in [
            ("src/d.rs", "e"),
            ("src/e.rs", "f"),
            ("src/f.rs", "g"),
            ("src/g.rs", "h"),
            ("src/h.rs", "i"),
            ("src/i.rs", "j"),
            ("src/j.rs", "z"),
        ] {
            index_source(
                &store,
                path,
                &format!(
                    "pub use crate::{next}::*;\nimpl Worker {{ pub fn keep_{next}(&self) {{}} }}\n"
                ),
            );
        }
        let a_src = "pub use crate::d::*;\nimpl Worker { pub fn start(&self) { self.local(); } }\n";
        let z_src = "pub use crate::types::*;\nimpl Worker { pub fn local(&self) {} pub fn call(&self) { self.run(); } }\n";
        let (a_file, z_file) = if a_first {
            let a = index_source(&store, "src/a.rs", a_src);
            let z = index_source(&store, "src/z.rs", z_src);
            (a, z)
        } else {
            let z = index_source(&store, "src/z.rs", z_src);
            let a = index_source(&store, "src/a.rs", a_src);
            (a, z)
        };
        let a_owner = pending_call_owner(&store, a_file, "local");
        let z_owner = pending_call_owner(&store, z_file, "run");
        resolve_pending(&store, None, None).expect("deep glob sweep");
        assert_eq!(
            call_target_files(&store, &a_owner),
            vec![z_file],
            "9-hop glob re-export chain must resolve a::start -> z::local (a_first={a_first})"
        );
        assert_eq!(
            call_target_files(&store, &z_owner),
            vec![types],
            "direct glob re-export z::call -> types::run must resolve cleanly (a_first={a_first})"
        );
    }
}

#[test]
fn rust_multi_branch_deep_glob_dag_is_order_independent() {
    for m0_first in [true, false] {
        let home = tempfile::tempdir().expect("rust multi-branch deep glob workspace");
        let store = open(home.path());
        // Decoy `Worker` prevents workspace-unique shortcuts.
        index_source(
            &store,
            "src/decoy.rs",
            "pub struct Worker;\nimpl Worker { pub fn local(&self) {} pub fn run(&self) {} }\n",
        );
        let types = index_source(
            &store,
            "src/types.rs",
            "pub struct Worker;\nimpl Worker { pub fn run(&self) {} }\n",
        );
        index_source(
            &store,
            "src/helper.rs",
            "pub use crate::types::*;\nimpl Worker { pub fn keep_helper(&self) {} }\n",
        );
        for (path, next, method) in [
            ("src/m8.rs", "helper", "keep_m8"),
            ("src/m7.rs", "m8", "keep_m7"),
            ("src/m6.rs", "m7", "keep_m6"),
            ("src/m5.rs", "m6", "keep_m5"),
            ("src/m4.rs", "m5", "keep_m4"),
            ("src/m3.rs", "m4", "keep_m3"),
            ("src/m2.rs", "m3", "keep_m2"),
        ] {
            index_source(
                &store,
                path,
                &format!(
                    "pub use crate::types::*;\npub use crate::{next}::*;\nimpl Worker {{ pub fn {method}(&self) {{}} }}\n"
                ),
            );
        }
        let m0_src = "pub use crate::types::*;\npub use crate::m1::*;\nimpl Worker {\n    pub fn start(&self) { self.local(); }\n    pub fn local(&self) {}\n}\n";
        let m1_src = "pub use crate::types::*;\npub use crate::m2::*;\nimpl Worker { pub fn warm(&self) { self.run(); } }\n";
        let (m0_file, m1_file) = if m0_first {
            let m0 = index_source(&store, "src/m0.rs", m0_src);
            let m1 = index_source(&store, "src/m1.rs", m1_src);
            (m0, m1)
        } else {
            let m1 = index_source(&store, "src/m1.rs", m1_src);
            let m0 = index_source(&store, "src/m0.rs", m0_src);
            (m0, m1)
        };
        let m0_owner = pending_call_owner(&store, m0_file, "local");
        let m1_owner = pending_call_owner(&store, m1_file, "run");
        resolve_pending(&store, None, None).expect("multi-branch deep glob sweep");
        assert_eq!(
            call_target_files(&store, &m0_owner),
            vec![m0_file],
            "9-level multi-branch glob DAG must resolve m0::start -> m0::local (m0_first={m0_first})"
        );
        assert_eq!(
            call_target_files(&store, &m1_owner),
            vec![types],
            "9-level multi-branch glob DAG must resolve m1::warm -> types::run (m0_first={m0_first})"
        );
    }
}

#[test]
fn java_static_import_ignores_instance_and_inaccessible_methods() {
    // 1. F1h & F1m: A has an inaccessible 0-arg `work()` (instance, private
    // static, or cross-package package-private static) plus public static `work(int)`.
    // B has public static `work(String...)`, unimported C has public static `work()`.
    // Calling `work()` must bind B.work(String...), never A.work().
    for (label, app_pkg, a_src) in [
        (
            "instance_method",
            "p",
            "package p;\npublic class A {\n  public void work() {}\n  public static void work(int i) {}\n}\n",
        ),
        (
            "private_static_method",
            "p",
            "package p;\npublic class A {\n  private static void work() {}\n  public static void work(int i) {}\n}\n",
        ),
        (
            "cross_package_default_static_method",
            "q",
            "package p;\npublic class A {\n  static void work() {}\n  public static void work(int i) {}\n}\n",
        ),
        (
            "cross_package_protected_static_method",
            "q",
            "package p;\npublic class A {\n  protected static void work() {}\n  public static void work(int i) {}\n}\n",
        ),
    ] {
        let home = tempfile::tempdir().expect("java static access workspace");
        let store = open(home.path());
        index_source(&store, "p/A.java", a_src);
        let file_b = index_source(
            &store,
            "p/B.java",
            "package p;\npublic class B {\n  public static void work(String... xs) {}\n}\n",
        );
        index_source(
            &store,
            "p/C.java",
            "package p;\npublic class C {\n  public static void work() {}\n}\n",
        );
        let app = index_source(
            &store,
            &format!("{app_pkg}/App.java"),
            &format!(
                "package {app_pkg};\nimport static p.A.work;\nimport static p.B.work;\nclass App {{\n  void run() {{ work(); }}\n}}\n"
            ),
        );
        let owner = pending_call_owner(&store, app, "work");
        resolve_pending(&store, None, None).expect("static access sweep");
        assert_eq!(
            call_target_files(&store, &owner),
            vec![file_b],
            "static import ({label}) must skip inaccessible A.work() and bind B.work(String...)"
        );
    }
}

#[test]
fn java_protected_static_import_allows_same_package_and_cross_package_subclass() {
    for (label, caller_path, caller_src, expect_a) in [
        (
            "same_package_access",
            "p/App.java",
            "package p;\nimport static p.A.work;\nimport static p.B.work;\nclass App {\n  void run() { work(); }\n}\n",
            true,
        ),
        (
            "cross_package_subclass_qualified_extends",
            "q/Sub.java",
            "package q;\nimport static p.A.work;\nimport static p.B.work;\nclass Sub extends p.A {\n  void run() { work(); }\n}\n",
            true,
        ),
        (
            "cross_package_subclass_imported_extends",
            "q/Sub.java",
            "package q;\nimport p.A;\nimport static p.A.work;\nimport static p.B.work;\nclass Sub extends A {\n  void run() { work(); }\n}\n",
            true,
        ),
        (
            "cross_package_unrelated_extends_same_simple_name",
            "q/Other.java",
            "package q;\nimport static p.A.work;\nimport static p.B.work;\nclass Other extends external.A {\n  void run() { work(); }\n}\n",
            false,
        ),
        (
            "default_package_caller_cannot_access_protected_static",
            "App.java",
            "import static p.A.work;\nimport static p.B.work;\nclass App {\n  void run() { work(); }\n}\n",
            false,
        ),
    ] {
        let home = tempfile::tempdir().expect("java protected static workspace");
        let store = open(home.path());
        let file_a = index_source(
            &store,
            "p/A.java",
            "package p;\npublic class A {\n  protected static void work() {}\n  public static void work(int i) {}\n}\n",
        );
        let file_b = index_source(
            &store,
            "p/B.java",
            "package p;\npublic class B {\n  public static void work(String... xs) {}\n}\n",
        );
        index_source(
            &store,
            "p/C.java",
            "package p;\npublic class C {\n  public static void work() {}\n}\n",
        );
        let caller = index_source(&store, caller_path, caller_src);
        let owner = pending_call_owner(&store, caller, "work");
        resolve_pending(&store, None, None).expect("protected static sweep");
        let expected = if expect_a { vec![file_a] } else { vec![file_b] };
        assert_eq!(
            call_target_files(&store, &owner),
            expected,
            "protected static import ({label}) mismatch"
        );
    }
}

#[test]
fn java_scoped_constructors_and_receivers_support_varargs_overloads() {
    let home = tempfile::tempdir().expect("java scoped varargs workspace");
    let store = open(home.path());
    let file_v = index_source(
        &store,
        "p/V.java",
        concat!(
            "package p;\n",
            "public class V {\n",
            "  public V(String... xs) {}\n",
            "  public static void work() {}\n",
            "  public static void work(String... xs) {}\n",
            "}\n",
        ),
    );
    let file_w = index_source(
        &store,
        "p/W.java",
        concat!(
            "package p;\n",
            "public class W {\n",
            "  public W() {}\n",
            "  public W(String... xs) {}\n",
            "}\n",
        ),
    );
    let app = index_source(
        &store,
        "p/App.java",
        concat!(
            "package p;\n",
            "class App {\n",
            "  V one() { return new V(\"x\"); }\n",
            "  V zero() { return new V(); }\n",
            "  W wZero() { return new W(); }\n",
            "  W wTwo() { return new W(\"a\", \"b\"); }\n",
            "  void callZero() { V.work(); }\n",
            "  void callVarargs() { V.work(\"a\", \"b\"); }\n",
            "}\n",
        ),
    );
    let one = pending_call_owner(&store, app, "V");
    let w_zero = pending_call_owner(&store, app, "W");
    let call_zero = pending_call_owner(&store, app, "work");
    resolve_pending(&store, None, None).expect("scoped varargs sweep");
    assert_eq!(call_target_files(&store, &one), vec![file_v]);
    assert_eq!(call_target_files(&store, &w_zero), vec![file_w]);
    assert_eq!(call_target_files(&store, &call_zero), vec![file_v]);

    let snapshot = store.resolution_snapshot(None).expect("snapshot");
    let resolved_targets_for = |method: &str| -> Vec<String> {
        let owner_id = snapshot
            .lookup_candidates(method)
            .expect("owner lookup")
            .iter()
            .find(|hit| hit.file_id == app.get())
            .expect("owner entity")
            .entity_id
            .clone();
        store
            .read_snapshot(|view| {
                view.neighborhood(
                    &owner_id,
                    Direction::Out,
                    Some(&[GraphEdgeKind::Calls]),
                    |rows| rows.map(|edge| edge.map(|edge| edge.target)).collect(),
                )
            })
            .expect("call targets")
    };
    let w_zero_targets = resolved_targets_for("wZero");
    let w_two_targets = resolved_targets_for("wTwo");
    let call_zero_targets = resolved_targets_for("callZero");
    let call_varargs_targets = resolved_targets_for("callVarargs");
    assert_eq!(w_zero_targets.len(), 1);
    assert_eq!(w_two_targets.len(), 1);
    assert_ne!(
        w_zero_targets, w_two_targets,
        "new W() must bind fixed 0-arg W() while new W(\"a\", \"b\") binds W(String...)"
    );
    assert_eq!(call_zero_targets.len(), 1);
    assert_eq!(call_varargs_targets.len(), 1);
    assert_ne!(
        call_zero_targets, call_varargs_targets,
        "V.work() must bind fixed 0-arg work() while V.work(\"a\", \"b\") binds work(String...)"
    );
    assert_eq!(resolved_targets_for("zero").len(), 1);
}

#[test]
fn java_external_and_wildcard_static_imports_stay_conservative() {
    // 1. F1i: external explicit or wildcard static import must not fall through
    // to global arity matching onto an unrelated workspace varargs method.
    for (label, import_stmt) in [
        ("explicit_external", "import static java.util.Objects.hash;"),
        ("wildcard_external", "import static java.util.Objects.*;"),
    ] {
        let home = tempfile::tempdir().expect("java external static import workspace");
        let store = open(home.path());
        index_source(
            &store,
            "p/X.java",
            "package p;\npublic class X {\n  public static int hash(int x) { return x; }\n}\n",
        );
        index_source(
            &store,
            "p/Y.java",
            "package p;\npublic class Y {\n  public static int hash(String... xs) { return xs.length; }\n}\n",
        );
        let app = index_source(
            &store,
            "p/App.java",
            &format!(
                "package p;\n{import_stmt}\nclass App {{\n  int run() {{ return hash(\"a\", \"b\"); }}\n}}\n"
            ),
        );
        let owner = pending_call_owner(&store, app, "hash");
        resolve_pending(&store, None, None).expect("external static import sweep");
        assert!(
            call_target_files(&store, &owner).is_empty(),
            "external static import ({label}) must not bind unrelated Y.hash(String...)"
        );
    }

    // 2. F1n: mixed external + local static imports (wildcard or explicit) must
    // not bind local varargs A.nanoTime(String...) over external System.nanoTime().
    for (label, import_block) in [
        (
            "mixed_wildcard",
            "import static java.lang.System.*;\nimport static p.A.*;\n",
        ),
        (
            "mixed_explicit",
            "import static java.lang.System.nanoTime;\nimport static p.A.nanoTime;\n",
        ),
    ] {
        let home = tempfile::tempdir().expect("java mixed static import workspace");
        let store = open(home.path());
        index_source(
            &store,
            "p/A.java",
            "package p;\npublic class A {\n  public static long nanoTime(String... xs) { return xs.length; }\n}\n",
        );
        index_source(
            &store,
            "p/C.java",
            "package p;\npublic class C {\n  public static long nanoTime(String... xs) { return 0; }\n}\n",
        );
        let app = index_source(
            &store,
            "p/App.java",
            &format!(
                "package p;\n{import_block}class App {{\n  long run() {{ return nanoTime(); }}\n}}\n"
            ),
        );
        let owner = pending_call_owner(&store, app, "nanoTime");
        resolve_pending(&store, None, None).expect("mixed static import sweep");
        assert!(
            call_target_files(&store, &owner).is_empty(),
            "mixed external+local static import ({label}) must not falsely bind A.nanoTime"
        );
    }
}

#[test]
fn java_inherited_static_method_and_extends_preserve_baseline_behavior() {
    // 1. F1o: importing an inherited static method through a subclass (explicit
    // or wildcard) must keep resolving to Parent.inherited rather than deferring.
    for (label, import_stmt) in [
        ("explicit_subclass", "import static p.Sub.inherited;"),
        ("wildcard_subclass", "import static p.Sub.*;"),
    ] {
        let home = tempfile::tempdir().expect("java inherited static workspace");
        let store = open(home.path());
        let parent = index_source(
            &store,
            "p/Parent.java",
            "package p;\npublic class Parent {\n  public static void inherited() {}\n}\n",
        );
        index_source(
            &store,
            "p/Sub.java",
            "package p;\npublic class Sub extends Parent {}\n",
        );
        let app = index_source(
            &store,
            "p/App.java",
            &format!(
                "package p;\n{import_stmt}\nclass App {{\n  void run() {{ inherited(); }}\n}}\n"
            ),
        );
        let owner = pending_call_owner(&store, app, "inherited");
        resolve_pending(&store, None, None).expect("inherited static sweep");
        assert_eq!(
            call_target_files(&store, &owner),
            vec![parent],
            "inherited static method import ({label}) must resolve to Parent.inherited"
        );
    }
}

#[test]
fn java_extends_respects_qualified_explicit_and_wildcard_imports() {
    // F1j, F1l & F1q: wildcard `import q.*;` must not bind `Child extends Base`
    // to `q.Base` over same-package `p.Base`; qualified `extends q.Base` must
    // bind `q.Base` even when `import p.Base;` is in scope; qualified
    // `extends missing.Base` must stay unresolved instead of binding `p.Base`;
    // explicit `import q.Base;` binds `q.Base`.
    let extends_targets = |store: &IndexStore, child_file: FileId| -> Vec<FileId> {
        let snapshot = store.resolution_snapshot(None).expect("snapshot");
        let child_id = snapshot
            .lookup_candidates("Child")
            .expect("Child candidates")
            .iter()
            .find(|hit| hit.file_id == child_file.get())
            .expect("Child entity")
            .entity_id
            .clone();
        store
            .read_snapshot(|view| {
                let targets: Vec<EntityId> = view.neighborhood(
                    &child_id,
                    Direction::Out,
                    Some(&[GraphEdgeKind::Extends]),
                    |rows| {
                        rows.map(|edge| edge.map(|edge| EntityId::from_string(edge.target)))
                            .collect()
                    },
                )?;
                let metadata = view.fetch_code_metadata(&targets)?;
                Ok(targets
                    .into_iter()
                    .map(|target| metadata.get(&target).expect("base metadata").0)
                    .collect())
            })
            .expect("extends targets")
    };

    for (label, child_path, child_src, expect_q_base) in [
        (
            "wildcard_does_not_override_same_package",
            "p/Child.java",
            "package p;\nimport q.*;\npublic class Child extends Base {}\n",
            false,
        ),
        (
            "qualified_base_binds_qualified_package",
            "p/Child.java",
            "package p;\npublic class Child extends q.Base {}\n",
            true,
        ),
        (
            "qualified_base_not_hijacked_by_simple_name_import",
            "r/Child.java",
            "package r;\nimport p.Base;\nimport static q.Base.other;\npublic class Child extends q.Base { Base field; void run() { other(); } }\n",
            true,
        ),
        (
            "qualified_missing_base_not_hijacked_by_import",
            "r/Child.java",
            "package r;\nimport p.Base;\npublic class Child extends missing.Base {}\n",
            false,
        ),
        (
            "explicit_import_binds_target",
            "p/Child.java",
            "package p;\nimport q.Base;\npublic class Child extends Base {}\n",
            true,
        ),
    ] {
        let home = tempfile::tempdir().expect("java extends workspace");
        let store = open(home.path());
        index_source(&store, "p/Base.java", "package p;\npublic class Base {}\n");
        let base_q = index_source(
            &store,
            "q/Base.java",
            "package q;\npublic class Base { public static void other() {} }\n",
        );
        let child = index_source(&store, child_path, child_src);
        resolve_pending(&store, None, None).expect("extends sweep");
        let expected = if expect_q_base { vec![base_q] } else { vec![] };
        assert_eq!(
            extends_targets(&store, child),
            expected,
            "Java extends resolution ({label}) mismatch"
        );
    }

    // Same-package unqualified outer-class nested inheritance (`extends Outer.Inner`)
    // must keep resolving cleanly.
    let home = tempfile::tempdir().expect("java nested extends workspace");
    let store = open(home.path());
    let outer = index_source(
        &store,
        "p/Outer.java",
        "package p;\npublic class Outer { public static class Inner {} }\n",
    );
    let child = index_source(
        &store,
        "p/Child.java",
        "package p;\npublic class Child extends Outer.Inner {}\n",
    );
    resolve_pending(&store, None, None).expect("nested extends sweep");
    assert_eq!(extends_targets(&store, child), vec![outer]);
}

#[test]
fn java_qualified_base_expansion_preserves_declaring_file() {
    // F1t: `r.Child extends q.Base` resolves to `q.Base`, which extends
    // `q.Grand` defining `work()`. Unrelated `p.Base` also declares `work()`.
    // Expanding `q.Base` must keep its declaring file so `this.work()` binds
    // `q.Grand.work`, never `p.Base.work`.
    let home = tempfile::tempdir().expect("java qualified base member workspace");
    let store = open(home.path());
    index_source(
        &store,
        "p/Base.java",
        "package p;\npublic class Base { public void work() {} }\n",
    );
    let grand = index_source(
        &store,
        "q/Grand.java",
        "package q;\npublic class Grand { public void work() {} }\n",
    );
    index_source(
        &store,
        "q/Base.java",
        "package q;\npublic class Base extends Grand {}\n",
    );
    let child = index_source(
        &store,
        "r/Child.java",
        "package r;\npublic class Child extends q.Base {\n  void run() { this.work(); }\n}\n",
    );
    let owner = pending_call_owner(&store, child, "work");
    resolve_pending(&store, None, None).expect("qualified base member sweep");
    assert_eq!(call_target_files(&store, &owner), vec![grand]);

    let snapshot = store.resolution_snapshot(None).expect("snapshot");
    let expected_id = snapshot
        .lookup_candidates("work")
        .expect("work lookup")
        .iter()
        .find(|hit| hit.file_id == grand.get() && hit.qualified_name == "Grand::work")
        .expect("Grand::work entity")
        .entity_id
        .clone();
    let resolved_ids: Vec<String> = store
        .read_snapshot(|view| {
            view.neighborhood(
                &owner,
                Direction::Out,
                Some(&[GraphEdgeKind::Calls]),
                |rows| rows.map(|edge| edge.map(|edge| edge.target)).collect(),
            )
        })
        .expect("resolved call ids");
    assert_eq!(resolved_ids, vec![expected_id]);
}

#[test]
fn java_unproven_receiver_does_not_bind_unimported_varargs() {
    // F1u: an unresolved JDK import (`import java.util.Objects;`) or unproven
    // short class receiver must not fall back to `resolve_receiver_arity` and
    // bind an unimported workspace varargs overload `p.Objects.hash(String...)`.
    for (label, app_src, extra_q_objects) in [
        (
            "external_import_objects",
            "package r;\nimport java.util.Objects;\nclass App {\n  int run() { return Objects.hash(\"a\", \"b\"); }\n}\n",
            false,
        ),
        (
            "unimported_ambiguous_objects",
            "package r;\nclass App {\n  int run() { return Objects.hash(\"a\", \"b\"); }\n}\n",
            true,
        ),
    ] {
        let home = tempfile::tempdir().expect("java unproven receiver workspace");
        let store = open(home.path());
        index_source(
            &store,
            "p/Objects.java",
            concat!(
                "package p;\n",
                "public class Objects {\n",
                "  public static int hash() { return 0; }\n",
                "  public static int hash(String... xs) { return xs.length; }\n",
                "}\n",
            ),
        );
        if extra_q_objects {
            index_source(
                &store,
                "q/Objects.java",
                "package q;\npublic class Objects {\n  public static int hash(int x) { return x; }\n}\n",
            );
        }
        let app = index_source(&store, "r/App.java", app_src);
        let owner = pending_call_owner(&store, app, "hash");
        resolve_pending(&store, None, None).expect("unproven receiver sweep");
        assert!(
            call_target_files(&store, &owner).is_empty(),
            "unproven receiver ({label}) must stay deferred instead of binding p.Objects.hash"
        );
    }
}

#[test]
fn java_explicit_external_import_blocks_workspace_unique_extends_and_protected_spoof() {
    // F1v: `import external.A;` with unindexed `external.A` must prevent
    // `extends A` from binding workspace-unique `p.A`, so `protected static
    // p.A.work()` stays inaccessible and `work()` resolves to `p.B.work(String...)`.
    let home = tempfile::tempdir().expect("java external explicit extends workspace");
    let store = open(home.path());
    index_source(
        &store,
        "p/A.java",
        "package p;\npublic class A {\n  protected static void work() {}\n  public static void work(int i) {}\n}\n",
    );
    let file_b = index_source(
        &store,
        "p/B.java",
        "package p;\npublic class B {\n  public static void work(String... xs) {}\n}\n",
    );
    index_source(
        &store,
        "p/C.java",
        "package p;\npublic class C {\n  public static void work() {}\n}\n",
    );
    let other = index_source(
        &store,
        "q/Other.java",
        concat!(
            "package q;\n",
            "import external.A;\n",
            "import static p.A.work;\n",
            "import static p.B.work;\n",
            "class Other extends A {\n",
            "  void run() { work(); }\n",
            "}\n",
        ),
    );
    let call_owner = pending_call_owner(&store, other, "work");
    resolve_pending(&store, None, None).expect("explicit external extends sweep");

    let snapshot = store.resolution_snapshot(None).expect("snapshot");
    let other_class_id = snapshot
        .lookup_candidates("Other")
        .expect("Other lookup")
        .iter()
        .find(|hit| hit.file_id == other.get())
        .expect("Other entity")
        .entity_id
        .clone();
    let extends_edges: Vec<String> = store
        .read_snapshot(|view| {
            view.neighborhood(
                &other_class_id,
                Direction::Out,
                Some(&[GraphEdgeKind::Extends]),
                |rows| rows.map(|edge| edge.map(|edge| edge.target)).collect(),
            )
        })
        .expect("Other extends targets");
    assert!(
        extends_edges.is_empty(),
        "explicit external import must prevent extends A from binding p.A"
    );
    assert_eq!(call_target_files(&store, &call_owner), vec![file_b]);
}

#[test]
fn java_nested_extends_follows_wildcard_and_explicit_outer_precedence() {
    // F1w: `extends Outer.Inner` resolves `Outer` using Java's full precedence
    // (explicit import > same-package > wildcard `import q.*;`).
    let extends_files = |store: &IndexStore, child_file: FileId| -> Vec<FileId> {
        let snapshot = store.resolution_snapshot(None).expect("snapshot");
        let child_id = snapshot
            .lookup_candidates("Child")
            .expect("Child lookup")
            .iter()
            .find(|hit| hit.file_id == child_file.get())
            .expect("Child entity")
            .entity_id
            .clone();
        store
            .read_snapshot(|view| {
                let targets: Vec<EntityId> = view.neighborhood(
                    &child_id,
                    Direction::Out,
                    Some(&[GraphEdgeKind::Extends]),
                    |rows| {
                        rows.map(|edge| edge.map(|edge| EntityId::from_string(edge.target)))
                            .collect()
                    },
                )?;
                let metadata = view.fetch_code_metadata(&targets)?;
                Ok(targets
                    .into_iter()
                    .map(|target| metadata.get(&target).expect("base metadata").0)
                    .collect())
            })
            .expect("extends files")
    };

    // 1. Wildcard `import q.*;` resolves `Outer.Inner` to `q.Outer.Inner`.
    {
        let home = tempfile::tempdir().expect("wildcard nested extends workspace");
        let store = open(home.path());
        let outer_q = index_source(
            &store,
            "q/Outer.java",
            "package q;\npublic class Outer { public static class Inner {} }\n",
        );
        let child = index_source(
            &store,
            "r/Child.java",
            "package r;\nimport q.*;\npublic class Child extends Outer.Inner {}\n",
        );
        resolve_pending(&store, None, None).expect("wildcard nested extends sweep");
        assert_eq!(extends_files(&store, child), vec![outer_q]);
    }

    // 2. Explicit `import p.Outer;` beats wildcard `import q.*;`.
    {
        let home = tempfile::tempdir().expect("explicit nested extends workspace");
        let store = open(home.path());
        let outer_p = index_source(
            &store,
            "p/Outer.java",
            "package p;\npublic class Outer { public static class Inner {} }\n",
        );
        index_source(
            &store,
            "q/Outer.java",
            "package q;\npublic class Outer { public static class Inner {} }\n",
        );
        let child = index_source(
            &store,
            "r/Child.java",
            "package r;\nimport p.Outer;\nimport q.*;\npublic class Child extends Outer.Inner {}\n",
        );
        resolve_pending(&store, None, None).expect("explicit nested extends sweep");
        assert_eq!(extends_files(&store, child), vec![outer_p]);
    }

    // 3. Same-package `r.Outer` beats wildcard `import q.*;`.
    {
        let home = tempfile::tempdir().expect("same-pkg nested extends workspace");
        let store = open(home.path());
        let outer_r = index_source(
            &store,
            "r/Outer.java",
            "package r;\npublic class Outer { public static class Inner {} }\n",
        );
        index_source(
            &store,
            "q/Outer.java",
            "package q;\npublic class Outer { public static class Inner {} }\n",
        );
        let child = index_source(
            &store,
            "r/Child.java",
            "package r;\nimport q.*;\npublic class Child extends Outer.Inner {}\n",
        );
        resolve_pending(&store, None, None).expect("same-pkg nested extends sweep");
        assert_eq!(extends_files(&store, child), vec![outer_r]);
    }
}

#[test]
fn java_protected_static_import_walks_deep_resolved_hierarchy() {
    // F1x: 9-hop resolved subclass chain (`Deep -> L8 -> ... -> L1 -> p.A`)
    // must still prove cross-package protected static access and select
    // `p.A.work()` instead of falling through to `p.B.work(String...)`.
    let home = tempfile::tempdir().expect("java deep protected static workspace");
    let store = open(home.path());
    let file_a = index_source(
        &store,
        "p/A.java",
        "package p;\npublic class A {\n  protected static void work() {}\n  public static void work(int i) {}\n}\n",
    );
    index_source(
        &store,
        "p/B.java",
        "package p;\npublic class B {\n  public static void work(String... xs) {}\n}\n",
    );
    index_source(
        &store,
        "p/C.java",
        "package p;\npublic class C {\n  public static void work() {}\n}\n",
    );
    index_source(
        &store,
        "q/L1.java",
        "package q;\npublic class L1 extends p.A {}\n",
    );
    for level in 2..=8 {
        let prev = level - 1;
        index_source(
            &store,
            &format!("q/L{level}.java"),
            &format!("package q;\npublic class L{level} extends L{prev} {{}}\n"),
        );
    }
    let deep = index_source(
        &store,
        "q/Deep.java",
        concat!(
            "package q;\n",
            "import static p.A.work;\n",
            "import static p.B.work;\n",
            "public class Deep extends L8 {\n",
            "  void run() { work(); }\n",
            "}\n",
        ),
    );
    let owner = pending_call_owner(&store, deep, "work");
    resolve_pending(&store, None, None).expect("deep protected static sweep");
    assert_eq!(call_target_files(&store, &owner), vec![file_a]);
}

#[test]
fn java_hierarchy_edit_requeues_protected_static_import_to_match_rebuild() {
    // F1ab: editing an intermediate ancestor (`L1.java` drops `extends p.A`)
    // must requeue Java `import_bound` calls so incremental reindex matches a
    // clean rebuild (`p.B.work(String...)`), and restoring `extends p.A` must
    // rebind back to `p.A.work()`.
    let home = tempfile::tempdir().expect("java hierarchy incremental workspace");
    let store = open(home.path());
    let file_a = index_source(
        &store,
        "p/A.java",
        "package p;\npublic class A {\n  protected static void work() {}\n  public static void work(int i) {}\n}\n",
    );
    let file_b = index_source(
        &store,
        "p/B.java",
        "package p;\npublic class B {\n  public static void work(String... xs) {}\n}\n",
    );
    index_source(
        &store,
        "p/C.java",
        "package p;\npublic class C {\n  public static void work() {}\n}\n",
    );
    index_source(
        &store,
        "q/L1.java",
        "package q;\npublic class L1 extends p.A {}\n",
    );
    for level in 2..=8 {
        let prev = level - 1;
        index_source(
            &store,
            &format!("q/L{level}.java"),
            &format!("package q;\npublic class L{level} extends L{prev} {{}}\n"),
        );
    }
    let deep = index_source(
        &store,
        "q/Deep.java",
        concat!(
            "package q;\n",
            "import static p.A.work;\n",
            "import static p.B.work;\n",
            "public class Deep extends L8 {\n",
            "  void run() { work(); }\n",
            "}\n",
        ),
    );
    let owner = pending_call_owner(&store, deep, "work");
    store
        .clear_stale_resolutions()
        .expect("clear full-build stale evidence");
    resolve_pending(&store, None, None).expect("initial deep hierarchy sweep");
    assert_eq!(call_target_files(&store, &owner), vec![file_a]);

    // Drop `extends p.A` from intermediate ancestor `L1.java` and run an
    // incremental requeue + sweep; `Deep.run -> work()` must rebind to `p.B.work`.
    index_source(&store, "q/L1.java", "package q;\npublic class L1 {}\n");
    assert!(
        store
            .requeue_stale_resolutions()
            .expect("requeue after hierarchy drop")
            > 0
    );
    resolve_pending(&store, None, None).expect("incremental hierarchy drop sweep");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![file_b],
        "dropping extends p.A from L1 must requeue Deep.run -> work() to match clean rebuild"
    );

    // Restore `extends p.A` on `L1.java` and verify it rebinds back to `p.A.work`.
    index_source(
        &store,
        "q/L1.java",
        "package q;\npublic class L1 extends p.A {}\n",
    );
    assert!(
        store
            .requeue_stale_resolutions()
            .expect("requeue after hierarchy restore")
            > 0
    );
    resolve_pending(&store, None, None).expect("incremental hierarchy restore sweep");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![file_a],
        "restoring extends p.A on L1 must requeue Deep.run -> work() back to p.A.work()"
    );
}

#[test]
fn java_child_varargs_does_not_shadow_inherited_fixed_overload() {
    // F1y: `Child extends Base` with `Base.work()` and `Child.work(int)` +
    // `Child.work(String...)`; calling `c.work()` must not bind `Child.work(String...)`.
    let home = tempfile::tempdir().expect("java child varargs base overload workspace");
    let store = open(home.path());
    index_source(
        &store,
        "p/Base.java",
        "package p;\npublic class Base {\n  public void work() {}\n}\n",
    );
    index_source(
        &store,
        "p/Child.java",
        concat!(
            "package p;\n",
            "public class Child extends Base {\n",
            "  public void work(int i) {}\n",
            "  public void work(String... xs) {}\n",
            "}\n",
        ),
    );
    let app = index_source(
        &store,
        "r/App.java",
        concat!(
            "package r;\n",
            "import p.Child;\n",
            "class App {\n",
            "  void run(Child c) { c.work(); }\n",
            "}\n",
        ),
    );
    let owner = pending_call_owner(&store, app, "work");
    resolve_pending(&store, None, None).expect("child varargs sweep");
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "Child.work(String...) must not shadow inherited Base.work()"
    );
}

#[test]
fn java_cross_package_protected_instance_checks_receiver_type() {
    let call_targets = |store: &IndexStore, owner_id: &str| -> Vec<String> {
        store
            .read_snapshot(|view| {
                view.neighborhood(
                    owner_id,
                    Direction::Out,
                    Some(&[GraphEdgeKind::Calls]),
                    |rows| rows.map(|edge| edge.map(|edge| edge.target)).collect(),
                )
            })
            .expect("call targets")
    };

    // F1z Scenario A: cross-package `protected` instance method on `A other`
    // inside `q.Sub extends p.A` is inaccessible (JLS §6.6.2 -> `A.work(String...)`),
    // while on `Sub other` it is accessible (`A.work()`), and on sibling
    // subclass `Sub other` inside `Sub2` it is inaccessible (`A.work(String...)`).
    let home = tempfile::tempdir().expect("java protected instance workspace");
    let store = open(home.path());
    let file_a = index_source(
        &store,
        "p/A.java",
        concat!(
            "package p;\n",
            "public class A {\n",
            "  protected void work() {}\n",
            "  public void work(String... xs) {}\n",
            "}\n",
        ),
    );
    let sub = index_source(
        &store,
        "q/Sub.java",
        concat!(
            "package q;\n",
            "import p.A;\n",
            "public class Sub extends A {\n",
            "  void viaBase(A other) { other.work(); }\n",
            "  void viaSub(Sub other) { other.work(); }\n",
            "}\n",
        ),
    );
    let sub2 = index_source(
        &store,
        "q/Sub2.java",
        concat!(
            "package q;\n",
            "import p.A;\n",
            "public class Sub2 extends A {\n",
            "  void viaSibling(Sub other) { other.work(); }\n",
            "}\n",
        ),
    );
    resolve_pending(&store, None, None).expect("protected instance sweep");
    let snapshot = store.resolution_snapshot(None).expect("snapshot");
    let work_hits = snapshot.lookup_candidates("work").expect("work lookup");
    let fixed_id = work_hits
        .iter()
        .find(|hit| hit.file_id == file_a.get() && hit.java_varargs_min_arity.is_none())
        .expect("fixed A.work()")
        .entity_id
        .clone();
    let varargs_id = work_hits
        .iter()
        .find(|hit| hit.file_id == file_a.get() && hit.java_varargs_min_arity.is_some())
        .expect("varargs A.work(String...)")
        .entity_id
        .clone();
    let owner_for = |file: FileId, method: &str| {
        snapshot
            .lookup_candidates(method)
            .expect("method lookup")
            .iter()
            .find(|hit| hit.file_id == file.get())
            .expect("method entity")
            .entity_id
            .clone()
    };
    assert_eq!(
        call_targets(&store, &owner_for(sub, "viaBase")),
        vec![varargs_id.clone()]
    );
    assert_eq!(
        call_targets(&store, &owner_for(sub, "viaSub")),
        vec![fixed_id]
    );
    assert_eq!(
        call_targets(&store, &owner_for(sub2, "viaSibling")),
        vec![varargs_id]
    );
}

#[test]
fn java_same_file_sibling_top_level_class_cannot_access_private_method() {
    // F1z Scenario B: sibling top-level class `App` in the same file cannot
    // access `A`'s `private void work()`, so `a.work()` binds `public A.work(String...)`.
    let home = tempfile::tempdir().expect("java same-file private workspace");
    let store = open(home.path());
    let file = index_source(
        &store,
        "App.java",
        concat!(
            "class A {\n",
            "  private void work() {}\n",
            "  public void work(String... xs) {}\n",
            "}\n",
            "class App {\n",
            "  void run(A a) { a.work(); }\n",
            "}\n",
        ),
    );
    resolve_pending(&store, None, None).expect("same-file private sweep");
    let snapshot = store.resolution_snapshot(None).expect("snapshot");
    let varargs_id = snapshot
        .lookup_candidates("work")
        .expect("work lookup")
        .iter()
        .find(|hit| hit.file_id == file.get() && hit.java_varargs_min_arity.is_some())
        .expect("varargs A.work(String...)")
        .entity_id
        .clone();
    let run_id = snapshot
        .lookup_candidates("run")
        .expect("run lookup")
        .iter()
        .find(|hit| hit.file_id == file.get())
        .expect("App.run entity")
        .entity_id
        .clone();
    let targets: Vec<String> = store
        .read_snapshot(|view| {
            view.neighborhood(
                &run_id,
                Direction::Out,
                Some(&[GraphEdgeKind::Calls]),
                |rows| rows.map(|edge| edge.map(|edge| edge.target)).collect(),
            )
        })
        .expect("call targets");
    assert_eq!(targets, vec![varargs_id]);
}

#[test]
fn java_nested_extends_explicit_import_beats_default_package_outer() {
    // F1aa: explicit `import q.Outer;` in `package r` must resolve `extends
    // Outer.Inner` to `q.Outer::Inner`, never to default-package `Outer::Inner`,
    // and a named package without imports must never bind default-package `Outer::Inner`.
    let home = tempfile::tempdir().expect("java default-package nested extends workspace");
    let store = open(home.path());
    index_source(
        &store,
        "Outer.java",
        "public class Outer {\n  public static class Inner {}\n}\n",
    );
    let outer_q = index_source(
        &store,
        "q/Outer.java",
        "package q;\npublic class Outer {\n  public static class Inner {}\n}\n",
    );
    let child = index_source(
        &store,
        "r/Child.java",
        "package r;\nimport q.Outer;\npublic class Child extends Outer.Inner {}\n",
    );
    let unimported = index_source(
        &store,
        "r/Unimported.java",
        "package r;\npublic class Unimported extends Outer.Inner {}\n",
    );
    resolve_pending(&store, None, None).expect("nested default-package sweep");

    let snapshot = store.resolution_snapshot(None).expect("snapshot");
    let expected_inner_id = snapshot
        .lookup_candidates("Inner")
        .expect("Inner lookup")
        .iter()
        .find(|hit| hit.file_id == outer_q.get() && hit.qualified_name == "Outer::Inner")
        .expect("q.Outer::Inner entity")
        .entity_id
        .clone();
    let extends_ids = |file: FileId, class_name: &str| -> Vec<String> {
        let class_id = snapshot
            .lookup_candidates(class_name)
            .expect("class lookup")
            .iter()
            .find(|hit| hit.file_id == file.get())
            .expect("class entity")
            .entity_id
            .clone();
        store
            .read_snapshot(|view| {
                view.neighborhood(
                    &class_id,
                    Direction::Out,
                    Some(&[GraphEdgeKind::Extends]),
                    |rows| rows.map(|edge| edge.map(|edge| edge.target)).collect(),
                )
            })
            .expect("extends target ids")
    };
    assert_eq!(extends_ids(child, "Child"), vec![expected_inner_id]);
    assert!(
        extends_ids(unimported, "Unimported").is_empty(),
        "named package must never bind default-package Outer.Inner"
    );
}
