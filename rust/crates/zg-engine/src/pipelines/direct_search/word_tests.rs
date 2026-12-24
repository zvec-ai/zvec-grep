//! Direct search (`--rg`) tests for Word (`.docx`) documents:
//! - T06: non-contiguous page windows (pages 2 and 9) omit intermediate pages and retain `WordMetadata`.
//! - T13: unindexed `.docx` files use live text extraction unless `-a` requests raw bytes.
//! - Retrieval-only Word proxy entities (`AltText` / `FormulaLinear`) are excluded from `--rg`.

use std::{collections::BTreeMap, fs, path::PathBuf, sync::Arc};

use super::*;
use crate::{
    api::context::{options::RgOptions, result::ContentRange},
    domain::{
        Content, ContentKind, Entity, EntityFragment, EntityId, EntityMetadata, FileIndexStatus,
        FileRecord, FileSnapshot, FragmentId, FtsConfig, IndexDescriptor, IndexState,
        LocalPageLocation, Range, ScanRules, SourcePath, WordDocumentPaginationStatus,
        WordFieldOrigin, WordMetadata, WordPageCompleteness, WordPageLocatorMethod, WordRange,
        WordSourceMap, WordSourcePart, WordUnitKind, Workspace, WorkspaceLayout,
        model::{EmbeddingMetric, EmbeddingModelInfo, ModelInfo},
    },
    storage::{
        IndexStore,
        types::{IndexedFragment, WorkspaceIndexStorageOptions},
    },
    workspace::{CURRENT_INDEX_VERSION, manifest::write_workspace_manifest},
};

#[tokio::test]
async fn unindexed_docx_searches_current_text_without_creating_an_index() {
    let dir = tempfile::tempdir().expect("workspace");
    let root = dir.path();
    let path = root.join("课程.DoCx");
    let bytes = docx_bytes(
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
      <w:body>
        <w:p><w:r><w:t>组织</w:t></w:r><w:r><w:t>小组</w:t></w:r></w:p>
        <w:tbl><w:tr>
          <w:tc><w:p><w:r><w:t>志愿者</w:t></w:r></w:p></w:tc>
          <w:tc><w:p><w:r><w:t>第一课时</w:t></w:r></w:p></w:tc>
        </w:tr></w:tbl>
      </w:body>
    </w:document>"#,
    );
    fs::write(&path, &bytes).expect("write docx");
    fs::write(root.join("~$课程.docx"), &bytes).expect("owner lock");
    let sources = DocumentSources::default();
    let source = sources
        .read_word(&path, false, None)
        .expect("read")
        .expect("text");
    let text = String::from_utf8(source.bytes).expect("utf8");
    assert!(
        text.contains("组织小组") && text.contains("志愿者\n第一课时"),
        "{text}"
    );
    assert!(!text.contains('|'));
    assert!(sources.read_word(&path, true, None).expect("raw").is_none());
    assert!(word::read(&path, Some(16)).is_err());

    let svc = DirectSearchService::default();
    let search = |query: &str| {
        svc.context(ContextOptions {
            root: Some(root.to_path_buf()),
            query: Some(query.to_owned()),
            rg: true,
            ..ContextOptions::default()
        })
    };
    for query in ["组织小组", "第一课时"] {
        let result = search(query).await.expect("search");
        assert_eq!(result.items.len(), 1);
        let item = &result.items[0];
        assert!(item.content.contains(query));
        assert!(item.entity_id.is_none() && item.media.is_empty());
        assert!(matches!(&item.metadata, Some(EntityMetadata::Word(_))));
        assert!(matches!(&item.range, ContentRange::Word {
            verified_pages, completeness: WordPageCompleteness::Unavailable, ..
        } if verified_pages.is_empty()));
        let diagnostics = result.diagnostics.rg.expect("diagnostics");
        assert!(diagnostics.unindexed_files.is_empty());
        assert!(diagnostics.index_warnings.is_empty());
    }
    assert!(search(r"\|").await.expect("separator").items.is_empty());
    let updated = docx_bytes(
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
          <w:body><w:p><w:r><w:t>更新后的内容</w:t></w:r></w:p></w:body>
        </w:document>"#,
    );
    fs::write(&path, updated).expect("update docx");
    assert!(
        search("组织小组")
            .await
            .expect("previous text")
            .items
            .is_empty()
    );
    assert_eq!(
        search("更新后的内容")
            .await
            .expect("updated text")
            .items
            .len(),
        1
    );
    assert!(!root.join(".zvec-grep").exists());
}

#[tokio::test]
async fn missing_word_index_entry_uses_live_text_alongside_indexed_and_invalid_files() {
    let dir = build_indexed_word_workspace();
    let root = dir.path();
    let path = root.join("added.docx");
    fs::write(
        &path,
        docx_bytes(
            r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
          <w:body><w:p><w:r><w:t>canary added</w:t></w:r></w:p></w:body>
        </w:document>"#,
        ),
    )
    .expect("write new document");
    let text = DocumentSources::default()
        .read_word(&path, false, None)
        .expect("read")
        .expect("text");
    assert_eq!(text.bytes, b"canary added");
    let result = DirectSearchService::default()
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            query: Some("canary".into()),
            rg: true,
            ..ContextOptions::default()
        })
        .await
        .expect("mixed search");
    assert_eq!(result.items.len(), 2);
    assert_eq!(result.items[0].content, "canary added");
    assert!(result.items[0].entity_id.is_none());
    assert!(result.items[1].entity_id.is_some());
    let diagnostics = result.diagnostics.rg.expect("diagnostics");
    assert!(diagnostics.unindexed_files.is_empty());
    assert_eq!(diagnostics.index_warnings.len(), 1);
    assert!(diagnostics.index_warnings[0].contains("unindexed.docx"));
}

