use super::*;
use crate::{
    api::context::{options::RgOptions, result::ContentRange},
    domain::{
        Content, ContentKind, Entity, EntityFragment, EntityId, FileIndexStatus, FileRecord,
        FileSnapshot, FragmentId, FtsConfig, IndexDescriptor, IndexState, PdfBlock, PdfSourceMap,
        PdfSourcePart, Range, ScanRules, SourcePath, Workspace, WorkspaceLayout,
        model::{EmbeddingMetric, EmbeddingModelInfo, ModelInfo},
    },
    storage::{
        IndexStore,
        types::{IndexedFragment, StorageBackend, WorkspaceIndexStorageOptions},
    },
    workspace::{CURRENT_INDEX_VERSION, manifest::write_workspace_manifest},
};
use std::{collections::BTreeMap, fs, sync::Arc};

mod page_windows;

fn fixture_with_pages(texts: &[&[(u32, &str)]]) -> tempfile::TempDir {
    fixture_with_files(texts, &["manual.pdf"])
}

fn fixture_with_files(texts: &[&[(u32, &str)]], names: &[&str]) -> tempfile::TempDir {
    fixture_with_offsets(texts, names, &[])
}

fn fixture_with_offsets(
    texts: &[&[(u32, &str)]],
    names: &[&str],
    offsets: &[usize],
) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("workspace");
    write_fixture(dir.path(), texts, names, offsets, FtsConfig::default());
    dir
}

#[expect(
    clippy::too_many_lines,
    reason = "Persisted fixture covers source mappings and FTS projections"
)]
fn write_fixture(
    root: &Path,
    texts: &[&[(u32, &str)]],
    names: &[&str],
    offsets: &[usize],
    fts: FtsConfig,
) {
    let layout = WorkspaceLayout::new(root).expect("layout");
    let schema = EmbeddingModelInfo::new(
        ModelInfo::new("fixture", "pdf-rg", [ContentKind::Text], 32).expect("model"),
        3,
        EmbeddingMetric::Cosine,
        None,
        None,
    )
    .expect("schema");
    fs::create_dir_all(layout.index_dir()).expect("index directory");
    let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        backend: StorageBackend::Zvec,
        graph_enabled: false,
        storage_path: layout.index_dir().into(),
        indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
        fts: fts.clone(),
    })
    .expect("store");
    fs::write(root.join("a.md"), "Recovery wait is 5 minutes.\n").expect("ordinary text");
    for name in names {
        fs::write(root.join(name), "%PDF-1.7\n<xmp>metadata-only</xmp>").expect("raw PDF");
        let id = store.resolve_file_ids(&[PathBuf::from(name)]).expect("id")[0];
        let file = FileRecord::new(
            id,
            SourcePath::new(*name).expect("path"),
            FileSnapshot {
                size_bytes: fs::metadata(root.join(name))
                    .expect("valid test fixture")
                    .len(),
                modified_epoch_ms: Some(0),
                content_hash: Some(crate::utils::sha256_hex(
                    &fs::read(root.join(name)).expect("valid test fixture"),
                )),
            },
            FileIndexStatus::NotIndexed,
        )
        .expect("file");
        let mut start = 0;
        let mut entities = Vec::new();
        let mut fragments = Vec::new();
        for (index, blocks) in texts.iter().enumerate() {
            let mut text = String::new();
            let mut parts = Vec::new();
            for (block_index, (page, block_text)) in blocks.iter().enumerate() {
                let start = text.len();
                text.push_str(block_text);
                parts.push(PdfSourcePart {
                    range: start..text.trim_end_matches('\n').len(),
                    block: PdfBlock {
                        page: *page,
                        id: u32::try_from(block_index + 1).expect("block ID"),
                        page_width: 612.0,
                        page_height: 792.0,
                        bbox: Some(crate::domain::PdfRect {
                            x: 10.125,
                            y: 20.0625,
                            width: 40.5,
                            height: 8.75,
                        }),
                    },
                });
            }
            let map = Arc::new(PdfSourceMap {
                markdown_start: offsets.get(index).copied().unwrap_or(start),
                text_len: text.len(),
                parts,
            });
            let range = Range::Pdf(map.locate(0..text.len()).expect("location").into());
            let text_len = text.len();
            let content = Content::Text(text);
            let entity_id =
                EntityId::new_with_source_map(id, &content, &range, Some(&map)).expect("entity id");
            let fragment_id = FragmentId::new(&entity_id, 0);
            entities.push(
                Entity::new(
                    entity_id.clone(),
                    id,
                    range,
                    content,
                    None,
                    vec![EntityFragment {
                        id: fragment_id.clone(),
                        range: Range::Full,
                    }],
                )
                .expect("entity")
                .with_source_map(Some(map))
                .expect("source map"),
            );
            fragments.push(IndexedFragment {
                entity_id,
                fragment_id,
                model: schema.model().reference(),
                vector: vec![1.0, 0.0, 0.0],
                fts_text: format!("unrelated search projection {index}"),
            });
            start += text_len + 2;
        }
        store
            .replace_file(&file, &entities, &fragments)
            .expect("store entities");
    }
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
    write_workspace_manifest(layout.manifest_path(), &workspace).expect("publish");
}

