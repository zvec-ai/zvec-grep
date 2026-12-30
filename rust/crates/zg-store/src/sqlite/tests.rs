use std::collections::HashSet;
use std::path::PathBuf;

use zg_code::{
    EngineError,
    domain::{
        CodeMetadata, Content, Entity, EntityFragment, EntityId, EntityMetadata, FileId,
        FileIndexStatus, FileRecord, FileSnapshot, FragmentId, IndexLayout, Range, SourcePath,
        SymbolType,
    },
};

use super::open_tables;
use crate::directories::DirectoriesTable;
use crate::entities::EntitiesTable;
use crate::files::FilesTable;
use crate::fragments::FragmentsTable;
use crate::types::{IndexedFragment, StoragePathFilter, StorageSearchFilter};

fn file_record(id: FileId, path: &str) -> FileRecord {
    FileRecord::new(
        id,
        SourcePath::new(path).expect("source path"),
        FileSnapshot {
            size_bytes: 10,
            modified_epoch_ms: Some(1_000),
            content_hash: Some("content-hash".into()),
        },
        FileIndexStatus::Indexed {
            indexed_epoch_ms: 1,
            entity_count: 1,
        },
    )
    .expect("file record")
}

fn symbol_entity(file_id: FileId, name: &str) -> Entity {
    let content = Content::Text("canonical content".into());
    let id = EntityId::new(file_id, &content, &Range::Full).expect("entity ID");
    Entity::new(
        id.clone(),
        file_id,
        Range::Full,
        content,
        Some(EntityMetadata::Code(CodeMetadata {
            symbol_name: Some(name.into()),
            symbol_type: Some(SymbolType::Function),
            scope: Some("module".into()),
            signature: Some("fn symbol()".into()),
            visibility: None,
            language: None,
            documentation: Some("documentation".into()),
            arity: None,
            is_exported: false,
            is_declaration: false,
            is_conditional: false,
            has_rust_path_override: false,
            package: None,
            has_internal_linkage: false,
            declares_type: false,
            alias_of: None,
            object_members: Vec::new(),
            overwritten_by: None,
            exported_as: Vec::new(),
        })),
        vec![EntityFragment {
            id: FragmentId::new(&id, 0),
            range: Range::Full,
        }],
    )
    .expect("entity")
}

fn fragment_entry(entity: &Entity) -> IndexedFragment {
    IndexedFragment {
        entity_id: entity.id().clone(),
        fragment_id: entity.fragments()[0].id.clone(),
        model: "provider/model".into(),
        vector: vec![0.25],
        fts_text: "searchable text".into(),
    }
}

/// Writes one file with its directories, entity, and fragment projections.
fn store_file(
    files: &mut crate::sqlite::files::Files,
    directories: &crate::sqlite::directories::Directories,
    entities: &crate::sqlite::entities::Entities,
    fragments: &crate::sqlite::fragments::Fragments,
    path: &str,
    symbol: &str,
) -> (FileRecord, Entity) {
    let source = SourcePath::new(path).expect("source path");
    let id = files
        .resolve_ids(std::slice::from_ref(&source.as_path().to_path_buf()))
        .expect("file ID")[0];
    let file = file_record(id, path);
    let directory_ids = directories.ensure(&source).expect("directory IDs");
    files.put(&file, &directory_ids).expect("write file");
    let entity = symbol_entity(file.id(), symbol);
    entities
        .insert(std::slice::from_ref(&entity))
        .expect("write entity");
    fragments
        .replace_file_rows(
            &file,
            std::slice::from_ref(&entity),
            std::slice::from_ref(&fragment_entry(&entity)),
            &directory_ids,
        )
        .expect("write fragments");
    (file, entity)
}