#[test]
fn native_word_search_uses_indexed_text_and_only_falls_back_on_explicit_text() {
    let dir = build_indexed_word_workspace();
    let sources = DocumentSources::default();
    let indexed = dir.path().join("indexed.docx");
    let source = sources
        .read_word(&indexed, false, None)
        .expect("read")
        .expect("indexed");
    let text = String::from_utf8(source.bytes).expect("utf8");
    assert!(text.contains("Page two mentions canary rollback plan."));
    assert!(text.contains("Page nine repeats canary rollback verification."));
    assert!(!text.contains("proxy only"));
    let missing = dir.path().join("unindexed.docx");
    assert!(
        sources
            .read_word(&missing, false, None)
            .expect("read")
            .expect("skip")
            .bytes
            .is_empty()
    );
    assert!(
        sources
            .read_word(&missing, true, None)
            .expect("raw")
            .is_none()
    );
    assert!(native_pdf::raw_word_fallback(&["-na".into()]));
    assert!(!native_pdf::raw_word_fallback(&[
        "-e".into(),
        "-a".into(),
        "--".into(),
        "--text".into()
    ]));
}

#[allow(clippy::too_many_lines)]
fn build_indexed_word_workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let layout = WorkspaceLayout::new(root).expect("layout");
    fs::create_dir_all(layout.index_dir()).expect("index dir");

    let schema = EmbeddingModelInfo::new(
        ModelInfo::new("fixture", "word-rg", [ContentKind::Text], 32).expect("model"),
        3,
        EmbeddingMetric::Cosine,
        None,
        None,
    )
    .expect("schema");
    let fts = FtsConfig::default();
    let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        graph_enabled: false,
        storage_path: layout.index_dir().into(),
        indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
        fts: fts.clone(),
    })
    .expect("store");

    // Put a dummy binary payload with an obvious raw string that must NOT be grepped on unindexed.docx.
    fs::write(root.join("indexed.docx"), b"PK\x03\x04RAW_ZIP_SECRET_TOKEN").expect("indexed");
    fs::write(
        root.join("unindexed.docx"),
        b"PK\x03\x04UNINDEXED_DOCX_RAW_PAYLOAD",
    )
    .expect("unindexed");

    let file_id = store
        .resolve_file_ids(&[PathBuf::from("indexed.docx")])
        .expect("id")[0];
    let file = FileRecord::new(
        file_id,
        SourcePath::new("indexed.docx").expect("path"),
        FileSnapshot {
            size_bytes: fs::metadata(root.join("indexed.docx")).expect("meta").len(),
            modified_epoch_ms: Some(0),
            content_hash: Some(crate::utils::sha256_hex(
                &fs::read(root.join("indexed.docx")).expect("read"),
            )),
        },
        FileIndexStatus::Indexed {
            indexed_epoch_ms: 0,
            entity_count: 2,
        },
    )
    .expect("file");

    // Section spanning pages 2, 5 (gap), and 9 with hits on pages 2 and 9!
    let p2 = "Page two mentions canary rollback plan.\n";
    let mut p5_lines = String::new();
    for i in 0..12 {
        use std::fmt::Write as _;
        let _ = writeln!(p5_lines, "Intermediate page five filler line {i}.");
    }
    let p9 = "Page nine repeats canary rollback verification.\n";
    let text = format!("{p2}{p5_lines}{p9}");
    let p5_start = p2.len();
    let p9_start = p5_start + p5_lines.len();

    let map = WordSourceMap {
        document_start: 0,
        text_len: text.len(),
        document_pagination: WordDocumentPaginationStatus::Verified {
            backend: "mock:v1".to_owned(),
            page_count: 10,
        },
        parts: vec![
            WordSourcePart {
                range: 0..p5_start,
                block_id: 1,
                origin: WordFieldOrigin::Body,
                location: LocalPageLocation::VerifiedSpan {
                    pages: vec![2],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            },
            WordSourcePart {
                range: p5_start..p9_start,
                block_id: 2,
                origin: WordFieldOrigin::Body,
                location: LocalPageLocation::VerifiedSpan {
                    pages: vec![5],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            },
            WordSourcePart {
                range: p9_start..text.len(),
                block_id: 3,
                origin: WordFieldOrigin::Body,
                location: LocalPageLocation::VerifiedSpan {
                    pages: vec![9],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            },
        ],
    };
    let section_range = Range::Word(Arc::new(WordRange {
        unit_ordinal: 0,
        pages: map.locate(0..text.len()).expect("loc").into_aggregate(),
    }));
    let content = Content::Text(text);
    let eid = EntityId::new(file_id, &content, &section_range).expect("eid");
    let frag = EntityFragment::simple(FragmentId::new(&eid, 0), Range::Full);
    let section_entity = Entity::new(
        eid,
        file_id,
        section_range,
        content,
        Some(EntityMetadata::Word(WordMetadata {
            heading: Some("Rollback Plan".to_owned()),
            level: Some(2),
            scope: Some("Deployment".to_owned()),
            unit_kind: WordUnitKind::Section,
            ..WordMetadata::default()
        })),
        vec![frag.clone()],
    )
    .expect("entity")
    .with_source_map(Some(Arc::new(map)))
    .expect("map");

    // Also add a retrieval_only proxy entity (alt text / formula linear) that `--rg` MUST skip!
    let proxy_content = Content::Text("canary alt text proxy only".to_owned());
    let proxy_map = WordSourceMap {
        document_start: 0,
        text_len: "canary alt text proxy only".len(),
        document_pagination: WordDocumentPaginationStatus::Verified {
            backend: "mock:v1".to_owned(),
            page_count: 10,
        },
        parts: vec![WordSourcePart {
            range: 0.."canary alt text proxy only".len(),
            block_id: 99,
            origin: WordFieldOrigin::AltText,
            location: LocalPageLocation::CoarseEvidenceOnly {
                pages: vec![7],
                reason: crate::domain::WordPageUnavailableReason::LocalAlignmentFailed,
            },
        }],
    };
    let proxy_range = Range::Word(Arc::new(WordRange {
        unit_ordinal: 1,
        pages: proxy_map
            .locate(0.."canary alt text proxy only".len())
            .expect("proxy loc")
            .into_aggregate(),
    }));
    let proxy_id = EntityId::new(file_id, &proxy_content, &proxy_range).expect("proxy id");
    let proxy_frag = EntityFragment {
        id: FragmentId::new(&proxy_id, 0),
        range: Range::Full,
        field_origin: Some(WordFieldOrigin::AltText),
        vector_prefix: None,
        embedding_truncated: false,
    };
    let proxy_entity = Entity::new(
        proxy_id,
        file_id,
        proxy_range,
        proxy_content,
        Some(EntityMetadata::Word(WordMetadata {
            unit_kind: WordUnitKind::Media,
            retrieval_only: true,
            ..WordMetadata::default()
        })),
        vec![proxy_frag.clone()],
    )
    .expect("proxy")
    .with_source_map(Some(Arc::new(proxy_map)))
    .expect("proxy map");

    let indexed_frags = vec![
        IndexedFragment {
            entity_id: section_entity.id().clone(),
            fragment_id: frag.id,
            model: schema.model().reference(),
            vector: vec![1.0, 0.0, 0.0],
            fts_text: "canary rollback".to_owned(),
        },
        IndexedFragment {
            entity_id: proxy_entity.id().clone(),
            fragment_id: proxy_frag.id,
            model: schema.model().reference(),
            vector: vec![0.0, 1.0, 0.0],
            fts_text: "canary alt text proxy only".to_owned(),
        },
    ];
    store
        .replace_file(&file, &[section_entity, proxy_entity], &indexed_frags)
        .expect("replace");
    store.close().expect("close");

    let workspace = Workspace::new(
        root,
        layout.clone(),
        ScanRules::default(),
        CURRENT_INDEX_VERSION,
        Some(uuid::Uuid::new_v4().to_string()),
        1,
        1,
        None,
        IndexState::Enabled(Box::new(
            IndexDescriptor::new(
                fts,
                BTreeMap::new(),
                BTreeMap::new(),
                schema,
                false,
                crate::domain::ImageIndexing::Auto,
            )
            .expect("descriptor"),
        )),
    )
    .expect("workspace");
    write_workspace_manifest(layout.manifest_path(), &workspace).expect("manifest");
    dir
}

#[tokio::test]
async fn t06_word_rg_preserves_non_contiguous_page_windows_metadata_and_skips_proxy_entities() {
    let dir = build_indexed_word_workspace();
    let svc = DirectSearchService::default();
    let result = svc
        .context(ContextOptions {
            root: Some(dir.path().to_path_buf()),
            query: Some("canary".to_owned()),
            rg: true,
            rg_options: RgOptions {
                before_context: 0,
                after_context: 0,
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        })
        .await
        .expect("rg search");

    // Must hit ONLY the canonical section entity (skipping retrieval_only alt-text proxy!).
    assert_eq!(result.items.len(), 1);
    let item = &result.items[0];
    assert_eq!(item.relative_path, PathBuf::from("indexed.docx"));

    // WordMetadata preserved!
    match item.metadata.as_ref() {
        Some(EntityMetadata::Word(word)) => {
            assert_eq!(word.heading.as_deref(), Some("Rollback Plan"));
            assert_eq!(word.scope.as_deref(), Some("Deployment"));
        }
        other => panic!("expected WordMetadata on --rg hit, got {other:?}"),
    }

    // Verified matched pages MUST be [2, 9] — page 5 gap MUST NOT leak into matched pages!
    match &item.range {
        ContentRange::Word {
            verified_pages,
            completeness,
            ..
        } => {
            assert_eq!(verified_pages, &[2, 9]);
            assert_eq!(*completeness, WordPageCompleteness::Complete);
        }
        other => panic!("expected ContentRange::Word, got {other:?}"),
    }

    // Two distinct content_windows: page [2] and page [9] independently!
    assert_eq!(item.content_windows.len(), 2);
    assert!(matches!(
        &item.content_windows[0],
        ContentRange::Word { verified_pages, .. } if verified_pages == &[2]
    ));
    assert!(matches!(
        &item.content_windows[1],
        ContentRange::Word { verified_pages, .. } if verified_pages == &[9]
    ));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn t13_invalid_docx_is_skipped_by_default_and_only_raw_grepped_with_text_flag() {
    let dir = build_indexed_word_workspace();
    let svc = DirectSearchService::default();

    // Invalid DOCX packages must warn without searching their raw bytes.
    let default_res = svc
        .context(ContextOptions {
            root: Some(dir.path().to_path_buf()),
            query: Some("UNINDEXED_DOCX_RAW_PAYLOAD".to_owned()),
            rg: true,
            ..ContextOptions::default()
        })
        .await
        .expect("rg default");
    assert!(
        default_res.items.is_empty(),
        "T13: must never raw-grep unindexed .docx without -a/--text"
    );
    let rg_diag = default_res.diagnostics.rg.expect("rg diagnostics");
    // Skipped files must not trigger the "searched raw content" summary.
    assert!(rg_diag.unindexed_files.is_empty());
    assert!(
        rg_diag
            .index_warnings
            .iter()
            .any(|w| w.contains("unindexed.docx")
                && w.contains("Cannot parse DOCX")
                && w.contains("-a/--text"))
    );

    // Explicit `-a`/`--text` searches raw bytes, labels the raw fallback explicitly, and
    // NEVER fabricates Word section metadata or page numbers (§5.1 row 10 / T13)!
    let raw_res = svc
        .context(ContextOptions {
            root: Some(dir.path().to_path_buf()),
            query: Some("UNINDEXED_DOCX_RAW_PAYLOAD".to_owned()),
            rg: true,
            rg_options: RgOptions {
                text: true,
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        })
        .await
        .expect("rg -a");
    assert_eq!(raw_res.items.len(), 1);
    assert!(
        matches!(raw_res.items[0].range, ContentRange::Text { .. }),
        "T13: raw -a/--text match must emit plain raw coordinates, not Word pages: {:?}",
        raw_res.items[0].range
    );
    assert!(
        raw_res.items[0].metadata.is_none(),
        "T13: raw -a/--text match must not attach Word section metadata"
    );
    assert!(
        raw_res.items[0].source_page_spans.is_empty(),
        "T13: raw -a/--text match must not attach Word page provenance spans"
    );
    let raw_diag = raw_res.diagnostics.rg.expect("raw rg diagnostics");
    assert!(
        raw_diag
            .unindexed_files
            .iter()
            .any(|p| p.ends_with("unindexed.docx")),
        "T13: raw fallback must still record unindexed.docx in unindexed_files"
    );
    assert!(
        raw_diag.index_warnings.iter().any(|w| {
            w.contains("unindexed.docx")
                && w.contains("raw bytes (-a/--text)")
                && w.contains("no Word section or page coordinates")
        }),
        "T13: raw fallback must emit explicit raw-mode diagnostic warning: {:?}",
        raw_diag.index_warnings
    );

    // Distinct failure mode: corrupt/unreadable extraction index on a `.docx` workspace
    // must STILL refuse raw-byte grep without `-a` AND report the distinct index-read failure!
    let corrupt_dir = tempfile::tempdir().expect("corrupt workspace");
    fs::write(
        corrupt_dir.path().join("broken_index.docx"),
        b"PK\x03\x04CORRUPT_INDEX_DOCX_RAW_TOKEN",
    )
    .expect("broken_index.docx");
    let zg_meta = corrupt_dir.path().join(".zvec-grep");
    fs::create_dir_all(&zg_meta).expect("create .zvec-grep");
    fs::write(zg_meta.join("manifest.json"), b"{not-valid-json").expect("corrupt manifest");
    let corrupt_res = svc
        .context(ContextOptions {
            root: Some(corrupt_dir.path().to_path_buf()),
            query: Some("CORRUPT_INDEX_DOCX_RAW_TOKEN".to_owned()),
            rg: true,
            ..ContextOptions::default()
        })
        .await
        .expect("rg on corrupt index");
    assert!(
        corrupt_res.items.is_empty(),
        "T13: corrupt index must still refuse raw-byte grep of .docx without -a"
    );
    let corrupt_diag = corrupt_res.diagnostics.rg.expect("corrupt rg diagnostics");
    assert!(corrupt_diag.unindexed_files.is_empty());
    assert!(corrupt_diag.index_warnings.iter().any(|warning| {
        warning.contains("broken_index.docx") && warning.contains("Cannot parse DOCX")
    }));
    assert!(
        corrupt_diag
            .index_warnings
            .iter()
            .any(|w| w.contains("Cannot read extraction index")),
        "T13: corrupt index warning must be distinct from simply-unindexed warning: {:?}",
        corrupt_diag.index_warnings
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn d04_rg_excludes_synthetic_table_pipes_before_matching_and_limits() {
    use crate::domain::{PageLocateAggregate, WordPageUnavailableReason};

    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let layout = WorkspaceLayout::new(root).expect("layout");
    fs::create_dir_all(layout.index_dir()).expect("index dir");
    let docx_path = root.join("table.docx");
    fs::write(&docx_path, b"PK\x03\x04dummy-table").expect("write table.docx");

    let schema = EmbeddingModelInfo::new(
        ModelInfo::new("fixture", "word-rg-table", [ContentKind::Text], 32).expect("model"),
        3,
        EmbeddingMetric::Cosine,
        None,
        None,
    )
    .expect("schema");
    let fts = FtsConfig::default();
    let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        graph_enabled: false,
        storage_path: layout.index_dir().into(),
        indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
        fts: fts.clone(),
    })
    .expect("store");

    let file_id = store
        .resolve_file_ids(&[PathBuf::from("table.docx")])
        .expect("id")[0];

    // Canonical table row with SyntheticSeparator framing pipes: `| AlphaCell | BetaCell |`
    let row_text = "| AlphaCell | BetaCell |";
    let parts = vec![
        WordSourcePart {
            range: 0..2,
            block_id: 0,
            origin: WordFieldOrigin::SyntheticSeparator,
            location: LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed,
            },
        },
        WordSourcePart {
            range: 2..11,
            block_id: 1,
            origin: WordFieldOrigin::TableCell,
            location: LocalPageLocation::VerifiedSpan {
                pages: vec![4],
                method: WordPageLocatorMethod::DirectLayout,
            },
        },
        WordSourcePart {
            range: 11..14,
            block_id: 0,
            origin: WordFieldOrigin::SyntheticSeparator,
            location: LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed,
            },
        },
        WordSourcePart {
            range: 14..22,
            block_id: 2,
            origin: WordFieldOrigin::TableCell,
            location: LocalPageLocation::VerifiedSpan {
                pages: vec![4],
                method: WordPageLocatorMethod::DirectLayout,
            },
        },
        WordSourcePart {
            range: 22..24,
            block_id: 0,
            origin: WordFieldOrigin::SyntheticSeparator,
            location: LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed,
            },
        },
    ];
    let source_map = Arc::new(WordSourceMap {
        document_start: 0,
        text_len: row_text.len(),
        document_pagination: WordDocumentPaginationStatus::Verified {
            backend: "mock:v1".to_owned(),
            page_count: 5,
        },
        parts,
    });
    let source_range = Range::Word(Arc::new(WordRange {
        unit_ordinal: 0,
        pages: PageLocateAggregate {
            verified_pages: vec![4],
            coarse_evidence_pages: Vec::new(),
            completeness: WordPageCompleteness::Complete,
            unavailable_reasons: Vec::new(),
        },
    }));
    let content = Content::Text(row_text.to_owned());
    let entity_id = EntityId::new(file_id, &content, &source_range).expect("entity id");
    let frag_id = FragmentId::new(&entity_id, 0);
    let entity = Entity::new(
        entity_id.clone(),
        file_id,
        source_range,
        content,
        Some(EntityMetadata::Word(WordMetadata {
            heading: Some("Metrics Table".to_owned()),
            level: Some(1),
            unit_kind: WordUnitKind::Section,
            ..WordMetadata::default()
        })),
        vec![EntityFragment {
            id: frag_id.clone(),
            range: Range::Full,
            field_origin: None,
            vector_prefix: None,
            embedding_truncated: false,
        }],
    )
    .expect("entity")
    .with_source_map(Some(source_map))
    .expect("source map");

    let file = FileRecord::new(
        file_id,
        SourcePath::new("table.docx").expect("path"),
        FileSnapshot {
            size_bytes: fs::metadata(&docx_path).expect("meta").len(),
            modified_epoch_ms: Some(0),
            content_hash: Some(crate::utils::sha256_hex(
                &fs::read(&docx_path).expect("read"),
            )),
        },
        FileIndexStatus::Indexed {
            indexed_epoch_ms: 0,
            entity_count: 1,
        },
    )
    .expect("file");
    store
        .replace_file(
            &file,
            &[entity],
            &[IndexedFragment {
                entity_id,
                fragment_id: frag_id,
                model: schema.model().reference(),
                vector: vec![1.0, 0.0, 0.0],
                fts_text: row_text.to_owned(),
            }],
        )
        .expect("replace");
    store.close().expect("close");

    let workspace = Workspace::new(
        root,
        layout.clone(),
        ScanRules::default(),
        CURRENT_INDEX_VERSION,
        Some(uuid::Uuid::new_v4().to_string()),
        1,
        1,
        None,
        IndexState::Enabled(Box::new(
            IndexDescriptor::new(
                fts,
                BTreeMap::new(),
                BTreeMap::new(),
                schema,
                false,
                crate::domain::ImageIndexing::Auto,
            )
            .expect("descriptor"),
        )),
    )
    .expect("workspace");
    write_workspace_manifest(layout.manifest_path(), &workspace).expect("manifest");

    let svc = DirectSearchService::new();

    // 1. `--rg -F '|'` MUST return ZERO hits (never match synthetic table pipes)!
    let pipe_res = svc
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            query: Some("|".to_owned()),
            rg: true,
            rg_options: RgOptions {
                fixed_strings: true,
                max_count: Some(1),
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        })
        .await
        .expect("rg pipe");
    assert!(
        pipe_res.items.is_empty(),
        "D04: `--rg -F '|'` must not match synthetic table pipes: {:?}",
        pipe_res.items
    );

    // 2. `--rg -F 'AlphaCell | BetaCell'` MUST return ZERO hits (cannot cross synthetic separator)!
    let cross_res = svc
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            query: Some("AlphaCell | BetaCell".to_owned()),
            rg: true,
            rg_options: RgOptions {
                fixed_strings: true,
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        })
        .await
        .expect("rg cross pipe");
    assert!(
        cross_res.items.is_empty(),
        "D04: `--rg -F 'AlphaCell | BetaCell'` must not cross synthetic separator: {:?}",
        cross_res.items
    );

    // 3. `--rg -F 'AlphaCell'` with `max_count = 1` STILL returns the real cell hit on page 4!
    let real_res = svc
        .context(ContextOptions {
            root: Some(root.to_path_buf()),
            query: Some("AlphaCell".to_owned()),
            rg: true,
            rg_options: RgOptions {
                fixed_strings: true,
                max_count: Some(1),
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        })
        .await
        .expect("rg real cell");
    assert_eq!(real_res.items.len(), 1);
    assert_eq!(real_res.items[0].match_ranges.len(), 1);
    assert!(matches!(
        real_res.items[0].match_ranges[0],
        ContentRange::Word { ref verified_pages, .. } if verified_pages == &[4]
    ));
}

#[tokio::test]
#[allow(clippy::too_many_lines, clippy::similar_names)]
async fn s05_cross_workspace_rg_signs_each_workspace_independently() {
    use crate::api::media::{MediaRendition, ReadMediaOptions, read_media_sync};
    use crate::domain::{
        MediaLocation, MediaOccurrence, MediaRenderStatus, WordAttachedMedia, WordMediaKind,
    };
    use crate::storage::{blobs::BlobStore, media_handle::load_or_create_media_key};

    let parent = tempfile::tempdir().expect("parent");
    let parent_root = fs::canonicalize(parent.path()).expect("canon parent");

    let build_sub_ws =
        |name: &str, init_key: bool| -> (std::path::PathBuf, WorkspaceLayout, String) {
            let ws_root = parent_root.join(name);
            fs::create_dir_all(&ws_root).expect("mkdir ws");
            let docx_path = ws_root.join(format!("{name}.docx"));
            fs::write(&docx_path, b"PK\x03\x04stub-docx").expect("docx");

            let layout = WorkspaceLayout::new(&ws_root).expect("layout");
            fs::create_dir_all(layout.storage_dir()).expect("storage");
            let fts = FtsConfig::default();
            let schema = EmbeddingModelInfo::new(
                ModelInfo::new("test", "m", [ContentKind::Text], 8).expect("model"),
                3,
                EmbeddingMetric::Cosine,
                Some(512),
                None,
            )
            .expect("schema");
            let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
                graph_enabled: false,
                storage_path: layout.index_dir().into(),
                indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
                fts: fts.clone(),
            })
            .expect("store");

            let mut img = image::RgbaImage::new(8, 8);
            let shade = if name == "ws_a" { 40 } else { 200 };
            for p in img.pixels_mut() {
                *p = image::Rgba([shade, 100, 150, 255]);
            }
            let mut png_cur = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut png_cur, image::ImageFormat::Png)
                .expect("png");
            let png = png_cur.into_inner();
            let sha = crate::utils::sha256_hex(&png);
            BlobStore::new(layout.index_dir())
                .write_blob(&sha, &png)
                .expect("blob");

            let text = format!("Shared cross_ws_needle inside {name}");
            let file_id = store
                .resolve_file_ids(&[PathBuf::from(format!("{name}.docx"))])
                .expect("file id")[0];
            let source_map = WordSourceMap {
                document_start: 0,
                text_len: text.len(),
                document_pagination: WordDocumentPaginationStatus::Verified {
                    backend: "mock".to_owned(),
                    page_count: 1,
                },
                parts: vec![WordSourcePart {
                    range: 0..text.len(),
                    block_id: 1,
                    origin: WordFieldOrigin::Body,
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![1],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                }],
            };
            let range = Range::Word(Arc::new(WordRange {
                unit_ordinal: 0,
                pages: source_map
                    .locate(0..text.len())
                    .expect("loc")
                    .into_aggregate(),
            }));
            let content = Content::Text(text.clone());
            let entity_id = EntityId::new(file_id, &content, &range).expect("eid");
            let frag_id = FragmentId::new(&entity_id, 0);
            let occ_id = format!("occ:{name}");
            let entity = Entity::new(
                entity_id.clone(),
                file_id,
                range,
                content,
                Some(EntityMetadata::Word(WordMetadata {
                    heading: Some(format!("Section {name}")),
                    level: Some(1),
                    unit_kind: WordUnitKind::Section,
                    attached_media: vec![WordAttachedMedia {
                        occurrence_id: occ_id.clone(),
                        kind: WordMediaKind::Image,
                        blob_sha256: Some(sha.clone()),
                        mime: Some("image/png".to_owned()),
                        width: Some(8),
                        height: Some(8),
                        byte_size: Some(png.len() as u64),
                        alt_text: Some(format!("Img {name}")),
                        title: None,
                        caption: None,
                        formula_linear: None,
                        formula_label: None,
                        location: LocalPageLocation::VerifiedSpan {
                            pages: vec![1],
                            method: WordPageLocatorMethod::DirectLayout,
                        },
                        render_status: MediaRenderStatus::Ready,
                        projection_status: None,
                        anchor_byte_offset: Some(0),
                    }],
                    ..WordMetadata::default()
                })),
                vec![EntityFragment::simple(frag_id.clone(), Range::Full)],
            )
            .expect("ent")
            .with_source_map(Some(Arc::new(source_map)))
            .expect("map");

            let mut file = FileRecord::new(
                file_id,
                SourcePath::new(format!("{name}.docx")).expect("rel"),
                FileSnapshot {
                    size_bytes: fs::metadata(&docx_path).expect("meta").len(),
                    modified_epoch_ms: Some(0),
                    content_hash: Some(crate::utils::sha256_hex(
                        &fs::read(&docx_path).expect("read"),
                    )),
                },
                FileIndexStatus::Indexed {
                    indexed_epoch_ms: 0,
                    entity_count: 1,
                },
            )
            .expect("file");
            file.set_media_occurrences(vec![MediaOccurrence {
                occurrence_id: occ_id,
                kind: WordMediaKind::Image,
                blob_sha256: Some(sha.clone()),
                mime: Some("image/png".to_owned()),
                width: Some(8),
                height: Some(8),
                byte_size: Some(png.len() as u64),
                alt_text: Some(format!("Img {name}")),
                title: None,
                caption: None,
                formula_linear: None,
                formula_label: None,
                section_entity_id: Some(entity_id.as_str().to_owned()),
                context_span_refs: std::iter::once(0..text.len()).collect(),
                location: MediaLocation::Word(LocalPageLocation::VerifiedSpan {
                    pages: vec![1],
                    method: WordPageLocatorMethod::DirectLayout,
                }),
                render_status: MediaRenderStatus::Ready,
                projection_status: None,
                source_part: None,
            }]);
            store
                .replace_file(
                    &file,
                    &[entity],
                    &[IndexedFragment {
                        entity_id,
                        fragment_id: frag_id,
                        model: schema.model().reference(),
                        vector: vec![1.0, 0.0, 0.0],
                        fts_text: text,
                    }],
                )
                .expect("replace");
            store.close().expect("close");

            let workspace = Workspace::new(
                &ws_root,
                layout.clone(),
                ScanRules::default(),
                CURRENT_INDEX_VERSION,
                Some(uuid::Uuid::new_v4().to_string()),
                1,
                1,
                None,
                IndexState::Enabled(Box::new(
                    IndexDescriptor::new(
                        fts,
                        BTreeMap::new(),
                        BTreeMap::new(),
                        schema,
                        false,
                        crate::domain::ImageIndexing::Auto,
                    )
                    .expect("desc"),
                )),
            )
            .expect("ws");
            write_workspace_manifest(layout.manifest_path(), &workspace).expect("manifest");
            if init_key {
                load_or_create_media_key(&layout).expect("init key");
            }
            (ws_root, layout, sha)
        };

    // Phase 1: `ws_a` has NO `media.key`, `ws_b` HAS its own `media.key`.
    let (ws_a_root, ws_a_layout, _) = build_sub_ws("ws_a", false);
    let (ws_b_root, _, sha_b) = build_sub_ws("ws_b", true);

    let svc = DirectSearchService::new();
    let res1 = svc
        .context(ContextOptions {
            root: Some(parent_root.clone()),
            query: Some("cross_ws_needle".to_owned()),
            rg: true,
            ..ContextOptions::default()
        })
        .await
        .expect("rg across parent dir");
    assert_eq!(res1.items.len(), 2, "must match both ws_a and ws_b");
    let item_a1 = res1
        .items
        .iter()
        .find(|i| i.absolute_path.starts_with(&ws_a_root))
        .expect("ws_a item");
    let item_b1 = res1
        .items
        .iter()
        .find(|i| i.absolute_path.starts_with(&ws_b_root))
        .expect("ws_b item");
    assert!(
        item_a1.media[0].handle.is_none(),
        "S05: ws_a without media.key must not produce a handle"
    );
    assert!(
        !ws_a_layout.media_key_path().exists(),
        "S05: query must NOT create media.key in ws_a"
    );
    let handle_b1 = item_b1.media[0]
        .handle
        .as_deref()
        .expect("S05: ws_b MUST produce a valid handle even when ws_a lacks a key");
    assert_eq!(
        item_b1.media[0].workspace_root.as_deref(),
        Some(ws_b_root.as_path()),
        "S05: ws_b media must carry its own workspace_root"
    );
    let read_b1 = read_media_sync(
        &ReadMediaOptions {
            root: item_b1.media[0].workspace_root.clone(),
            handle: handle_b1.to_owned(),
            rendition: MediaRendition::Persisted,
            max_bytes: None,
            max_dimension: None,
        },
        None,
    )
    .expect("S05: reading ws_b handle against ws_b root must succeed");
    assert_eq!(read_b1.blob_sha256, sha_b);

    // Phase 2: Now BOTH `ws_a` and `ws_b` have distinct media signing keys -> each signs with its OWN key!
    load_or_create_media_key(&ws_a_layout).expect("init ws_a key");
    let res2 = svc
        .context(ContextOptions {
            root: Some(parent_root),
            query: Some("cross_ws_needle".to_owned()),
            rg: true,
            ..ContextOptions::default()
        })
        .await
        .expect("rg across parent dir phase 2");
    assert_eq!(res2.items.len(), 2);
    let item_a2 = res2
        .items
        .iter()
        .find(|i| i.absolute_path.starts_with(&ws_a_root))
        .expect("ws_a item 2");
    let item_b2 = res2
        .items
        .iter()
        .find(|i| i.absolute_path.starts_with(&ws_b_root))
        .expect("ws_b item 2");
    let handle_a2 = item_a2.media[0].handle.as_deref().expect("ws_a handle");
    let handle_b2 = item_b2.media[0].handle.as_deref().expect("ws_b handle");
    assert_eq!(
        item_a2.media[0].workspace_root.as_deref(),
        Some(ws_a_root.as_path())
    );
    assert_eq!(
        item_b2.media[0].workspace_root.as_deref(),
        Some(ws_b_root.as_path())
    );
    read_media_sync(
        &ReadMediaOptions {
            root: Some(ws_a_root.clone()),
            handle: handle_a2.to_owned(),
            rendition: MediaRendition::Persisted,
            max_bytes: None,
            max_dimension: None,
        },
        None,
    )
    .expect("ws_a handle reads against ws_a");
    read_media_sync(
        &ReadMediaOptions {
            root: Some(ws_b_root.clone()),
            handle: handle_b2.to_owned(),
            rendition: MediaRendition::Persisted,
            max_bytes: None,
            max_dimension: None,
        },
        None,
    )
    .expect("ws_b handle reads against ws_b");
    let cross_err = read_media_sync(
        &ReadMediaOptions {
            root: Some(ws_a_root),
            handle: handle_b2.to_owned(),
            rendition: MediaRendition::Persisted,
            max_bytes: None,
            max_dimension: None,
        },
        None,
    )
    .expect_err("S05: ws_b handle MUST NOT authorize against ws_a");
    assert!(cross_err.message().contains("[media:unauthorized]"));
}