fn fixture() -> tempfile::TempDir {
    fixture_with_pages(&[
        &[
            (2, "# Recovery\n\nRecovery wait is 5 minutes.\n"),
            (3, "中😀 Recovery wait is 10 minutes.\n"),
            (4, "entity tail"),
        ],
        &[(2, "entity head\nRecovery restarts here.\n")],
    ])
}
fn options(root: &Path, query: &str) -> ContextOptions {
    ContextOptions {
        root: Some(root.into()),
        query: Some(query.into()),
        rg: true,
        file_types: vec!["pdf".into()],
        limit: None,
        ..ContextOptions::default()
    }
}

#[test]
fn native_pdf_source_merges_overlaps_and_uses_the_nearest_index() {
    let root = fixture_with_offsets(
        &[
            &[(1, "中😀 tail")],
            &[(1, "a中😀")],
            &[(2, "end")],
            &[(1, "中")],
        ],
        &["manual.pdf"],
        &[1, 0, 15, 1],
    );
    let nested = root.path().join("nested");
    fs::create_dir(&nested).expect("nested workspace");
    write_fixture(
        &nested,
        &[&[(1, "inner document")]],
        &["manual.pdf"],
        &[],
        FtsConfig::default(),
    );

    let sources = PdfSources::default();
    for (directory, expected) in [
        (root.path(), "a中😀 tail\n\nend"),
        (nested.as_path(), "inner document"),
    ] {
        let source = sources
            .read(&directory.join("manual.pdf"))
            .expect("read index")
            .expect("indexed PDF");
        assert_eq!(source.bytes, expected.as_bytes());
    }
    let missing = root.path().join("unindexed.pdf");
    fs::write(&missing, b"%PDF-1.7\nraw").expect("raw PDF");
    assert!(sources.read(&missing).expect("raw fallback").is_none());
}

#[test]
fn native_pdf_reports_match_pages_and_warns_about_stale_text() {
    // rg owns process-wide logging and writes directly to stdout and stderr.
    const MESSAGES: &str = "ZG_TEST_PDF_MESSAGES";
    if let Some(flag) = std::env::var_os(MESSAGES) {
        let args = [
            "--no-config".into(),
            flag,
            "needle".into(),
            "manual.pdf".into(),
        ];
        assert_eq!(
            crate::ZvecGrep::run_pattern_cli(&args),
            std::process::ExitCode::SUCCESS
        );
        return;
    }

    // The first hit follows an overlapping UTF-8 prefix. The second spans
    // two pages after a gap in the original Markdown.
    let root = fixture_with_offsets(
        &[
            &[(1, "中😀 ind")],
            &[(1, "😀 indexed "), (2, "needle\n")],
            &[(3, "second nee"), (4, "dle\n")],
        ],
        &["manual.pdf"],
        &[0, "中".len(), 100],
    );
    let search = |flag: &str| {
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "pipelines::direct_search::pdf_tests::native_pdf_reports_match_pages_and_warns_about_stale_text",
                "--nocapture",
            ])
            .current_dir(root.path())
            .env(MESSAGES, flag)
            .output()
            .expect("native PDF search");
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("[pages: 2] 中😀 indexed needle\n")
                && stdout.contains("[pages: 3,4] second needle\n")
                && !stdout.contains("Warning:"),
            "{stdout}"
        );
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    assert!(!search("--messages").contains("Warning:"));
    fs::write(root.path().join("manual.pdf"), "%PDF-1.7\nchanged").expect("changed PDF");
    let warning = search("--messages");
    assert!(
        warning.contains("manual.pdf") && warning.contains("possibly stale"),
        "{warning}"
    );
    assert!(!search("--no-messages").contains("Warning:"));
}

#[tokio::test]
async fn pdf_rg_uses_the_candidate_workspace_from_an_unindexed_parent() {
    let parent = tempfile::tempdir().expect("parent");
    let project = parent.path().join("project");
    fs::create_dir(&project).expect("project");
    write_fixture(
        &project,
        &[&[(2, "needle recovery instructions\n")]],
        &["manual.pdf"],
        &[],
        FtsConfig::default(),
    );
    let service = DirectSearchService::new();
    for (root, paths, expected_path) in [
        (project.as_path(), vec!["manual.pdf"], "manual.pdf"),
        (
            parent.path(),
            vec!["project/manual.pdf"],
            "project/manual.pdf",
        ),
        (parent.path(), vec!["project"], "project/manual.pdf"),
        (parent.path(), vec![], "project/manual.pdf"),
    ] {
        let mut request = options(root, "needle");
        request.rg_paths = paths.into_iter().map(PathBuf::from).collect();
        let result = service.context(request).await.expect("extracted search");
        assert_eq!(result.items.len(), 1);
        let item = &result.items[0];
        assert_eq!(item.relative_path, Path::new(expected_path));
        assert_eq!(item.content, "needle recovery instructions\n");
        assert!(matches!(&item.range, ContentRange::Pdf { pages, .. } if pages == &[2]));
        assert_eq!(item.pdf_boxes.len(), 1);
        let diagnostics = result.diagnostics.rg.expect("diagnostics");
        assert!(diagnostics.index_warnings.is_empty());
        assert!(diagnostics.unindexed_files.is_empty());
    }
    // A single walk can mix indexed children with ordinary raw PDFs.
    fs::write(parent.path().join("raw.pdf"), "%PDF-1.7\nneedle raw\n").expect("raw PDF");
    let result = service
        .context(options(parent.path(), "needle"))
        .await
        .expect("mixed workspaces");
    assert_eq!(result.items.len(), 2);
    assert!(matches!(result.items[0].range, ContentRange::Pdf { .. }));
    assert_eq!(result.items[1].relative_path, Path::new("raw.pdf"));
    assert!(matches!(result.items[1].range, ContentRange::Text { .. }));
    let diagnostics = result.diagnostics.rg.expect("diagnostics");
    assert!(diagnostics.unindexed_files.is_empty());
    assert!(diagnostics.index_warnings.is_empty());
    assert!(!parent.path().join(".zvec-grep").exists());
}

