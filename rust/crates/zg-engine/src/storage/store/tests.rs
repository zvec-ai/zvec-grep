use super::super::types::StoragePathFilter;
use super::*;
use crate::domain::SourcePath;
use crate::domain::model::EmbeddingMetric;
use crate::domain::{
    CodeMetadata, Content, EdgeProvenance, Entity, EntityFragment, EntityId, EntityMetadata,
    FileGraphNode, FileGraphResult, FileRecord, FileSnapshot, FragmentId, GraphEdgeKind,
    PendingRef, PendingRefStatus, Range, SymbolType,
};
use crate::pipelines::indexing::graph_resolver::resolve_pending;

/// Test input keeps canonical entities and model outputs separate, as the writer does.
#[derive(Clone)]
struct FixtureEntity {
    entity: Entity,
    model: String,
    vector: Vec<f32>,
    fts_text: String,
}

fn fixture_records(
    fixtures: &[FixtureEntity],
) -> (Vec<Entity>, Vec<super::super::types::IndexedFragment>) {
    let entities = fixtures
        .iter()
        .map(|fixture| fixture.entity.clone())
        .collect();
    let entries =
        fixtures
            .iter()
            .flat_map(|fixture| {
                fixture.entity.fragments().iter().map(|fragment| {
                    super::super::types::IndexedFragment {
                        entity_id: fixture.entity.id().clone(),
                        fragment_id: fragment.id.clone(),
                        model: fixture.model.clone(),
                        vector: fixture.vector.clone(),
                        fts_text: fixture.fts_text.clone(),
                    }
                })
            })
            .collect();
    (entities, entries)
}

impl IndexStore {
    fn replace_fixture_file(
        &self,
        file: &FileRecord,
        fixtures: &[FixtureEntity],
    ) -> EngineResult<()> {
        let (entities, entries) = fixture_records(fixtures);
        self.replace_file(file, &entities, &entries)
    }
}

fn file_at(storage: &IndexStore, path: &str) -> (FileRecord, FixtureEntity) {
    let (file, mut entry) = fixture(None, "template", "orchard", vec![1.0, 0.0, 0.0]);
    let relative_path = SourcePath::new(path).expect("source path");
    let id = storage
        .resolve_file_ids(&[relative_path.to_path_buf()])
        .expect("reserve identity")[0];
    let file = FileRecord::new(
        id,
        relative_path,
        file.snapshot().clone(),
        file.index_status().clone(),
    )
    .expect("file record");
    entry.entity = fixture_entity(
        file.id(),
        entry.entity.content().clone(),
        entry.entity.metadata().cloned(),
    );
    (file, entry)
}

#[test]
fn indexed_sources_reads_only_requested_existing_files_in_writers_and_readers() {
    let directory = tempfile::tempdir().expect("workspace");
    let storage = open(directory.path(), false);
    let (watched, entry) = file_at(&storage, "src/watched.rs");
    storage
        .replace_fixture_file(&watched, std::slice::from_ref(&entry))
        .expect("index watched file");
    let (other, other_entry) = file_at(&storage, "src/other.rs");
    storage
        .replace_fixture_file(&other, &[other_entry])
        .expect("index other file");
    let paths = HashSet::from([
        watched.relative_path().to_path_buf(),
        PathBuf::from("missing.rs"),
    ]);
    let check = |store: &IndexStore| {
        let sources = store.indexed_sources(&paths).expect("watched sources");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id, watched.id());
        assert_eq!(sources[0].path, watched.relative_path().as_path());
        assert_eq!(
            sources[0].entities,
            vec![super::IndexedSourceEntity {
                id: entry.entity.id().clone(),
                range: entry.entity.source_range(),
                source_bytes: entry.entity.source_byte_offsets(),
                searchable: true
            }]
        );
    };
    check(&storage);
    storage.close().expect("close writer");
    let reader = open(directory.path(), true);
    check(&reader);
    reader.close().expect("close reader");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "Compare FTS and ANN across the same complete metadata fixture"
)]
fn directory_and_filename_filters_match_both_retrieval_collections() {
    let directory = tempfile::tempdir().expect("workspace");
    let storage = open(directory.path(), false);
    let paths = [
        "main.rs",
        "src/main.rs",
        "src/nested/lib.rs",
        "src/main.ts",
        "src-old/main.rs",
        "docs/readme.md",
        "src/under_score.rs",
        "src/percent%.rs",
        "src/quote'name.rs",
    ];
    let mut files = Vec::new();
    for path in paths {
        let (file, entry) = file_at(&storage, path);
        storage
            .replace_fixture_file(&file, &[entry])
            .expect("indexed fixture");
        files.push(file);
    }
    let src = SourcePath::new("src").expect("path");
    let nested = SourcePath::new("src/nested").expect("path");
    let cases = [
        (
            StoragePathFilter::Directory(src.clone()),
            vec![1, 2, 3, 6, 7, 8],
        ),
        (
            StoragePathFilter::Not(Box::new(StoragePathFilter::Directory(src.clone()))),
            vec![0, 4, 5],
        ),
        (
            StoragePathFilter::Not(Box::new(StoragePathFilter::Or(vec![
                StoragePathFilter::Directory(src.clone()),
                StoragePathFilter::FileNameExact("main.rs".into()),
            ]))),
            vec![5],
        ),
        (
            StoragePathFilter::FileNameExact("main.rs".into()),
            vec![0, 1, 4],
        ),
        (
            StoragePathFilter::FileNamePrefix("main".into()),
            vec![0, 1, 3, 4],
        ),
        (
            StoragePathFilter::FileNameSuffix(".rs".into()),
            vec![0, 1, 2, 4, 6, 7, 8],
        ),
        (
            StoragePathFilter::Not(Box::new(StoragePathFilter::Not(Box::new(
                StoragePathFilter::FileNameSuffix(".md".into()),
            )))),
            vec![5],
        ),
        (StoragePathFilter::FileNamePrefix("under_".into()), vec![6]),
        (
            StoragePathFilter::FileNameExact("quote'name.rs".into()),
            vec![8],
        ),
        (StoragePathFilter::FileNameSuffix("%.rs".into()), vec![7]),
        (
            StoragePathFilter::And(vec![
                StoragePathFilter::Directory(src.clone()),
                StoragePathFilter::FileNameSuffix(".rs".into()),
                StoragePathFilter::Not(Box::new(StoragePathFilter::Directory(nested.clone()))),
            ]),
            vec![1, 6, 7, 8],
        ),
        (
            StoragePathFilter::Or(vec![
                StoragePathFilter::Directory(nested.clone()),
                StoragePathFilter::FileNameSuffix(".md".into()),
            ]),
            vec![2, 5],
        ),
        (StoragePathFilter::None, vec![]),
        (
            StoragePathFilter::Not(Box::new(StoragePathFilter::All)),
            vec![],
        ),
        (
            StoragePathFilter::Not(Box::new(StoragePathFilter::None)),
            (0..files.len()).collect(),
        ),
        (StoragePathFilter::And(vec![]), (0..files.len()).collect()),
        (StoragePathFilter::Or(vec![]), vec![]),
    ];
    for (path, indices) in cases {
        let filter = StorageSearchFilter {
            path: Some(path.clone()),
            ..StorageSearchFilter::default()
        };
        let mut expected = indices
            .into_iter()
            .map(|index| files[index].id())
            .collect::<Vec<_>>();
        expected.sort();
        for hits in [
            storage
                .search_fts("orchard", 20, Some(&filter))
                .expect("FTS"),
            storage
                .search_vector(CollectionKind::Text, &[1.0, 0.0, 0.0], 20, Some(&filter))
                .expect("vector"),
        ] {
            let mut actual = hits.into_iter().map(|hit| hit.file_id).collect::<Vec<_>>();
            actual.sort();
            assert_eq!(actual, expected, "{path:?}");
        }
    }
    storage
        .delete_file(files[2].id())
        .expect("delete nested file");
    let filter = StorageSearchFilter {
        path: Some(StoragePathFilter::Directory(nested.clone())),
        ..StorageSearchFilter::default()
    };
    assert!(
        storage
            .search_vector(CollectionKind::Text, &[1.0, 0.0, 0.0], 20, Some(&filter))
            .expect("no stale vectors")
            .is_empty()
    );
    storage.close().expect("close storage");
    let reader = open(directory.path(), true);
    assert!(
        reader
            .search_vector(CollectionKind::Text, &[1.0, 0.0, 0.0], 20, Some(&filter))
            .expect("reopened filter")
            .is_empty()
    );
    assert!(reader.resolve_file_ids(&[PathBuf::from("new.rs")]).is_err());
    reader.close().expect("close reader");
}

#[test]
fn file_id_reservations_survive_reopen_and_rebuilds_are_independent() {
    let temporary = tempfile::tempdir().expect("workspace");
    let first_home = temporary.path().join("first");
    let second_home = temporary.path().join("second");
    let first = open(&first_home, false);
    let (file, entry) = file_at(&first, "src/main.rs");
    first.replace_fixture_file(&file, &[entry]).expect("write");
    let reserved = first
        .resolve_file_ids(&[PathBuf::from("pending.rs")])
        .expect("reserve")[0];
    first.close().expect("close storage");
    let reopened = open(&first_home, false);
    assert_eq!(
        reopened
            .resolve_file_ids(&[PathBuf::from("src/main.rs")])
            .expect("stored ID"),
        [file.id()]
    );
    // Reservations remain consumed even without a stored file record.
    assert_eq!(
        reopened
            .resolve_file_ids(&[PathBuf::from("different.rs")])
            .expect("new ID"),
        [FileId::new(reserved.get() + 1)]
    );
    reopened.close().expect("close");
    let second = open(&second_home, false);
    assert_eq!(
        second
            .resolve_file_ids(&[PathBuf::from("unrelated.rs")])
            .expect("new generation"),
        [FileId::new(0)]
    );
    second.close().expect("close");
}

#[test]
fn deleting_a_record_releases_its_path_but_never_reuses_a_live_id() {
    let temporary = tempfile::tempdir().expect("workspace");
    let storage = open(temporary.path(), false);
    let (file, entry) = file_at(&storage, "src/main.rs");
    storage
        .replace_fixture_file(&file, &[entry])
        .expect("write");
    storage.delete_file(file.id()).expect("delete");
    let (replacement, entry) = file_at(&storage, "src/main.rs");
    assert_ne!(file.id(), replacement.id());
    storage
        .replace_fixture_file(&replacement, &[entry])
        .expect("replace");
    let (mismatched, entry) = file_at(&storage, "other.rs");
    let mismatched = FileRecord::new(
        mismatched.id(),
        replacement.relative_path().clone(),
        mismatched.snapshot().clone(),
        mismatched.index_status().clone(),
    )
    .expect("file record");
    assert!(storage.replace_fixture_file(&mismatched, &[entry]).is_err());
    storage.close().expect("close storage");
    let reopened = open(temporary.path(), false);
    assert_eq!(
        reopened
            .resolve_file_ids(&[PathBuf::from("src/main.rs")])
            .expect("retained"),
        [replacement.id()]
    );
    assert!(
        reopened
            .resolve_file_ids(&[PathBuf::from("new.rs")])
            .expect("new")[0]
            > replacement.id()
    );
    reopened.close().expect("close");
}

