use super::*;
use crate::{
    ZvecGrep,
    api::{
        context::options::{ContextRoute, ContextRouteMode},
        index::progress::IndexProgressReporter,
    },
    domain::model::{EmbeddingResult, ModelProgress},
    extraction::{ExtractionService, PdfExtractionError, PdfExtractionPort, PdfMarkdownSource},
    models::{EmbeddingConcurrencyDefaults, EmbeddingOptions, EmbeddingPrepareOptions, ModelError},
    pipelines::indexing::pipeline::{IndexEmbeddingRuntime, IndexingContext, index_workspace},
    workspace::manifest::read_workspace_manifest,
};
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use zg_host_native::NativeScanner;

mod boundaries;

// Supply the output of native page conversion. Entity extraction, binding,
// fragment projection, and index writes all run through index_workspace.
struct SurveyPages(Vec<(u32, String)>);

#[async_trait]
impl PdfExtractionPort for SurveyPages {
    async fn convert(
        &self,
        _: &SourcePath,
        _: Vec<u8>,
        _: CancellationToken,
        _: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
    ) -> Result<PdfMarkdownSource, PdfExtractionError> {
        let mut text = String::new();
        let mut parts = Vec::new();
        for (page, body) in &self.0 {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            let start = text.len();
            text.push_str(body);
            parts.push(PdfSourcePart {
                range: start..text.len(),
                block: PdfBlock {
                    page: *page,
                    id: 1,
                    page_width: 612.0,
                    page_height: 792.0,
                    bbox: None,
                },
            });
        }
        Ok(PdfMarkdownSource {
            source_map: PdfSourceMap {
                markdown_start: 0,
                text_len: text.len(),
                parts,
            },
            text,
            warnings: Vec::new(),
        })
    }
}

struct FixtureEmbedding(EmbeddingModelInfo);

#[async_trait]
impl IndexEmbeddingRuntime for FixtureEmbedding {
    fn info(&self) -> &EmbeddingModelInfo {
        &self.0
    }

    fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
        EmbeddingConcurrencyDefaults {
            initial: 1,
            maximum: 1,
        }
    }

    async fn prepare(
        &self,
        _: EmbeddingPrepareOptions,
        _: Option<IndexProgressReporter>,
    ) -> Result<(), ModelError> {
        Ok(())
    }

    async fn embed(
        &self,
        contents: &[Vec<Content>],
        _: EmbeddingOptions,
        _: Option<IndexProgressReporter>,
    ) -> Result<EmbeddingResult, ModelError> {
        Ok(EmbeddingResult {
            vectors: vec![vec![1.0; self.0.dimension()]; contents.len()],
            truncated: Vec::new(),
        })
    }
}

async fn index_files(root: &Path, survey_pages: Vec<(u32, String)>) {
    if !survey_pages.is_empty() {
        fs::write(root.join("survey.pdf"), b"%PDF-1.7\nsurvey fixture").expect("source PDF");
    }
    let layout = WorkspaceLayout::new(root).expect("layout");
    let workspace = read_workspace_manifest(root, &layout)
        .expect("manifest")
        .expect("workspace");
    let descriptor = workspace.index().descriptor().expect("descriptor");
    let model = FixtureEmbedding(descriptor.default_embedding_model().clone());
    let storage = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        storage_path: layout.index_dir().into(),
        graph_enabled: false,
        indexes: descriptor.content_indexes(),
        fts: descriptor.fts(),
    })
    .expect("open writable index");
    let result = index_workspace(&IndexingContext {
        workspace: &workspace,
        storage: &storage,
        scanner: &NativeScanner::new(),
        extractor: &ExtractionService::with_pdf(SurveyPages(survey_pages)),
        embedding_models: &[&model],
        embedding_concurrency: None,
        on_progress: None,
        signal: None,
        changes: &[],
    })
    .await
    .expect("index fixture files");
    assert_eq!(result.files_failed, 0);
    storage.close().expect("close writer");
}