#[tokio::test]
async fn pdf_rg_stop_on_nonmatch_is_file_scoped_across_entities() {
    let cases: &[&[&[(u32, &str)]]] = &[
        &[&[(1, "prefix\nhit first\ngap\n")], &[(2, "hit hidden\n")]],
        &[&[(1, "hit first\n")], &[(2, "gap\nhit hidden\n")]],
    ];
    for texts in cases {
        let dir = fixture_with_files(texts, &["first.pdf", "second.pdf"]);
        let service = DirectSearchService::new();
        let mut request = options(dir.path(), "hit");
        request.rg_options.stop_on_nonmatch = true;
        request.rg_options.after_context = 1;
        let result = service.context(request).await.expect("PDF query");
        assert_eq!(result.items.len(), 2);
        for name in ["first.pdf", "second.pdf"] {
            let item = result
                .items
                .iter()
                .find(|item| item.relative_path == Path::new(name))
                .expect("each file has its own matching state");
            assert!(item.content.contains("hit first"));
            assert!(!item.content.contains("hit hidden"));
            assert_eq!(item.match_ranges.len(), 1);
            assert!(matches!(&item.range, ContentRange::Pdf { pages, .. } if pages == &[1]));
        }
    }
}

#[tokio::test]
async fn pdf_rg_searches_canonical_entities_and_merges_cross_page_matches() {
    let dir = fixture();
    let service = DirectSearchService::new();
    let mut request = options(dir.path(), "Recovery wait");
    request.rg_options.fixed_strings = true;
    let result = service.context(request).await.expect("PDF query");
    assert_eq!(result.items.len(), 1);
    let item = &result.items[0];
    assert_eq!(item.relative_path, Path::new("manual.pdf"));
    assert_eq!(item.pdf_boxes.len(), 3);
    let wire = serde_json::to_string(item).expect("serialize context");
    let restored: crate::api::context::result::ContextItem =
        serde_json::from_str(&wire).expect("deserialize context");
    assert_eq!(restored.pdf_boxes, item.pdf_boxes);
    assert!(matches!(&item.range, ContentRange::Pdf { pages, .. } if pages == &[2,3]));
    assert_eq!(item.match_ranges.len(), 2);
    assert!(item.content.contains("中😀 Recovery wait is 10 minutes."));
    assert!(!item.content.contains("entity tail"));
    for matched in &item.match_ranges {
        let start = matched.start_byte_offset().expect("offset")
            - item.content_range.start_byte_offset().expect("offset");
        let end = matched.end_byte_offset().expect("offset")
            - item.content_range.start_byte_offset().expect("offset");
        assert_eq!(&item.content[start..end], "Recovery wait");
    }
    let xml = service
        .context(options(dir.path(), "metadata-only"))
        .await
        .expect("XML excluded");
    assert!(xml.items.is_empty());
    let mut boundary = options(dir.path(), "entity tail\\s+entity head");
    boundary.rg_options.multiline = true;
    assert!(
        service
            .context(boundary)
            .await
            .expect("entity boundary")
            .items
            .is_empty()
    );
}

#[tokio::test]
async fn pdf_rg_pages_exclude_context_and_gaps_between_matches() {
    let dir = fixture();
    let service = DirectSearchService::new();
    for (query, pages) in [
        ("5 minutes", vec![2]),
        ("中😀", vec![3]),
        ("entity tail", vec![4]),
        ("Recovery wait|entity tail", vec![2, 3, 4]),
        ("5 minutes|entity tail", vec![2, 4]),
    ] {
        let mut request = options(dir.path(), query);
        request.rg_options.before_context = 10;
        request.rg_options.after_context = 10;
        let result = service.context(request).await.expect("PDF query");
        assert_eq!(result.items.len(), 1, "{query}");
        let item = &result.items[0];
        assert!(
            matches!(&item.range, ContentRange::Pdf { pages: actual, .. } if actual == &pages),
            "{query}: {:?}",
            item.range
        );
        assert!(
            matches!(&item.content_range, ContentRange::Pdf { pages, .. } if pages == &[2, 3, 4])
        );
        assert!(item.content.starts_with("# Recovery"));
        assert!(item.content.ends_with("entity tail"));
    }
}

#[tokio::test]
async fn pdf_rg_maps_matches_inside_a_joined_cross_page_paragraph() {
    let dir = fixture_with_pages(&[&[
        (1, "Highprecision codes preserve recall "),
        (2, "but increase "),
        (3, "memory traffic.\n"),
    ]]);
    let service = DirectSearchService::new();
    for (query, pages) in [
        ("Highprecision codes preserve recall", vec![1]),
        ("memory traffic", vec![3]),
        ("recall but", vec![1, 2]),
        ("Highprecision|traffic", vec![1, 3]),
    ] {
        let result = service
            .context(options(dir.path(), query))
            .await
            .expect("joined paragraph");
        assert_eq!(result.items.len(), 1);
        let item = &result.items[0];
        assert!(
            matches!(&item.range, ContentRange::Pdf { pages: actual, .. } if actual == &pages),
            "{query}: {:?}",
            item.range
        );
        assert!(
            matches!(&item.content_range, ContentRange::Pdf { pages, .. } if pages == &[1, 2, 3])
        );
        assert_eq!(
            item.range.end_byte_offset(),
            item.match_ranges
                .last()
                .expect("exact match")
                .end_byte_offset()
        );
    }
    let selected = service
        .context_selected_files(
            options(dir.path(), "memory traffic"),
            vec![dir.path().join("manual.pdf")],
            1,
        )
        .await
        .expect("path lookup retains entity range");
    assert!(
        matches!(&selected.items[0].range, ContentRange::Pdf { pages, .. } if pages == &[1, 2, 3])
    );
    assert!(
        matches!(&selected.items[0].excerpt_range, Some(ContentRange::Pdf { pages, .. }) if pages == &[3])
    );
}

