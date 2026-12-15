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
        embeddings: vec![model.0.clone()],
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
    let mut complete = crossing
        .items
        .iter()
        .filter(|item| item.content.contains("Tamarisk\n\nJuniper"));
    let hit = complete.next().expect("phrase in indexed context");
    assert!(complete.next().is_none());
    assert_eq!(pages(&hit.range), [116, 117]);
    assert_eq!(
        pages(hit.excerpt_range.as_ref().expect("fragment")),
        [116, 117]
    );

    let last = engine
        .context(fts(root, "Observatory"))
        .await
        .expect("page 117 FTS");
    let [hit] = last.items.as_slice() else {
        panic!("one final-page hit")
    };
    assert_eq!(pages(&hit.range), [116, 117]);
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
    // Both documents put the start of the overlap inside "unemployment".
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
    assert_eq!(terms.items.len(), 2);
    for name in ["long.md", "survey.pdf"] {
        assert!(
            terms
                .items
                .iter()
                .any(|item| item.relative_path == Path::new(name)
                    && item.content.contains("unemployment")),
            "missing whole word in {name}"
        );
    }
    let shared = engine
        .context(fts(root, "needle"))
        .await
        .expect("shared term");
    let [hit] = shared.items.as_slice() else {
        panic!("a single occurrence must not consume two result slots")
    };
    assert!(hit.content.contains("needle"));
    assert!(pages(&hit.range).contains(&116));
    let evidence = hit.excerpt_range.as_ref().unwrap_or(&hit.range);
    assert!(pages(evidence).contains(&116));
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
    // a natural sentence boundary. The second relies on overlap alone.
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