fn fts(root: &Path, query: &str) -> ContextOptions {
    ContextOptions {
        root: Some(root.into()),
        auto_update: false,
        routes: vec![ContextRoute {
            mode: ContextRouteMode::Fts,
            query: query.into(),
        }],
        ..ContextOptions::default()
    }
}

fn pages(range: &ContentRange) -> &[u32] {
    let ContentRange::Pdf { pages, .. } = range else {
        panic!("expected a PDF range, got {range:?}")
    };
    pages
}

fn survey_pages(items: &[ContextItem]) -> BTreeMap<u32, &ContextItem> {
    let mut found = BTreeMap::new();
    for item in items
        .iter()
        .filter(|i| i.relative_path == Path::new("survey.pdf"))
    {
        let [page] = pages(&item.range) else {
            panic!("one physical page per indexed PDF result")
        };
        assert_eq!(item.content_range, item.range);
        assert!(found.insert(*page, item).is_none(), "duplicate page {page}");
    }
    found
}

#[tokio::test]
async fn overlap_keeps_independent_stem_and_identifier_matches() {
    let english = crate::config::fts_languages::builtins()
        .remove("en")
        .expect("English preset")
        .config;
    let mut code = FtsConfig::default();
    code.prepend_code_filter();
    for (config, first, query, last) in [
        (english, "running", "runs", "running"),
        (code, "getUserName", "user", "get_user_name"),
    ] {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path();
        write_fixture(root, &[], &[], &[], config);
        index_files(
            root,
            vec![
                (1, format!("# Survey\n{first}")),
                (2, query.into()),
                (3, last.into()),
            ],
        )
        .await;
        let engine = ZvecGrep::new();
        let result = engine.context(fts(root, query)).await.expect("FTS");
        engine.close();
        let found = result
            .items
            .iter()
            .flat_map(|item| pages(&item.range).iter().copied())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(found, [1, 2, 3].into_iter().collect(), "{query}");
    }
}

#[tokio::test]
async fn default_fts_deduplicates_a_word_next_to_a_cut_suffix() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    // The length-only cut would skip "un". Only the last word on page 2 is
    // an independent occurrence, visible in both windows.
    index_files(
        root,
        vec![
            (1, "# Survey\nwages".into()),
            (2, format!("unemployment {}\nemployment", "a".repeat(516))),
            (3, format!("{}wages", "word ".repeat(400))),
        ],
    )
    .await;
    let engine = ZvecGrep::new();
    let result = engine.context(fts(root, "employment")).await.expect("FTS");
    let distinct = engine.context(fts(root, "wages")).await.expect("FTS");
    engine.close();
    // The surviving window contributes two pages, but only one occurrence.
    assert_eq!(result.items.len(), 2);
    let hits = survey_pages(&result.items);
    assert!(hits[&2].content.ends_with("\nemployment"));
    assert_eq!(result.items[0].entity_id, result.items[1].entity_id);
    // Identical terms on opposite sides of the overlap are separate hits.
    let hits = survey_pages(&distinct.items);
    assert_eq!(hits.keys().copied().collect::<Vec<_>>(), [1, 2, 3]);
    assert!(hits[&1].content.ends_with("wages"));
    assert!(hits[&3].content.ends_with("wages"));
    assert_ne!(hits[&1].entity_id, hits[&3].entity_id);
}

#[tokio::test]
async fn whitespace_token_survives_pdf_overlap_cut() {
    let dir = tempfile::tempdir().expect("workspace");
    let root = dir.path();
    let config = FtsConfig {
        tokenizer: "whitespace".into(),
        filters: vec![],
        extra_params: serde_json::Map::new(),
    };
    write_fixture(root, &[], &[], &[], config);
    // A 540-unit overlap can start just after the hyphen.
    index_files(
        root,
        vec![
            (1, "# H".into()),
            (2, format!("red-blue {}", "a".repeat(533))),
            (3, "tail".into()),
        ],
    )
    .await;
    let engine = ZvecGrep::new();
    let whole = engine.context(fts(root, "red-blue")).await.expect("whole");
    let suffix = engine.context(fts(root, "blue")).await.expect("suffix");
    engine.close();
    let hits = survey_pages(&whole.items);
    assert_eq!(hits.len(), 2);
    assert!(hits[&2].content.starts_with("red-blue "));
    assert!(suffix.items.is_empty());
}