#[test]
fn failed_files_retain_queryable_paths_and_directory_ownership() {
    let temporary = tempfile::tempdir().expect("workspace");
    let storage = open(temporary.path(), false);
    let (file, _) = file_at(&storage, "src/deep/failed.rs");
    let expected = [0, 1];
    storage
        .mark_file_failed(&file, "extraction failed")
        .expect("record failure");
    assert_eq!(
        storage.list_file_paths().expect("paths"),
        [(file.id(), file.relative_path().to_path_buf())]
    );
    storage.close().expect("close storage");

    let path = temporary.path().join("files");
    let mut options = zvec_rust::CollectionOptions::new().expect("options");
    options.set_read_only(true).expect("read only");
    #[cfg(windows)]
    let path = dunce::simplified(&path);
    let files = zvec_rust::Collection::open(path.to_str().expect("native path"), Some(&options))
        .expect("inspect files");
    let mut docs = files.iter_with_options(None, false).expect("iterator");
    let doc = docs.next().expect("failed file").expect("document");
    for key in expected {
        let mut query = zvec_rust::SearchQuery::scalar(2).expect("query");
        query
            .set_filter(&format!("ancestor_directory_ids CONTAIN_ANY ({key})"))
            .expect("directory filter");
        assert_eq!(files.query(&query).expect("directory membership").len(), 1);
    }
    assert_eq!(
        doc.get_string("file_name").expect("file name"),
        Some("failed.rs".into())
    );
    assert!(docs.next().is_none());
}

#[test]
fn a_skipped_file_keeps_its_snapshot_and_drops_its_content() {
    let temporary = tempfile::tempdir().expect("workspace");
    let storage = open(temporary.path(), false);
    let (file, entry) = file_at(&storage, "assets/logo.js");
    storage
        .replace_fixture_file(&file, std::slice::from_ref(&entry))
        .expect("index file");
    assert_eq!(
        storage
            .search_fts("orchard", 10, None)
            .expect("search")
            .len(),
        1
    );

    let indexed = storage.list_files().expect("files").remove(0);
    storage.mark_file_skipped(&indexed).expect("record skip");
    let skipped = storage.list_files().expect("files").remove(0);
    assert!(skipped.index_status().is_skipped());
    assert_eq!(skipped.snapshot(), indexed.snapshot());
    assert!(
        storage
            .search_fts("orchard", 10, None)
            .expect("search")
            .is_empty(),
        "skipped content must not stay queryable"
    );

    // The pass refreshes the snapshot of an unchanged skipped file, so the
    // record has to accept that write instead of demanding a published file.
    let mut refreshed = skipped.clone();
    refreshed
        .set_snapshot(FileSnapshot {
            modified_epoch_ms: Some(321),
            ..refreshed.snapshot().clone()
        })
        .expect("snapshot");
    storage
        .update_file_snapshot(&refreshed)
        .expect("refresh skip snapshot");
    assert_eq!(storage.list_files().expect("files"), [refreshed]);
    storage.close().expect("close storage");

    let reopened = open(temporary.path(), false);
    assert!(
        reopened
            .list_files()
            .expect("files")
            .remove(0)
            .index_status()
            .is_skipped()
    );
    reopened.close().expect("close");
}

#[test]
fn query_attributes_follow_replacement_failure_deletion_and_reopen() {
    let temporary = tempfile::tempdir().expect("workspace");
    let storage = open(temporary.path(), false);
    let (mut file, entry) = file_at(&storage, "source.txt");
    file.set_snapshot(FileSnapshot {
        modified_epoch_ms: Some(0),
        ..file.snapshot().clone()
    })
    .expect("file snapshot");
    storage
        .replace_fixture_file(&file, &[entry])
        .expect("write");
    assert_eq!(
        storage.list_file_attributes().expect("attributes"),
        [StoredFileAttributes::from(&file)]
    );

    file.set_snapshot(FileSnapshot {
        modified_epoch_ms: None,
        ..file.snapshot().clone()
    })
    .expect("file snapshot");
    storage
        .mark_file_failed(&file, "extractor failed")
        .expect("replace with failed record");
    assert_eq!(
        storage.list_file_attributes().expect("updated attributes"),
        [StoredFileAttributes::from(&file)]
    );
    storage.close().expect("close storage");

    let reopened = open(temporary.path(), false);
    assert_eq!(
        reopened
            .list_file_attributes()
            .expect("persisted attributes"),
        [StoredFileAttributes::from(&file)]
    );
    reopened.delete_file(file.id()).expect("delete");
    assert!(
        reopened
            .list_file_attributes()
            .expect("deleted attributes")
            .is_empty()
    );
    reopened.close().expect("close");
}

fn schema() -> EmbeddingModelInfo {
    EmbeddingModelInfo::new(
        crate::domain::model::ModelInfo::new(
            "fixture".to_owned(),
            "fixture-model".to_owned(),
            [
                crate::domain::ContentKind::Text,
                crate::domain::ContentKind::Code,
                crate::domain::ContentKind::Image,
            ],
            32,
        )
        .expect("valid model metadata"),
        3,
        EmbeddingMetric::Cosine,
        None,
        None,
    )
    .expect("valid embedding metadata")
}

#[test]
fn stored_model_info_preserves_metadata_and_only_checks_index_fields() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let home = directory.path();
    let original = EmbeddingModelInfo::new(
        schema().model().clone(),
        3,
        EmbeddingMetric::DotProduct,
        Some(8192),
        Some(1_048_576),
    )
    .expect("model");
    IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        fts: crate::domain::FtsConfig::default(),
        graph_enabled: false,
        storage_path: home.to_owned(),
        indexes: vec![ContentIndex::text(original.clone())],
    })
    .expect("create index")
    .close()
    .expect("close index");
    let descriptor = home.join("schema.json");
    let persisted = fs::read(&descriptor).expect("read descriptor");
    let record: serde_json::Value = serde_json::from_slice(&persisted).expect("descriptor JSON");
    assert_eq!(
        record,
        serde_json::json!({"path_encoding": "components", "indexes": [{"kind":"text","embedding": original}], "fts": crate::domain::FtsConfig::default()})
    );
    assert_eq!(
        read_json::<SchemaRecord>(&descriptor)
            .expect("read model info")
            .validate()
            .expect("valid model info")
            .indexes,
        vec![ContentIndex::text(original.clone())]
    );

    let current = EmbeddingModelInfo::new(
        crate::domain::model::ModelInfo::new(
            "fixture",
            "fixture-model",
            original.model().content_kinds().iter().copied(),
            64,
        )
        .expect("model"),
        3,
        EmbeddingMetric::DotProduct,
        Some(4096),
        None,
    )
    .expect("embedding");

    IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        fts: crate::domain::FtsConfig::default(),
        graph_enabled: false,
        storage_path: home.to_owned(),
        indexes: vec![ContentIndex::text(current.clone())],
    })
    .expect("runtime metadata changes do not invalidate an index")
    .close()
    .expect("close reused index");

    for (field, value) in [
        ("provider", serde_json::json!("other")),
        ("name", serde_json::json!("other")),
        ("dimension", serde_json::json!(4)),
        ("metric", serde_json::json!("cosine")),
    ] {
        let mut data = serde_json::to_value(&current).expect("metadata");
        if matches!(field, "provider" | "name") {
            data["model"][field] = value;
        } else {
            data[field] = value;
        }
        let changed = serde_json::from_value(data).expect("valid model metadata");
        let error = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            fts: crate::domain::FtsConfig::default(),
            graph_enabled: false,
            storage_path: home.to_owned(),
            indexes: vec![ContentIndex::text(changed)],
        })
        .err()
        .expect("index fields must match");
        assert!(
            error.message().contains("rebuild the index")
                || error
                    .help()
                    .is_some_and(|help| help.contains("zg --index --rebuild")),
            "{field}"
        );
    }
    assert_eq!(
        fs::read(descriptor).expect("unchanged descriptor"),
        persisted
    );
}

#[test]
fn rejects_corrupt_embedding_limits_before_opening_native_storage() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let path = directory.path();
    for field in ["maxBatchSize", "maxInputTokens", "maxImageBytes"] {
        let mut record = serde_json::to_value(SchemaRecord::new(
            &[ContentIndex::text(schema())],
            crate::domain::FtsConfig::default(),
        ))
        .expect("descriptor JSON");
        if field == "maxBatchSize" {
            record["indexes"][0]["embedding"]["model"][field] = serde_json::json!(0);
        } else {
            record["indexes"][0]["embedding"][field] = serde_json::json!(0);
        }
        fs::write(
            path.join("schema.json"),
            serde_json::to_vec(&record).expect("encode descriptor"),
        )
        .expect("write corrupt descriptor");
        for options in [
            WorkspaceIndexStorageOptions::ReadOnly {
                graph_enabled: true,
                storage_path: directory.path().to_owned(),
            },
            WorkspaceIndexStorageOptions::ReadWrite {
                fts: crate::domain::FtsConfig::default(),
                graph_enabled: false,
                storage_path: directory.path().to_owned(),
                indexes: vec![ContentIndex::text(schema())],
            },
        ] {
            let error = IndexStore::open(options).err().expect("corrupt metadata");
            assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
            assert!(error.message().contains("schema.json"));
        }
    }
    assert_eq!(fs::read_dir(path).expect("storage files").count(), 2);
}

#[test]
fn initializes_schema_only_in_empty_storage() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let path = directory.path();
    open(directory.path(), false)
        .close()
        .expect("initialize empty storage");
    assert!(path.join("schema.json").is_file());
    open(directory.path(), true)
        .close()
        .expect("reopen initialized storage");
}

#[test]
fn initialization_barriers_retry_each_interruption_and_skip_completed_opens() {
    use std::cell::RefCell;

    for graph_enabled in [false, true] {
        for fail_at in 0..if graph_enabled { 3 } else { 2 } {
            let directory = tempfile::tempdir().expect("fixture directory");
            let path = directory.path().join("index");
            fs::create_dir(&path).expect("index directory");
            if graph_enabled {
                fs::create_dir(path.join("graph")).expect("graph directory");
            }
            let marker = path.join("initialization.complete");
            let mut expected = Vec::new();
            if graph_enabled {
                expected.push(path.join("graph"));
            }
            expected.extend([path.clone(), directory.path().to_path_buf()]);
            let calls = RefCell::new(Vec::new());
            complete_initialization(&path, Some(directory.path()), graph_enabled, &|dir| {
                let mut calls = calls.borrow_mut();
                calls.push(dir.to_path_buf());
                if calls.len() - 1 == fail_at {
                    return Err(EngineError::storage_failure(
                        "injected initialization failure",
                    ));
                }
                sync_directory(dir)
            })
            .expect_err("interrupted initialization");
            assert!(!marker.exists());
            assert_eq!(*calls.borrow(), expected[..=fail_at]);
            calls.borrow_mut().clear();
            complete_initialization(&path, Some(directory.path()), graph_enabled, &|dir| {
                calls.borrow_mut().push(dir.to_path_buf());
                sync_directory(dir)
            })
            .expect("retry all initialization barriers");
            assert_eq!(*calls.borrow(), expected);
            assert_eq!(fs::read(&marker).expect("durable marker"), b"ready\n");
            complete_initialization(&path, Some(directory.path()), graph_enabled, &|_| {
                panic!("completed initialization must skip directory barriers")
            })
            .expect("clean reopen");
        }
    }
}

