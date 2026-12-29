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
use crate::storage::types::{IndexedFragment, StorageBackend, WorkspaceIndexStorageOptions};
use tokio_util::sync::CancellationToken;

use super::graph_assembly::assemble_file_graph;
use super::graph_resolver::resolve_pending;
use super::pipeline::bind_entities;

const MODEL: &str = "fixture/fixture-model";

pub(super) fn open(path: &std::path::Path) -> IndexStore {
    IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        backend: StorageBackend::Zvec,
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
fn single_sweep_converges_java_varargs_and_dual_static_imports() {
    use super::graph_resolver::needs_resolution_sweep;

    // 1. Java varargs static import (`A.work(String...)` vs `B.work(int)`):
    // Pass 1 resolves `import static p.A.work`, Pass 2 refreshes import scopes
    // and binds `work("a", "b")` in one `resolve_pending()` call.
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
    resolve_pending(&varargs_store, None, None).expect("single varargs sweep");
    assert_eq!(
        call_target_files(&varargs_store, &varargs_owner),
        vec![varargs_a]
    );
    assert!(!needs_resolution_sweep(&varargs_store, None, None).expect("varargs settled"));

    // 2. Java dual static import (`A.work(int)` vs `B.work()` & `B.work(int, int)`):
    // `work()` resolves to `B.work()` in one `resolve_pending()` call without
    // being hijacked to `A.work(int)`.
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
    let dual_app = index_source(
        &dual_store,
        "p/App.java",
        "package p;\nimport static p.A.work;\nimport static p.B.work;\nclass App {\n  void run() { work(); }\n}\n",
    );
    let dual_owner = pending_call_owner(&dual_store, dual_app, "work");
    resolve_pending(&dual_store, None, None).expect("single dual static sweep");
    assert_eq!(call_target_files(&dual_store, &dual_owner), vec![dual_b]);
    assert!(!needs_resolution_sweep(&dual_store, None, None).expect("dual settled"));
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
fn rust_deep_reexport_chain_converges_in_one_sweep_and_on_calls_only_requeue() {
    use super::graph_resolver::needs_resolution_sweep;

    // F1ai: 9-hop Rust re-export chain (`a -> d -> e -> f -> g -> h -> i -> j
    // -> z -> helper`) must converge both `a::start -> z::local` and
    // `z::call -> helper::run` in a single `resolve_pending()` call for BOTH
    // insertion orders, AND when only call edges are requeued while all imports
    // stay resolved.
    for a_first in [true, false] {
        let home = tempfile::tempdir().expect("rust chain workspace");
        let store = open(home.path());
        let helper = index_source(
            &store,
            "src/helper.rs",
            "pub struct Worker;\nimpl Worker { pub fn run(&self) {} }\n",
        );
        for (path, source) in [
            ("src/d.rs", "pub use crate::e::Worker;\npub fn keep() {}\n"),
            ("src/e.rs", "pub use crate::f::Worker;\npub fn keep() {}\n"),
            ("src/f.rs", "pub use crate::g::Worker;\npub fn keep() {}\n"),
            ("src/g.rs", "pub use crate::h::Worker;\npub fn keep() {}\n"),
            ("src/h.rs", "pub use crate::i::Worker;\npub fn keep() {}\n"),
            ("src/i.rs", "pub use crate::j::Worker;\npub fn keep() {}\n"),
            ("src/j.rs", "pub use crate::z::Worker;\npub fn keep() {}\n"),
        ] {
            index_source(&store, path, source);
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
            "9-hop chain must resolve a::start -> z::local (a_first={a_first})"
        );
        assert_eq!(
            call_target_files(&store, &z_owner),
            vec![helper],
            "9-hop chain must resolve z::call -> helper::run (a_first={a_first})"
        );
        assert!(!needs_resolution_sweep(&store, None, None).expect("settled"));

        if a_first {
            // Requeue ONLY call edges while keeping all import edges resolved.
            // Pass 0 resolves `a::start -> z::local` (`pass_resolved == 1`) and
            // Pass 1 (with reset `rust_types.identities`) resolves `z::call -> helper::run`.
            let graph_path = crate::domain::IndexLayout::new(home.path()).graph_db_path();
            let raw = rusqlite::Connection::open(&graph_path).expect("raw sqlite");
            raw.execute(
                "UPDATE edges SET status = 'pending', target = NULL, provenance = NULL, candidates = NULL
                 WHERE kind = 'calls' AND reference_name IS NOT NULL",
                [],
            )
            .expect("requeue calls only");
            drop(raw);
            store.clear_sweep_complete().expect("clear sweep marker");

            resolve_pending(&store, None, None).expect("calls-only convergence sweep");
            assert_eq!(
                call_target_files(&store, &a_owner),
                vec![z_file],
                "calls-only requeue must resolve a::start -> z::local"
            );
            assert_eq!(
                call_target_files(&store, &z_owner),
                vec![helper],
                "calls-only requeue must converge z::call -> helper::run in one sweep"
            );
            assert!(!needs_resolution_sweep(&store, None, None).expect("resettled"));
        }
    }
}

#[test]
fn ts_deep_shared_tsconfig_extends_converges_in_both_orders() {
    use super::graph_resolver::needs_resolution_sweep;

    // The 33-config chain a -> mid0..mid29 -> b -> base exceeds a's budget.
    // A qualified Foo.ping() can independently trigger another pass. With
    // x.run() instead, only b can make progress, regardless of lookup order.
    for (a_first, qualified) in [(true, true), (false, true), (true, false), (false, false)] {
        let root = tempfile::tempdir().expect("ts shared tsconfig workspace");
        std::fs::create_dir_all(root.path().join("a/src")).expect("a/src");
        std::fs::create_dir_all(root.path().join("b/src")).expect("b/src");
        std::fs::create_dir_all(root.path().join("chain")).expect("chain");

        std::fs::write(
            root.path().join("b/base.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
        )
        .expect("b base.json");
        std::fs::write(
            root.path().join("b/tsconfig.json"),
            r#"{"extends":"./base.json"}"#,
        )
        .expect("b tsconfig.json");
        for i in (0..30).rev() {
            let next = if i == 29 {
                "../b/tsconfig.json".to_owned()
            } else {
                format!("./mid{}.json", i + 1)
            };
            std::fs::write(
                root.path().join(format!("chain/mid{i}.json")),
                format!(r#"{{"extends":"{next}"}}"#),
            )
            .expect("mid tsconfig");
        }
        std::fs::write(
            root.path().join("a/tsconfig.json"),
            r#"{"extends":"../chain/mid0.json"}"#,
        )
        .expect("a tsconfig.json");

        let store = open(&root.path().join("index"));
        let foo = index_source(
            &store,
            "b/src/foo.ts",
            "export class Foo { ping() {} run() {} }\n",
        );
        index_source(
            &store,
            "b/src/decoy.ts",
            "export class Decoy { run() {} }\n",
        );
        let (a_src, a_method) = if qualified {
            (
                "import { Foo as Worker } from '@/foo';\nexport function useA(Foo: Worker) { Foo.ping(); }\n",
                "ping",
            )
        } else {
            (
                "import { Foo } from '@/foo';\nexport function useA(x: Foo) { x.run(); }\n",
                "run",
            )
        };
        let b_src = "import { Foo } from '@/foo';\nexport function useB(x: Foo) { x.run(); }\n";
        let (a_file, b_file) = if a_first {
            let a = index_source(&store, "a/src/a.ts", a_src);
            let b = index_source(&store, "b/src/b.ts", b_src);
            (a, b)
        } else {
            let b = index_source(&store, "b/src/b.ts", b_src);
            let a = index_source(&store, "a/src/a.ts", a_src);
            (a, b)
        };
        let a_owner = pending_call_owner(&store, a_file, a_method);
        let b_owner = pending_call_owner(&store, b_file, "run");

        resolve_pending(&store, Some(root.path()), None).expect("single sweep");
        assert_eq!(
            call_target_files(&store, &a_owner),
            if qualified { vec![foo] } else { vec![] },
            "a must respect the depth cutoff (a_first={a_first}, qualified={qualified})"
        );
        assert_eq!(
            call_target_files(&store, &b_owner),
            vec![foo],
            "b must resolve independently (a_first={a_first}, qualified={qualified})"
        );
        assert!(
            !needs_resolution_sweep(&store, Some(root.path()), None).expect("settled"),
            "sweep must settle after converging (a_first={a_first})"
        );
    }
}

#[test]
fn go_mod_change_requeues_previously_resolved_edges_and_matches_rebuild() {
    use super::graph_resolver::needs_resolution_sweep;

    let root = tempfile::tempdir().expect("go workspace");
    let go_mod = root.path().join("go.mod");
    std::fs::write(&go_mod, "module example.com/app/v1\n").expect("initial go.mod");
    let store = open(&root.path().join("index"));
    let lib = index_source(&store, "lib/lib.go", "package lib\nfunc Work() {}\n");
    let v1_lib = index_source(&store, "v1/lib/lib.go", "package lib\nfunc Work() {}\n");
    let cmd_lib = index_source(&store, "cmd/lib/lib.go", "package lib\nfunc Work() {}\n");
    let main_go = index_source(
        &store,
        "cmd/main.go",
        "package main\nimport \"example.com/app/v1/lib\"\nfunc run() { lib.Work() }\n",
    );
    let owner = pending_call_owner(&store, main_go, "Work");

    // 1. Initial sweep resolves `lib.Work()` against `lib/lib.go`.
    resolve_pending(&store, Some(root.path()), None).expect("initial sweep");
    assert_eq!(call_target_files(&store, &owner), vec![lib]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("settled 1"));

    // 2. Renaming the module in `go.mod` makes the previously resolved call
    // unresolvable: the stale edge must be cleared instead of remaining stuck.
    std::fs::write(&go_mod, "module example.com/wrong\n").expect("rename go.mod");
    assert!(
        needs_resolution_sweep(&store, Some(root.path()), None).expect("rename detected"),
        "go.mod rename must request a sweep"
    );
    resolve_pending(&store, Some(root.path()), None).expect("unresolvable sweep");
    assert!(
        call_target_files(&store, &owner).is_empty(),
        "stale Go call edge must be removed when go.mod no longer matches"
    );
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("settled 2"));

    // 3. Switching module path prefix rebinds `lib.Work()` to `v1/lib/lib.go`.
    std::fs::write(&go_mod, "module example.com/app\n").expect("retarget go.mod");
    assert!(needs_resolution_sweep(&store, Some(root.path()), None).expect("retarget detected"));
    resolve_pending(&store, Some(root.path()), None).expect("retarget sweep");
    assert_eq!(
        call_target_files(&store, &owner),
        vec![v1_lib],
        "switching go.mod module prefix must rebind call to v1/lib/lib.go"
    );
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("settled 3"));

    // 4. Adding a nested `cmd/go.mod` rebinds `lib.Work()` to `cmd/lib/lib.go`
    // and replaces tracked Go config deps (dropping root `go.mod`).
    std::fs::create_dir_all(root.path().join("cmd")).expect("cmd dir");
    std::fs::write(
        root.path().join("cmd/go.mod"),
        "module example.com/app/v1\n",
    )
    .expect("nested go.mod");
    assert!(needs_resolution_sweep(&store, Some(root.path()), None).expect("nested go.mod"));
    resolve_pending(&store, Some(root.path()), None).expect("nested sweep");
    assert_eq!(call_target_files(&store, &owner), vec![cmd_lib]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("settled 4"));

    // Root `go.mod` is no longer consulted once `cmd/go.mod` owns `cmd/main.go`.
    std::fs::write(&go_mod, "module example.com/unused\n").expect("unused root edit");
    assert!(
        !needs_resolution_sweep(&store, Some(root.path()), None).expect("unused root ignored"),
        "stale root go.mod dependency must be dropped after Go scope requeue"
    );

    // 5. Fresh rebuild against the final disk state agrees with the incremental index.
    let rebuild_store = open(&root.path().join("rebuild_index"));
    index_source(
        &rebuild_store,
        "lib/lib.go",
        "package lib\nfunc Work() {}\n",
    );
    index_source(
        &rebuild_store,
        "v1/lib/lib.go",
        "package lib\nfunc Work() {}\n",
    );
    let rebuild_cmd_lib = index_source(
        &rebuild_store,
        "cmd/lib/lib.go",
        "package lib\nfunc Work() {}\n",
    );
    let rebuild_main = index_source(
        &rebuild_store,
        "cmd/main.go",
        "package main\nimport \"example.com/app/v1/lib\"\nfunc run() { lib.Work() }\n",
    );
    let rebuild_owner = pending_call_owner(&rebuild_store, rebuild_main, "Work");
    resolve_pending(&rebuild_store, Some(root.path()), None).expect("rebuild sweep");
    assert_eq!(
        call_target_files(&rebuild_store, &rebuild_owner),
        vec![rebuild_cmd_lib]
    );
}

fn write_ts_alias(root: &std::path::Path, target: &str) {
    std::fs::create_dir_all(root.join("app")).expect("app");
    std::fs::write(
        root.join("app/tsconfig.json"),
        serde_json::json!({"compilerOptions":{"baseUrl":".","paths":{"@/*":[target]}}}).to_string(),
    )
    .expect("tsconfig");
}

fn index_ts_alias_call(store: &IndexStore) -> (String, FileId, FileId) {
    let src_foo = index_source(store, "app/src/foo.ts", "export class Foo { run() {} }\n");
    let other_foo = index_source(store, "app/other/foo.ts", "export class Foo { run() {} }\n");
    let user = index_source(
        store,
        "app/src/u.ts",
        "import { Foo } from '@/foo';\nexport function u(x: Foo) { x.run(); }\n",
    );
    (pending_call_owner(store, user, "run"), src_foo, other_foo)
}

fn assert_rebuilt_alias_targets_other(root: &std::path::Path) {
    let rebuilt = open(&root.join("rebuilt"));
    let (owner, _, other) = index_ts_alias_call(&rebuilt);
    resolve_pending(&rebuilt, Some(root), None).expect("fresh rebuild");
    assert_eq!(call_target_files(&rebuilt, &owner), vec![other]);
}

#[test]
fn missing_config_dependencies_initialize_existing_calls_once() {
    use super::graph_resolver::needs_resolution_sweep;

    let root = tempfile::tempdir().expect("ts workspace");
    let source = Some(root.path());
    write_ts_alias(root.path(), "src/*");
    let store = open(&root.path().join("index"));
    let (owner, src, other) = index_ts_alias_call(&store);
    store
        .clear_stale_resolutions()
        .expect("clear build evidence");
    resolve_pending(&store, source, None).expect("initial sweep");
    assert_eq!(call_target_files(&store, &owner), vec![src]);

    // An older writer has already resolved the call but recorded neither
    // config dependencies nor a completion marker. No file edits follow.
    store
        .requeue_languages_and_update_state(&[], "config_dependencies", None)
        .expect("simulate older index");
    assert!(needs_resolution_sweep(&store, source, None).expect("initialization needed"));
    resolve_pending(&store, source, None).expect("initialize tracking");
    assert!(!needs_resolution_sweep(&store, source, None).expect("initialized"));

    write_ts_alias(root.path(), "other/*");
    assert!(needs_resolution_sweep(&store, source, None).expect("alias change detected"));
    resolve_pending(&store, source, None).expect("refresh");
    assert_eq!(call_target_files(&store, &owner), vec![other]);
    assert!(!needs_resolution_sweep(&store, source, None).expect("settled"));

    assert_rebuilt_alias_targets_other(root.path());
}

#[test]
fn interrupted_sweep_rediscovers_config_for_committed_calls() {
    use super::graph_resolver::needs_resolution_sweep;

    let root = tempfile::tempdir().expect("ts workspace");
    let source = Some(root.path());
    let index = root.path().join("index");
    let store = open(&index);
    resolve_pending(&store, source, None).expect("initial sweep");
    assert_eq!(
        store
            .resolver_state("config_dependencies")
            .expect("state")
            .as_deref(),
        Some("{}")
    );

    write_ts_alias(root.path(), "src/*");
    let (owner, src, other) = index_ts_alias_call(&store);
    store.requeue_stale_resolutions().expect("consume edits");
    let db = rusqlite::Connection::open(crate::domain::IndexLayout::new(&index).graph_db_path())
        .expect("graph db");
    // Let the page commit its call, then abort the final marker transaction.
    db.execute_batch(
        "CREATE TRIGGER fail_completion BEFORE INSERT ON zg_resolver_state
         WHEN NEW.key = 'sweep_complete'
         BEGIN SELECT RAISE(ABORT, 'injected completion failure'); END;",
    )
    .expect("inject failure");
    resolve_pending(&store, source, None).expect_err("completion must fail");
    assert_eq!(call_target_files(&store, &owner), vec![src]);
    for key in ["sweep_complete", "config_dependencies"] {
        assert!(store.resolver_state(key).expect("state").is_none(), "{key}");
    }
    db.execute_batch("DROP TRIGGER fail_completion")
        .expect("allow completion");
    drop(db);
    drop(store);

    write_ts_alias(root.path(), "other/*");
    let store = open(&index);
    assert!(needs_resolution_sweep(&store, source, None).expect("retry needed"));
    resolve_pending(&store, source, None).expect("retry");
    assert_eq!(call_target_files(&store, &owner), vec![other]);
    assert!(!needs_resolution_sweep(&store, source, None).expect("settled"));

    assert_rebuilt_alias_targets_other(root.path());
    write_ts_alias(root.path(), "src/*");
    assert!(needs_resolution_sweep(&store, source, None).expect("tracking restored"));
}

#[test]
fn sweep_pass_limit_preserves_config_and_resumes_without_replaying_calls() {
    use super::graph_resolver::needs_resolution_sweep;

    let root = tempfile::tempdir().expect("workspace");
    let source = Some(root.path());
    let index = root.path().join("index");
    let store = open(&index);
    write_ts_alias(root.path(), "src/*");
    let (owner, src, _) = index_ts_alias_call(&store);
    index_source(&store, "helper.py", "def tick():\n    pass\n");
    index_source(&store, "main.py", "def run():\n    tick()\n    missing()\n");
    store
        .clear_stale_resolutions()
        .expect("clear build evidence");

    // Keep one resolvable call and one deferred call in every pass so the
    // sweep stops at its pass limit without touching the TypeScript call.
    let db = rusqlite::Connection::open(crate::domain::IndexLayout::new(&index).graph_db_path())
        .expect("graph db");
    db.execute_batch(
        "CREATE TRIGGER repeat_tick AFTER UPDATE OF status ON edges
         WHEN NEW.status = 'resolved' AND NEW.reference_name = 'tick'
         BEGIN
           UPDATE edges SET status = 'pending', target = NULL, provenance = NULL WHERE id = NEW.id;
         END;",
    )
    .expect("force more passes");
    resolve_pending(&store, source, None).expect("bounded sweep");
    assert_eq!(call_target_files(&store, &owner), vec![src]);
    assert!(needs_resolution_sweep(&store, source, None).expect("still incomplete"));
    db.execute_batch("DROP TRIGGER repeat_tick")
        .expect("allow convergence");
    drop(db);

    let resumed = resolve_pending(&store, source, None).expect("resume");
    assert_eq!(resumed.resolved, 1, "only tick should need resolution");
    assert!(!needs_resolution_sweep(&store, source, None).expect("settled"));
    write_ts_alias(root.path(), "other/*");
    assert!(needs_resolution_sweep(&store, source, None).expect("alias tracked"));
}

#[test]
fn empty_config_dependencies_remain_initialized_until_state_is_lost() {
    use super::graph_resolver::needs_resolution_sweep;

    let root = tempfile::tempdir().expect("workspace");
    let store = open(&root.path().join("index"));
    let source = Some(root.path());
    index_source(&store, "a.py", "def run():\n    missing()\n");
    resolve_pending(&store, source, None).expect("initial sweep");
    assert!(!needs_resolution_sweep(&store, source, None).expect("no configs to check"));
    store
        .delete_resolver_state("config_dependencies")
        .expect("drop tracking");
    assert!(needs_resolution_sweep(&store, source, None).expect("missing state"));
}

#[test]
fn config_io_error_retries_go_and_preserves_ts_alias_tracking() {
    use super::graph_resolver::needs_resolution_sweep;

    let root = tempfile::tempdir().expect("mixed workspace");
    let source = Some(root.path());
    write_ts_alias(root.path(), "src/*");
    let store = open(&root.path().join("index"));
    let (owner, src, other) = index_ts_alias_call(&store);
    let go_mod = root.path().join("go.mod");
    // Invalid UTF-8 reliably fails read_to_string even for privileged users.
    std::fs::write(&go_mod, [0xff]).expect("unreadable go.mod");
    let lib = index_source(&store, "lib/lib.go", "package lib\nfunc Work() {}\n");
    index_source(&store, "other/lib.go", "package lib\nfunc Work() {}\n");
    let main = index_source(
        &store,
        "cmd/main.go",
        "package main\nimport \"example.com/app/lib\"\nfunc run() { lib.Work() }\n",
    );
    let go_owner = pending_call_owner(&store, main, "Work");
    store
        .clear_stale_resolutions()
        .expect("clear build evidence");
    resolve_pending(&store, source, None).expect("partial success");
    assert_eq!(call_target_files(&store, &owner), vec![src]);
    assert!(call_target_files(&store, &go_owner).is_empty());
    assert!(needs_resolution_sweep(&store, source, None).expect("retry needed"));
    let raw = store
        .resolver_state("config_dependencies")
        .expect("state")
        .expect("tracked");
    let state: serde_json::Value = serde_json::from_str(&raw).expect("config state");
    assert_eq!(state["go"], "dirty");
    assert!(state["js_ts"]["tracked"]["app/tsconfig.json"].is_object());
    assert!(
        store
            .resolver_state("sweep_complete")
            .expect("marker")
            .is_none()
    );

    std::fs::write(&go_mod, "module example.com/app\n").expect("repair go.mod");
    write_ts_alias(root.path(), "other/*");
    resolve_pending(&store, source, None).expect("retry");
    assert_eq!(call_target_files(&store, &owner), vec![other]);
    assert_eq!(call_target_files(&store, &go_owner), vec![lib]);
    assert!(!needs_resolution_sweep(&store, source, None).expect("settled"));
}

#[test]
fn tsconfig_paths_change_requeues_previously_resolved_ts_edges_and_converges() {
    use super::graph_resolver::needs_resolution_sweep;

    let root = tempfile::tempdir().expect("ts workspace");
    write_ts_alias(root.path(), "src/*");
    let store = open(&root.path().join("index"));
    let (owner, src_foo, other_foo) = index_ts_alias_call(&store);
    let tsx_user = index_source(
        &store,
        "app/src/view.tsx",
        "import { Foo } from '@/foo';\nexport function render(x: Foo) { x.run(); }\n",
    );
    let tsx_owner = pending_call_owner(&store, tsx_user, "run");

    // 1. Initial sweep resolves both `.ts` and `.tsx` callers to `app/src/foo.ts`.
    resolve_pending(&store, Some(root.path()), None).expect("ts sweep 1");
    assert_eq!(call_target_files(&store, &owner), vec![src_foo]);
    assert_eq!(call_target_files(&store, &tsx_owner), vec![src_foo]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("ts settled 1"));

    // 2. Switching `@/*` alias to `other/*` rebinds previously resolved calls.
    write_ts_alias(root.path(), "other/*");
    assert!(needs_resolution_sweep(&store, Some(root.path()), None).expect("ts changed 2"));
    resolve_pending(&store, Some(root.path()), None).expect("ts sweep 2");
    assert_eq!(call_target_files(&store, &owner), vec![other_foo]);
    assert_eq!(call_target_files(&store, &tsx_owner), vec![other_foo]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("ts settled 2"));

    // 3. Removing the alias clears the stale resolved edges.
    std::fs::write(
        root.path().join("app/tsconfig.json"),
        r#"{"compilerOptions":{}}"#,
    )
    .expect("remove alias");
    assert!(needs_resolution_sweep(&store, Some(root.path()), None).expect("ts changed 3"));
    resolve_pending(&store, Some(root.path()), None).expect("ts sweep 3");
    assert!(call_target_files(&store, &owner).is_empty());
    assert!(call_target_files(&store, &tsx_owner).is_empty());
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("ts settled 3"));
}

#[test]
fn unrelated_file_edit_preserves_config_dependencies_across_incremental_passes() {
    use super::graph_resolver::needs_resolution_sweep;

    let root = tempfile::tempdir().expect("polyglot workspace");
    std::fs::create_dir_all(root.path().join("app/src")).expect("app/src");
    std::fs::create_dir_all(root.path().join("app/other")).expect("app/other");
    let go_mod = root.path().join("go.mod");
    let tsconfig = root.path().join("app/tsconfig.json");
    std::fs::write(&go_mod, "module example.com/app\n").expect("go.mod");
    std::fs::write(
        &tsconfig,
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
    )
    .expect("tsconfig.json");

    let store = open(&root.path().join("index"));
    let go_lib = index_source(&store, "lib/lib.go", "package lib\nfunc Work() {}\n");
    index_source(&store, "other/other.go", "package other\nfunc Work() {}\n");
    let go_main = index_source(
        &store,
        "cmd/main.go",
        "package main\nimport \"example.com/app/lib\"\nfunc run() { lib.Work() }\n",
    );
    let ts_src = index_source(&store, "app/src/foo.ts", "export class Foo { run() {} }\n");
    let ts_other = index_source(
        &store,
        "app/other/foo.ts",
        "export class Foo { run() {} }\n",
    );
    let ts_user = index_source(
        &store,
        "app/src/u.ts",
        "import { Foo } from '@/foo';\nexport function u(x: Foo) { x.run(); }\n",
    );
    let py_helper = index_source(&store, "py/helper.py", "def ping():\n    pass\n");
    let py_main = index_source(
        &store,
        "py/script.py",
        "from helper import ping\ndef go():\n    ping()\n",
    );

    let go_owner = pending_call_owner(&store, go_main, "Work");
    let ts_owner = pending_call_owner(&store, ts_user, "run");
    let py_owner = pending_call_owner(&store, py_main, "ping");

    // Pass 1: Initial build resolves Go, TS, and Python and persists config deps.
    store.clear_stale_resolutions().expect("clear build stale");
    resolve_pending(&store, Some(root.path()), None).expect("pass 1");
    assert_eq!(call_target_files(&store, &go_owner), vec![go_lib]);
    assert_eq!(call_target_files(&store, &ts_owner), vec![ts_src]);
    assert_eq!(call_target_files(&store, &py_owner), vec![py_helper]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("settled 1"));

    // Pass 2: Edit ONLY the Python file. Go and TS have no pending edges, so
    // neither `go.mod` nor `tsconfig.json` is consulted during Pass 2.
    index_source(
        &store,
        "py/script.py",
        "from helper import ping\ndef go():\n    # unrelated edit\n    ping()\n",
    );
    store.requeue_stale_resolutions().expect("requeue py");
    resolve_pending(&store, Some(root.path()), None).expect("pass 2");
    assert_eq!(call_target_files(&store, &go_owner), vec![go_lib]);
    assert_eq!(call_target_files(&store, &ts_owner), vec![ts_src]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("settled 2"));

    // Pass 3: Edit `go.mod`. Go's config dependency must still be tracked!
    std::fs::write(&go_mod, "module example.com/wrong\n").expect("break go.mod");
    assert!(
        needs_resolution_sweep(&store, Some(root.path()), None).expect("go.mod change detected"),
        "unrelated Python edit must not wipe Go's recorded go.mod dependency"
    );
    resolve_pending(&store, Some(root.path()), None).expect("pass 3");
    assert!(call_target_files(&store, &go_owner).is_empty());
    assert_eq!(call_target_files(&store, &ts_owner), vec![ts_src]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("settled 3"));

    // Pass 4: Edit `tsconfig.json`. JS/TS's dependency must have survived BOTH
    // the Python edit AND the Go-only config sweep!
    std::fs::write(
        &tsconfig,
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["other/*"]}}}"#,
    )
    .expect("switch tsconfig");
    assert!(
        needs_resolution_sweep(&store, Some(root.path()), None).expect("tsconfig change detected"),
        "unrelated Python edit and Go config sweep must preserve JS/TS config deps"
    );
    resolve_pending(&store, Some(root.path()), None).expect("pass 4");
    assert_eq!(call_target_files(&store, &ts_owner), vec![ts_other]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("settled 4"));
}

