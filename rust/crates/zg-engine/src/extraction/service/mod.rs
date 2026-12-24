//! Extraction service and asynchronous file preparation. Format dependencies stay
//! behind this boundary; callers choose chunk budgets only after prepared inputs
//! are available.
use super::{
    ChunkOptions, ExtractionOutput, TextSource,
    extractors::pdf::{
        PdfExtractionError, PdfExtractionPort, PdfExtractionService, PdfMarkdownSource,
    },
};
use crate::{
    EngineError, ErrorReport,
    api::index::result::SkippedFileReason,
    domain::{FileCategory, FileFormat, ImageContent, SourcePath, model::ModelProgress},
    models::{LayoutModelConfig, ModelRuntimeManager},
    utils::{DecodeFailure, decode_index_text},
};
use std::{collections::HashMap, path::PathBuf, sync::Arc};
use tokio_util::sync::CancellationToken;

/// Whether file preparation supports the detected formats.
pub(crate) fn supports(formats: &[FileFormat]) -> bool {
    source_kind(formats).is_some()
}

/// Preview searchable content for consent without rendering PDF pages, loading
/// layout models, or collecting the file graph.
pub(crate) fn preview_fragments(
    path: &SourcePath,
    formats: &[FileFormat],
    bytes: Vec<u8>,
    signal: &CancellationToken,
) -> Result<Vec<super::ExtractedEntity>, EngineError> {
    let prepared = match source_kind(formats) {
        Some(SourceKind::Text) => prepare_text(path, formats, bytes)?,
        Some(SourceKind::Image) => prepare_image(bytes)?,
        Some(SourceKind::Pdf) => match super::extractors::pdf::native_text(&bytes, signal) {
            Ok(pdf) => Preparation::Ready(PreparedSource::Pdf(pdf)),
            Err(
                PdfExtractionError::PasswordRequired
                | PdfExtractionError::UnsupportedSecurityHandler,
            ) => return Ok(Vec::new()),
            Err(PdfExtractionError::Document(error) | PdfExtractionError::Runtime(error)) => {
                return Err(error);
            }
        },
        None => return Ok(Vec::new()),
    };
    let Preparation::Ready(source) = prepared else {
        return Ok(Vec::new());
    };
    Ok(source
        .extract(path, formats, ChunkOptions::default(), false)?
        .fragments)
}

pub(crate) struct ExtractionService {
    pdf: Box<dyn PdfExtractionPort>,
}

impl ExtractionService {
    pub(crate) fn new(models: ModelRuntimeManager, cache_dir: Option<PathBuf>) -> Self {
        Self {
            pdf: Box::new(PdfExtractionService::new(
                models,
                LayoutModelConfig { cache_dir },
            )),
        }
    }

    pub(crate) fn start_operation(&self) -> ExtractionOperation<'_> {
        ExtractionOperation {
            service: self,
            failed: HashMap::new(),
            warnings: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_pdf(pdf: impl PdfExtractionPort + 'static) -> Self {
        Self { pdf: Box::new(pdf) }
    }
}

#[cfg(test)]
impl Default for ExtractionService {
    fn default() -> Self {
        Self::new(ModelRuntimeManager::new(), None)
    }
}

/// Dependency failure suppression and warnings live for one indexing operation,
/// including retry passes. A later operation retries with a clean slate.
pub(crate) struct ExtractionOperation<'a> {
    service: &'a ExtractionService,
    failed: HashMap<SourceKind, ErrorReport>,
    warnings: Vec<String>,
}

pub(crate) enum Preparation {
    Ready(PreparedSource),
    Skipped(SkippedFileReason),
}