#[test]
fn writable_reopen_repairs_absent_or_incomplete_initialization_markers() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let path = directory.path();
    let marker = path.join("initialization.complete");
    open(path, false).close().expect("initialize storage");
    assert_eq!(
        fs::read(&marker).expect("completed initialization"),
        b"ready\n"
    );
    fs::remove_file(&marker).expect("simulate interrupted or legacy initialization");
    for incomplete in [None, Some(b"".as_slice()), Some(b"incomplete".as_slice())] {
        if let Some(bytes) = incomplete {
            fs::write(&marker, bytes).expect("incomplete marker");
        }
        open(path, false)
            .close()
            .expect("retry initialization of existing storage");
        assert_eq!(fs::read(&marker).expect("repaired marker"), b"ready\n");
    }
}

#[test]
fn failed_initialization_marker_publication_repeats_directory_barriers() {
    use std::cell::Cell;

    let directory = tempfile::tempdir().expect("fixture directory");
    let path = directory.path().join("index");
    fs::create_dir(&path).expect("index directory");
    let marker = path.join("initialization.complete");
    complete_initialization(&path, Some(directory.path()), false, &|dir| {
        sync_directory(dir)?;
        if dir == directory.path() {
            fs::create_dir(&marker).expect("block marker publication after barriers");
        }
        Ok(())
    })
    .expect_err("marker publication fails");
    assert!(!marker.is_file());
    fs::remove_dir(&marker).expect("clear injected failure");
    let barriers = Cell::new(0);
    complete_initialization(&path, Some(directory.path()), false, &|dir| {
        barriers.set(barriers.get() + 1);
        sync_directory(dir)
    })
    .expect("retry marker publication");
    assert_eq!(barriers.get(), 2);
    assert_eq!(fs::read(marker).expect("durable marker"), b"ready\n");
}

#[test]
fn rejects_existing_collections_without_schema_before_opening_them() {
    for collection in ["files", "directories", "entities", "text"] {
        let directory = tempfile::tempdir().expect("fixture directory");
        let path = directory.path();
        let collection_path = path.join(collection);
        fs::create_dir_all(&collection_path).expect("existing collection");
        let marker = collection_path.join("preserved");
        fs::write(&marker, "existing data").expect("existing collection data");
        for options in [
            WorkspaceIndexStorageOptions::ReadOnly {
                graph_enabled: true,
                storage_path: directory.path().to_owned(),
            },
            WorkspaceIndexStorageOptions::ReadWrite {
                fts: crate::domain::FtsConfig::default(),
                graph_enabled: false,
                storage_path: directory.path().to_owned(),
                indexes: vec![ContentIndex::text(schema())],
            },
        ] {
            let error = IndexStore::open(options)
                .err()
                .expect("missing schema must reject existing storage");
            assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
            assert!(error.message().contains("missing its schema"));
            assert!(error.message().contains("rebuild the index"));
            assert!(!path.join("schema.json").exists());
            assert_eq!(
                fs::read_to_string(&marker).expect("preserved data"),
                "existing data"
            );
        }
    }
}

fn open(path: &Path, read_only: bool) -> IndexStore {
    let options = if read_only {
        WorkspaceIndexStorageOptions::ReadOnly {
            graph_enabled: true,
            storage_path: path.to_owned(),
        }
    } else {
        WorkspaceIndexStorageOptions::ReadWrite {
            fts: crate::domain::FtsConfig::default(),
            graph_enabled: false,
            storage_path: path.to_owned(),
            indexes: vec![ContentIndex::text(schema())],
        }
    };
    IndexStore::open(options).expect("open real zvec storage")
}

#[test]
fn storage_requires_its_recorded_fts_configuration() {
    let root = tempfile::tempdir().expect("storage");
    let open_writer = |fts| {
        IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            storage_path: root.path().to_owned(),
            graph_enabled: false,
            indexes: vec![ContentIndex::text(schema())],
            fts,
        })
    };
    open_writer(crate::domain::FtsConfig::jieba_lowercase())
        .expect("create Jieba index")
        .close()
        .expect("close");
    let error = open_writer(crate::domain::FtsConfig::default())
        .err()
        .expect("incompatible writer");
    assert_eq!(
        error.message(),
        r#"FTS tokenizer would change from "jieba" to "standard""#
    );
    let path = root.path().join("schema.json");
    let mut record: serde_json::Value = read_json(&path).expect("schema");
    record.as_object_mut().expect("object").remove("fts");
    let incomplete = serde_json::to_vec(&record).expect("incomplete schema");
    fs::write(&path, &incomplete).expect("write schema");
    let reader = IndexStore::open(WorkspaceIndexStorageOptions::ReadOnly {
        graph_enabled: false,
        storage_path: root.path().to_owned(),
    });
    for result in [reader, open_writer(crate::domain::FtsConfig::default())] {
        let error = result.err().expect("missing FTS settings");
        assert!(error.message().contains("rebuild the index"));
    }
    assert_eq!(fs::read(path).expect("unchanged schema"), incomplete);
}

/// Opens a writable store whose index stores the code graph, the shape the
/// cross-file resolver sweeps.
fn open_graph(path: &Path) -> IndexStore {
    IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        fts: crate::domain::FtsConfig::default(),
        storage_path: path.to_owned(),
        graph_enabled: true,
        indexes: vec![ContentIndex::text(schema())],
    })
    .expect("open real zvec storage with a graph")
}

fn fixture(
    storage: Option<&IndexStore>,
    name: &str,
    text: &str,
    vector: Vec<f32>,
) -> (FileRecord, FixtureEntity) {
    let relative_path = crate::domain::SourcePath::new(format!("{name}.txt")).expect("source path");
    let id = storage.map_or_else(
        || FileId::new(1),
        |storage| {
            storage
                .resolve_file_ids(&[relative_path.to_path_buf()])
                .expect("reserve file ID")[0]
        },
    );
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
    let content = Content::Text(text.to_owned());
    let entry = FixtureEntity {
        fts_text: format!("quoted'\\name\0suffix\n{text}\n"),
        model: "fixture/fixture-model".into(),
        entity: fixture_entity(
            id,
            content,
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_type: Some(SymbolType::Function),
                symbol_name: Some("quoted'\\name\0suffix".to_owned()),
                scope: None,
                signature: None,
                visibility: None,
                language: None,
                documentation: None,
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
        ),
        vector,
    };
    (file, entry)
}

fn fixture_entity(file_id: FileId, content: Content, metadata: Option<EntityMetadata>) -> Entity {
    let id = EntityId::new(file_id, &content, &Range::Full).expect("entity id");
    let fragment = EntityFragment {
        id: FragmentId::new(&id, 0),
        range: Range::Full,
    };
    Entity::new(id, file_id, Range::Full, content, metadata, vec![fragment]).expect("valid entity")
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "Keep the storage lifecycle in execution order"
)]
fn persists_filters_and_replaces_complete_files() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let home = directory.path();
    let storage = open(home, false);
    let (first, entry) = fixture(
        Some(&storage),
        "first",
        "orchard\0苹果 数据库",
        vec![1.0, 0.0, 0.0],
    );
    let (second, other) = fixture(
        Some(&storage),
        "second",
        "orchard vineyard",
        vec![0.0, 1.0, 0.0],
    );
    storage
        .replace_fixture_file(&first, std::slice::from_ref(&entry))
        .expect("first file");
    storage
        .replace_fixture_file(&second, &[other])
        .expect("second file");

    let filter = StorageSearchFilter {
        path: None,
        file_ids: Some(vec![first.id()]),
        entity_ids: Some(vec![entry.entity.id().clone()]),
        symbol_names: Some(vec!["quoted'\\name\0suffix".to_owned()]),
        symbol_types: Some(vec![SymbolType::Function]),
    };
    for query in ["orchard", "数据库", "orchard\0"] {
        let hits = storage
            .search_fts(query, 10, Some(&filter))
            .expect("filtered FTS");
        assert_eq!(hits.len(), 1);
        let loaded = storage.load_search_hits(&hits).expect("FTS result details");
        assert_eq!(
            loaded.fragments[&hits[0].document_id],
            entry.entity.fragments()[0]
        );
    }
    let hits = storage
        .search_vector(CollectionKind::Text, &[1.0, 0.0, 0.0], 10, Some(&filter))
        .expect("filtered ANN");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].file_id, first.id());
    let loaded = storage.load_search_hits(&hits).expect("ANN result details");
    let stored = &loaded.entities[&hits[0].entity_id];
    assert_eq!(stored.file.snapshot(), first.snapshot());
    assert!(stored.file.index_status().is_indexed());
    let ranked = storage
        .search_vector(CollectionKind::Text, &[1.0, 0.0, 0.0], 10, None)
        .expect("ranked ANN");
    assert_eq!(ranked.len(), 2);
    let loaded = storage
        .load_search_hits(&ranked)
        .expect("ranked result details");
    assert_eq!(
        loaded.fragments[&ranked[0].document_id],
        entry.entity.fragments()[0]
    );
    for rejected in [
        StorageSearchFilter {
            file_ids: Some(vec![second.id()]),
            ..filter.clone()
        },
        StorageSearchFilter {
            entity_ids: Some(vec![
                EntityId::new(first.id(), &Content::Text("missing".into()), &Range::Full)
                    .expect("entity id"),
            ]),
            ..filter.clone()
        },
        StorageSearchFilter {
            symbol_names: Some(vec!["quoted'\\name suffix".to_owned()]),
            ..filter.clone()
        },
        StorageSearchFilter {
            symbol_types: Some(vec![SymbolType::Value]),
            ..filter.clone()
        },
    ] {
        assert!(
            storage
                .search_fts("orchard", 10, Some(&rejected))
                .expect("FTS exclusion")
                .is_empty()
        );
        assert!(
            storage
                .search_vector(CollectionKind::Text, &[1.0, 0.0, 0.0], 10, Some(&rejected))
                .expect("ANN exclusion")
                .is_empty()
        );
    }
    assert_eq!(
        loaded.entities[entry.entity.id()].entity,
        entry.entity.search_projection()
    );
    let empty = StorageSearchFilter {
        file_ids: Some(Vec::new()),
        ..StorageSearchFilter::default()
    };
    assert!(
        storage
            .search_fts("orchard", 10, Some(&empty))
            .expect("empty filter")
            .is_empty()
    );
    assert!(
        storage
            .search_vector(CollectionKind::Text, &[1.0, 0.0, 0.0], 10, Some(&empty))
            .expect("empty filter")
            .is_empty()
    );

    storage
        .mark_file_failed(&first, "fixture extraction error")
        .expect("mark failed");
    assert!(
        storage
            .search_fts("数据库", 10, None)
            .expect("old content removed")
            .is_empty()
    );
    assert!(
        storage
            .search_vector(CollectionKind::Text, &entry.vector, 10, Some(&filter))
            .expect("old vector removed")
            .is_empty()
    );
    assert_eq!(
        storage.list_files().expect("files")[0]
            .index_status()
            .error(),
        Some("fixture extraction error")
    );
    storage
        .replace_fixture_file(&first, &[entry])
        .expect("retry failed file");
    storage.delete_file(second.id()).expect("delete file");
    storage.close().expect("close writer");
    assert_eq!(
        storage.list_files().expect_err("closed lease").code(),
        EngineError::RESOURCE_CLOSED
    );
    let reader = open(home, true);
    assert_eq!(reader.list_files().expect("reopened files").len(), 1);
    assert_eq!(
        reader
            .search_fts("数据库", 10, None)
            .expect("reopened FTS")
            .len(),
        1
    );
    assert_eq!(
        reader
            .search_vector(CollectionKind::Text, &[1.0, 0.0, 0.0], 10, None)
            .expect("reopened ANN")
            .len(),
        1
    );
    assert!(reader.delete_file(first.id()).is_err());
    let second_reader = open(home, true);
    reader.close().expect("close one reader");
    assert_eq!(
        second_reader
            .list_files()
            .expect("other lease survives")
            .len(),
        1
    );
    assert!(IndexStore::delete(home).is_err());
    second_reader.close().expect("close other reader");
    IndexStore::delete(home).expect("drop storage");
    assert!(!directory_exists(home).expect("absence"));
}

