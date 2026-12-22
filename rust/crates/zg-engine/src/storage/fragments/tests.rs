use super::*;
use crate::domain::{
    ByteRange, Content, FileIndexStatus, FileSnapshot, MarkdownMetadata, Range, SymbolType,
    TextRange,
};
use std::path::{Path, PathBuf};

fn file(id: u32, path: impl Into<PathBuf>) -> FileRecord {
    FileRecord::new(
        FileId::new(id),
        crate::domain::SourcePath::new(path).expect("source path"),
        FileSnapshot {
            size_bytes: 100,
            modified_epoch_ms: None,
            content_hash: Some("fixture-hash".into()),
        },
        FileIndexStatus::Indexed {
            indexed_epoch_ms: 1,
            entity_count: 1,
        },
    )
    .expect("file record")
}

fn model() -> EmbeddingModelInfo {
    EmbeddingModelInfo::new(
        crate::domain::model::ModelInfo::new(
            "fixture",
            "fixture",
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

fn metadata_store(path: &Path) -> Fragments {
    super::super::zvec::initialize().expect("initialize zvec");
    Fragments::open(
        IndexLayout::new(path),
        &[model()],
        &FtsConfig::default(),
        false,
        VectorEngine::Hnsw,
    )
    .expect("fragment storage")
}

#[test]
fn fts_language_presets_work_with_the_native_analyzer_and_stem_english_by_default() {
    super::super::zvec::initialize().expect("initialize zvec");
    for preset in crate::config::fts_languages::builtins().into_values() {
        let root = tempfile::tempdir().expect("storage");
        let layout = IndexLayout::new(root.path());
        let store = Fragments::open(
            layout,
            &[model()],
            &preset.config,
            false,
            VectorEngine::Hnsw,
        )
        .unwrap_or_else(|error| panic!("{}: {error}", preset.name));
        let (file, entities, mut entries) = metadata_fragments(1, "fixture");
        entries.truncate(1);
        entries[0].fts_text = "running".into();
        write_fixture(&store, &file, &entities, &entries);
        store.flush().expect("flush");
        drop(store);
        let reopened =
            Fragments::open(layout, &[model()], &preset.config, true, VectorEngine::Hnsw)
                .unwrap_or_else(|error| panic!("reopen {}: {error}", preset.name));
        let query = if preset.name == "en" {
            "runs"
        } else {
            "running"
        };
        assert_eq!(
            reopened.search_fts(query, 10, None).expect("query").len(),
            1,
            "{}",
            preset.name
        );
    }
}

#[test]
fn configured_fts_analysis_controls_real_queries_and_survives_reopening() {
    super::super::zvec::initialize().expect("initialize zvec");
    let cases = [
        (
            "standard",
            vec!["lowercase"],
            serde_json::json!({}),
            vec!["De ideeën van het team", "De patiënt wacht", "Gewone tekst"],
            vec![("ideeën", 1), ("patiënt", 1), ("xyzzy plugh", 0)],
        ),
        (
            "standard",
            vec!["lowercase", "stemmer"],
            serde_json::json!({"stemmer_lang": "russian"}),
            vec![
                "архитектурное требование",
                "архитектурных требований",
                "unrelated text",
            ],
            vec![("требование", 2), ("требований", 2), ("xyzzy plugh", 0)],
        ),
        (
            "whitespace",
            vec![],
            serde_json::json!({}),
            vec!["UpperCase", "lowercase"],
            vec![("UpperCase", 1), ("uppercase", 0)],
        ),
    ];
    for (tokenizer, filters, parameters, texts, queries) in cases {
        let root = tempfile::tempdir().expect("storage");
        let layout = IndexLayout::new(root.path());
        let config = FtsConfig {
            tokenizer: tokenizer.into(),
            filters: filters.into_iter().map(str::to_owned).collect(),
            extra_params: parameters.as_object().expect("parameters").clone(),
        };
        let store = Fragments::open(layout, &[model()], &config, false, VectorEngine::Hnsw)
            .expect("custom analyzer");
        for (index, text) in texts.into_iter().enumerate() {
            let (file, entities, mut entries) =
                metadata_fragments(u32::try_from(index + 1).expect("file id"), "fixture");
            entries.truncate(1);
            entries[0].fts_text = text.into();
            write_fixture(&store, &file, &entities, &entries);
        }
        store.flush().expect("flush");
        drop(store);
        let reopened =
            Fragments::open(layout, &[model()], &config, true, VectorEngine::Hnsw).expect("reopen");
        for (query, expected) in queries {
            assert_eq!(
                reopened
                    .search_fts(query, 10, None)
                    .expect("FTS query")
                    .len(),
                expected,
                "{tokenizer}: {query}"
            );
        }
    }
}

const DIRECTORY_LOOKUP: fn(&SourcePath) -> EngineResult<Option<DirectoryId>> =
    |path| Ok((path.as_path() == Path::new("src")).then(|| DirectoryId::new(u32::MAX)));

fn write_fixture(
    store: &Fragments,
    file: &FileRecord,
    entities: &[Entity],
    entries: &[IndexedFragment],
) {
    let directories = if file.relative_path().as_path().starts_with("src") {
        vec![DirectoryId::new(u32::MAX)]
    } else {
        Vec::new()
    };
    let docs =
        Fragments::prepare(file, entities, entries, &directories).expect("prepare fragments");
    store.write(&docs).expect("write fragments");
}

fn metadata_fragments(
    file_id: u32,
    label: &str,
) -> (FileRecord, Vec<Entity>, Vec<IndexedFragment>) {
    let source = file(file_id, "harvest.rs");
    let mut text = "Harvest outline".to_owned();
    text.push_str(&" ".repeat(20 - text.len()));
    text.push_str("orchard fruit");
    text.push_str(&" ".repeat(40 - text.len()));
    text.push_str(label);
    text.push_str(&" ".repeat(100 - text.len()));
    let content = Content::Text(text);
    let source_range =
        Range::Text(TextRange::from_coordinates(0, 100, 1, 1, 0, 100).expect("owner range"));
    let id = EntityId::new(source.id(), &content, &source_range).expect("entity id");
    let owner = Entity::new(
        id.clone(),
        source.id(),
        source_range,
        content,
        Some(EntityMetadata::Code(CodeMetadata {
            symbol_type: Some(SymbolType::Function),
            symbol_name: Some("harvest 春'\\crop".into()),
            scope: Some("Garden".into()),
            signature: Some("pub async fn harvest() -> Crop".into()),
            visibility: None,
            language: None,
            documentation: Some("Produces the seasonal crop.".into()),
            arity: None,
            is_exported: false,
            is_declaration: false,
            is_conditional: false,
            package: None,
            has_internal_linkage: false,
            declares_type: false,
            alias_of: None,
            object_members: Vec::new(),
            overwritten_by: None,
            exported_as: Vec::new(),
        })),
        vec![
            EntityFragment {
                id: FragmentId::new(&id, 0),
                range: Range::Byte(ByteRange::new(0, 15).expect("ordered byte offsets")),
            },
            EntityFragment {
                id: FragmentId::new(&id, 1),
                range: Range::Byte(ByteRange::new(20, 40).expect("ordered byte offsets")),
            },
        ],
    )
    .expect("valid entity");
    let entries = owner
        .fragments()
        .iter()
        .zip([
            (vec![0.0, 1.0, 0.0], "Harvest outline\n"),
            (vec![1.0, 0.0, 0.0], "orchard fruit        \n"),
        ])
        .map(|(fragment, (vector, text))| IndexedFragment {
            fts_text: format!("harvest 春'\\crop\nGarden\npub async fn harvest() -> Crop\nProduces the seasonal crop.\n{text}"),
            model: "fixture/fixture".into(),
            entity_id: owner.id().clone(),
            fragment_id: fragment.id.clone(),
            vector,
        })
        .collect();
    (source, vec![owner], entries)
}

fn fragment_document(collection: &Collection, id: &str) -> Doc {
    let key = id.to_owned();
    fetch_map(collection, std::slice::from_ref(&key))
        .expect("stored documents")
        .remove(&key)
        .expect("stored fragment")
}

#[test]
fn metadata_projection_skips_missing_and_null_fields_but_keeps_empty_strings() {
    for json in [
        serde_json::json!({}),
        serde_json::json!({"symbol_name": null, "symbol_type": null}),
    ] {
        assert!(
            encode_metadata_fields(&json)
                .expect("empty projection")
                .is_empty()
        );
    }

    assert_eq!(
        encode_metadata_fields(&serde_json::json!({
            "symbol_name": null,
            "symbol_type": "function",
        }))
        .expect("present field"),
        vec![(CodeMetadata::SYMBOL_TYPE, "function".into())]
    );
    assert_eq!(
        encode_metadata_fields(&serde_json::json!({"symbol_name": ""}))
            .expect("empty string is a value"),
        vec![(CodeMetadata::SYMBOL_NAME, primary_key("symbol", ""))]
    );
}

#[test]
fn metadata_projection_rejects_values_that_do_not_match_the_declared_type() {
    for field in EntityMetadata::index_schema() {
        for value in [
            serde_json::json!(false),
            serde_json::json!(2),
            serde_json::json!(["function"]),
            serde_json::json!({"value": "function"}),
        ] {
            let mut json = serde_json::json!({});
            json[field.name()] = value;
            assert!(
                encode_metadata_fields(&json).is_err(),
                "accepted a non-string value for {}: {json}",
                field.name()
            );
        }
    }
}

#[test]
fn metadata_fields_are_indexed_and_allow_entities_without_filter_values() {
    let temporary = tempfile::tempdir().expect("temporary storage");
    let store = metadata_store(temporary.path());
    {
        let collection = &store.indexes["fixture/fixture"];
        let schema = collection.schema().expect("retrieval schema");
        for IndexField::String(name) in EntityMetadata::index_schema() {
            assert!(schema.has_field(name), "missing metadata field: {name}");
            assert!(schema.has_index(name), "missing metadata index: {name}");
        }
        for name in ["scope", "signature", "documentation", "heading", "level"] {
            assert!(!schema.has_field(name), "JSON-only metadata field: {name}");
        }
    }

    for metadata in [
        None,
        Some(EntityMetadata::Markdown(MarkdownMetadata {
            heading: Some("Seasonal harvest".into()),
            level: Some(2),
            scope: Some("Garden".into()),
        })),
    ] {
        let (source, mut entities, entries) = metadata_fragments(0, "owner");
        entities[0] = Entity::new(
            entities[0].id().clone(),
            entities[0].file_id(),
            entities[0].source_range(),
            entities[0].content().clone(),
            metadata,
            entities[0].fragments().to_vec(),
        )
        .expect("valid entity with replacement metadata");
        store
            .delete_file(source.id())
            .expect("remove prior projection");
        write_fixture(&store, &source, &entities, &entries);
        store.flush().expect("flush fragments");
        {
            let collection = &store.indexes["fixture/fixture"];
            for entry in &entries {
                let doc = fragment_document(collection, entry.fragment_id.as_str());
                for IndexField::String(name) in EntityMetadata::index_schema() {
                    assert!(
                        doc.is_field_null(name),
                        "unexpected metadata filter value: {name}"
                    );
                }
            }
        }
    }
}

#[test]
fn symbol_filters_distinguish_classes_enums_and_unclassified_entities() {
    let temporary = tempfile::tempdir().expect("temporary storage");
    let store = metadata_store(temporary.path());
    let (mut source, mut entities, mut entries) = metadata_fragments(0, "class");
    for id in ["enum", "unclassified"] {
        let (_, added_entities, added_entries) = metadata_fragments(0, id);
        entities.extend(added_entities);
        entries.extend(added_entries);
    }
    for (owner, symbol_type) in
        entities
            .iter_mut()
            .zip([Some(SymbolType::Class), Some(SymbolType::Enum), None])
    {
        let Some(EntityMetadata::Code(mut metadata)) = owner.metadata().cloned() else {
            panic!("code metadata");
        };
        metadata.symbol_type = symbol_type;
        *owner = Entity::new(
            owner.id().clone(),
            owner.file_id(),
            owner.source_range(),
            owner.content().clone(),
            Some(EntityMetadata::Code(metadata)),
            owner.fragments().to_vec(),
        )
        .expect("valid entity with replacement symbol type");
    }
    source
        .set_index_status(FileIndexStatus::Indexed {
            indexed_epoch_ms: 1,
            entity_count: 3,
        })
        .expect("file status");
    write_fixture(&store, &source, &entities, &entries);
    store.flush().expect("flush storage");

    for (index, symbol_type) in [SymbolType::Class, SymbolType::Enum]
        .into_iter()
        .enumerate()
    {
        let filter = StorageSearchFilter {
            symbol_types: Some(vec![symbol_type]),
            ..StorageSearchFilter::default()
        };
        let filter = build_filter(Some(&filter), &DIRECTORY_LOOKUP).expect("symbol filter");
        for (hits, count) in [
            (store.search_fts("orchard", 10, filter.as_deref()), 1),
            (
                store.search_vector("fixture/fixture", &entries[1].vector, 10, filter.as_deref()),
                2,
            ),
        ] {
            let hits = hits.expect("filtered results");
            assert_eq!(hits.len(), count);
            assert!(
                hits.iter()
                    .all(|hit| &hit.entity_id == entities[index].id())
            );
        }
    }

    let classified = StorageSearchFilter {
        symbol_types: Some(vec![
            SymbolType::Alias,
            SymbolType::Class,
            SymbolType::Enum,
            SymbolType::Function,
            SymbolType::Interface,
            SymbolType::Module,
            SymbolType::Value,
        ]),
        ..StorageSearchFilter::default()
    };
    let classified = build_filter(Some(&classified), &DIRECTORY_LOOKUP).expect("classified filter");
    for (all, filtered) in [
        (
            store.search_fts("orchard", 10, None),
            store.search_fts("orchard", 10, classified.as_deref()),
        ),
        (
            store.search_vector("fixture/fixture", &entries[1].vector, 10, None),
            store.search_vector(
                "fixture/fixture",
                &entries[1].vector,
                10,
                classified.as_deref(),
            ),
        ),
    ] {
        let all = all.expect("unfiltered results");
        assert!(
            all.iter().any(|hit| hit.entity_id == *entities[2].id()),
            "unclassified entity remains searchable"
        );
        assert!(
            filtered
                .expect("classified results")
                .iter()
                .all(|hit| { hit.entity_id != *entities[2].id() })
        );
    }
}

#[test]
fn filename_like_uses_single_wildcards_and_literal_escaping() {
    for (filter, expected) in [
        (
            StoragePathFilter::FileNamePrefix("main".into()),
            "file_name LIKE 'main%'",
        ),
        (
            StoragePathFilter::FileNameSuffix(".rs".into()),
            "file_name LIKE '%.rs'",
        ),
        (
            StoragePathFilter::FileNamePrefix("under_".into()),
            r"file_name LIKE 'under\_%'",
        ),
        (
            StoragePathFilter::FileNameSuffix("%.rs".into()),
            r"file_name LIKE '%\%.rs'",
        ),
        (
            StoragePathFilter::FileNamePrefix(r"back\".into()),
            r"file_name LIKE 'back\\%'",
        ),
        (
            StoragePathFilter::FileNamePrefix("quote'".into()),
            r"file_name LIKE 'quote\'%'",
        ),
        (
            StoragePathFilter::FileNamePrefix("果园".into()),
            "file_name LIKE '果园%'",
        ),
    ] {
        assert_eq!(
            path_filter(&DIRECTORY_LOOKUP, &filter, false).expect("SQL"),
            expected
        );
        let negative = StoragePathFilter::Not(Box::new(filter));
        assert_eq!(
            path_filter(&DIRECTORY_LOOKUP, &negative, false).expect("negative SQL"),
            expected.replace(" LIKE ", " NOT LIKE ")
        );
        assert_eq!(
            path_filter(
                &DIRECTORY_LOOKUP,
                &StoragePathFilter::Not(Box::new(negative)),
                false
            )
            .expect("double negation"),
            expected
        );
    }
}

#[test]
fn filename_like_negation_propagates_native_query_errors() {
    let temporary = tempfile::tempdir().expect("storage");
    let store = metadata_store(temporary.path());
    let (source, entities, entries) = metadata_fragments(0, "owner");
    write_fixture(&store, &source, &entities, &entries);
    for (positive, sql) in [
        (
            StoragePathFilter::FileNamePrefix("main".into()),
            "file_name NOT LIKE 'main%'",
        ),
        (
            StoragePathFilter::FileNameSuffix(".rs".into()),
            "file_name NOT LIKE '%.rs'",
        ),
    ] {
        let mut query = SearchQuery::scalar(10).expect("native query");
        query.set_filter(sql).expect("native filter");
        let native_error = store.indexes["fixture/fixture"]
            .query(&query)
            .err()
            .expect("the pinned zvec release does not parse NOT LIKE");
        let filter = StorageSearchFilter {
            path: Some(StoragePathFilter::Not(Box::new(positive))),
            ..StorageSearchFilter::default()
        };
        let filter = build_filter(Some(&filter), &DIRECTORY_LOOKUP).expect("negated filter");
        for (operation, result) in [
            (
                "search full-text index",
                store.search_fts("orchard", 10, filter.as_deref()),
            ),
            (
                "search vector index",
                store.search_vector("fixture/fixture", &[1.0, 0.0, 0.0], 10, filter.as_deref()),
            ),
        ] {
            let error = result.expect_err("native rejection reaches the caller");
            assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
            assert_eq!(error.message(), format!("zvec {operation}: {native_error}"));
        }
    }
    let nested = StoragePathFilter::Not(Box::new(StoragePathFilter::Or(vec![
        StoragePathFilter::FileNamePrefix("main".into()),
        StoragePathFilter::Not(Box::new(StoragePathFilter::FileNameSuffix(".rs".into()))),
    ])));
    assert_eq!(
        path_filter(&DIRECTORY_LOOKUP, &nested, false).expect("nested negation"),
        "(file_name NOT LIKE 'main%' AND file_name LIKE '%.rs')"
    );
}

fn index_named_filter_sources(store: &Fragments, paths: &[&str]) {
    for (index, path) in paths.iter().enumerate() {
        let id = u32::try_from(index + 1).expect("file ID");
        let (source, entities, entries) = metadata_fragments(id, &format!("owner-{id}"));
        let source = FileRecord::new(
            source.id(),
            SourcePath::new(*path).expect("source path"),
            source.snapshot().clone(),
            source.index_status().clone(),
        )
        .expect("file record");
        write_fixture(store, &source, &entities, &entries);
    }
}

fn assert_filter_file_ids(store: &Fragments, path: &StoragePathFilter, expected: &[u32]) {
    let filter = StorageSearchFilter {
        path: Some(path.clone()),
        ..StorageSearchFilter::default()
    };
    let filter = build_filter(Some(&filter), &DIRECTORY_LOOKUP).expect("path filter");
    for (label, result, fragments_per_file) in [
        (
            "FTS",
            store.search_fts("orchard", 100, filter.as_deref()),
            1,
        ),
        (
            "vector",
            store.search_vector("fixture/fixture", &[1.0, 0.0, 0.0], 100, filter.as_deref()),
            2,
        ),
    ] {
        let mut actual = result
            .expect("native filtered search")
            .into_iter()
            .map(|hit| hit.file_id.get())
            .collect::<Vec<_>>();
        actual.sort_unstable();
        let mut expected = expected
            .iter()
            .flat_map(|id| std::iter::repeat_n(*id, fragments_per_file))
            .collect::<Vec<_>>();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{label}: {path:?}");
    }
}

fn reopen_filter_store(path: &Path) -> Fragments {
    Fragments::open(
        IndexLayout::new(path),
        &[model()],
        &FtsConfig::default(),
        true,
        VectorEngine::Hnsw,
    )
    .expect("reopen fragments")
}

#[test]
fn filename_like_matches_literals_and_case_before_and_after_reopen() {
    let temporary = tempfile::tempdir().expect("storage");
    let store = metadata_store(temporary.path());
    let mut names = vec![
        "main.rs",
        "Main.rs",
        "main.RS",
        "under_.rs",
        "underX.rs",
        "literal%.rs",
        "literalX.rs",
        "quote'.rs",
        "quoteX.rs",
        "果园.rs",
        "果园.txt",
        "unrelated.txt",
    ];
    let mut suffix_matches = vec![1, 2, 4, 5, 6, 7, 8, 9, 10];
    let mut cases = vec![
        (StoragePathFilter::FileNamePrefix("main".into()), vec![1, 3]),
        (StoragePathFilter::FileNamePrefix("Main".into()), vec![2]),
        (StoragePathFilter::FileNameSuffix(".RS".into()), vec![3]),
        (StoragePathFilter::FileNamePrefix("under_".into()), vec![4]),
        (StoragePathFilter::FileNameSuffix("_.rs".into()), vec![4]),
        (
            StoragePathFilter::FileNamePrefix("literal%".into()),
            vec![6],
        ),
        (StoragePathFilter::FileNameSuffix("%.rs".into()), vec![6]),
        (StoragePathFilter::FileNamePrefix("quote'".into()), vec![8]),
        (StoragePathFilter::FileNameSuffix("'.rs".into()), vec![8]),
        (
            StoragePathFilter::FileNamePrefix("果园".into()),
            vec![10, 11],
        ),
        (StoragePathFilter::FileNameSuffix("园.rs".into()), vec![10]),
        (StoragePathFilter::FileNameSuffix(".missing".into()), vec![]),
    ];
    if cfg!(unix) {
        names.extend([r"back\.rs", "backX.rs"]);
        suffix_matches.extend([13, 14]);
        cases.extend([
            (StoragePathFilter::FileNamePrefix(r"back\".into()), vec![13]),
            (StoragePathFilter::FileNameSuffix(r"\.rs".into()), vec![13]),
        ]);
    }
    cases.push((
        StoragePathFilter::FileNameSuffix(".rs".into()),
        suffix_matches,
    ));
    index_named_filter_sources(&store, &names);
    let verify = |store: &Fragments| {
        for (path, expected) in &cases {
            assert_filter_file_ids(store, path, expected);
        }
    };
    verify(&store);
    store.flush().expect("flush filter storage");
    verify(&store);
    drop(store);
    verify(&reopen_filter_store(temporary.path()));
}

#[test]
fn negated_directory_contains_empty_root_arrays_before_and_after_reopen() {
    let temporary = tempfile::tempdir().expect("storage");
    let store = metadata_store(temporary.path());
    index_named_filter_sources(
        &store,
        &[
            "root.rs",
            "src/main.rs",
            "src/nested/deep.rs",
            "other/main.rs",
        ],
    );
    let directory = StoragePathFilter::Directory(SourcePath::new("src").expect("directory"));
    let complement = StoragePathFilter::Not(Box::new(directory.clone()));
    let id = DirectoryId::new(u32::MAX);
    assert_eq!(
        path_filter(&DIRECTORY_LOOKUP, &complement, false).expect("native complement"),
        format!("ancestor_directory_ids NOT CONTAIN_ANY ({id})")
    );
    let cases = [
        (directory, vec![2, 3]),
        (complement, vec![1, 4]),
        (
            StoragePathFilter::Not(Box::new(StoragePathFilter::Directory(
                SourcePath::new("absent").expect("directory"),
            ))),
            vec![1, 2, 3, 4],
        ),
        (
            StoragePathFilter::Not(Box::new(StoragePathFilter::Or(vec![
                StoragePathFilter::Directory(SourcePath::new("src").expect("directory")),
                StoragePathFilter::FileNameExact("main.rs".into()),
            ]))),
            vec![1],
        ),
    ];
    let verify = |store: &Fragments| {
        for (path, expected) in &cases {
            assert_filter_file_ids(store, path, expected);
        }
    };
    verify(&store);
    store.flush().expect("flush empty-array storage");
    verify(&store);
    drop(store);
    verify(&reopen_filter_store(temporary.path()));
}

#[test]
fn projection_validation_keeps_one_model_and_one_row_per_fragment() {
    let (_, entities, entries) = metadata_fragments(0, "owner");
    validate_projections(&entities, &entries).expect("complete projections");
    assert!(validate_projections(&entities, &entries[..1]).is_err());
    let mut duplicate = entries.clone();
    duplicate.push(entries[0].clone());
    assert!(validate_projections(&entities, &duplicate).is_err());
    let mut mixed = entries;
    mixed[1].model = "fixture/other".into();
    assert!(validate_projections(&entities, &mixed).is_err());
}

#[test]
fn fragment_ownership_is_checked_across_model_collections() {
    super::super::zvec::initialize().expect("initialize zvec");
    let home = tempfile::tempdir().expect("storage");
    let mut other = model();
    {
        let mut metadata = serde_json::to_value(&other).expect("model metadata");
        metadata["model"]["name"] = serde_json::json!("other");
        other = serde_json::from_value(metadata).expect("valid model metadata");
    }
    let store = Fragments::open(
        IndexLayout::new(home.path()),
        &[model(), other],
        &FtsConfig::default(),
        false,
        VectorEngine::Hnsw,
    )
    .expect("two models");
    let (source, entities, entries) = metadata_fragments(u32::MAX, "owner");
    write_fixture(&store, &source, &entities, &entries);
    store
        .validate_ownership(&entries, source.id())
        .expect("same file");
    let mut foreign = entries.clone();
    for entry in &mut foreign {
        entry.model = "fixture/other".into();
    }
    assert!(store.validate_ownership(&foreign, FileId::new(0)).is_err());
    let hits = store.search_fts("orchard", 10, None).expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].file_id, source.id());
    assert_eq!(hits[0].document_id, entries[1].fragment_id.as_str());
    assert_eq!(hits[0].entity_id, *entities[0].id());
    store.delete_file(source.id()).expect("delete projections");
    store.delete_file(source.id()).expect("idempotent delete");
    assert!(
        store
            .search_fts("orchard", 10, None)
            .expect("search deleted")
            .is_empty()
    );
}

#[test]
fn fp16_indexes_remain_searchable_after_reopen() {
    for (engine, index_type) in [
        (VectorEngine::Hnsw, IndexType::Hnsw),
        (VectorEngine::Diskann, IndexType::Diskann),
    ] {
        verify_fp16_index(engine, index_type);
    }
}

fn verify_fp16_index(engine: VectorEngine, index_type: IndexType) {
    super::super::zvec::initialize().expect("initialize zvec");
    let home = tempfile::tempdir().expect("storage");
    let layout = IndexLayout::new(home.path());
    let store = Fragments::open(layout, &[model()], &FtsConfig::default(), false, engine)
        .expect("create fragments");
    let (source, entities, entries) = metadata_fragments(1, "diskann");
    let mut entries = entries;
    entries[1].vector = vec![0.1, -0.2, 1.25];
    write_fixture(&store, &source, &entities, &entries);
    store.flush().expect("flush storage");

    let collection = store
        .collection("fixture/fixture")
        .expect("model collection");
    let stored = collection
        .fetch(&[entries[1].fragment_id.as_str()])
        .expect("fetch fragment");
    assert_eq!(stored.len(), 1);
    let decoded = stored[0]
        .get_vector_f16("embedding")
        .expect("decode embedding")
        .expect("stored vector");
    assert_eq!(decoded.len(), entries[1].vector.len());
    for (decoded, original) in decoded.iter().zip(&entries[1].vector) {
        assert_eq!(decoded.to_bits(), f16::from_f32(*original).to_bits());
    }
    assert_ne!(
        decoded[0].to_f32().to_bits(),
        entries[1].vector[0].to_bits()
    );
    let field = super::super::schema_validation::vector_field_info(collection, c"embedding")
        .expect("inspect schema")
        .expect("embedding field");
    assert_eq!(field.index_type, index_type);
    assert_eq!(field.data_type, DataType::VectorFp16);
    assert_eq!(field.dimension, 3);
    store.optimize().expect("finalize writes");
    let stats = collection.stats().expect("fragment stats");
    let expected = if engine == VectorEngine::Diskann {
        0.0
    } else {
        1.0
    };
    assert!((stats.indexes[0].completeness - expected).abs() < f32::EPSILON);
    drop(store);
    let store = Fragments::open(layout, &[model()], &FtsConfig::default(), true, engine)
        .expect("reopen read-only");

    let hits = store
        .search_vector("fixture/fixture", &entries[1].vector, 1, None)
        .expect("vector search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].document_id, entries[1].fragment_id.as_str());
    assert_eq!(hits[0].path, StorageSearchPath::Vector);
}

fn append_segment_fixture(
    store: &Fragments,
    rows: std::ops::Range<u32>,
) -> Result<(), Box<dyn std::error::Error>> {
    for start in (rows.start..rows.end).step_by(1024) {
        let mut docs = Vec::new();
        for id in start..rows.end.min(start + 1024) {
            let key = format!("v{id}");
            let mut doc = Doc::new()?;
            doc.set_pk(&key);
            doc.add_string("document_id", &key)?;
            doc.add_string("entity_id", &key)?;
            doc.add_u32("file_id", 1)?;
            doc.add_array_u32("ancestor_directory_ids", &[1])?;
            doc.add_string("file_name", "test.rs")?;
            doc.add_string("text", "fruit")?;
            let seed = id.wrapping_mul(2_654_435_761).to_le_bytes();
            let vector = match id {
                0 => [-1.0, 0.0, 0.0],
                400_000 => [0.0, -1.0, 0.0],
                _ => {
                    let mut direction =
                        [f32::from(seed[0]), f32::from(seed[1]), f32::from(seed[2])];
                    direction[usize::from(id >= 200_000)] += 512.0;
                    direction
                }
            };
            doc.add_vector_f16("embedding", &encode_embedding(&vector))?;
            docs.push(doc);
        }
        store.write(&BTreeMap::from([("fixture/fixture".to_owned(), docs)]))?;
    }
    Ok(())
}

#[test]
#[ignore = "builds two production-size DiskANN segments"]
fn diskann_promotes_full_segments_and_preserves_the_flat_tail()
-> Result<(), Box<dyn std::error::Error>> {
    const MODEL: &str = "fixture/fixture";
    const CAPACITY: u32 = 200_000;
    fn check(
        store: &Fragments,
        indexed: u32,
        total: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let stats = store.collection(MODEL)?.stats()?;
        assert_eq!(stats.doc_count, u64::from(total));
        assert!(
            (f64::from(stats.indexes[0].completeness) * f64::from(total) - f64::from(indexed))
                .abs()
                < 0.1
        );
        Ok(())
    }

    super::super::zvec::initialize()?;
    let root = tempfile::tempdir()?;
    let layout = IndexLayout::new(root.path());
    let embedding = model();
    let models = std::slice::from_ref(&embedding);
    let fts = FtsConfig::default();
    let open = |read_only| Fragments::open(layout, models, &fts, read_only, VectorEngine::Diskann);
    let store = open(false)?;
    append_segment_fixture(&store, 0..100_000)?;
    store.optimize()?;
    check(&store, 0, 100_000)?;
    drop(store);

    let store = open(false)?;
    append_segment_fixture(&store, 100_000..CAPACITY - 1)?;
    store.optimize()?;
    check(&store, 0, CAPACITY - 1)?;
    store
        .collection(MODEL)?
        .delete_by_filter("document_id = 'v1'")?;
    append_segment_fixture(&store, CAPACITY - 1..CAPACITY)?;
    check(&store, CAPACITY - 1, CAPACITY - 1)?;
    append_segment_fixture(&store, CAPACITY..2 * CAPACITY - 1)?;
    store.optimize()?;
    check(&store, CAPACITY - 1, 2 * CAPACITY - 2)?;
    append_segment_fixture(&store, 2 * CAPACITY - 1..2 * CAPACITY + 1)?;
    // Native segments use numeric directory names. The writable tail has its own.
    let collection_path = layout.fragments_dir(&embedding);
    let segment_count = || -> std::io::Result<usize> {
        let mut count = 0;
        for entry in std::fs::read_dir(&collection_path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && entry.file_name().to_string_lossy().parse::<u32>().is_ok()
            {
                count += 1;
            }
        }
        Ok(count)
    };
    check(&store, 2 * CAPACITY - 1, 2 * CAPACITY)?;
    assert_eq!(segment_count()?, 3, "two full graphs and the Flat tail");
    store.optimize()?;
    assert_eq!(segment_count()?, 2, "one compacted graph and the Flat tail");
    drop(store);

    let store = open(true)?;
    check(&store, 2 * CAPACITY - 1, 2 * CAPACITY)?;
    // Both clusters in the compacted graph and the distinct Flat tail remain searchable.
    for (vector, ids) in [
        ([1.0, 0.1, 0.1], 0..CAPACITY),
        ([0.1, 1.0, 0.1], CAPACITY..2 * CAPACITY),
    ] {
        let hits = store.search_vector(MODEL, &vector, 1, None)?;
        assert!(hits[0].score > 0.99);
        let id = hits[0]
            .document_id
            .strip_prefix('v')
            .expect("fixture key")
            .parse::<u32>()?;
        assert!(ids.contains(&id));
    }
    let tail = store.search_vector(MODEL, &[0.0, -1.0, 0.0], 1, None)?;
    assert_eq!(tail[0].document_id, "v400000");
    drop(store);

    let store = open(false)?;
    append_segment_fixture(&store, 0..1)?; // replace a built row with a new Flat version
    store
        .collection(MODEL)?
        .delete_by_filter("document_id = 'v400000'")?;
    store.optimize()?;
    drop(store);
    let store = open(true)?;
    check(&store, 2 * CAPACITY - 2, 2 * CAPACITY - 1)?;
    let updated = store.search_vector(MODEL, &[-1.0, 0.0, 0.0], 1, None)?;
    assert_eq!(updated[0].document_id, "v0");
    let deleted = store.search_vector(
        MODEL,
        &[0.0, -1.0, 0.0],
        10,
        Some("document_id IN ('v1', 'v400000')"),
    )?;
    assert!(deleted.is_empty());
    Ok(())
}

#[test]
fn empty_selection_lists_compile_to_false_without_native_in_syntax() {
    for filter in [
        StorageSearchFilter {
            file_ids: Some(Vec::new()),
            ..Default::default()
        },
        StorageSearchFilter {
            entity_ids: Some(Vec::new()),
            ..Default::default()
        },
        StorageSearchFilter {
            symbol_names: Some(Vec::new()),
            ..Default::default()
        },
        StorageSearchFilter {
            symbol_types: Some(Vec::new()),
            ..Default::default()
        },
    ] {
        assert_eq!(
            build_filter(Some(&filter), &DIRECTORY_LOOKUP).expect("empty filter"),
            Some("file_id IS NULL".into())
        );
    }
}

#[test]
fn query_limits_preserve_native_boundaries() {
    assert!(top_k(MAX_TOP_K).is_ok());
    assert!(top_k(MAX_TOP_K + 1).is_err());
}

#[test]
fn exact_symbol_lookup_collects_all_models_and_deduplicates_large_fragment_sets() {
    super::super::zvec::initialize().expect("initialize zvec");
    let root = tempfile::tempdir().expect("storage");
    let first = model();
    let second = EmbeddingModelInfo::new(
        crate::domain::model::ModelInfo::new(
            first.model().provider(),
            "second",
            first.model().content_kinds().iter().copied(),
            first.model().max_batch_size(),
        )
        .expect("second model metadata"),
        first.dimension(),
        first.metric(),
        first.max_input_tokens(),
        first.max_image_bytes(),
    )
    .expect("second model");
    let store = Fragments::open(
        IndexLayout::new(root.path()),
        &[first.clone(), second.clone()],
        &FtsConfig::default(),
        false,
        VectorEngine::Hnsw,
    )
    .expect("model tables");
    let mut entities = Vec::new();
    let mut entries = Vec::new();
    for i in 0..125 {
        let (_, mut owners, mut projections) = metadata_fragments(1, &format!("body-{i}"));
        let mut owner = owners.remove(0);
        if i == 0 {
            // One entity alone fills a query batch; splitting must skip its
            // remaining fragments without hiding other matching entities.
            let fragments = (0..1100)
                .map(|ordinal| EntityFragment {
                    id: FragmentId::new(owner.id(), ordinal),
                    range: Range::Full,
                })
                .collect();
            owner = Entity::new(
                owner.id().clone(),
                owner.file_id(),
                owner.source_range(),
                owner.content().clone(),
                owner.metadata().cloned(),
                fragments,
            )
            .expect("fragmented entity");
            projections = owner
                .fragments()
                .iter()
                .map(|fragment| IndexedFragment {
                    entity_id: owner.id().clone(),
                    fragment_id: fragment.id.clone(),
                    model: first.model().reference(),
                    vector: vec![1.0, 0.0, 0.0],
                    fts_text: "harvest".into(),
                })
                .collect();
        }
        if i == 124 {
            for projection in &mut projections {
                projection.model = second.model().reference();
            }
        }
        entities.push(owner);
        entries.extend(projections);
    }
    write_fixture(&store, &file(1, "harvest.rs"), &entities, &entries);
    let expected: BTreeSet<_> = entities.iter().map(|entity| entity.id().clone()).collect();
    let found = store
        .find_symbol_entity_ids("harvest 春'\\crop", None)
        .expect("all exact definitions");
    assert_eq!(found, expected.into_iter().collect::<Vec<_>>());
    assert!(
        store
            .find_symbol_entity_ids("Harvest 春'\\crop", None)
            .expect("case-sensitive lookup")
            .is_empty()
    );
}

#[test]
fn native_diskann_single_vector_reopens_with_pq_and_all_metrics() {
    super::super::zvec::initialize().expect("initialize zvec");
    for (metric, expected_score) in [
        (MetricType::Cosine, 0.0),
        (MetricType::Ip, 2.0),
        (MetricType::L2, 1.0),
    ] {
        let directory = tempfile::tempdir().expect("collection directory");
        let path = directory.path().join("vectors");
        let schema = CollectionSchema::builder("vectors")
            .add_vector_field(
                "embedding",
                DataType::VectorFp16,
                2,
                IndexParams::diskann(metric, 32, 100, 2).expect("DiskANN params"),
            )
            .build()
            .expect("schema");
        let collection = Collection::create_and_open(path.to_str().expect("path"), &schema, None)
            .expect("create");
        let mut doc = Doc::new().expect("document");
        doc.set_pk("only");
        doc.add_vector_f16("embedding", &encode_embedding(&[2.0, 0.0]))
            .expect("FP16");
        let result = collection.insert(&[&doc]).expect("insert");
        assert_eq!(result.error_count, 0);
        collection.optimize().expect("build DiskANN and PQ");
        drop(collection);
        let mut options = zvec_rust::CollectionOptions::new().expect("options");
        options.set_read_only(true).expect("read only");
        let collection =
            Collection::open(path.to_str().expect("path"), Some(&options)).expect("reopen");
        let field = super::super::schema_validation::vector_field_info(&collection, c"embedding")
            .expect("schema")
            .expect("field");
        assert_eq!(field.data_type, DataType::VectorFp16);
        assert_eq!(field.index_type, IndexType::Diskann);
        assert_eq!(field.dimension, 2);
        assert_eq!(field.metric, metric);
        assert!(
            super::super::schema_validation::vector_field_info(&collection, c"missing")
                .expect("absent field")
                .is_none()
        );
        let mut query = embedding_query(&[1.0, 0.0], 10).expect("query");
        query
            .set_diskann_params(DiskannQueryParams::new(300))
            .expect("query params");
        let hits = collection
            .query(&query)
            .expect("query reopened single-node index");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].get_pk(), Some("only"));
        assert!((hits[0].get_score() - expected_score).abs() < 0.001);
    }
}
