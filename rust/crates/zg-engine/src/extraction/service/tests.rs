use super::*;
use crate::domain::{PdfBlock, PdfSourceMap, PdfSourcePart};
use crate::extraction::PdfExtractionError;
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Default)]
struct FixturePdf {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl PdfExtractionPort for FixturePdf {
    async fn convert(
        &self,
        _path: &SourcePath,
        bytes: Vec<u8>,
        _signal: CancellationToken,
        _on_progress: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
    ) -> Result<PdfMarkdownSource, PdfExtractionError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match bytes.as_slice() {
            b"dependency" => Err(PdfExtractionError::Runtime(EngineError::internal(
                "missing runtime",
            ))),
            b"document" => Err(PdfExtractionError::Document(EngineError::invalid_argument(
                "invalid source",
            ))),
            b"cancel" => Err(PdfExtractionError::Runtime(EngineError::cancelled(
                "cancelled",
            ))),
            _ => {
                let text = "# Heading\n\nContent";
                Ok(PdfMarkdownSource {
                    text: text.into(),
                    source_map: PdfSourceMap {
                        markdown_start: 0,
                        text_len: text.len(),
                        parts: vec![PdfSourcePart {
                            range: 0..text.len(),
                            block: PdfBlock {
                                page: 1,
                                id: 1,
                                page_width: 612.0,
                                page_height: 792.0,
                                bbox: None,
                            },
                        }],
                    },
                    warnings: Vec::new(),
                })
            }
        }
    }
}

fn request<'a>(
    path: &'a SourcePath,
    formats: &'a [FileFormat],
    bytes: &'static [u8],
) -> ExtractionRequest<'a> {
    ExtractionRequest {
        path,
        formats,
        bytes: bytes.to_vec(),
        multimodal_enabled: false,
        max_raw_file_bytes: None,
        max_media_bytes: None,
        signal: CancellationToken::new(),
        on_progress: None,
    }
}