#[test]
fn rust_cargo_toml_rebinds_resolved_edges_and_recovers_from_dirty_or_corrupt_state() {
    use super::graph_resolver::needs_resolution_sweep;

    let root = tempfile::tempdir().expect("rust workspace");
    std::fs::write(root.path().join("Cargo.toml"), "[workspace]\n").expect("root cargo");
    std::fs::create_dir_all(root.path().join("crates/sub/src")).expect("sub crate");

    let store = open(&root.path().join("index"));
    let root_helper = index_source(
        &store,
        "helper.rs",
        "pub struct Worker;\nimpl Worker { pub fn run(&self) {} }\n",
    );
    let sub_helper = index_source(
        &store,
        "crates/sub/src/helper.rs",
        "pub struct Worker;\nimpl Worker { pub fn run(&self) {} }\n",
    );
    let sub_extra = index_source(
        &store,
        "crates/sub/src/extra.rs",
        "use crate::helper::Worker;\nimpl Worker { pub fn go(&self) { self.run(); } }\n",
    );
    let owner = pending_call_owner(&store, sub_extra, "run");

    // 1. Without `crates/sub/Cargo.toml`, `crate::helper` resolves to root `helper.rs`.
    resolve_pending(&store, Some(root.path()), None).expect("rs sweep 1");
    assert_eq!(call_target_files(&store, &owner), vec![root_helper]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("rs settled 1"));

    // 2. Creating `crates/sub/Cargo.toml` requeues the previously resolved Rust
    // call and rebinds it to `crates/sub/src/helper.rs`.
    let sub_cargo = root.path().join("crates/sub/Cargo.toml");
    std::fs::write(&sub_cargo, "[package]\nname = \"sub\"\n").expect("add sub cargo");
    assert!(needs_resolution_sweep(&store, Some(root.path()), None).expect("sub cargo added"));
    resolve_pending(&store, Some(root.path()), None).expect("rs sweep 2");
    assert_eq!(call_target_files(&store, &owner), vec![sub_helper]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("rs settled 2"));

    // 3. Simulate a mid-sweep interruption after marking Rust dirty (e.g. a
    // cancelled sweep after partial commit) followed by reverting `Cargo.toml`
    // before recovery: the `dirty` state must still force a requeue and converge.
    store
        .requeue_languages_and_update_state(&[], "config_dependencies", Some(r#"{"rust":"dirty"}"#))
        .expect("simulate dirty config state");
    std::fs::remove_file(&sub_cargo).expect("remove sub cargo");
    assert!(needs_resolution_sweep(&store, Some(root.path()), None).expect("dirty needs sweep"));
    resolve_pending(&store, Some(root.path()), None).expect("dirty recovery sweep");
    assert_eq!(call_target_files(&store, &owner), vec![root_helper]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("rs settled 3"));

    // 4. Malformed persisted JSON must safely requeue config-dependent languages
    // and settle on the reconstructed state.
    std::fs::write(&sub_cargo, "[package]\nname = \"sub\"\n").expect("re-add sub cargo");
    store
        .requeue_languages_and_update_state(&[], "config_dependencies", Some("not-valid-json"))
        .expect("corrupt config state");
    assert!(needs_resolution_sweep(&store, Some(root.path()), None).expect("corrupt needs sweep"));
    resolve_pending(&store, Some(root.path()), None).expect("corrupt recovery sweep");
    assert_eq!(call_target_files(&store, &owner), vec![sub_helper]);
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("rs settled 4"));

    // 5. Deleting all Rust files prunes Rust's recorded config dependencies so
    // subsequent Cargo.toml edits no longer trigger sweeps.
    store.delete_file(root_helper).expect("delete root_helper");
    store.delete_file(sub_helper).expect("delete sub_helper");
    store.delete_file(sub_extra).expect("delete sub_extra");
    store.requeue_stale_resolutions().expect("requeue delete");
    resolve_pending(&store, Some(root.path()), None).expect("prune sweep");
    assert!(!needs_resolution_sweep(&store, Some(root.path()), None).expect("pruned settled"));
    std::fs::remove_file(&sub_cargo).expect("delete unused cargo");
    assert!(
        !needs_resolution_sweep(&store, Some(root.path()), None).expect("unused cargo ignored"),
        "deleting all Rust files must prune Rust config dependencies"
    );
}

#[test]
fn reset_for_next_pass_preserves_csharp_project_layout_snapshot_when_csproj_flickers() {
    use zg_store::resolver::{
        Outcome, RuleCaches, classify, project_layout_changed_for_unchanged_index,
        sync_project_layout,
    };

    let home = tempfile::tempdir().expect("csharp layout flicker workspace");
    std::fs::create_dir(home.path().join("Lib")).expect("lib dir");
    std::fs::write(home.path().join("App.csproj"), "<Project/>").expect("app csproj");
    let lib_csproj = home.path().join("Lib/Lib.csproj");
    std::fs::write(&lib_csproj, "<Project/>").expect("lib csproj");

    let store = open(&home.path().join("index"));
    index_source(
        &store,
        "Lib/Worker.cs",
        "class Worker { public static void Run() {} }",
    );
    let caller = index_source(
        &store,
        "Caller.cs",
        "class Caller { void Go() { Worker.Run(); } }",
    );

    let snapshot = store.resolution_snapshot(None).expect("snapshot");
    let mut caches = RuleCaches {
        source_root: Some(home.path().to_path_buf()),
        ..RuleCaches::default()
    };
    sync_project_layout(&store, &snapshot, &mut caches, None).expect("sync project layout");
    let pending = store
        .list_pending_refs(64, 0, &snapshot)
        .expect("pending refs");
    let call_ref = pending
        .refs
        .iter()
        .find(|r| r.file_id == caller.get() && r.name_tail == "Run")
        .expect("Worker.Run pending ref");

    // Pass 0 sees two separate projects and keeps Worker.Run() pending.
    assert!(matches!(
        classify(&store, &snapshot, call_ref, &mut caches).expect("pass 0 classify"),
        Outcome::Deferred
    ));

    // Simulate `Lib/Lib.csproj` briefly disappearing during atomic replace
    // before Pass 1; resetting caches must retain the Pass-0 project layout
    // snapshot instead of re-probing disk and folding Lib/Worker.cs into App.
    let hidden = home.path().join("Lib/Lib.csproj.tmp");
    std::fs::rename(&lib_csproj, &hidden).expect("hide lib csproj");
    caches.reset_for_next_pass();
    assert!(
        matches!(
            classify(&store, &snapshot, call_ref, &mut caches).expect("pass 1 classify"),
            Outcome::Deferred
        ),
        "Pass 1 must keep using the synced C# project layout snapshot"
    );

    // Once Lib/Lib.csproj is back, disk matches the persisted fingerprint.
    std::fs::rename(&hidden, &lib_csproj).expect("restore lib csproj");
    assert!(
        !project_layout_changed_for_unchanged_index(&store, Some(home.path()), None)
            .expect("layout check")
    );
}