#[tokio::test]
async fn pdf_rg_maps_zero_width_matches_and_unmapped_separators_locally() {
    let dir = fixture_with_pages(&[&[(2, "first\n\n"), (3, "中😀 last")]]);
    let service = DirectSearchService::new();
    for (query, pages) in [
        (r"\A", vec![2]),
        (r"\z", vec![3]),
        (r"(?m)^", vec![2, 3]),
        (r"\n\n", vec![2]),
    ] {
        let mut request = options(dir.path(), query);
        request.rg_options.multiline = true;
        let result = service.context(request).await.expect("boundary search");
        assert_eq!(result.items.len(), 1, "{query}");
        assert!(
            matches!(&result.items[0].range, ContentRange::Pdf { pages: actual, .. } if actual == &pages),
            "{query}: {:?}",
            result.items[0].range
        );
    }
}

#[tokio::test]
async fn pdf_rg_inverted_search_reports_selected_pages_without_context_pages() {
    let dir = fixture_with_pages(&[&[(1, "needle\n"), (2, "keep this line\n")]]);
    let mut request = options(dir.path(), "needle");
    request.rg_options.invert_match = true;
    request.rg_options.before_context = 1;
    let result = DirectSearchService::new()
        .context(request)
        .await
        .expect("invert");
    assert_eq!(result.items.len(), 1);
    let item = &result.items[0];
    assert!(matches!(&item.range, ContentRange::Pdf { pages, .. } if pages == &[2]));
    assert!(matches!(&item.content_range, ContentRange::Pdf { pages, .. } if pages == &[1, 2]));
    assert!(item.match_ranges.is_empty());
}

#[tokio::test]
async fn pdf_rg_preserves_regex_case_context_limits_and_file_filters() {
    let dir = fixture();
    let service = DirectSearchService::new();
    let mut request = options(dir.path(), "recovery wait is (5|10)");
    assert!(
        service
            .context(request.clone())
            .await
            .expect("case sensitive")
            .items
            .is_empty()
    );
    request.rg_options.ignore_case = true;
    request.rg_options.before_context = 2;
    request.rg_options.after_context = 1;
    let result = service.context(request).await.expect("case and context");
    assert_eq!(result.items.len(), 1);
    assert!(result.items[0].content.starts_with("# Recovery"));
    assert!(result.items[0].content.ends_with("entity tail"));
    let mut request = options(dir.path(), "Recovery");
    request.rg_options.max_count = Some(1);
    let result = service.context(request).await.expect("per file max count");
    assert_eq!(result.items.len(), 1);
    assert!(matches!(&result.items[0].range, ContentRange::Pdf { pages, .. } if pages == &[2]));
    assert_eq!(result.coverage, ContextCoverage::RgTruncated);
    let mut request = options(dir.path(), "Recovery");
    request.file_types.clear();
    request.limit = Some(1);
    let result = service.context(request).await.expect("mixed files limit");
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].relative_path, Path::new("a.md"));
    assert_eq!(result.coverage, ContextCoverage::RgTruncated);
    let mut request = options(dir.path(), "Recovery");
    request.globs = vec!["!*.pdf".into()];
    assert!(
        service
            .context(request)
            .await
            .expect("exclude pdf")
            .items
            .is_empty()
    );
    let mut request = options(dir.path(), "Recovery");
    request.file_types.clear();
    request.rg_paths = vec!["manual.pdf".into()];
    assert_eq!(
        service
            .context(request)
            .await
            .expect("explicit PDF")
            .items
            .len(),
        2
    );
}

#[tokio::test]
async fn pdf_global_limit_counts_hits_before_entity_grouping() {
    let dir = fixture_with_pages(&[
        &[(1, "hit hit first\n"), (2, "hit second\n")],
        &[(3, "hit third\n")],
    ]);
    let service = DirectSearchService::new();
    for limit in 1..=4 {
        let mut request = options(dir.path(), "hit");
        request.limit = Some(limit);
        let result = service.context(request).await.expect("limited search");
        let selected = result
            .items
            .iter()
            .flat_map(ContextItem::visible_content)
            .flat_map(|(_, content)| content.lines())
            .collect::<Vec<_>>();
        assert_eq!(
            selected,
            ["hit hit first", "hit second", "hit third"][..limit.min(3)]
        );
        assert_eq!(
            result.coverage,
            if limit < 3 {
                ContextCoverage::RgTruncated
            } else {
                ContextCoverage::RgExhaustive
            }
        );
        assert_eq!(result.items.len(), if limit <= 2 { 1 } else { 2 });
        let expected_pages = if limit == 1 { vec![1] } else { vec![1, 2] };
        assert!(
            matches!(&result.items[0].range, ContentRange::Pdf { pages, .. } if pages == &expected_pages)
        );
    }
    // Inverted matches have no highlight ranges but still consume the bound.
    let mut request = options(dir.path(), "absent");
    request.rg_options.invert_match = true;
    request.limit = Some(1);
    let result = service.context(request).await.expect("inverted limit");
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].content, "hit hit first\n");
    assert!(result.items[0].match_ranges.is_empty());
    assert_eq!(result.coverage, ContextCoverage::RgTruncated);
}