impl ExtractionOperation<'_> {
    pub(crate) async fn prepare(
        &mut self,
        request: ExtractionRequest<'_>,
    ) -> Result<Preparation, EngineError> {
        let ExtractionRequest {
            path,
            formats,
            bytes,
            signal,
            on_progress,
        } = request;
        if signal.is_cancelled() {
            return Err(EngineError::cancelled("Source extraction cancelled"));
        }
        let Some(kind) = source_kind(formats) else {
            return Err(EngineError::unsupported(format!(
                "cannot index {}: unsupported source",
                path.display()
            )));
        };
        if let Some(error) = self.failed.get(&kind) {
            return Err(EngineError::from_report(error.clone()));
        }
        match kind {
            SourceKind::Text => prepare_text(path, formats, bytes),
            SourceKind::Image => {
                super::image::run_image_task(Some(signal), move || prepare_image(bytes)).await
            }
            SourceKind::Pdf => self.prepare_pdf(path, bytes, signal, on_progress).await,
        }
    }

    pub(crate) fn into_warnings(self) -> Vec<String> {
        self.warnings
    }

    async fn prepare_pdf(
        &mut self,
        path: &SourcePath,
        bytes: Vec<u8>,
        signal: CancellationToken,
        on_progress: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
    ) -> Result<Preparation, EngineError> {
        let mut pdf = match self
            .service
            .pdf
            .convert(path, bytes, signal, on_progress)
            .await
        {
            Ok(pdf) => pdf,
            Err(PdfExtractionError::PasswordRequired) => {
                self.record_warning(format!(
                    "{}: skipped PDF: password required",
                    path.display()
                ));
                return Ok(Preparation::Skipped(SkippedFileReason::PdfPasswordRequired));
            }
            Err(PdfExtractionError::UnsupportedSecurityHandler) => {
                self.record_warning(format!(
                    "{}: skipped PDF: unsupported security handler",
                    path.display()
                ));
                return Ok(Preparation::Skipped(
                    SkippedFileReason::PdfUnsupportedSecurityHandler,
                ));
            }
            Err(PdfExtractionError::Document(error)) => return Err(error),
            Err(PdfExtractionError::Runtime(error)) => {
                if error.code() != EngineError::CANCELLED {
                    self.failed.insert(SourceKind::Pdf, error.report());
                }
                return Err(error);
            }
        };
        for warning in std::mem::take(&mut pdf.warnings) {
            self.record_warning(warning);
        }
        if pdf.text.trim().is_empty() {
            self.record_warning(format!(
                "{}: no searchable native text remained after PDF extraction; OCR is not enabled",
                path.display()
            ));
        }
        Ok(Preparation::Ready(PreparedSource::Pdf(pdf)))
    }

    fn record_warning(&mut self, warning: String) {
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }
}

pub(crate) struct ExtractionRequest<'a> {
    pub path: &'a SourcePath,
    pub formats: &'a [FileFormat],
    pub bytes: Vec<u8>,
    pub signal: CancellationToken,
    pub on_progress: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
}

pub(crate) enum PreparedSource {
    Text(String),
    Pdf(PdfMarkdownSource),
    Image(ImageContent),
}

impl PreparedSource {
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Pdf(pdf) => Some(&pdf.text),
            Self::Image(_) => None,
        }
    }

    /// Extract entities using the path and formats from the preparation request.
    pub(crate) fn extract(
        self,
        path: &SourcePath,
        formats: &[FileFormat],
        options: ChunkOptions,
        collect_graph: bool,
    ) -> Result<ExtractionOutput, EngineError> {
        match self {
            Self::Text(text) => super::extractors::extract_text(
                TextSource {
                    relative_path: path.as_path(),
                    formats,
                    text: &text,
                },
                options,
                collect_graph,
            ),
            Self::Pdf(pdf) => Ok(ExtractionOutput {
                fragments: super::extractors::extract_pdf(&pdf, options)?,
                graph: None,
            }),
            Self::Image(image) => Ok(ExtractionOutput {
                fragments: super::extractors::extract_image(image),
                graph: None,
            }),
        }
    }
}

fn prepare_text(
    path: &SourcePath,
    formats: &[FileFormat],
    bytes: Vec<u8>,
) -> Result<Preparation, EngineError> {
    match decode_index_text(formats, bytes) {
        Ok(text) => Ok(Preparation::Ready(PreparedSource::Text(text))),
        Err(DecodeFailure::Binary) => Ok(Preparation::Skipped(SkippedFileReason::Binary)),
        Err(DecodeFailure::MalformedBom) => Err(EngineError::invalid_argument(format!(
            "cannot extract text from {}: malformed BOM-marked text",
            path.display()
        ))),
    }
}

fn prepare_image(bytes: Vec<u8>) -> Result<Preparation, EngineError> {
    Ok(match super::image::index_image(bytes)? {
        Some(image) => Preparation::Ready(PreparedSource::Image(image)),
        None => Preparation::Skipped(SkippedFileReason::Unsupported),
    })
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum SourceKind {
    Text,
    Pdf,
    Image,
}

fn source_kind(formats: &[FileFormat]) -> Option<SourceKind> {
    if formats.contains(&FileFormat::Pdf) {
        return Some(SourceKind::Pdf);
    }
    if FileCategory::Image.matches_any(formats) {
        return formats
            .iter()
            .copied()
            .any(is_supported_image)
            .then_some(SourceKind::Image);
    }
    if FileCategory::Code.matches_any(formats)
        || FileCategory::Data.matches_any(formats)
        || formats.iter().copied().any(is_text_document)
    {
        Some(SourceKind::Text)
    } else {
        None
    }
}

fn is_supported_image(format: FileFormat) -> bool {
    matches!(
        format,
        FileFormat::Jpeg | FileFormat::Png | FileFormat::Webp
    )
}

fn is_text_document(format: FileFormat) -> bool {
    matches!(
        format,
        FileFormat::AsciiDoc
            | FileFormat::Eml
            | FileFormat::Markdown
            | FileFormat::Mhtml
            | FileFormat::Org
            | FileFormat::Rst
            | FileFormat::Rtf
            | FileFormat::Srt
            | FileFormat::Text
            | FileFormat::WebVtt
    )
}

#[cfg(test)]
mod tests;