#[tokio::test]
async fn show_cross_page_match_once() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    index_files(
        root,
        vec![
            (1, "# Survey\nAlpha".into()),
            (2, "Beta".into()),
            (3, "Gamma\nAfter".into()),
        ],
    )
    .await;
    let engine = ZvecGrep::new();
    for (context, expected) in [
        (0, "Alpha\n\nBeta\n\nGamma\n"),
        (1, "# Survey\nAlpha\n\nBeta\n\nGamma\nAfter"),
    ] {
        let mut request = options(root, r"Alpha\s+Beta\s+Gamma");
        request.rg_options.multiline = true;
        request.rg_options.before_context = context;
        request.rg_options.after_context = context;
        let result = engine.context(request).await.expect("multiline");
        let visible = result
            .items
            .iter()
            .flat_map(ContextItem::visible_content)
            .map(|(_, text)| text)
            .collect::<String>();
        assert_eq!(visible, expected);
    }
    engine.close();
}

#[tokio::test]
async fn markdown_preserves_final_word_before_trailing_padding() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    let path = "directory/".repeat(53) + "lib/";
    let cases = [
        ("", 14_390, ""),
        ("", 14_400, ""),
        ("", 30_000, ""),
        ("", 30_000, "after"),
        (path.as_str(), 30_000, "after"),
    ];
    for (id, (prefix, spaces, tail)) in cases.iter().enumerate() {
        fs::write(
            root.join(format!("pad-{id}.md")),
            format!("# H\n{prefix}quasarx{}{tail}", " ".repeat(*spaces)),
        )
        .expect("Markdown");
    }
    index_files(root, vec![]).await;
    let engine = ZvecGrep::new();
    let whole = engine.context(fts(root, "quasarx")).await.expect("whole");
    let prefix = engine.context(fts(root, "quasar")).await.expect("prefix");
    engine.close();
    assert_eq!(whole.items.len(), cases.len());
    assert!(
        whole
            .items
            .iter()
            .all(|item| item.content.contains("quasarx"))
    );
    assert!(prefix.items.is_empty());
}

#[tokio::test]
async fn queries_reopen_pdf_page_windows_and_find_the_cross_page_phrase() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    let prose = "Employment in the region grew this year. ";
    index_files(
        root,
        vec![
            (115, format!("# Survey\n\n{}", prose.repeat(60))),
            (116, format!("{}Willow tree.\nTamarisk", prose.repeat(65))),
            (117, format!("Juniper {}\nObservatory", prose.repeat(150))),
        ],
    )
    .await;
    let engine = ZvecGrep::new();

    // Only the second window can contain both words. FTS evidence is a
    // retrieved fragment, whereas a literal search locates the exact phrase.
    let crossing = engine
        .context(fts(root, "Tamarisk Juniper"))
        .await
        .expect("cross-page FTS");
    let hits = survey_pages(&crossing.items);
    assert_eq!(hits.len(), 2);
    assert!(hits[&116].content.ends_with("Tamarisk"));
    assert!(hits[&117].content.starts_with("Juniper"));
    for (page, term) in [(116, "Tamarisk"), (117, "Juniper")] {
        let hit = hits[&page];
        let fragment = hit.excerpt_range.as_ref().expect("fragment");
        assert_eq!(pages(fragment), [page]);
        let origin = hit.range.start_byte_offset().expect("page start");
        let start = fragment.start_byte_offset().expect("fragment start") - origin;
        let end = fragment.end_byte_offset().expect("fragment end") - origin;
        assert!(hit.content[start..end].contains(term));
    }

    let last = engine
        .context(fts(root, "Observatory"))
        .await
        .expect("page 117 FTS");
    let [hit] = last.items.as_slice() else {
        panic!("one final-page hit")
    };
    assert_eq!(pages(&hit.range), [117]);
    assert!(hit.content.starts_with("Juniper"));
    assert!(hit.content.ends_with("Observatory"));
    assert_eq!(pages(hit.excerpt_range.as_ref().expect("fragment")), [117]);

    for (query, expected_pages) in [
        (r"Tamarisk\s+Juniper", &[116, 117][..]),
        ("Tamarisk", &[116][..]),
        ("Willow", &[116][..]),
    ] {
        let mut request = options(root, query);
        request.rg_options.multiline = true;
        let matches = engine.context(request).await.expect("literal PDF search");
        let [hit] = matches.items.as_slice() else {
            panic!("one exact occurrence of {query}")
        };
        assert_eq!(pages(&hit.range), expected_pages);
        assert_eq!(hit.match_ranges.len(), 1);
    }
    engine.close();
}

