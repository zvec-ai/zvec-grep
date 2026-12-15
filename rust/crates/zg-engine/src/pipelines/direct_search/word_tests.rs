//! Direct search (`--rg`) tests for Word (`.docx`) documents:
//! - T06: non-contiguous page windows (pages 2 and 9) omit intermediate pages and retain `WordMetadata`.
//! - T13: unindexed `.docx` files are skipped with warning rather than raw-byte grepped unless `-a`.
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
        embeddings: vec![schema.clone()],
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
            IndexDescriptor::new(fts, BTreeMap::new(), BTreeMap::new(), schema, false)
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
async fn t13_unindexed_docx_is_skipped_by_default_and_only_raw_grepped_with_text_flag() {
    let dir = build_indexed_word_workspace();
    let svc = DirectSearchService::default();

    // Default `--rg` MUST NOT raw-grep unindexed.docx and MUST emit unindexed warning!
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
    assert!(
        rg_diag
            .unindexed_files
            .iter()
            .any(|p| p.ends_with("unindexed.docx"))
    );
    assert!(
        rg_diag
            .index_warnings
            .iter()
            .any(|w| w.contains("unindexed.docx") && w.contains("-a/--text"))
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
    assert!(
        corrupt_diag
            .unindexed_files
            .iter()
            .any(|p| p.ends_with("broken_index.docx"))
    );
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
        embeddings: vec![schema.clone()],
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
            IndexDescriptor::new(fts, BTreeMap::new(), BTreeMap::new(), schema, false)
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