#[tokio::test]
async fn pdf_global_limit_is_shared_with_text_and_raw_fallback() {
    let dir = fixture_with_pages(&[&[(2, "hit pdf first\nhit pdf second\n")]]);
    fs::write(dir.path().join("a.md"), "hit markdown\n").expect("text");
    fs::write(dir.path().join("z.pdf"), "%PDF-1.7\nhit raw\n").expect("unindexed pdf");
    let service = DirectSearchService::new();
    for limit in 1..=4 {
        let mut request = options(dir.path(), "hit");
        request.file_types.clear();
        request.limit = Some(limit);
        let result = service.context(request).await.expect("mixed search");
        let selected = result
            .items
            .iter()
            .flat_map(ContextItem::visible_content)
            .flat_map(|(_, content)| content.lines())
            .collect::<Vec<_>>();
        assert_eq!(
            selected,
            ["hit markdown", "hit pdf first", "hit pdf second", "hit raw"][..limit]
        );
        assert_eq!(
            result.coverage,
            if limit < 4 {
                ContextCoverage::RgTruncated
            } else {
                ContextCoverage::RgExhaustive
            }
        );
    }
}

#[tokio::test]
async fn v2_index_falls_back_to_raw_pdf_without_losing_text_matches() {
    let dir = fixture();
    let path = dir.path().join(".zvec-grep/manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).expect("manifest")).expect("JSON");
    manifest["indexVersion"] = 2.into();
    fs::write(path, manifest.to_string()).expect("v2");
    fs::write(dir.path().join("manual.pdf"), "%PDF-1.7\nRecovery raw\n").expect("raw pdf");
    let mut request = options(dir.path(), "Recovery");
    request.file_types.clear();
    let result = DirectSearchService::new()
        .context(request)
        .await
        .expect("raw fallback");
    assert_eq!(result.items.len(), 2);
    assert!(
        result
            .items
            .iter()
            .all(|item| matches!(item.range, ContentRange::Text { .. }))
    );
    let warnings = &result.diagnostics.rg.expect("diagnostics").index_warnings;
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("unsupported index version 2"));
}

#[tokio::test]
async fn pdf_rg_without_workspace_index_searches_raw_files() {
    let dir = tempfile::tempdir().expect("workspace");
    fs::write(dir.path().join("raw.pdf"), "%PDF-1.7\nneedle").expect("fixture");
    let mut request = options(dir.path(), "needle");
    request.rg_paths = vec!["raw.pdf".into()];
    let result = DirectSearchService::new()
        .context(request)
        .await
        .expect("raw search");
    assert_eq!(result.items.len(), 1);
    let item = &result.items[0];
    assert_eq!(item.content, "needle");
    assert_eq!(item.range.start_line(), Some(2));
    assert!(matches!(item.range, ContentRange::Text { .. }));
    assert!(item.pdf_boxes.is_empty());
    let diagnostics = result.diagnostics.rg.expect("rg diagnostics");
    assert!(diagnostics.unindexed_files.is_empty());
    assert!(diagnostics.index_warnings.is_empty());
    assert!(!dir.path().join(".zvec-grep").exists());
}

#[tokio::test]
async fn pdf_rg_multiline_and_invert_match_use_the_embedded_matcher() {
    let dir = fixture();
    let service = DirectSearchService::new();
    let mut request = options(dir.path(), "5 minutes\\.\\n中😀 Recovery");
    request.rg_options = RgOptions {
        multiline: true,
        ..RgOptions::default()
    };
    let result = service.context(request).await.expect("multiline");
    assert_eq!(result.items.len(), 1);
    assert!(matches!(&result.items[0].range, ContentRange::Pdf { pages, .. } if pages == &[2, 3]));
    assert_eq!(result.items[0].match_ranges.len(), 1);
    let mut request = options(dir.path(), "Recovery");
    request.rg_options.invert_match = true;
    let result = service.context(request).await.expect("invert");
    assert_eq!(result.items.len(), 2);
    for item in &result.items {
        let origin = item.content_range.start_byte_offset().expect("offset");
        for window in &item.content_windows {
            let content = &item.content[window.start_byte_offset().expect("offset") - origin
                ..window.end_byte_offset().expect("offset") - origin];
            assert!(
                !content.contains("Recovery"),
                "inverted matches must omit matching lines"
            );
        }
    }
}

