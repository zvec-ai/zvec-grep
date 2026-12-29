//! Store-level integration tests for the SQLite table backend: writes through
//! `IndexStore`, durable reopens, backend exclusivity, and search degradation.

use super::*;
use crate::domain::{
    CodeMetadata, Content, EntityFragment, EntityId, EntityMetadata, FileSnapshot, FragmentId,
    Range, SourcePath, SymbolType,
};

fn open_sqlite(path: &Path, read_only: bool) -> IndexStore {
    let options = if read_only {
        WorkspaceIndexStorageOptions::ReadOnly {
            graph_enabled: false,
            storage_path: path.to_owned(),
        }
    } else {
        WorkspaceIndexStorageOptions::ReadWrite {
            backend: StorageBackend::Sqlite,
            fts: crate::domain::FtsConfig::default(),
            graph_enabled: false,
            storage_path: path.to_owned(),
            indexes: vec![crate::domain::ContentIndex::text(super::tests::schema())],
        }
    };
    IndexStore::open(options).expect("open SQLite-backed storage")
}

fn open_zvec_writer(path: &Path) -> IndexStore {
    IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        backend: StorageBackend::Zvec,
        fts: crate::domain::FtsConfig::default(),
        graph_enabled: false,
        storage_path: path.to_owned(),
        indexes: vec![crate::domain::ContentIndex::text(super::tests::schema())],
    })
    .expect("open zvec-backed storage")
}

fn sqlite_fixture(storage: &IndexStore, path: &str) -> (FileRecord, Entity, IndexedFragment) {
    let relative_path = SourcePath::new(path).expect("source path");
    let id = storage
        .resolve_file_ids(&[relative_path.to_path_buf()])
        .expect("reserve file ID")[0];
    let file = FileRecord::new(
        id,
        relative_path,
        FileSnapshot {
            size_bytes: 7,
            modified_epoch_ms: Some(1),
            content_hash: Some(crate::utils::sha256_hex(b"orchard")),
        },
        crate::domain::FileIndexStatus::NotIndexed,
    )
    .expect("file record");
    let entity_id = EntityId::new(
        file.id(),
        &Content::Text("orchard".to_owned()),
        &Range::Full,
    )
    .expect("entity id");
    let entity = Entity::new(
        entity_id.clone(),
        file.id(),
        Range::Full,
        Content::Text("orchard".to_owned()),
        Some(EntityMetadata::Code(CodeMetadata {
            symbol_type: Some(SymbolType::Function),
            symbol_name: Some("orchard".to_owned()),
            ..CodeMetadata::default()
        })),
        vec![EntityFragment {
            id: FragmentId::new(&entity_id, 0),
            range: Range::Full,
        }],
    )
    .expect("valid entity");
    let fragment = IndexedFragment {
        entity_id: entity.id().clone(),
        fragment_id: FragmentId::new(&entity_id, 0),
        model: "fixture/fixture-model".to_owned(),
        vector: vec![1.0, 0.0, 0.0],
        fts_text: "orchard".to_owned(),
    };
    (file, entity, fragment)
}

#[test]
fn sqlite_backend_round_trips_writes_and_reopens() {
    let directory = tempfile::tempdir().expect("workspace");
    let home = directory.path();
    let storage = open_sqlite(home, false);
    let (file, entity, fragment) = sqlite_fixture(&storage, "src/orchard.rs");
    storage
        .replace_file(
            &file,
            std::slice::from_ref(&entity),
            std::slice::from_ref(&fragment),
        )
        .expect("index file in SQLite tables");
    storage.close().expect("close writer");

    // Writable reopens keep serving the published rows.
    let storage = open_sqlite(home, false);
    let files = storage.list_files().expect("stored files");
    assert_eq!(files.len(), 1);
    assert_eq!(
        files[0].relative_path().as_path(),
        Path::new("src/orchard.rs")
    );
    assert_eq!(storage.count_fragments().expect("fragment count"), 1);
    let sources = storage
        .indexed_sources(&HashSet::from([PathBuf::from("src/orchard.rs")]))
        .expect("indexed sources");
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].entities.len(), 1);
    assert!(sources[0].entities[0].searchable);
    storage.close().expect("close reopen");

    // Read-only sessions read the same rows.
    let reader = open_sqlite(home, true);
    assert_eq!(reader.count_fragments().expect("reader fragments"), 1);
    reader.close().expect("close reader");
}

#[test]
fn sqlite_storage_rejects_zvec_writers_and_vice_versa() {
    let directory = tempfile::tempdir().expect("workspace");
    let home = directory.path();
    let sqlite = open_sqlite(home, false);
    let (file, entity, fragment) = sqlite_fixture(&sqlite, "src/orchard.rs");
    sqlite
        .replace_file(
            &file,
            std::slice::from_ref(&entity),
            std::slice::from_ref(&fragment),
        )
        .expect("index file");
    sqlite.close().expect("close sqlite writer");

    let error = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        backend: StorageBackend::Zvec,
        fts: crate::domain::FtsConfig::default(),
        graph_enabled: false,
        storage_path: home.to_owned(),
        indexes: vec![crate::domain::ContentIndex::text(super::tests::schema())],
    })
    .err()
    .expect("sqlite storage rejects a zvec writer");
    assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
    assert!(error.message().contains("storage backend changed"));

    let zvec_home = tempfile::tempdir().expect("zvec workspace");
    let zvec = open_zvec_writer(zvec_home.path());
    zvec.close().expect("close zvec writer");
    let error = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        backend: StorageBackend::Sqlite,
        fts: crate::domain::FtsConfig::default(),
        graph_enabled: false,
        storage_path: zvec_home.path().to_owned(),
        indexes: vec![crate::domain::ContentIndex::text(super::tests::schema())],
    })
    .err()
    .expect("zvec storage rejects a sqlite writer");
    assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
    assert!(error.message().contains("storage backend changed"));
}

#[test]
fn sqlite_storage_recalls_text_without_native_collections() {
    let directory = tempfile::tempdir().expect("workspace");
    let storage = open_sqlite(directory.path(), false);
    let (file, entity, fragment) = sqlite_fixture(&storage, "src/orchard.rs");
    storage
        .replace_file(
            &file,
            std::slice::from_ref(&entity),
            std::slice::from_ref(&fragment),
        )
        .expect("index file");
    let hits = storage
        .search_fts("orchard", 10, None)
        .expect("substring full-text recall works without the native analyzer");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entity_id, *entity.id());
    let error = storage
        .search_vector(CollectionKind::Text, &[1.0, 0.0, 0.0], 10, None)
        .expect_err("vector search needs the native collections");
    assert_eq!(error.code(), EngineError::UNSUPPORTED);
    storage.close().expect("close");
}