fn docx_bytes(doc_xml: &str) -> Vec<u8> {
    crate::extraction::build_docx(doc_xml, None, None, &[])
}

#[tokio::test]
async fn word_notes_do_not_replace_body_matches_at_the_same_offset() {
    let dir = tempfile::tempdir().expect("workspace");
    let path = dir.path().join("notes.docx");
    let bytes = crate::extraction::build_docx(
        r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:body><w:p><w:r><w:t>needle body</w:t><w:footnoteReference w:id="1"/></w:r></w:p></w:body>
        </w:document>"#,
        None,
        Some(r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdFn" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/>
        </Relationships>"#),
        &[("word/footnotes.xml", br#"<w:footnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:footnote w:id="1" w:type="normal"><w:p><w:r><w:t>needle note</w:t></w:r></w:p></w:footnote>
        </w:footnotes>"#)],
    );
    fs::write(&path, bytes).expect("write docx");
    let source = DocumentSources::default()
        .read_word(&path, false, None)
        .expect("read")
        .expect("text");
    assert_eq!(source.bytes, b"needle body\nneedle note");
    let result = DirectSearchService::default()
        .context(ContextOptions {
            root: Some(dir.path().to_path_buf()),
            query: Some("needle".into()),
            rg: true,
            ..ContextOptions::default()
        })
        .await
        .expect("search");
    assert_eq!(result.items.len(), 2);
    assert_eq!(result.items[0].content, "needle body");
    assert_eq!(result.items[1].content, "needle note");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn d04_r3_rg_invert_match_ignores_synthetic_table_separators() {
    use crate::api::context::options::RgOptions;
    use crate::extraction::{ChunkOptions, WordPreparedSource, extract_word};

    let docx_bytes = docx_bytes(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:tbl>
      <w:tr>
        <w:tc><w:p><w:r><w:t>AlphaCell</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>BetaCell</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>GammaCell</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>DeltaCell</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#,
    );
    let parsed =
        zg_ooxml::parse_docx(&docx_bytes, &zg_ooxml::OoxmlLimits::default()).expect("parse");
    let prepared = WordPreparedSource {
        document: parsed.document,
        pagination: crate::extraction::WordPaginationResult::unavailable(
            crate::domain::WordPageUnavailableReason::LayoutEngineUnavailable,
            None,
            false,
        ),
        normalized_images: std::collections::HashMap::new(),
        rendered_formulas: std::collections::HashMap::new(),
        derivation_fingerprint: "d04-r3".to_owned(),
        derived_status: crate::domain::FileDerivedStatus::Complete,
        warnings: Vec::new(),
    };
    let extracted = extract_word(&prepared, ChunkOptions::default(), false).expect("extract");

    let temp = tempfile::tempdir().expect("temp");
    let root = fs::canonicalize(temp.path()).expect("canon");
    let docx_path = root.join("table.docx");
    fs::write(&docx_path, &docx_bytes).expect("write docx");

    let layout = WorkspaceLayout::new(&root).expect("layout");
    fs::create_dir_all(layout.storage_dir()).expect("mkdir");
    let fts = FtsConfig::default();
    let schema = EmbeddingModelInfo::new(
        ModelInfo::new("test", "m", [ContentKind::Text], 8).expect("model"),
        3,
        EmbeddingMetric::Cosine,
        Some(512),
        None,
    )
    .expect("schema");
    let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        graph_enabled: false,
        storage_path: layout.index_dir().into(),
        indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
        fts: fts.clone(),
    })
    .expect("store");
    let file_id = store
        .resolve_file_ids(&[PathBuf::from("table.docx")])
        .expect("fid")[0];
    let mut entities = Vec::new();
    let mut frags = Vec::new();
    for ext in extracted.fragments {
        let eid = EntityId::new_with_entity_source_map(
            file_id,
            &ext.content,
            &ext.source_range,
            ext.source_map.as_ref(),
        )
        .expect("eid");
        let mut efrags = Vec::new();
        for (i, f) in ext.fragments.iter().enumerate() {
            let fid = FragmentId::new(&eid, u32::try_from(i).expect("idx"));
            frags.push(IndexedFragment {
                entity_id: eid.clone(),
                fragment_id: fid.clone(),
                model: schema.model().reference(),
                vector: vec![1.0, 0.0, 0.0],
                fts_text: String::new(),
            });
            efrags.push(EntityFragment {
                id: fid,
                range: f.range.clone(),
                field_origin: f.field_origin,
                vector_prefix: f.vector_prefix.clone(),
                embedding_truncated: false,
            });
        }
        entities.push(
            Entity::new(
                eid,
                file_id,
                ext.source_range,
                ext.content,
                ext.metadata,
                efrags,
            )
            .expect("ent")
            .with_source_map(ext.source_map)
            .expect("map"),
        );
    }
    let meta = fs::metadata(&docx_path).expect("meta");
    let file_record = FileRecord::new(
        file_id,
        SourcePath::new("table.docx").expect("sp"),
        FileSnapshot {
            size_bytes: meta.len(),
            modified_epoch_ms: None,
            content_hash: Some(crate::utils::sha256_hex(&docx_bytes)),
        },
        FileIndexStatus::Indexed {
            indexed_epoch_ms: 1,
            entity_count: u64::try_from(entities.len()).expect("u64"),
        },
    )
    .expect("file");
    store
        .replace_file(&file_record, &entities, &frags)
        .expect("replace");
    store.close().expect("close");
    let workspace = Workspace::new(
        &root,
        layout.clone(),
        ScanRules::default(),
        CURRENT_INDEX_VERSION,
        Some(uuid::Uuid::new_v4().to_string()),
        1,
        1,
        None,
        IndexState::Enabled(Box::new(
            IndexDescriptor::new(
                fts,
                BTreeMap::new(),
                BTreeMap::new(),
                schema,
                false,
                crate::domain::ImageIndexing::Auto,
            )
            .expect("desc"),
        )),
    )
    .expect("ws");
    write_workspace_manifest(layout.manifest_path(), &workspace).expect("manifest");

    let svc = DirectSearchService::new();

    // 1. Forward `--rg -F '|'`: synthetic table pipes MUST yield 0 hits.
    let fwd_pipe = svc
        .context(ContextOptions {
            root: Some(root.clone()),
            query: Some("|".to_owned()),
            rg: true,
            rg_options: RgOptions {
                fixed_strings: true,
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        })
        .await
        .expect("fwd pipe");
    assert!(
        fwd_pipe.items.is_empty(),
        "D04: forward `--rg -F '|'` must return 0 hits"
    );

    // 2. Inverted `--rg -v -F '|'`: synthetic table pipes MUST NOT suppress table rows!
    let inv_pipe = svc
        .context(ContextOptions {
            root: Some(root.clone()),
            query: Some("|".to_owned()),
            rg: true,
            rg_options: RgOptions {
                fixed_strings: true,
                invert_match: true,
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        })
        .await
        .expect("inv pipe");
    let inv_pipe_text: String = inv_pipe.items.iter().map(|i| i.content.as_str()).collect();
    assert!(
        inv_pipe_text.contains("AlphaCell") && inv_pipe_text.contains("GammaCell"),
        "D04-R3: `--rg -v -F '|'` MUST return both table rows (synthetic pipes do not match!): {:?}",
        inv_pipe.items
    );

    // 3. Inverted `--rg -v -F 'AlphaCell'`: genuine cell match excludes row 1, keeps row 2!
    let inv_alpha = svc
        .context(ContextOptions {
            root: Some(root.clone()),
            query: Some("AlphaCell".to_owned()),
            rg: true,
            rg_options: RgOptions {
                fixed_strings: true,
                invert_match: true,
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        })
        .await
        .expect("inv alpha");
    let inv_alpha_text: String = inv_alpha.items.iter().map(|i| i.content.as_str()).collect();
    assert!(
        !inv_alpha_text.contains("AlphaCell") && inv_alpha_text.contains("GammaCell"),
        "D04-R3: `--rg -v -F 'AlphaCell'` must exclude row 1 and keep row 2: {inv_alpha_text:?}"
    );

    // 4. Inverted `--rg -v -F 'AlphaCell | BetaCell'`: cross-cell match over synthetic separator
    //    is excluded, so BOTH rows remain unmatched and are returned!
    let inv_cross = svc
        .context(ContextOptions {
            root: Some(root.clone()),
            query: Some("AlphaCell | BetaCell".to_owned()),
            rg: true,
            rg_options: RgOptions {
                fixed_strings: true,
                invert_match: true,
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        })
        .await
        .expect("inv cross");
    let inv_cross_text: String = inv_cross.items.iter().map(|i| i.content.as_str()).collect();
    assert!(
        inv_cross_text.contains("AlphaCell") && inv_cross_text.contains("GammaCell"),
        "D04-R3: `--rg -v -F 'AlphaCell | BetaCell'` must return both rows: {inv_cross_text:?}"
    );

    // 5. Inverted with `max_count = 1`: returns only 1 row (respects line limit!).
    let inv_limited = svc
        .context(ContextOptions {
            root: Some(root),
            query: Some("|".to_owned()),
            rg: true,
            rg_options: RgOptions {
                fixed_strings: true,
                invert_match: true,
                max_count: Some(1),
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        })
        .await
        .expect("inv max_count");
    let limited_lines: usize = inv_limited
        .items
        .iter()
        .map(|i| i.content.lines().count())
        .sum();
    assert_eq!(
        limited_lines, 1,
        "D04-R3: `--rg -v -F '|' -m 1` must stop after 1 unmatched row"
    );
}