#[test]
fn deletion_rejects_an_external_storage_lock_and_succeeds_after_release() {
    let directory = tempfile::tempdir().expect("workspace");
    let home = directory.path().join("index");
    fs::create_dir(&home).expect("index directory");
    let record = home.join("record");
    fs::write(&record, b"preserve while locked").expect("stored record");

    let reader = acquire_storage_lock(IndexLayout::new(&home), true).expect("external reader lock");
    let error = IndexStore::delete(&home).expect_err("active reader prevents deletion");
    assert_eq!(error.code(), EngineError::RESOURCE_BUSY);
    assert_eq!(
        fs::read(&record).expect("preserved record"),
        b"preserve while locked"
    );
    drop(reader);

    IndexStore::delete(&home).expect("delete closed storage");
    assert!(!home.exists());
    IndexStore::delete(&home).expect("deletion is idempotent");
}

#[test]
fn close_preserves_failure_status() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let home = directory.path();
    let storage = open(home, false);
    let (file, entry) = fixture(Some(&storage), "source", "orchard", vec![1.0, 0.0, 0.0]);
    let (failed, _) = fixture(Some(&storage), "failed", "unreadable", vec![0.0, 1.0, 0.0]);
    storage
        .replace_fixture_file(&file, &[entry])
        .expect("small write");
    storage
        .mark_file_failed(&failed, "fixture failure")
        .expect("failed source");
    storage.close().expect("close storage");
    storage.close().expect("close is idempotent");
    drop(storage);

    let reader = open(home, true);
    assert_eq!(
        reader
            .search_fts("orchard", 10, None)
            .expect("finalized source")
            .len(),
        1
    );
    let files = reader.list_files().expect("finalized file status");
    let stored = files
        .iter()
        .find(|file| file.id() == failed.id())
        .expect("failed source remains");
    let status = stored.index_status();
    assert_eq!(status.error(), Some("fixture failure"));
    assert_eq!(status.indexed_epoch_ms(), None);
    reader.close().expect("close reader");
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "verify invalid writes leave the same writer usable"
)]
fn rejects_invalid_writes_without_poisoning_storage() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let home = directory.path();
    let storage = open(home, false);
    let (file, mut entry) = fixture(
        Some(&storage),
        "source",
        "healthy document",
        vec![1.0, 0.0, 0.0],
    );
    for invalid in [vec![1.0], vec![f32::NAN, 0.0, 0.0]] {
        entry.vector = invalid;
        assert_eq!(
            storage
                .replace_fixture_file(&file, std::slice::from_ref(&entry))
                .expect_err("invalid vector")
                .code(),
            EngineError::INVALID_ARGUMENT
        );
        assert!(
            storage
                .list_files()
                .expect("storage still usable")
                .is_empty()
        );
    }
    entry.vector = vec![1.0, 0.0, 0.0];
    storage
        .replace_fixture_file(&file, std::slice::from_ref(&entry))
        .expect("valid write after rejections");
    let healthy_files = storage.list_files().expect("healthy file records");
    entry.vector = vec![1.0];
    assert_eq!(
        storage
            .replace_fixture_file(&file, &[entry])
            .expect_err("invalid replacement of source")
            .code(),
        EngineError::INVALID_ARGUMENT
    );
    assert_eq!(
        storage.list_files().expect("preserved file records"),
        healthy_files
    );
    assert_eq!(
        storage
            .search_fts("healthy", 10, None)
            .expect("invalid input leaves accepted writes readable")
            .len(),
        1
    );
    assert!(
        IndexStore::open(WorkspaceIndexStorageOptions::ReadOnly {
            graph_enabled: true,
            storage_path: home.to_owned(),
        })
        .is_err(),
        "readers cannot open during a writer lease"
    );
    storage.close().expect("close writer");
    let mut incompatible = schema();
    {
        let mut metadata = serde_json::to_value(&incompatible).expect("model metadata");
        metadata["dimension"] = serde_json::json!(4);
        incompatible = serde_json::from_value(metadata).expect("valid model metadata");
    }
    assert!(
        IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            fts: crate::domain::FtsConfig::default(),
            graph_enabled: false,
            storage_path: home.to_owned(),
            indexes: vec![ContentIndex::text(incompatible)],
        })
        .is_err()
    );
    let storage = open(home, false);
    assert_eq!(
        storage
            .list_files()
            .expect("schema rejection preserved index")
            .len(),
        1
    );
    storage.close().expect("close writer");
}

#[test]
fn persists_zero_cosine_vector_without_failing_its_file() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let writer = open(directory.path(), false);
    let (file, entry) = fixture(
        Some(&writer),
        "zero",
        "hexadecimal shading data",
        vec![0.0, 0.0, 0.0],
    );
    writer
        .replace_fixture_file(&file, &[entry])
        .expect("zvec accepts a zero vector");
    writer.close().expect("persist zero vector");

    let reader = open(directory.path(), true);
    let files = reader.list_files().expect("read indexed file");
    assert_eq!(files.len(), 1);
    assert!(files[0].index_status().is_indexed());
    assert_eq!(
        reader
            .search_fts("hexadecimal", 10, None)
            .expect("search text from zero-vector fragment")
            .len(),
        1
    );
    reader.close().expect("close reader");
}

#[test]
fn invalid_file_states_and_owners_leave_storage_unchanged() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let storage = open(directory.path(), false);
    let (file, entry) = fixture(
        Some(&storage),
        "state",
        "source content",
        vec![1.0, 0.0, 0.0],
    );
    let mut unread = file.clone();
    unread
        .set_snapshot(FileSnapshot {
            content_hash: None,
            ..unread.snapshot().clone()
        })
        .expect("unread file snapshot");
    assert!(
        storage
            .replace_fixture_file(&unread, std::slice::from_ref(&entry))
            .is_err()
    );
    let other = FileRecord::new(
        FileId::new(99),
        file.relative_path().clone(),
        file.snapshot().clone(),
        file.index_status().clone(),
    )
    .expect("file record");
    assert!(
        storage
            .replace_fixture_file(&other, std::slice::from_ref(&entry))
            .is_err()
    );
    let mut duplicate_entity = entry.clone();
    duplicate_entity.entity = Entity::new(
        entry.entity.id().clone(),
        entry.entity.file_id(),
        entry.entity.source_range(),
        entry.entity.content().clone(),
        entry.entity.metadata().cloned(),
        vec![EntityFragment {
            id: FragmentId::new(entry.entity.id(), 1),
            range: Range::Full,
        }],
    )
    .expect("valid entity with duplicate ID");
    let mut duplicate_fragment = entry.clone();
    duplicate_fragment.entity = Entity::new(
        EntityId::new(file.id(), &Content::Text("other".into()), &Range::Full).expect("entity id"),
        entry.entity.file_id(),
        entry.entity.source_range(),
        entry.entity.content().clone(),
        entry.entity.metadata().cloned(),
        entry.entity.fragments().to_vec(),
    )
    .expect("valid entity with duplicate fragment ID");
    for (duplicate, expected_error) in [
        (duplicate_entity, "duplicate entity id"),
        (duplicate_fragment, "duplicate fragment id"),
    ] {
        let error = storage
            .replace_fixture_file(&file, &[entry.clone(), duplicate])
            .expect_err("canonical IDs must be unique across the batch");
        assert_eq!(error.message(), expected_error);
    }
    let (entities, entries) = fixture_records(std::slice::from_ref(&entry));
    let mut wrong_owner = entries[0].clone();
    wrong_owner.entity_id =
        EntityId::new(file.id(), &Content::Text("unrelated".into()), &Range::Full)
            .expect("entity id");
    let mut unknown_fragment = entries[0].clone();
    unknown_fragment.fragment_id = FragmentId::new(entry.entity.id(), 1);
    for invalid in [
        vec![],
        vec![entries[0].clone(), entries[0].clone()],
        vec![wrong_owner],
        vec![unknown_fragment],
    ] {
        assert!(
            storage.replace_file(&file, &entities, &invalid).is_err(),
            "every canonical fragment requires exactly one projection of its owner"
        );
    }
    assert!(storage.list_files().expect("no partial records").is_empty());
    storage
        .replace_fixture_file(&file, &[])
        .expect("successful empty extraction");
    storage.close().expect("close empty storage");
    let reader = open(directory.path(), true);
    let files = reader.list_files().expect("read empty indexed source");
    assert_eq!(files.len(), 1);
    assert!(files[0].index_status().is_indexed());
    assert_eq!(files[0].index_status().entity_count(), 0);
    assert_eq!(files[0].snapshot(), file.snapshot());
    reader.close().expect("close reader");
}