#[tokio::test]
async fn dependency_failure_is_scoped_to_source_kind_and_operation() {
    let pdf = FixturePdf::default();
    let service = ExtractionService::with_pdf(pdf.clone());
    let path = SourcePath::new("document.pdf").expect("valid fixture");
    let mut operation = service.start_operation();
    assert!(
        operation
            .prepare(request(&path, &[FileFormat::Pdf], b"dependency"))
            .await
            .is_err()
    );
    assert!(
        operation
            .prepare(request(&path, &[FileFormat::Pdf], b"ok"))
            .await
            .is_err()
    );
    assert_eq!(pdf.calls.load(Ordering::SeqCst), 1);
    assert!(
        operation
            .prepare(request(&path, &[FileFormat::Markdown], b"ok"))
            .await
            .expect("markdown unaffected")
            .is_some()
    );
    let recovered = service
        .start_operation()
        .prepare(request(&path, &[FileFormat::Pdf], b"ok"))
        .await
        .expect("new operation retries PDF")
        .expect("recovered PDF source");
    let extracted = recovered
        .extract(
            &path,
            &[FileFormat::Pdf],
            ChunkOptions::default(),
            false,
            false,
        )
        .expect("extract recovered PDF");
    assert_eq!(extracted.fragments.len(), 1);
    assert!(matches!(
        extracted.fragments[0].source_range,
        crate::domain::Range::Pdf(_)
    ));
    assert_eq!(pdf.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn document_failure_and_cancellation_do_not_poison_dependencies() {
    let pdf = FixturePdf::default();
    let service = ExtractionService::with_pdf(pdf.clone());
    let path = SourcePath::new("document.pdf").expect("valid fixture");
    let mut operation = service.start_operation();
    for input in [b"document".as_slice(), b"cancel"] {
        assert!(
            operation
                .prepare(request(&path, &[FileFormat::Pdf], input))
                .await
                .is_err()
        );
        assert!(
            operation
                .prepare(request(&path, &[FileFormat::Pdf], b"ok"))
                .await
                .expect("pdf still works")
                .is_some()
        );
    }
    assert_eq!(pdf.calls.load(Ordering::SeqCst), 4);
    assert!(
        operation
            .prepare(request(&path, &[FileFormat::Pdf], b"dependency"))
            .await
            .is_err()
    );
    let cancelled = request(&path, &[FileFormat::Pdf], b"ok");
    cancelled.signal.cancel();
    let Err(error) = operation.prepare(cancelled).await else {
        panic!("must cancel")
    };
    assert_eq!(error.code(), EngineError::CANCELLED);
    assert_eq!(pdf.calls.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn text_preparation_preserves_decoding_and_never_prepares_models() {
    let cache = tempfile::tempdir().expect("valid fixture");
    let models = ModelRuntimeManager::new();
    let extractor = ExtractionService::new(models.clone(), Some(cache.path().to_owned()));
    let mut operation = extractor.start_operation();
    let path = SourcePath::new("notes.md").expect("valid fixture");
    let formats = &[FileFormat::Markdown];
    let source = operation
        .prepare(request(&path, formats, b"\xef\xbb\xbf# Heading\n\nContent"))
        .await
        .expect("prepare native Markdown")
        .expect("searchable Markdown");
    assert_eq!(source.text(), Some("# Heading\n\nContent"));
    let extracted = source
        .extract(&path, formats, ChunkOptions::default(), false, false)
        .expect("extract Markdown");
    assert!(matches!(
        extracted.fragments[0].metadata.as_ref(),
        Some(crate::domain::EntityMetadata::Markdown(section)) if section.heading.as_deref() == Some("Heading")
    ));
    assert!(
        operation
            .prepare(request(&path, formats, b"\x00\x80\xff"))
            .await
            .expect("binary bytes skip cleanly")
            .is_none()
    );
    let bom_error = operation
        .prepare(request(&path, formats, b"\xff\xfe\x00"))
        .await
        .err()
        .expect("malformed BOM fails");
    assert_eq!(bom_error.code(), EngineError::INVALID_ARGUMENT);
    assert_eq!(models.snapshot().cached_runtimes, 0);
    assert!(
        std::fs::read_dir(cache.path())
            .expect("valid fixture")
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn image_preparation_and_extraction_preserve_bytes_without_copying() {
    use crate::domain::{Content, Range};

    let extractor = ExtractionService::default();
    let mut operation = extractor.start_operation();
    let path = SourcePath::new("diagram.png").expect("valid fixture");
    let formats = &[FileFormat::Png];
    let expected_bytes = b"\x89PNG\r\n\x1a\n";
    let bytes = expected_bytes.to_vec();
    let ptr = bytes.as_ptr();

    let source = operation
        .prepare(ExtractionRequest {
            path: &path,
            formats,
            bytes,
            multimodal_enabled: false,
            max_raw_file_bytes: None,
            max_media_bytes: None,
            signal: CancellationToken::new(),
            on_progress: None,
        })
        .await
        .expect("prepare PNG")
        .expect("non-empty image");
    assert_eq!(source.text(), None);

    let extracted = source
        .extract(&path, formats, ChunkOptions::default(), true, false)
        .expect("extract PNG");
    assert!(extracted.graph.is_none());
    assert_eq!(extracted.fragments.len(), 1);
    let entity = &extracted.fragments[0];
    assert_eq!(entity.source_range, Range::Full);
    assert_eq!(
        entity.fragments,
        vec![crate::extraction::ExtractedFragment::from_range(Range::Full)]
    );
    assert_eq!(entity.metadata, None);
    let Content::Image(image) = &entity.content else {
        panic!("image content expected");
    };
    assert_eq!(image.format(), FileFormat::Png);
    assert_eq!(image.data(), expected_bytes);
    assert_eq!(image.data().as_ptr(), ptr);

    assert!(
        operation
            .prepare(request(&path, formats, b""))
            .await
            .expect("empty image skips cleanly")
            .is_none()
    );
    let unsupported = operation
        .prepare(request(&path, &[FileFormat::Svg], b"<svg/>"))
        .await
        .err()
        .expect("SVG is unsupported");
    assert_eq!(unsupported.code(), EngineError::UNSUPPORTED);
}