async fn index_overlapping_pages(root: &Path) {
    // Counting the two newlines before page 117, a fixed 540-unit overlap
    // would start immediately after the "un" in "unemployment".
    index_files(
        root,
        vec![
            (115, "# Survey".into()),
            (116, format!("unemployment {}\nneedle", "a".repeat(520))),
            (117, "followup".into()),
        ],
    )
    .await;
}

#[tokio::test]
async fn pdf_overlap_does_not_create_line_or_word_boundaries() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    index_overlapping_pages(root).await;
    let engine = ZvecGrep::new();
    for (query, whole_word, expected) in [
        ("^employment", false, 0),
        ("employment", true, 0),
        ("employment", false, 1),
        ("unemployment", true, 1),
        ("^unemployment", false, 1),
    ] {
        let mut request = options(root, query);
        request.rg_options.word_regexp = whole_word;
        let matches = engine.context(request).await.expect("PDF search");
        assert_eq!(
            matches.items.len(),
            expected,
            "{query}, whole word={whole_word}"
        );
        if let [hit] = matches.items.as_slice() {
            assert_eq!(pages(&hit.range), [116]);
            assert_eq!(hit.match_ranges.len(), 1);
        }
    }
    engine.close();
}

#[tokio::test]
async fn pdf_overlap_preserves_requested_context_on_the_next_page() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    index_overlapping_pages(root).await;
    let engine = ZvecGrep::new();
    let mut request = options(root, "needle");
    request.rg_options.after_context = 2;
    let matches = engine.context(request).await.expect("PDF after context");
    let [hit] = matches.items.as_slice() else {
        panic!("one source occurrence in the overlap")
    };
    assert_eq!(hit.content, "needle\n\nfollowup");
    assert_eq!(pages(&hit.range), [116]);
    assert_eq!(pages(&hit.content_range), [116, 117]);
    assert_eq!(hit.match_ranges.len(), 1);
    assert_eq!(pages(&hit.match_ranges[0]), [116]);
    engine.close();
}