#[test]
fn writes_fragments_across_native_batch_boundaries() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let home = directory.path();
    let storage = open(home, false);
    let (file, prototype) = fixture(Some(&storage), "batch", "harvest", vec![1.0, 0.0, 0.0]);
    let entries = (0..1025)
        .map(|index| {
            let entity = fixture_entity(
                file.id(),
                Content::Text(format!("harvest {index}")),
                prototype.entity.metadata().cloned(),
            );
            FixtureEntity {
                model: "fixture/fixture-model".into(),
                entity,
                vector: prototype.vector.clone(),
                fts_text: prototype.fts_text.clone(),
            }
        })
        .collect::<Vec<_>>();
    storage
        .replace_fixture_file(&file, &entries)
        .expect("batched write");
    let last = entries.last().expect("last batch entry");
    let filter = StorageSearchFilter {
        entity_ids: Some(vec![last.entity.id().clone()]),
        ..StorageSearchFilter::default()
    };
    assert_eq!(
        storage
            .search_fts("harvest", 1030, None)
            .expect("all batches")
            .len(),
        entries.len()
    );
    let hits = storage
        .search_vector(CollectionKind::Text, &prototype.vector, 10, Some(&filter))
        .expect("last batch ANN");
    assert_eq!(hits.len(), 1);
    let loaded = storage
        .load_search_hits(&hits)
        .expect("last batch result details");
    assert_eq!(
        loaded.fragments[&hits[0].document_id],
        last.entity.fragments()[0]
    );
    storage
        .replace_fixture_file(&file, &[])
        .expect("replace with empty file");
    assert!(
        storage
            .search_fts("harvest", 10, None)
            .expect("no stale fragments")
            .is_empty()
    );
    assert!(
        storage
            .search_vector(CollectionKind::Text, &prototype.vector, 10, Some(&filter))
            .expect("no stale vector")
            .is_empty()
    );
    storage.close().expect("close storage");
}

#[cfg(unix)]
#[test]
fn reopened_readers_detect_non_unicode_names_without_loading_the_allocation_cache() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let temporary = tempfile::tempdir().expect("workspace");
    let storage = open(temporary.path(), false);
    let (file, _) = fixture(None, "native", "source", vec![1.0, 0.0, 0.0]);
    let relative_path =
        SourcePath::new(OsString::from_vec(b"src/\xff.rs".to_vec())).expect("native path");
    let id = storage
        .resolve_file_ids(&[relative_path.to_path_buf()])
        .expect("ID")[0];
    let file = FileRecord::new(
        id,
        relative_path,
        file.snapshot().clone(),
        file.index_status().clone(),
    )
    .expect("file record");
    storage
        .mark_file_failed(&file, "fixture")
        .expect("file record");
    assert!(storage.has_non_unicode_file_names().expect("writer"));
    storage.close().expect("close storage");
    let reader = open(temporary.path(), true);
    assert!(reader.has_non_unicode_file_names().expect("reader"));
    reader.close().expect("close");
    let writer = open(temporary.path(), false);
    writer.delete_file(file.id()).expect("delete");
    writer.close().expect("close storage");
    let reader = open(temporary.path(), true);
    assert!(!reader.has_non_unicode_file_names().expect("empty reader"));
    reader.close().expect("close");
}

#[test]
fn directory_collection_preserves_membership_after_reopen_and_replacement() {
    let home = tempfile::tempdir().expect("workspace");
    let storage = open(home.path(), false);
    let (file, entry) = file_at(&storage, "src/nested/file.rs");
    storage
        .replace_fixture_file(&file, &[entry])
        .expect("indexed source");
    storage.close().expect("close storage");
    assert!(home.path().join("directories").is_dir());
    let filter = StorageSearchFilter {
        path: Some(StoragePathFilter::Directory(
            crate::domain::SourcePath::new("src").expect("path"),
        )),
        ..StorageSearchFilter::default()
    };
    let reader = open(home.path(), true);
    assert_eq!(
        reader
            .search_fts("orchard", 10, Some(&filter))
            .expect("directory query")
            .len(),
        1
    );
    reader.close().expect("close reader");
    let writer = open(home.path(), false);
    let (_, entry) = file_at(&writer, "src/nested/file.rs");
    writer
        .replace_fixture_file(&file, &[entry])
        .expect("reindex source");
    writer.close().expect("close recovered storage");
    let reader = open(home.path(), true);
    assert_eq!(
        reader
            .search_fts("orchard", 10, Some(&filter))
            .expect("recovered directory query")
            .len(),
        1
    );
    reader.close().expect("close reader");
}

fn multi_model_schema() -> Vec<ContentIndex> {
    let text = schema();
    let mut vision = schema();
    {
        let mut metadata = serde_json::to_value(&vision).expect("model metadata");
        metadata["model"]["name"] = serde_json::json!("vision");
        vision = serde_json::from_value(metadata).expect("valid model metadata");
    }
    {
        let mut metadata = serde_json::to_value(&vision).expect("model metadata");
        metadata["dimension"] = serde_json::json!(2);
        vision = serde_json::from_value(metadata).expect("valid model metadata");
    }
    vec![
        ContentIndex::text(text),
        ContentIndex {
            kind: CollectionKind::Image,
            embedding: vision,
        },
    ]
}

fn open_multi_model(path: &Path) -> IndexStore {
    IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        fts: crate::domain::FtsConfig::default(),
        graph_enabled: false,
        storage_path: path.to_owned(),
        indexes: multi_model_schema(),
    })
    .expect("multi-model storage")
}

fn multi_model_file(storage: &IndexStore) -> (FileRecord, Vec<FixtureEntity>) {
    let (file, text) = fixture(
        Some(storage),
        "nested/mixed",
        "orchard text",
        vec![1.0, 0.0, 0.0],
    );
    let mut image = text.clone();
    image.model = "fixture/vision".into();
    image.vector = vec![0.0, 1.0];
    let content = Content::Image(
        crate::domain::ImageContent::new(vec![1, 2, 3], crate::domain::FileFormat::Png)
            .expect("image"),
    );
    image.entity = fixture_entity(file.id(), content, image.entity.metadata().cloned());
    image.fts_text = "quoted'\\name\0suffix\n[image:png]\n".into();
    (file, vec![text, image])
}

fn vector_index_completeness(storage: &IndexStore, kind: CollectionKind) -> f32 {
    storage
        .read(|state| {
            let stats = state
                .fragments
                .collection(kind)?
                .stats()
                .expect("native index statistics");
            assert_eq!(stats.indexes.len(), 1);
            Ok(stats.indexes[0].completeness)
        })
        .expect("vector index completeness")
}

#[test]
fn parallel_optimization_joins_every_collection_after_success_or_failure() {
    use std::sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    };

    for fail in [false, true] {
        let started = Barrier::new(4);
        let completed = AtomicUsize::new(0);
        let optimize = |index| {
            started.wait();
            completed.fetch_add(1, Ordering::SeqCst);
            if fail && index == 0 {
                Err(EngineError::storage_failure("injected optimize failure"))
            } else {
                Ok(())
            }
        };
        let result =
            optimize_collections([&|| optimize(0), &|| optimize(1), &|| optimize(2), &|| {
                optimize(3)
            }]);
        assert_eq!(completed.load(Ordering::SeqCst), 4);
        if fail {
            assert!(
                result
                    .expect_err("optimize failure")
                    .message()
                    .contains("injected")
            );
        } else {
            result.expect("all collections optimized");
        }
    }
}

#[test]
fn partial_optimization_is_retried_on_the_same_store_and_after_reopening() {
    for reopen in [false, true] {
        let home = tempfile::tempdir().expect("workspace");
        let writer = open(home.path(), false);
        let (file, entry) = fixture(Some(&writer), "source", "orchard", vec![1.0, 0.0, 0.0]);
        writer.replace_fixture_file(&file, &[entry]).expect("file");
        writer.close().expect("flush without optimizing");

        let writer = open(home.path(), false);
        assert!(vector_index_completeness(&writer, CollectionKind::Text) < 1.0);
        let error = writer
            .finalize_writes_with(|state| {
                optimize_collections([
                    &|| state.directories.optimize(),
                    &|| state.entities.optimize(),
                    &|| {
                        Err(EngineError::storage_failure(
                            "injected files optimize failure",
                        ))
                    },
                    &|| state.fragments.optimize(),
                ])
            })
            .expect_err("one collection failed");
        assert!(error.message().contains("injected"));
        assert!(vector_index_completeness(&writer, CollectionKind::Text) >= 1.0);

        let writer = if reopen {
            writer.close().expect("close after partial failure");
            open(home.path(), false)
        } else {
            writer
        };
        let mut retried = false;
        writer
            .finalize_writes_with(|state| {
                retried = true;
                optimize_collections([
                    &|| state.directories.optimize(),
                    &|| state.entities.optimize(),
                    &|| state.files.optimize(),
                    &|| state.fragments.optimize(),
                ])
            })
            .expect("retry partial optimization");
        assert!(retried, "retry skipped (reopen={reopen})");
        writer.close().expect("close after success");

        let writer = open(home.path(), false);
        writer
            .finalize_writes_with(|_| panic!("successful optimization must not repeat"))
            .expect("completed optimization survives reopening");
        assert_eq!(
            writer.search_fts("orchard", 10, None).expect("FTS").len(),
            1
        );
        writer.close().expect("close verified store");
    }
}

#[test]
fn finalization_builds_every_model_index_in_reopened_flush_only_storage() {
    let home = tempfile::tempdir().expect("workspace");
    let writer = open_multi_model(home.path());
    let (file, entries) = multi_model_file(&writer);
    writer
        .replace_fixture_file(&file, &entries)
        .expect("complete file");
    writer.close().expect("flush without optimizing");

    let writer = open_multi_model(home.path());
    for entry in &entries {
        assert!(
            vector_index_completeness(&writer, CollectionKind::from(entry.entity.content().kind()))
                < 1.0
        );
    }
    writer.finalize_writes().expect("finish existing indexes");
    writer.finalize_writes().expect("unchanged finalization");
    writer.close().expect("close optimized writer");

    let reader = open(home.path(), true);
    for entry in &entries {
        assert!(
            vector_index_completeness(&reader, CollectionKind::from(entry.entity.content().kind()))
                >= 1.0
        );
        let hits = reader
            .search_vector(
                CollectionKind::from(entry.entity.content().kind()),
                &entry.vector,
                10,
                None,
            )
            .expect("optimized model retrieval");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].document_id, entry.entity.fragments()[0].id.as_str());
    }
    assert_eq!(reader.search_fts("name", 10, None).expect("FTS").len(), 1);
    reader.close().expect("close reader");
}