#[tokio::test]
async fn pdf_rg_borrows_published_writer_and_excludes_failed_files() {
    use crate::{
        pipelines::indexed_search::writer::{WriterContexts, WriterSession},
        workspace::{
            lock::{LockMode, acquire_workspace_lock},
            manifest::read_workspace_manifest,
        },
    };
    let dir = fixture();
    let layout = WorkspaceLayout::new(dir.path()).expect("layout");
    let workspace = read_workspace_manifest(dir.path(), &layout)
        .expect("manifest")
        .expect("workspace");
    let descriptor = workspace.index().descriptor().expect("descriptor");
    let lock = Arc::new(
        acquire_workspace_lock(&layout, LockMode::Exclusive, "test writer").expect("lock"),
    );
    let storage = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        backend: StorageBackend::Zvec,
        graph_enabled: false,
        storage_path: layout.index_dir().into(),
        indexes: descriptor.content_indexes(),
        fts: descriptor.fts(),
    })
    .expect("store");
    let writers = WriterContexts::default();
    let writer = writers.register(
        WriterSession::new(storage, Vec::new(), workspace, lock),
        true,
    );
    let service = DirectSearchService::new().with_writers(writers);
    let mut request = options(dir.path(), "Recovery");
    request.lock_timeout_ms = Some(0);
    let result = service
        .context(request.clone())
        .await
        .expect("borrow writer instead of waiting on our own lock");
    assert_eq!(result.items.len(), 2);
    let file = writer
        .session
        .storage
        .list_files()
        .expect("files")
        .pop()
        .expect("file");
    writer
        .session
        .storage
        .mark_file_failed(&file, "page 2 failed")
        .expect("failure marker");
    let result = service
        .context(request.clone())
        .await
        .expect("search raw file after failed extraction");
    assert!(result.items.is_empty(), "old entities are not visible");
    assert_eq!(
        result
            .diagnostics
            .rg
            .expect("valid test fixture")
            .unindexed_files,
        [dir.path().join("manual.pdf")]
    );
    request.query = Some("metadata-only".into());
    let result = service
        .context(request.clone())
        .await
        .expect("failed file fallback");
    assert_eq!(result.items.len(), 1);
    assert!(matches!(result.items[0].range, ContentRange::Text { .. }));
    assert!(
        result
            .diagnostics
            .rg
            .expect("rg diagnostics")
            .index_warnings
            .is_empty()
    );
    writer.retire().await;
    let result = service.context(request).await.expect("busy index fallback");
    assert_eq!(result.items.len(), 1);
    assert!(matches!(result.items[0].range, ContentRange::Text { .. }));
    let warnings = result
        .diagnostics
        .rg
        .expect("rg diagnostics")
        .index_warnings;
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("lock"), "{warnings:?}");
    writer.session.storage.close().expect("close writer");
}

#[tokio::test]
async fn unindexed_pdf_does_not_hide_text_or_filename_fallback_results() {
    let dir = tempfile::tempdir().expect("valid test fixture");
    fs::write(dir.path().join("README.md"), "recovery calls missing.go\n")
        .expect("valid test fixture");
    fs::write(dir.path().join("raw.pdf"), "%PDF-1.7\nrecovery missing.go")
        .expect("valid test fixture");
    let service = DirectSearchService::new();
    for paths in [vec![], vec![PathBuf::from(".")]] {
        let mut request = options(dir.path(), "recovery");
        request.file_types.clear();
        request.rg_paths = paths;
        let result = service.context(request).await.expect("valid test fixture");
        assert_eq!(result.items.len(), 2);
        assert_eq!(result.items[0].relative_path, Path::new("README.md"));
        assert_eq!(result.items[1].relative_path, Path::new("raw.pdf"));
        assert_eq!(
            result
                .diagnostics
                .rg
                .expect("valid test fixture")
                .unindexed_files
                .len(),
            0
        );
    }
    let result = crate::pipelines::path_search::lookup(
        &service,
        crate::api::paths::PathsOptions {
            root: Some(dir.path().into()),
            query: "missing.go".into(),
            ..Default::default()
        },
    )
    .await
    .expect("valid test fixture");
    let crate::api::paths::PathLookupResult::Text(result) = result else {
        panic!("literal fallback")
    };
    assert_eq!(result.items.len(), 2);
    assert_eq!(
        result
            .diagnostics
            .rg
            .as_ref()
            .expect("valid test fixture")
            .unindexed_files
            .len(),
        0
    );
}

#[tokio::test]
async fn mixed_pdf_index_coverage_preserves_available_hits_and_propagates_cancellation() {
    let dir = fixture();
    fs::write(dir.path().join("unindexed.pdf"), "%PDF-1.7\nRecovery").expect("valid test fixture");
    let service = DirectSearchService::new();
    let mut request = options(dir.path(), "Recovery");
    request.file_types.clear();
    let result = service
        .context(request.clone())
        .await
        .expect("valid test fixture");
    assert!(
        result
            .items
            .iter()
            .any(|item| item.relative_path == Path::new("a.md"))
    );
    assert!(
        result
            .items
            .iter()
            .any(|item| item.relative_path == Path::new("manual.pdf"))
    );
    let raw = result
        .items
        .iter()
        .find(|item| item.relative_path == Path::new("unindexed.pdf"))
        .expect("raw fallback included");
    assert!(matches!(raw.range, ContentRange::Text { .. }));
    assert!(raw.pdf_boxes.is_empty());
    assert_eq!(
        result
            .diagnostics
            .rg
            .expect("valid test fixture")
            .unindexed_files,
        [dir.path().join("unindexed.pdf")]
    );
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    request.signal = Some(token);
    assert_eq!(
        service
            .context(request)
            .await
            .expect_err("expected failure")
            .code(),
        EngineError::CANCELLED
    );
}