#[tokio::test]
async fn fts_overlap_preserves_real_terms_without_indexing_partial_or_duplicate_hits() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    // Both documents would start a fixed-size overlap inside "unemployment".
    let text = format!(
        "# H\n{}abc unemployment {}xyz\ntail",
        "word ".repeat(2_770),
        "word ".repeat(105),
    );
    fs::write(root.join("long.md"), text).expect("long Markdown");
    // Two distinct occurrences in the same section must remain searchable.
    let repeated = format!("# H\nraven {}\nraven", "word ".repeat(2_877));
    fs::write(root.join("repeated.md"), repeated).expect("repeated term");
    index_overlapping_pages(root).await;
    let engine = ZvecGrep::new();
    let suffix = engine
        .context(fts(root, "employment"))
        .await
        .expect("suffix");
    assert!(suffix.items.is_empty(), "overlap cannot invent a token");
    let terms = engine
        .context(fts(root, "unemployment"))
        .await
        .expect("word");
    assert_eq!(terms.items.len(), 3);
    let pdf = survey_pages(&terms.items);
    assert!(pdf[&116].content.contains("unemployment"));
    assert!(
        terms
            .items
            .iter()
            .any(|i| i.relative_path == Path::new("long.md") && i.content.contains("unemployment"))
    );
    let shared = engine
        .context(fts(root, "needle"))
        .await
        .expect("shared term");
    let hits = survey_pages(&shared.items);
    assert_eq!(hits.len(), 2);
    let hit = hits[&116];
    assert!(hit.content.contains("needle"));
    let evidence = hit.excerpt_range.as_ref().unwrap_or(&hit.range);
    assert_eq!(pages(evidence), [116]);
    let distinct = engine
        .context(fts(root, "raven"))
        .await
        .expect("distinct hits");
    assert_eq!(distinct.items.len(), 2);
    assert_ne!(distinct.items[0].range, distinct.items[1].range);
    engine.close();
}

#[tokio::test]
async fn unheaded_pdf_indexes_text_after_a_word_larger_than_a_window() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    // Several interior fragments have no complete word or heading to index.
    index_files(
        root,
        vec![(6, "x".repeat(42_000)), (7, "appendixprobe".into())],
    )
    .await;
    let engine = ZvecGrep::new();
    let result = engine
        .context(fts(root, "appendixprobe"))
        .await
        .expect("tail");
    let [hit] = result.items.as_slice() else {
        panic!("expected one hit after the long token")
    };
    assert!(hit.content.ends_with("appendixprobe"));
    assert!(pages(&hit.range).contains(&7));
    assert!(hit.metadata.is_none());
    engine.close();
}

#[tokio::test]
async fn megabyte_title_does_not_expand_indexed_previews() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    let document = format!("# Report {}\nappendixprobe", "x".repeat(1_000_000));
    fs::write(root.join("report.md"), &document).expect("long heading");
    index_files(root, Vec::new()).await;
    let engine = ZvecGrep::new();
    let result = engine
        .context(fts(root, "appendixprobe"))
        .await
        .expect("search");
    let [hit] = result.items.as_slice() else {
        panic!("expected one hit in the final window")
    };
    let Some(crate::domain::EntityMetadata::Markdown(metadata)) = &hit.metadata else {
        panic!("expected Markdown metadata")
    };
    assert_eq!(metadata.heading.as_deref(), Some("Report…"));
    assert!(hit.content.encode_utf16().count() <= 14_400);
    let start = hit.range.start_byte_offset().expect("source offset");
    assert_eq!(&document[start..], hit.content);
    assert!(hit.content.ends_with("appendixprobe"));
    engine.close();
}

#[tokio::test]
async fn markdown_fts_finds_a_word_at_the_section_size_limit() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    // Both limits fall between "cross" and "boundary". The first file has
    // a natural sentence boundary. The second needs a word boundary.
    let documents = [
        (
            "boundary.md",
            format!("# H\n{}crossboundary，后文", "数据。".repeat(4_797)),
        ),
        (
            "hard-cut.md",
            format!("# H\n{}(crossboundary)", "中".repeat(14_390)),
        ),
    ];
    for (name, document) in &documents {
        fs::write(root.join(name), document).expect("source Markdown");
    }
    index_files(root, Vec::new()).await;
    let engine = ZvecGrep::new();
    let hits = engine
        .context(fts(root, "crossboundary"))
        .await
        .expect("Markdown FTS");
    for (name, _) in documents {
        assert!(
            hits.items
                .iter()
                .any(|item| item.relative_path == Path::new(name)
                    && item.content.contains("crossboundary")),
            "missing complete term in {name}"
        );
    }
    let prefix = engine
        .context(fts(root, "cross"))
        .await
        .expect("prefix FTS");
    assert!(prefix.items.is_empty(), "a hard cut cannot invent a token");
    engine.close();
}