#[test]
fn finalization_preserves_replacements_and_deletions_after_reopen() {
    let home = tempfile::tempdir().expect("workspace");
    let writer = open(home.path(), false);
    let (first, entry) = fixture(Some(&writer), "first", "orchard", vec![1.0, 0.0, 0.0]);
    let (second, other) = fixture(Some(&writer), "second", "vineyard", vec![0.0, 1.0, 0.0]);
    writer
        .replace_fixture_file(&first, &[entry])
        .expect("first");
    writer
        .replace_fixture_file(&second, &[other])
        .expect("second");
    writer.finalize_writes().expect("build initial indexes");
    let (replacement, entry) = fixture(Some(&writer), "first", "meadow", vec![0.0, 0.0, 1.0]);
    writer
        .replace_fixture_file(&replacement, &[entry])
        .expect("replacement");
    writer.delete_file(second.id()).expect("deletion");
    writer
        .finalize_writes()
        .expect("defer optimize for a small change");
    writer.close().expect("close writer");

    let reader = open(home.path(), true);
    assert!(vector_index_completeness(&reader, CollectionKind::Text) < 1.0);
    for removed in ["orchard", "vineyard"] {
        assert!(
            reader
                .search_fts(removed, 10, None)
                .expect("removed FTS")
                .is_empty()
        );
    }
    let hits = reader
        .search_fts("meadow", 10, None)
        .expect("replacement FTS");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].file_id, first.id());
    let vectors = reader
        .search_vector(CollectionKind::Text, &[0.0, 0.0, 1.0], 10, None)
        .expect("replacement vector");
    assert_eq!(vectors.len(), 1);
    assert_eq!(vectors[0].document_id, hits[0].document_id);
    reader.close().expect("close reader");
}

#[test]
fn collection_kinds_partition_fragments_and_failed_files_clear_every_partition() {
    let home = tempfile::tempdir().expect("workspace");
    let writer = open_multi_model(home.path());
    let (file, entries) = multi_model_file(&writer);
    writer
        .replace_fixture_file(&file, &entries)
        .expect("complete file");
    writer.close().expect("close storage");

    let storage_path = home.path();
    let mut collections = fs::read_dir(storage_path)
        .expect("storage layout")
        .map(|entry| entry.expect("directory entry"))
        .filter(|entry| entry.file_type().expect("type").is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    collections.sort();
    assert_eq!(
        collections,
        ["directories", "entities", "files", "image", "text"],
        "three canonical collections and two retrieval collections"
    );

    let reader = open(home.path(), true);
    for (model, vector, id) in [
        (
            CollectionKind::Text,
            vec![1.0, 0.0, 0.0],
            entries[0].entity.fragments()[0].id.as_str(),
        ),
        (
            CollectionKind::Image,
            vec![0.0, 1.0],
            entries[1].entity.fragments()[0].id.as_str(),
        ),
    ] {
        let hits = reader
            .search_vector(model, &vector, 10, None)
            .expect("partition query");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].document_id, id);
        let loaded = reader.load_search_hits(&hits).expect("canonical fragment");
        assert_eq!(loaded.fragments[id].id.as_str(), id);
        if model == CollectionKind::Image {
            assert_eq!(
                loaded.entities[&hits[0].entity_id].entity.content(),
                entries[1].entity.search_projection().content()
            );
        }
    }
    assert!(
        reader
            .search_vector(CollectionKind::Text, &[1.0, 0.0], 10, None)
            .is_err()
    );
    assert!(
        reader
            .search_vector(CollectionKind::Image, &[1.0, 0.0, 0.0], 10, None)
            .is_err()
    );
    // Image metadata must never enter the shared text corpus.
    let hits = reader.search_fts("name", 10, None).expect("text FTS");
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0].document_id,
        entries[0].entity.fragments()[0].id.as_str()
    );
    reader.close().expect("close reader");

    let writer = open_multi_model(home.path());
    writer
        .mark_file_failed(&file, "vision request failed")
        .expect("file failure");
    let failed = writer.list_files().expect("failed files");
    assert!(
        matches!(failed[0].index_status(), FileIndexStatus::Failed { error } if error == "vision request failed")
    );
    assert!(
        writer
            .search_fts("name", 10, None)
            .expect("no FTS remnants")
            .is_empty()
    );
    for entry in &entries {
        assert!(
            writer
                .search_vector(
                    CollectionKind::from(entry.entity.content().kind()),
                    &entry.vector,
                    10,
                    None
                )
                .expect("no vector remnants")
                .is_empty()
        );
    }
    writer.close().expect("persist failure");
    let native = open(home.path(), true);
    assert_eq!(native.list_files().expect("failure remains").len(), 1);
    let loaded = native
        .load_search_hits(&hits)
        .expect("removed canonical entities are skipped");
    assert!(loaded.entities.is_empty());
    assert!(loaded.fragments.is_empty());
}

#[test]
fn duplicate_collection_kinds_are_rejected_before_opening_storage() {
    let home = tempfile::tempdir().expect("workspace");
    let indexes = vec![ContentIndex::text(schema()), ContentIndex::text(schema())];
    let error = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        fts: crate::domain::FtsConfig::default(),
        graph_enabled: false,
        storage_path: home.path().to_owned(),
        indexes: indexes.clone(),
    })
    .err()
    .expect("colliding collection names");
    assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
    assert!(error.message().contains("duplicate text collection"));
    assert_eq!(
        fs::read_dir(home.path())
            .expect("untouched storage")
            .count(),
        0
    );

    fs::write(
        home.path().join("schema.json"),
        serde_json::to_vec(&SchemaRecord::new(
            &indexes,
            crate::domain::FtsConfig::default(),
        ))
        .expect("descriptor JSON"),
    )
    .expect("write conflicting schema");
    let error = IndexStore::open(WorkspaceIndexStorageOptions::ReadOnly {
        graph_enabled: true,
        storage_path: home.path().to_owned(),
    })
    .err()
    .expect("stored collection names also require validation");
    assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
    assert!(error.message().contains("duplicate text collection"));
    assert!(!home.path().join("text").exists());
}

#[test]
fn model_set_changes_require_rebuild_and_order_does_not() {
    let home = tempfile::tempdir().expect("workspace");
    open_multi_model(home.path())
        .close()
        .expect("close storage");
    let mut reversed = multi_model_schema();
    reversed.reverse();
    IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        fts: crate::domain::FtsConfig::default(),
        graph_enabled: false,
        storage_path: home.path().to_owned(),
        indexes: reversed,
    })
    .expect("same models in different order")
    .close()
    .expect("close");
    for indexes in [
        vec![ContentIndex::text(schema())],
        vec![ContentIndex::text(schema()), ContentIndex::text(schema())],
    ] {
        assert!(
            IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
                fts: crate::domain::FtsConfig::default(),
                graph_enabled: false,
                storage_path: home.path().to_owned(),
                indexes,
            })
            .is_err()
        );
    }
}

#[test]
fn deleting_the_highest_id_does_not_reuse_it_after_reopen() {
    let root = tempfile::tempdir().expect("workspace");
    let store = open(root.path(), false);
    let (first, first_entry) = file_at(&store, "first.txt");
    let (last, last_entry) = file_at(&store, "last.txt");
    store
        .replace_fixture_file(&first, &[first_entry])
        .expect("first");
    store
        .replace_fixture_file(&last, &[last_entry])
        .expect("last");
    store.delete_file(last.id()).expect("delete highest ID");
    store.close().expect("close");

    let reopened = open(root.path(), false);
    let next = reopened
        .resolve_file_ids(&["next.txt".into()])
        .expect("next")[0];
    assert!(next > last.id());
    reopened
        .delete_file(first.id())
        .expect("delete remaining file");
    reopened.close().expect("close empty index");
    let empty = open(root.path(), false);
    assert!(empty.list_files().expect("files").is_empty());
    let fresh = empty
        .resolve_file_ids(&["fresh.txt".into()])
        .expect("fresh")[0];
    assert!(fresh > next);
    empty.close().expect("close");
}

#[test]
fn relocated_storage_preserves_identity_and_updates_only_the_snapshot() {
    let root = tempfile::tempdir().expect("workspace");
    let original = root.path().join("original");
    let relocated = root.path().join("relocated");
    let store = open(&original, false);
    let (file, entry) = file_at(&store, "rooms/客厅/design.txt");
    store
        .replace_fixture_file(&file, std::slice::from_ref(&entry))
        .expect("file");
    let reserved = store
        .resolve_file_ids(&["pending.txt".into()])
        .expect("reserve")[0];
    store.close().expect("close");
    fs::rename(&original, &relocated).expect("move index");

    let writer = open(&relocated, false);
    assert_eq!(
        writer
            .resolve_file_ids(&[file.relative_path().to_path_buf()])
            .expect("same ID"),
        [file.id()]
    );
    let filter = StorageSearchFilter {
        path: Some(StoragePathFilter::Directory(
            SourcePath::new("rooms/客厅").expect("directory"),
        )),
        ..StorageSearchFilter::default()
    };
    let hits = writer
        .search_fts("orchard", 10, Some(&filter))
        .expect("directory query");
    assert_eq!(hits.len(), 1);
    let stored = writer.load_search_hits(&hits).expect("entity");
    assert_eq!(
        stored.entities[entry.entity.id()].entity,
        entry.entity.search_projection()
    );
    let mut refreshed = stored.entities[entry.entity.id()].file.clone();
    refreshed
        .set_snapshot(FileSnapshot {
            modified_epoch_ms: Some(123_456),
            ..refreshed.snapshot().clone()
        })
        .expect("snapshot");
    writer
        .update_file_snapshot(&refreshed)
        .expect("refresh timestamp");
    let updated = writer.load_search_hits(&hits).expect("preserved entity");
    assert_eq!(updated.entities[entry.entity.id()].file, refreshed);
    assert_eq!(
        updated.entities[entry.entity.id()].entity,
        entry.entity.search_projection()
    );
    assert_eq!(
        writer.list_file_attributes().expect("attributes")[0].modified_epoch_ms,
        Some(123_456)
    );
    let mut changed = refreshed.clone();
    changed
        .set_snapshot(FileSnapshot {
            content_hash: Some("different content".into()),
            ..changed.snapshot().clone()
        })
        .expect("different content");
    assert!(writer.update_file_snapshot(&changed).is_err());
    let mut changed = refreshed.clone();
    changed
        .set_snapshot(FileSnapshot {
            size_bytes: changed.snapshot().size_bytes + 1,
            ..changed.snapshot().clone()
        })
        .expect("different size");
    assert!(writer.update_file_snapshot(&changed).is_err());
    assert_eq!(
        writer.load_search_hits(&hits).expect("unchanged").entities[entry.entity.id()].file,
        refreshed
    );
    let next = writer
        .resolve_file_ids(&["new.txt".into()])
        .expect("new ID")[0];
    assert!(next > reserved);
    writer.close().expect("close");
    let reader = open(&relocated, true);
    assert_eq!(
        reader.list_files().expect("persisted snapshot"),
        [refreshed]
    );
    reader.close().expect("close reader");
}