#[test]
fn tables_round_trip_and_reopen_in_both_modes() {
    let root = tempfile::tempdir().expect("storage");
    let layout = IndexLayout::new(root.path());
    let (mut files, directories, entities, fragments) =
        open_tables(layout, false).expect("open writable tables");
    let (file, entity) = store_file(
        &mut files,
        &directories,
        &entities,
        &fragments,
        "src/nested/helper.rs",
        "helper",
    );

    assert_eq!(files.list().expect("files"), vec![file.clone()]);
    assert_eq!(
        files.list_paths().expect("paths"),
        vec![(file.id(), PathBuf::from("src/nested/helper.rs"))]
    );
    let requested = HashSet::from([PathBuf::from("src/nested/helper.rs")]);
    assert_eq!(
        files.lookup_paths(&requested).expect("lookup"),
        vec![(file.id(), PathBuf::from("src/nested/helper.rs"))]
    );
    assert_eq!(
        entities
            .fetch(std::slice::from_ref(entity.id()))
            .expect("entities")[entity.id()],
        entity.search_projection()
    );
    assert_eq!(
        entities
            .fetch_code_metadata(std::slice::from_ref(entity.id()))
            .expect("code metadata")
            .keys()
            .collect::<Vec<_>>(),
        vec![entity.id()]
    );
    assert_eq!(fragments.count().expect("fragment count"), 1);
    let resolver = |path: &SourcePath| directories.get(path);
    assert_eq!(
        fragments
            .find_symbol_entity_ids("helper", None, &resolver)
            .expect("symbol lookup"),
        vec![entity.id().clone()]
    );
    files.mark_deleting(file.id()).expect("mark deleting");
    assert!(matches!(
        files.list().expect("deleting status")[0].index_status(),
        FileIndexStatus::Deleting
    ));
    drop((files, directories, entities, fragments));

    // Reopen writable: the durable sequence restores the same identity.
    let (mut files, _directories, _entities, _fragments) =
        open_tables(layout, false).expect("reopen writable tables");
    assert_eq!(
        files
            .resolve_ids(&[PathBuf::from("src/nested/helper.rs")])
            .expect("restored ID"),
        vec![file.id()]
    );
    drop(files);

    // Reopen read-only: reads still answer and writes are rejected.
    let (files, _directories, entities, fragments) =
        open_tables(layout, true).expect("reopen read-only tables");
    assert_eq!(files.list().expect("read-only files").len(), 1);
    assert_eq!(
        entities
            .fetch(std::slice::from_ref(entity.id()))
            .expect("read-only entities")
            .len(),
        1
    );
    let error = files
        .put(&file_record(file.id(), "src/nested/helper.rs"), &[])
        .expect_err("read-only files reject writes");
    assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
    let hits = fragments
        .search_fts("TEXT", 10, None, &|_path: &SourcePath| Ok(None))
        .expect("substring full-text recall");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entity_id, *entity.id());
    assert_eq!(hits[0].file_id, file.id());
    assert!(hits[0].document_id.contains(entity.id().as_str()));
    let hits = fragments
        .search_fts("missing", 10, None, &|_path: &SourcePath| Ok(None))
        .expect("absent terms recall nothing");
    assert!(hits.is_empty());
    let error = fragments
        .search_vector(
            zg_code::domain::CollectionKind::Text,
            &[0.5],
            1,
            None,
            &|_path: &SourcePath| Ok(None),
        )
        .expect_err("vector search is unsupported");
    assert_eq!(error.code(), EngineError::UNSUPPORTED);
}

#[test]
fn symbol_lookup_applies_path_filters() {
    let root = tempfile::tempdir().expect("storage");
    let layout = IndexLayout::new(root.path());
    let (mut files, directories, entities, fragments) =
        open_tables(layout, false).expect("open writable tables");
    let (_, source_entity) = store_file(
        &mut files,
        &directories,
        &entities,
        &fragments,
        "src/a/helper.rs",
        "helper",
    );
    let (_, docs_entity) = store_file(
        &mut files,
        &directories,
        &entities,
        &fragments,
        "docs/b/helper.rs",
        "helper",
    );

    let resolver = |path: &SourcePath| directories.get(path);
    let directory_filter = |path: StoragePathFilter| StorageSearchFilter {
        path: Some(path),
        ..StorageSearchFilter::default()
    };
    assert_eq!(
        fragments
            .find_symbol_entity_ids(
                "helper",
                Some(&directory_filter(StoragePathFilter::Directory(
                    SourcePath::new("src/a").expect("directory")
                ))),
                &resolver
            )
            .expect("directory filter"),
        vec![source_entity.id().clone()]
    );
    assert_eq!(
        fragments
            .find_symbol_entity_ids(
                "helper",
                Some(&directory_filter(StoragePathFilter::FileNamePrefix(
                    "hel".into()
                ))),
                &resolver
            )
            .expect("prefix filter"),
        [source_entity.id().clone(), docs_entity.id().clone()]
    );
    assert!(
        fragments
            .find_symbol_entity_ids(
                "helper",
                Some(&directory_filter(StoragePathFilter::FileNameSuffix(
                    ".md".into()
                ))),
                &resolver
            )
            .expect("suffix filter")
            .is_empty()
    );
    assert!(
        fragments
            .find_symbol_entity_ids(
                "helper",
                Some(&StorageSearchFilter {
                    entity_ids: Some(Vec::new()),
                    ..StorageSearchFilter::default()
                }),
                &resolver
            )
            .expect("empty filter")
            .is_empty()
    );
    assert_eq!(
        fragments
            .filtered_kinds(&[zg_code::domain::CollectionKind::Text], None, &resolver)
            .expect("kind coverage"),
        std::iter::once(zg_code::domain::CollectionKind::Text).collect()
    );
}

#[test]
fn reopen_rejects_stored_files_without_a_sequence() {
    let root = tempfile::tempdir().expect("storage");
    let layout = IndexLayout::new(root.path());
    let (mut files, directories, entities, fragments) =
        open_tables(layout, false).expect("open writable tables");
    store_file(
        &mut files,
        &directories,
        &entities,
        &fragments,
        "helper.rs",
        "helper",
    );
    drop((files, directories, entities, fragments));

    std::fs::remove_file(layout.file_ids_path()).expect("remove sequence");
    let error = open_tables(layout, false)
        .map(|_| ())
        .expect_err("sequence is required");
    assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
    assert!(error.message().contains("missing allocation sequence"));
}

#[test]
fn opening_rejects_an_unrelated_database() {
    let root = tempfile::tempdir().expect("storage");
    let layout = IndexLayout::new(root.path());
    std::fs::write(layout.tables_db_path(), b"not a database").expect("foreign file");
    let error = open_tables(layout, true)
        .map(|_| ())
        .expect_err("unrelated database");
    assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
}
