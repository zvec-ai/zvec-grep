use super::*;
use crate::{
    ZvecGrep,
    api::{
        context::options::{ContextRoute, ContextRouteMode},
        index::progress::IndexProgressReporter,
    },
    domain::{
        FileFormat,
        model::{EmbeddingResult, ModelProgress},
    },
    extraction::{
        ExtractionService, TextSource,
        pdf::{PdfExtractionError, PdfExtractionPort, PdfMarkdownSource},
    },
    models::{EmbeddingConcurrencyDefaults, EmbeddingOptions, EmbeddingPrepareOptions, ModelError},
    pipelines::indexing::pipeline::{IndexEmbeddingRuntime, IndexingContext, index_workspace},
    workspace::manifest::read_workspace_manifest,
};
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use zg_host_native::NativeScanner;

// Supply the output of native page conversion. Entity extraction, binding,
// fragment projection, and index writes all run through index_workspace.
struct SurveyPages;

#[async_trait]
impl PdfExtractionPort for SurveyPages {
    async fn convert(
        &self,
        path: SourcePath,
        _: Arc<[u8]>,
        _: CancellationToken,
        _: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
    ) -> Result<PdfMarkdownSource, PdfExtractionError> {
        let prose = "Employment in the region grew this year. ";
        let pages = [
            (115, format!("# Survey\n\n{}", prose.repeat(60))),
            (116, format!("{}Willow tree.\nTamarisk", prose.repeat(65))),
            (117, format!("Juniper {}\nObservatory", prose.repeat(150))),
        ];
        let mut text = String::new();
        let mut parts = Vec::new();
        for (page, body) in pages {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            let start = text.len();
            text.push_str(&body);
            parts.push(PdfSourcePart {
                range: start..text.len(),
                block: PdfBlock {
                    page,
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
            text: TextSource {
                relative_path: path,
                formats: vec![FileFormat::Pdf],
                text,
            },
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

async fn index_survey(root: &Path) {
    fs::write(root.join("survey.pdf"), b"%PDF-1.7\nsurvey fixture").expect("source PDF");
    let layout = WorkspaceLayout::new(root.join(".zvec-grep")).expect("layout");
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
        extractor: &ExtractionService::with_pdf(SurveyPages),
        embedding_models: &[&model],
        embedding_concurrency: None,
        on_progress: None,
        signal: None,
        changes: &[],
    })
    .await
    .expect("index survey");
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
    index_survey(root).await;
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