#[test]
fn native_path_schema_requires_rebuild_without_mutating_collections() {
    let root = tempfile::tempdir().expect("workspace");
    let bytes =
        serde_json::to_vec(&serde_json::json!({"embeddings": [schema()]})).expect("old schema");
    let path = root.path().join("schema.json");
    fs::write(&path, &bytes).expect("old descriptor");
    for options in [
        WorkspaceIndexStorageOptions::ReadOnly {
            graph_enabled: true,
            storage_path: root.path().to_owned(),
        },
        WorkspaceIndexStorageOptions::ReadWrite {
            fts: crate::domain::FtsConfig::default(),
            graph_enabled: false,
            storage_path: root.path().to_owned(),
            indexes: vec![ContentIndex::text(schema())],
        },
    ] {
        let error = IndexStore::open(options)
            .err()
            .expect("reject old encoding");
        assert!(error.message().contains("rebuild the index"));
        assert_eq!(fs::read(&path).expect("unchanged descriptor"), bytes);
        assert!(!root.path().join("files").exists());
    }
}

#[test]
fn missing_or_malformed_collections_are_not_recreated() {
    let root = tempfile::tempdir().expect("workspace");
    open(root.path(), false).close().expect("create index");
    let missing = root.path().join("directories");
    fs::remove_dir_all(&missing).expect("remove collection");
    for malformed in [false, true] {
        if malformed {
            fs::write(&missing, b"not a directory").expect("invalid collection entry");
        }
        for options in [
            WorkspaceIndexStorageOptions::ReadOnly {
                graph_enabled: true,
                storage_path: root.path().to_owned(),
            },
            WorkspaceIndexStorageOptions::ReadWrite {
                fts: crate::domain::FtsConfig::default(),
                graph_enabled: false,
                storage_path: root.path().to_owned(),
                indexes: vec![ContentIndex::text(schema())],
            },
        ] {
            let error = IndexStore::open(options)
                .err()
                .expect("reject incomplete storage");
            if malformed {
                assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
                assert_eq!(
                    fs::read(&missing).expect("unchanged entry"),
                    b"not a directory"
                );
            } else {
                assert!(error.message().contains("rebuild the index"));
                assert!(!missing.exists());
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn critical_storage_symlinks_are_rejected_before_opening_the_target() {
    let root = tempfile::tempdir().expect("workspace");
    let outside = root.path().join("outside");
    fs::create_dir(&outside).expect("outside");
    for name in [
        "storage.lock",
        "schema.json",
        "file-ids.json",
        "optimize.pending",
    ] {
        let index = root.path().join(name.replace('.', "-"));
        fs::create_dir(&index).expect("index directory");
        if matches!(name, "file-ids.json" | "optimize.pending") {
            open(&index, false).close().expect("create index");
            if name == "file-ids.json" {
                fs::remove_file(index.join(name)).expect("remove allocation");
            }
        }
        let target = outside.join(name);
        fs::write(&target, "preserve").expect("outside record");
        std::os::unix::fs::symlink(&target, index.join(name)).expect("alias");
        let error = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            fts: crate::domain::FtsConfig::default(),
            graph_enabled: false,
            storage_path: index,
            indexes: vec![ContentIndex::text(schema())],
        })
        .err()
        .expect("reject storage alias");
        assert!(error.message().contains("symbolic link"));
        assert_eq!(
            fs::read_to_string(target).expect("preserved target"),
            "preserve"
        );
    }
}

// --- Cross-file resolution ---

/// Writes one code file whose single entity declares `symbol` under `path`.
/// The path fixes the file language, so pending refs carry it to the resolver.
fn index_code_file(
    storage: &IndexStore,
    path: &str,
    text: &str,
    symbol: &str,
    graph: FileGraphResult,
) -> FileId {
    let (mut file, entry) = fixture(None, "code", text, vec![1.0, 0.0, 0.0]);
    let relative_path = SourcePath::new(path).expect("source path");
    let id = storage
        .resolve_file_ids(&[relative_path.to_path_buf()])
        .expect("reserve file ID")[0];
    file = FileRecord::new(
        id,
        relative_path,
        file.snapshot().clone(),
        FileIndexStatus::Indexed {
            indexed_epoch_ms: 1,
            entity_count: 1,
        },
    )
    .expect("file record");
    let entity = fixture_entity(
        id,
        Content::Code(text.to_owned()),
        Some(EntityMetadata::Code(CodeMetadata {
            symbol_type: Some(SymbolType::Function),
            symbol_name: Some(symbol.to_owned()),
            scope: None,
            signature: None,
            visibility: None,
            language: None,
            documentation: None,
            arity: Some(0),
            is_exported: true,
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
    );
    let graph = FileGraphResult {
        nodes: vec![FileGraphNode {
            id: entity.id().as_str().to_owned(),
            kind: SymbolType::Function,
            name: Some(symbol.to_owned()),
            qualified_name: symbol.to_owned(),
            language: "rust".to_owned(),
            range: None,
            signature: None,
            doc: None,
            arity: Some(0),
            visibility: None,
            is_exported: true,
            is_declaration: false,
        }],
        pending_refs: graph
            .pending_refs
            .into_iter()
            .map(|mut reference| {
                // Callers spell the file endpoint as `self`; resolve it here.
                if reference.owner_id == SELF_ENDPOINT {
                    reference.owner_id = format!("f{}", id.get());
                }
                reference
            })
            .collect(),
        ..graph
    };
    let fixture = FixtureEntity {
        model: entry.model,
        vector: entry.vector,
        fts_text: entry.fts_text,
        entity,
    };
    let (entities, entries) = fixture_records(std::slice::from_ref(&fixture));
    storage
        .replace_file_with_graph(&file, &entities, &entries, &graph)
        .expect("index code file");
    id
}

fn call_reference(owner: &str, name: &str) -> PendingRef {
    PendingRef {
        owner_id: owner.to_owned(),
        ref_name: name.to_owned(),
        receiver_name: None,
        ref_kind: GraphEdgeKind::Calls,
        arity: Some(0),
        line: 2,
        column: 0,
        status: PendingRefStatus::Pending,
        metadata: std::collections::BTreeMap::new(),
    }
}

fn import_reference(owner: &str, specifier: &str) -> PendingRef {
    PendingRef {
        ref_kind: GraphEdgeKind::Imports,
        metadata: std::collections::BTreeMap::new(),
        ..call_reference(owner, specifier)
    }
}

/// Pending refs addressed to the file itself use this placeholder; the writer
/// requires the real `f{file_id}` endpoint as owner.
const SELF_ENDPOINT: &str = "self";

/// Resolved outgoing edges of one file endpoint, read back from the graph.
fn resolved_edges(storage: &IndexStore, file: FileId) -> Vec<crate::domain::FileEdge> {
    storage
        .read(|state| {
            state
                .graph
                .as_ref()
                .expect("readable graph")
                .neighborhood(
                    &format!("f{}", file.get()),
                    crate::storage::graph::Direction::Out,
                    None,
                )
                .map_err(graph_error)
        })
        .expect("read resolved edges")
}

#[test]
fn resolver_binds_workspace_unique_cross_file_call() {
    let home = tempfile::tempdir().expect("workspace");
    let storage = open_graph(home.path());
    index_code_file(
        &storage,
        "src/lib.rs",
        "fn helper() {}",
        "helper",
        FileGraphResult::default(),
    );
    let caller = index_code_file(
        &storage,
        "src/main.rs",
        "fn run() { helper() }",
        "run",
        FileGraphResult {
            pending_refs: vec![call_reference(SELF_ENDPOINT, "helper")],
            ..FileGraphResult::default()
        },
    );
    let sweep = resolve_pending(&storage, None, None).expect("sweep");
    assert_eq!(sweep.scanned, 1);
    assert_eq!(sweep.resolved, 1);
    assert_eq!(sweep.failed, 0);
    assert!(
        storage
            .list_pending_refs(10, 0, &storage.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .is_empty()
    );
    // The call binds onto the definition's entity, not its file endpoint.
    let edges = resolved_edges(&storage, caller);
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].kind, GraphEdgeKind::Calls);
    assert_ne!(edges[0].target, format!("f{}", caller.get()));
    assert_eq!(edges[0].provenance, EdgeProvenance::WorkspaceUnique);
}

#[test]
fn resolver_maps_relative_import_onto_file_endpoint() {
    let home = tempfile::tempdir().expect("workspace");
    let storage = open_graph(home.path());
    let lib = index_code_file(
        &storage,
        "src/a.ts",
        "export function work() {}",
        "work",
        FileGraphResult::default(),
    );
    let importer = index_code_file(
        &storage,
        "src/b.ts",
        "import { work } from './a'",
        "main",
        FileGraphResult {
            pending_refs: vec![import_reference(SELF_ENDPOINT, "./a")],
            ..FileGraphResult::default()
        },
    );
    let sweep = resolve_pending(&storage, None, None).expect("sweep");
    assert_eq!(sweep.resolved, 1);
    assert_eq!(sweep.failed, 0);
    // The target is the file endpoint of the imported module.
    let edges = resolved_edges(&storage, importer);
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].kind, GraphEdgeKind::Imports);
    assert_eq!(edges[0].target, format!("f{}", lib.get()));
    assert_eq!(edges[0].provenance, EdgeProvenance::ImportScoped);
}

#[test]
fn resolver_fails_import_of_missing_package() {
    let home = tempfile::tempdir().expect("workspace");
    let storage = open_graph(home.path());
    index_code_file(
        &storage,
        "src/b.ts",
        "import react from 'react'",
        "main",
        FileGraphResult {
            pending_refs: vec![import_reference(SELF_ENDPOINT, "react")],
            ..FileGraphResult::default()
        },
    );
    let sweep = resolve_pending(&storage, None, None).expect("sweep");
    assert_eq!(sweep.resolved, 0);
    assert_eq!(sweep.failed, 1);
    assert!(
        storage
            .list_pending_refs(10, 0, &storage.resolution_snapshot(None).expect("snapshot"))
            .expect("queue")
            .refs
            .is_empty()
    );
}

#[test]
fn resolver_records_candidates_for_ambiguous_names() {
    let home = tempfile::tempdir().expect("workspace");
    let storage = open_graph(home.path());
    for path in ["src/left.rs", "src/right.rs"] {
        index_code_file(
            &storage,
            path,
            "fn dup() {}",
            "dup",
            FileGraphResult::default(),
        );
    }
    index_code_file(
        &storage,
        "src/main.rs",
        "fn run() { dup() }",
        "run",
        FileGraphResult {
            pending_refs: vec![call_reference(SELF_ENDPOINT, "dup")],
            ..FileGraphResult::default()
        },
    );
    let sweep = resolve_pending(&storage, None, None).expect("sweep");
    assert_eq!(sweep.scanned, 1);
    assert_eq!(sweep.resolved, 0, "two definitions stay ambiguous");
    assert_eq!(sweep.candidates_recorded, 1);
    let page = storage
        .list_pending_refs(10, 0, &storage.resolution_snapshot(None).expect("snapshot"))
        .expect("queue");
    assert_eq!(page.refs.len(), 1);
    let ref_id = page.refs[0].id;
    let candidates = page.refs[0].candidates.clone().expect("stored candidates");
    assert_eq!(candidates.len(), 2);

    let sweep = resolve_pending(&storage, None, None).expect("unchanged sweep");
    assert_eq!(sweep.scanned, 1);
    assert_eq!(sweep.resolved, 0);
    assert_eq!(sweep.failed, 0);
    assert_eq!(
        sweep.candidates_recorded, 0,
        "unchanged evidence is not rewritten"
    );
    let page = storage
        .list_pending_refs(10, 0, &storage.resolution_snapshot(None).expect("snapshot"))
        .expect("unchanged queue");
    assert_eq!(page.refs.len(), 1);
    assert_eq!(page.refs[0].id, ref_id);
    assert_eq!(page.refs[0].candidates.as_ref(), Some(&candidates));

    let third_file = index_code_file(
        &storage,
        "src/third.rs",
        "fn dup() {}",
        "dup",
        FileGraphResult::default(),
    );
    let snapshot = storage.resolution_snapshot(None).expect("updated snapshot");
    let third = snapshot
        .lookup_candidates("dup")
        .expect("visible candidates")
        .iter()
        .find(|candidate| candidate.file_id == third_file.get())
        .expect("third definition");
    let mut expected = candidates.clone();
    expected.push(third.entity_id.clone());
    expected.sort();
    let page = storage
        .list_pending_refs(10, 0, &snapshot)
        .expect("queue before sweep");
    assert_eq!(page.refs.len(), 1);
    assert_eq!(page.refs[0].id, ref_id);
    assert_eq!(page.refs[0].candidates.as_ref(), Some(&candidates));

    let sweep = resolve_pending(&storage, None, None).expect("changed candidate sweep");
    assert_eq!(sweep.scanned, 1);
    assert_eq!(sweep.resolved, 0, "three definitions stay ambiguous");
    assert_eq!(sweep.failed, 0);
    assert_eq!(
        sweep.candidates_recorded, 1,
        "changed evidence is persisted"
    );
    let page = storage
        .list_pending_refs(10, 0, &snapshot)
        .expect("updated queue");
    assert_eq!(page.refs.len(), 1);
    assert_eq!(page.refs[0].id, ref_id);
    assert_eq!(page.refs[0].candidates.as_ref(), Some(&expected));
}

#[test]
fn resolver_defers_scoped_import_instead_of_binding_a_same_named_entity() {
    let home = tempfile::tempdir().expect("workspace");
    let storage = open_graph(home.path());
    // An entity whose name happens to match the last path segment of the
    // specifier; the name tail of `@/utils` is `utils` after splitting.
    index_code_file(
        &storage,
        "src/utils.ts",
        "export function utils() {}",
        "utils",
        FileGraphResult::default(),
    );
    let importer = index_code_file(
        &storage,
        "src/app.ts",
        "import { utils } from '@/utils'",
        "main",
        FileGraphResult {
            pending_refs: vec![import_reference(SELF_ENDPOINT, "@/utils")],
            ..FileGraphResult::default()
        },
    );
    let sweep = resolve_pending(&storage, None, None).expect("sweep");
    assert_eq!(
        sweep.resolved, 0,
        "a module specifier is not an entity name: {sweep:?}"
    );
    assert_eq!(
        sweep.failed, 0,
        "a path alias may still route inside the workspace: {sweep:?}"
    );
    let page = storage
        .list_pending_refs(10, 0, &storage.resolution_snapshot(None).expect("snapshot"))
        .expect("queue");
    assert_eq!(
        page.refs.len(),
        1,
        "the import stays queued for later passes"
    );
    assert_eq!(page.refs[0].reference.ref_kind, GraphEdgeKind::Imports);
    assert!(resolved_edges(&storage, importer).is_empty());
}

#[test]
fn resolver_still_binds_rust_use_through_the_name_index() {
    let home = tempfile::tempdir().expect("workspace");
    let storage = open_graph(home.path());
    index_code_file(
        &storage,
        "src/model.rs",
        "pub fn Widget() {}",
        "Widget",
        FileGraphResult::default(),
    );
    let importer = index_code_file(
        &storage,
        "src/main.rs",
        "use crate::model::Widget;",
        "run",
        FileGraphResult {
            pending_refs: vec![import_reference(SELF_ENDPOINT, "crate::model::Widget")],
            ..FileGraphResult::default()
        },
    );
    let sweep = resolve_pending(&storage, None, None).expect("sweep");
    assert_eq!(sweep.resolved, 1, "a `use` specifier is a name binding");
    let edges = resolved_edges(&storage, importer);
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].kind, GraphEdgeKind::Imports);
    assert_eq!(edges[0].provenance, EdgeProvenance::WorkspaceUnique);
}