#[tokio::test]
async fn overlapping_pdf_entities_do_not_consume_max_count_twice() {
    let dir = fixture_with_offsets(
        &[&[(2, "hit\n")], &[(2, "hit\n"), (21, "hit\n")]],
        &["manual.pdf"],
        &[0, 0],
    );
    let mut request = options(dir.path(), "hit");
    request.rg_options.max_count = Some(2);
    let result = DirectSearchService::new()
        .context(request)
        .await
        .expect("valid test fixture");
    // Equal-start entities can be loaded in either order. The two source
    // matches must survive exactly once, whether grouped into one item or two.
    let mut positions = result
        .items
        .iter()
        .flat_map(|item| &item.match_ranges)
        .map(|range| range.start_byte_offset().expect("source offset"))
        .collect::<Vec<_>>();
    positions.sort_unstable();
    assert_eq!(positions, [0, 4]);
    let mut pages = result
        .items
        .iter()
        .flat_map(|item| match &item.range {
            ContentRange::Pdf { pages, .. } => pages.clone(),
            _ => panic!("PDF range expected"),
        })
        .collect::<Vec<_>>();
    pages.sort_unstable();
    pages.dedup();
    assert_eq!(pages, [2, 21]);
}

#[tokio::test]
async fn pdf_rg_prefers_the_window_with_the_requested_context() {
    let dir = fixture_with_offsets(
        &[
            &[(116, "# H\nlead\nneedle\n")],
            &[(116, "lead\nneedle\nnext\nlast")],
        ],
        &["manual.pdf"],
        &[100, 104],
    );
    let service = DirectSearchService::new();
    for (before, after, expected) in [
        (0, 1, "needle\nnext\n"),
        (2, 0, "# H\nlead\nneedle\n"),
        (1, 1, "lead\nneedle\nnext\n"),
        // Neither window can hold all five lines. The second has four.
        (2, 2, "lead\nneedle\nnext\nlast"),
    ] {
        let mut request = options(dir.path(), "needle");
        request.rg_options.before_context = before;
        request.rg_options.after_context = after;
        let result = service.context(request).await.expect("same-page context");
        let [item] = result.items.as_slice() else {
            panic!("expected a single hit");
        };
        assert_eq!(item.content, expected);
        assert_eq!(item.match_ranges.len(), 1);
        assert_eq!(item.range.start_byte_offset(), Some(109));
        assert_eq!(item.range.end_byte_offset(), Some(115));
    }
}

#[tokio::test]
async fn pdf_rg_overlapping_context_can_cross_pages_without_expanding_the_match() {
    let dir = fixture_with_offsets(
        &[
            &[(115, "# Survey\n"), (116, "needle\n\n")],
            &[(116, "needle\n\n"), (117, "followup")],
        ],
        &["manual.pdf"],
        &[0, 9],
    );
    let service = DirectSearchService::new();
    for (query, before, after, highlights) in [("needle", 0, 2, 1), ("^$", 1, 1, 0)] {
        let mut request = options(dir.path(), query);
        request.rg_options.before_context = before;
        request.rg_options.after_context = after;
        let result = service.context(request).await.expect("cross-page context");
        let [item] = result.items.as_slice() else {
            panic!("expected a single hit");
        };
        assert_eq!(item.content, "needle\n\nfollowup");
        assert_eq!(item.match_ranges.len(), highlights);
        assert!(matches!(&item.range, ContentRange::Pdf { pages, .. } if pages == &[116]));
        assert!(
            matches!(&item.content_range, ContentRange::Pdf { pages, .. } if pages == &[116, 117])
        );
    }
}

#[tokio::test]
async fn pdf_rg_counts_original_lines_before_distributing_overlapping_highlights() {
    // A line with three hits crosses four windows. The second hit is shared,
    // and the third window contains no hit at all.
    let source = "hit hit--------hit\nhit\nskip\nhit\n";
    let dir = fixture_with_offsets(
        &[
            &[(2, &source[..7])],
            &[(2, &source[4..11])],
            &[(2, &source[10..14])],
            &[(2, &source[13..19]), (3, &source[19..])],
        ],
        &["manual.pdf"],
        &[100, 104, 110, 113],
    );
    let service = DirectSearchService::new();
    let mut count = options(dir.path(), "hit");
    count.rg_options.max_count = Some(2);
    let mut stop = options(dir.path(), "hit");
    stop.rg_options.stop_on_nonmatch = true;
    let mut limit = options(dir.path(), "hit");
    limit.limit = Some(1);
    for (request, expected) in [
        (count, vec![100, 104, 115, 119]),
        (stop, vec![100, 104, 115, 119]),
        (limit, vec![100, 104, 115]),
    ] {
        let result = service.context(request).await.expect("line limit");
        let positions = result
            .items
            .iter()
            .flat_map(|item| &item.match_ranges)
            .map(|range| range.start_byte_offset().expect("source offset"))
            .collect::<Vec<_>>();
        assert_eq!(positions, expected);
        assert_eq!(result.coverage, ContextCoverage::RgTruncated);
    }

    // No individual window contains this match. Its projected highlights
    // must still cover it once, without repeating the shared bytes.
    let result = service
        .context(options(dir.path(), "hit-+hit"))
        .await
        .expect("match across several windows");
    let mut next = 104;
    for span in result.items.iter().flat_map(|item| &item.match_ranges) {
        assert_eq!(span.start_byte_offset(), Some(next));
        next = span.end_byte_offset().expect("source offset");
    }
    assert_eq!(next, 118);
}

