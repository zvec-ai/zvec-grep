//! Extraction service and asynchronous file preparation. Format dependencies stay
//! behind this boundary; callers choose chunk budgets only after prepared inputs
//! are available.
use super::{
    ChunkOptions, ExtractionOutput, TextSource,
    extractors::{
        pdf::{PdfExtractionError, PdfExtractionPort, PdfExtractionService, PdfMarkdownSource},
        word::{WordExtractionPort, WordExtractionService, WordPreparedSource},
    },
};
use crate::{
    EngineError, ErrorReport,
    api::index::result::SkippedFileReason,
    domain::{
        FileCategory, FileFormat, ImageContent, SourcePath, is_supported_word_source,
        model::ModelProgress,
    },
    models::{LayoutModelConfig, ModelRuntimeManager},
    utils::{DecodeFailure, decode_index_text},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

/// Whether file preparation supports the detected formats (legacy format-only check).
#[cfg(test)]
pub(crate) fn supports(formats: &[FileFormat]) -> bool {
    source_kind(formats).is_some()
}

/// Unified `SourceCapability` check considering both filename/extension and detected formats.
/// Enforces Phase-1 `.docx` admission and `~$*.docx` exclusion consistently across all paths.
pub(crate) fn supports_path(path: &Path, formats: &[FileFormat]) -> bool {
    source_kind_for_path(path, formats).is_some()
}

/// Preview searchable content for consent without rendering PDF pages, loading
/// layout models, or collecting the file graph.
pub(crate) fn preview_fragments(
    path: &SourcePath,
    formats: &[FileFormat],
    bytes: Vec<u8>,
    signal: &CancellationToken,
) -> Result<Vec<super::ExtractedEntity>, EngineError> {
    let prepared = match source_kind_for_path(path.as_path(), formats) {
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
        Some(SourceKind::Word) | None => return Ok(Vec::new()),
    };
    let Preparation::Ready(source) = prepared else {
        return Ok(Vec::new());
    };
    Ok(source
        .extract(path, formats, ChunkOptions::default(), false, false)?
        .fragments)
}

pub(crate) struct ExtractionService {
    pdf: Box<dyn PdfExtractionPort>,
    word: Box<dyn WordExtractionPort>,
}

impl ExtractionService {
    pub(crate) fn new(models: ModelRuntimeManager, cache_dir: Option<PathBuf>) -> Self {
        Self {
            pdf: Box::new(PdfExtractionService::new(
                models,
                LayoutModelConfig { cache_dir },
            )),
            word: Box::new(WordExtractionService::new()),
        }
    }

    pub(crate) fn start_operation(&self) -> ExtractionOperation<'_> {
        ExtractionOperation {
            service: self,
            failed: HashMap::new(),
            warnings: Vec::new(),
            word_fingerprint_cache: HashMap::new(),
        }
    }

    pub(crate) fn word_capability_fingerprint(
        &self,
        multimodal_enabled: bool,
        requested_max_media_bytes: Option<usize>,
    ) -> String {
        self.word
            .capability_fingerprint(multimodal_enabled, requested_max_media_bytes)
    }

    #[cfg(test)]
    pub(crate) fn with_pdf(pdf: impl PdfExtractionPort + 'static) -> Self {
        Self {
            pdf: Box::new(pdf),
            word: Box::new(WordExtractionService::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_word(word: impl WordExtractionPort + 'static) -> Self {
        Self {
            pdf: Box::new(PdfExtractionService::new(
                ModelRuntimeManager::new(),
                LayoutModelConfig { cache_dir: None },
            )),
            word: Box::new(word),
        }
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
    /// Operation-scoped immutable cache of effective Word derivation fingerprints so font
    /// environments are probed at most once per indexing operation (D20).
    word_fingerprint_cache: HashMap<(bool, Option<usize>), String>,
}

/// Outcome of source preparation: either prepared content or a deterministic skip carrying an
/// explicit [`SkippedFileReason`] (D21).
pub(crate) enum Preparation {
    Ready(PreparedSource),
    Skipped(SkippedFileReason),
}

impl ExtractionOperation<'_> {
    pub(crate) fn seed_word_capability_fingerprint(
        &mut self,
        multimodal_enabled: bool,
        requested_max_media_bytes: Option<usize>,
        fingerprint: String,
    ) {
        self.word_fingerprint_cache
            .entry((multimodal_enabled, requested_max_media_bytes))
            .or_insert(fingerprint);
    }

    pub(crate) fn word_capability_fingerprint(
        &mut self,
        multimodal_enabled: bool,
        requested_max_media_bytes: Option<usize>,
    ) -> String {
        let key = (multimodal_enabled, requested_max_media_bytes);
        if let Some(cached) = self.word_fingerprint_cache.get(&key) {
            return cached.clone();
        }
        let fp = self
            .service
            .word_capability_fingerprint(multimodal_enabled, requested_max_media_bytes);
        self.word_fingerprint_cache.insert(key, fp.clone());
        fp
    }

    /// Prepares a source for extraction. Returns [`Preparation::Skipped`] for binary content
    /// at a text-typed path, empty images, or deterministically skipped Word containers (encrypted,
    /// legacy CFB, unsupported content type).
    pub(crate) async fn prepare(
        &mut self,
        request: ExtractionRequest<'_>,
    ) -> Result<Preparation, EngineError> {
        let ExtractionRequest {
            path,
            formats,
            bytes,
            multimodal_enabled,
            max_raw_file_bytes,
            max_media_bytes,
            signal,
            on_progress,
        } = request;
        if signal.is_cancelled() {
            return Err(EngineError::cancelled("Source extraction cancelled"));
        }
        let Some(kind) = source_kind_for_path(path.as_path(), formats) else {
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
            SourceKind::Word => {
                self.prepare_word(
                    path,
                    bytes,
                    multimodal_enabled,
                    max_raw_file_bytes,
                    max_media_bytes,
                    signal,
                )
                .await
            }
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

    async fn prepare_word(
        &mut self,
        path: &SourcePath,
        bytes: Vec<u8>,
        multimodal_enabled: bool,
        max_raw_file_bytes: Option<u64>,
        max_media_bytes: Option<usize>,
        signal: CancellationToken,
    ) -> Result<Preparation, EngineError> {
        use crate::extraction::extractors::word::service::WordPrepareOutcome;
        let frozen_fp = self.word_capability_fingerprint(multimodal_enabled, max_media_bytes);
        // Per-document Word extraction failures (encrypted, corrupt, oversized, layout timeout)
        // NEVER insert into `self.failed`, preserving sibling documents in the same operation (T28).
        match self
            .service
            .word
            .prepare_with_frozen_fingerprint(
                path,
                bytes,
                multimodal_enabled,
                max_raw_file_bytes,
                max_media_bytes,
                Some(frozen_fp),
                signal,
            )
            .await?
        {
            WordPrepareOutcome::Prepared(mut word) => {
                for warning in std::mem::take(&mut word.warnings) {
                    self.record_warning(warning);
                }
                Ok(Preparation::Ready(PreparedSource::Word(word)))
            }
            WordPrepareOutcome::Skipped { warning, reason } => {
                self.record_warning(warning);
                Ok(Preparation::Skipped(reason))
            }
        }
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
    pub multimodal_enabled: bool,
    pub max_raw_file_bytes: Option<u64>,
    pub max_media_bytes: Option<usize>,
    pub signal: CancellationToken,
    pub on_progress: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
}

pub(crate) enum PreparedSource {
    Text(String),
    Pdf(PdfMarkdownSource),
    Word(Box<WordPreparedSource>),
    Image(ImageContent),
}

impl PreparedSource {
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Pdf(pdf) => Some(&pdf.text),
            Self::Word(_) | Self::Image(_) => None,
        }
    }

    /// Extract entities using the path and formats from the preparation request.
    pub(crate) fn extract(
        self,
        path: &SourcePath,
        formats: &[FileFormat],
        options: ChunkOptions,
        collect_graph: bool,
        multimodal_enabled: bool,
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
            Self::Pdf(pdf) => Ok(ExtractionOutput::simple(
                super::extractors::extract_pdf(&pdf, options)?,
                None,
            )),
            Self::Word(word) => super::extractors::extract_word(&word, options, multimodal_enabled),
            Self::Image(image) => Ok(ExtractionOutput::simple(
                super::extractors::extract_image(image),
                None,
            )),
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
    Word,
    Image,
}

fn source_kind(formats: &[FileFormat]) -> Option<SourceKind> {
    if formats.contains(&FileFormat::Pdf) {
        return Some(SourceKind::Pdf);
    }
    if formats.contains(&FileFormat::Word) {
        return Some(SourceKind::Word);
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

fn source_kind_for_path(path: &Path, formats: &[FileFormat]) -> Option<SourceKind> {
    if formats.contains(&FileFormat::Word) {
        return is_supported_word_source(path, formats).then_some(SourceKind::Word);
    }
    source_kind(formats)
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