#[test]
fn resolver_returns_an_empty_sweep_when_the_workspace_has_no_graph() {
    let home = tempfile::tempdir().expect("workspace");
    let storage = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        fts: crate::domain::FtsConfig::default(),
        storage_path: home.path().to_owned(),
        graph_enabled: false,
        indexes: vec![ContentIndex::text(schema())],
    })
    .expect("open graph-free storage");
    let sweep = resolve_pending(&storage, None, None)
        .expect("a graph-free workspace has nothing to resolve");
    assert_eq!(sweep.scanned, 0, "no snapshot is built without a graph");
    assert_eq!(sweep.resolved, 0);
    assert_eq!(sweep.failed, 0);
}

#[test]
fn resolver_keeps_self_receiver_pending_when_the_member_belongs_to_another_class() {
    let home = tempfile::tempdir().expect("workspace");
    let storage = open_graph(home.path());
    let path = "src/models.py";
    let text = "class A:\n    def run(self):\n        self.save()\n\nclass B:\n    def save(self):\n        pass\n";
    let (template, entry) = fixture(None, "code", text, vec![1.0, 0.0, 0.0]);
    let relative_path = SourcePath::new(path).expect("source path");
    let id = storage
        .resolve_file_ids(&[relative_path.to_path_buf()])
        .expect("reserve file ID")[0];
    // `A.run` calls `self.save()`, and the only `save` in the file belongs to
    // the unrelated class `B`. A same-file uniqueness test would bind it.
    let members: [(&str, Option<&str>, SymbolType); 4] = [
        ("A", None, SymbolType::Class),
        ("run", Some("A"), SymbolType::Function),
        ("B", None, SymbolType::Class),
        ("save", Some("B"), SymbolType::Function),
    ];
    let domain_entities: Vec<Entity> = members
        .iter()
        .map(|(name, scope, kind)| {
            fixture_entity(
                id,
                Content::Code(format!("{name}\n{text}")),
                Some(EntityMetadata::Code(CodeMetadata {
                    symbol_type: Some(*kind),
                    symbol_name: Some((*name).to_owned()),
                    scope: scope.map(str::to_owned),
                    ..CodeMetadata::default()
                })),
            )
        })
        .collect();
    let run_id = domain_entities[1].id().as_str().to_owned();
    let graph = FileGraphResult {
        nodes: members
            .iter()
            .zip(&domain_entities)
            .map(|((name, scope, kind), entity)| FileGraphNode {
                id: entity.id().as_str().to_owned(),
                kind: *kind,
                name: Some((*name).to_owned()),
                qualified_name: scope
                    .map_or_else(|| (*name).to_owned(), |scope| format!("{scope}::{name}")),
                language: "python".to_owned(),
                range: None,
                signature: None,
                doc: None,
                arity: Some(0),
                visibility: None,
                is_exported: true,
                is_declaration: false,
            })
            .collect(),
        pending_refs: vec![PendingRef {
            owner_id: run_id,
            ref_name: "save".to_owned(),
            receiver_name: Some("self".to_owned()),
            ref_kind: GraphEdgeKind::Calls,
            arity: Some(0),
            line: 3,
            column: 8,
            status: PendingRefStatus::Pending,
            metadata: std::collections::BTreeMap::new(),
        }],
        ..FileGraphResult::default()
    };
    let file = FileRecord::new(
        id,
        relative_path,
        template.snapshot().clone(),
        FileIndexStatus::Indexed {
            indexed_epoch_ms: 1,
            entity_count: members.len() as u64,
        },
    )
    .expect("file record");
    let fixtures: Vec<FixtureEntity> = domain_entities
        .into_iter()
        .map(|entity| FixtureEntity {
            model: entry.model.clone(),
            vector: entry.vector.clone(),
            fts_text: entry.fts_text.clone(),
            entity,
        })
        .collect();
    let (entities, entries) = fixture_records(&fixtures);
    storage
        .replace_file_with_graph(&file, &entities, &entries, &graph)
        .expect("index class file");

    let sweep = resolve_pending(&storage, None, None).expect("sweep");
    assert_eq!(
        sweep.resolved, 0,
        "self.save() must not bind to B.save: {sweep:?}"
    );
    let page = storage
        .list_pending_refs(10, 0, &storage.resolution_snapshot(None).expect("snapshot"))
        .expect("queue");
    assert_eq!(page.refs.len(), 1, "the receiver call stays queued");
    assert!(resolved_edges(&storage, id).is_empty());
}

#[test]
fn small_incremental_writes_defer_optimize_and_stay_searchable() {
    let home = tempfile::tempdir().expect("workspace");
    let writer = open(home.path(), false);
    let (file, entry) = fixture(Some(&writer), "first", "orchard", vec![1.0, 0.0, 0.0]);
    writer
        .replace_fixture_file(&file, &[entry])
        .expect("first file");
    writer.finalize_writes().expect("first build optimizes");
    assert!(vector_index_completeness(&writer, CollectionKind::Text) >= 1.0);
    writer.close().expect("close first build");

    let writer = open(home.path(), false);
    let (second, entry) = fixture(Some(&writer), "second", "vineyard", vec![0.0, 1.0, 0.0]);
    writer
        .replace_fixture_file(&second, &[entry])
        .expect("second file");
    writer.finalize_writes().expect("deferred optimize");
    assert!(vector_index_completeness(&writer, CollectionKind::Text) < 1.0);
    writer.finalize_writes().expect("no-op pass");
    writer.close().expect("close deferred pass");
    assert_eq!(
        fs::read_to_string(home.path().join("optimize.pending")).expect("debt marker"),
        "1"
    );

    let reader = open(home.path(), true);
    assert_eq!(
        reader.search_fts("vineyard", 10, None).expect("FTS").len(),
        1
    );
    let hits = reader
        .search_vector(CollectionKind::Text, &[0.0, 1.0, 0.0], 10, None)
        .expect("ANN");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].file_id, second.id());
    reader.close().expect("close reader");

    let writer = open(home.path(), false);
    writer
        .write(|state| {
            state.optimize_debt.files = DEFER_OPTIMIZE_FILES - 1;
            Ok(())
        })
        .expect("near the file limit");
    let (third, entry) = fixture(Some(&writer), "third", "harvest", vec![0.0, 0.0, 1.0]);
    writer
        .replace_fixture_file(&third, &[entry])
        .expect("third file");
    writer.finalize_writes().expect("due optimize");
    assert!(vector_index_completeness(&writer, CollectionKind::Text) >= 1.0);
    assert!(!home.path().join("optimize.pending").exists());
}