#[tokio::test]
async fn pdf_rg_overlap_preserves_word_ends_line_anchors_and_inverted_lines() {
    let dir = fixture_with_offsets(
        &[
            &[(2, "employment")],
            &[(2, "ployments\n")],
            &[(2, "ments\n"), (3, "employment")],
        ],
        &["manual.pdf"],
        &[0, 2, 6],
    );
    let service = DirectSearchService::new();
    let mut whole = options(dir.path(), "employment");
    whole.rg_options.word_regexp = true;
    let mut inverted = options(dir.path(), "employments");
    inverted.rg_options.invert_match = true;
    for request in [options(dir.path(), "employment$"), whole, inverted] {
        let highlight = !request.rg_options.invert_match;
        let result = service.context(request).await.expect("line boundary");
        let [hit] = result.items.as_slice() else {
            panic!("only the second line should match")
        };
        assert_eq!(hit.content, "employment");
        assert_eq!(hit.match_ranges.len(), usize::from(highlight));
        assert_eq!(hit.range.start_byte_offset(), Some(12));
        assert!(matches!(&hit.range, ContentRange::Pdf { pages, .. } if pages == &[3]));
    }
    let result = service
        .context(options(dir.path(), "^"))
        .await
        .expect("line starts");
    let starts = result
        .items
        .iter()
        .map(|hit| hit.range.start_byte_offset().expect("line start"))
        .collect::<Vec<_>>();
    assert_eq!(starts, [0, 12]);
    assert_eq!(result.items[1].content, "employment");
    assert!(matches!(&result.items[1].range, ContentRange::Pdf { pages, .. } if pages == &[3]));
}

#[tokio::test]
async fn pdf_rg_checks_content_hash_when_metadata_differs() {
    let dir = fixture();
    let service = DirectSearchService::new();
    let result = service
        .context(options(dir.path(), "Recovery"))
        .await
        .expect("valid test fixture");
    assert_eq!(result.items.len(), 2);
    assert!(
        result
            .items
            .iter()
            .all(|item| item.status == ContextItemStatus::Fresh)
    );
    fs::write(dir.path().join("manual.pdf"), "%PDF-1.7\nchanged").expect("valid test fixture");
    let result = service
        .context(options(dir.path(), "Recovery"))
        .await
        .expect("valid test fixture");
    assert_eq!(result.items.len(), 2, "stale extraction remains searchable");
    assert!(
        result
            .items
            .iter()
            .all(|item| item.status == ContextItemStatus::PossiblyStale)
    );
    assert!(
        result
            .items
            .iter()
            .all(|item| matches!(item.range, ContentRange::Pdf { .. }))
    );
    assert!(
        result
            .diagnostics
            .rg
            .expect("rg diagnostics")
            .unindexed_files
            .is_empty()
    );
}

#[tokio::test]
async fn pdf_raw_fallback_preserves_binary_policy_filters_and_limits() {
    let dir = fixture();
    fs::write(
        dir.path().join("0raw.pdf"),
        "%PDF-1.7\nRecovery raw\nRecovery again\n",
    )
    .expect("raw PDF");
    fs::write(
        dir.path().join("binary.pdf"),
        b"%PDF-1.7\n\0Recovery binary\n",
    )
    .expect("binary PDF");
    let service = DirectSearchService::new();
    let mut request = options(dir.path(), "Recovery");
    request.file_types.clear();
    request.limit = Some(1);
    let result = service.context(request).await.expect("merged limit");
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].relative_path, Path::new("0raw.pdf"));
    assert_eq!(result.items[0].rank, 1);
    assert_eq!(result.coverage, ContextCoverage::RgTruncated);

    let mut request = options(dir.path(), "Recovery");
    request.globs = vec!["!manual.pdf".into()];
    request.rg_options.max_count = Some(1);
    let result = service.context(request).await.expect("filtered fallback");
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].relative_path, Path::new("0raw.pdf"));

    let mut request = options(dir.path(), "Recovery");
    request.rg_paths = vec!["binary.pdf".into()];
    assert!(
        service
            .context(request.clone())
            .await
            .expect("binary skipped")
            .items
            .is_empty()
    );
    request.rg_options.text = true;
    let result = service.context(request).await.expect("explicit text mode");
    assert_eq!(result.items.len(), 1);
    assert!(matches!(result.items[0].range, ContentRange::Text { .. }));
    assert!(result.items[0].content.contains("Recovery binary"));
}

#[tokio::test]
async fn unreadable_pdf_index_warns_and_preserves_raw_and_ordinary_matches() {
    for corrupt_manifest in [true, false] {
        let dir = fixture();
        let layout = WorkspaceLayout::new(dir.path()).expect("layout");
        fs::write(dir.path().join("manual.pdf"), "%PDF-1.7\nRecovery raw").expect("raw PDF");
        if corrupt_manifest {
            fs::write(layout.manifest_path(), "not json").expect("corrupt manifest");
        } else {
            fs::remove_dir_all(layout.index_dir()).expect("remove index data");
        }
        let mut request = options(dir.path(), "Recovery");
        request.file_types.clear();
        let result = DirectSearchService::new()
            .context(request)
            .await
            .expect("raw fallback");
        assert_eq!(result.items.len(), 2);
        assert_eq!(result.items[0].relative_path, Path::new("a.md"));
        assert_eq!(result.items[1].relative_path, Path::new("manual.pdf"));
        assert!(
            result
                .items
                .iter()
                .all(|item| matches!(item.range, ContentRange::Text { .. }))
        );
        let diagnostics = result.diagnostics.rg.expect("rg diagnostics");
        assert_eq!(diagnostics.index_warnings.len(), 1);
        assert!(diagnostics.index_warnings[0].contains("Cannot read extraction index"));
        assert!(diagnostics.index_warnings[0].contains("raw files"));
        assert!(!diagnostics.index_warnings[0].contains("possibly_stale"));
    }
}
