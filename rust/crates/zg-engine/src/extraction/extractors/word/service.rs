//! Word (`.docx`) extraction port and per-document isolated service.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use zg_ooxml::formula::{
    FormulaRenderFailure, FormulaRendererPort, LatexRustFormulaRenderer, RenderedFormulaPng,
};
use zg_ooxml::media::{ImageSkipReason, NormalizedImage, normalize_embedded_image_with_options};
use zg_ooxml::{OoxmlError, OoxmlLimits, WordBlock, WordDocument, WordFormulaBlock, parse_docx};

use crate::EngineError;
use crate::api::index::result::SkippedFileReason;
use crate::domain::{FileDerivedStatus, SourcePath};

use super::paginator::{
    LibreOfficePaginatorConfig, LibreOfficePdfPaginator, WordPaginationResult, WordPaginatorPort,
};

/// Parser/extractor format version stamped into file-level derivation fingerprints.
pub(crate) const WORD_EXTRACTION_VERSION: &str = "zg-ooxml-docx-v2";
/// Embedded image normalizer version stamped into file-level derivation fingerprints (D20).
pub(crate) const WORD_IMAGE_NORMALIZER_VERSION: &str = "zg-ooxml-imgnorm-v1";

/// Default maximum normalized embedded image / rendered formula PNG byte budget (4 MiB).
pub(crate) const DEFAULT_MAX_MEDIA_BYTES: usize = 4 * 1024 * 1024;

/// Prepared Word document ready for deterministic entity & fragment extraction.
#[derive(Clone, Debug)]
pub(crate) struct WordPreparedSource {
    pub document: WordDocument,
    pub pagination: WordPaginationResult,
    /// Normalized embedded images keyed by package part path (`word/media/...`).
    pub normalized_images: HashMap<String, Result<NormalizedImage, ImageSkipReason>>,
    /// Rendered display formula PNGs keyed by `occurrence_id`.
    pub rendered_formulas: HashMap<String, Result<RenderedFormulaPng, FormulaRenderFailure>>,
    /// File-level derivation fingerprint (parser + paginator + formula renderer + normalizer).
    pub derivation_fingerprint: String,
    /// Completeness status (`Complete | TransientDegraded | PermanentPartial`).
    pub derived_status: FileDerivedStatus,
    /// Non-fatal warnings surfaced to indexing/diagnostics.
    pub warnings: Vec<String>,
}

/// Immutable snapshot of all effective Word derivation parameters that affect extracted
/// structure, page alignment, formula rendering, or media projection (v2.2 §6.2 / D20).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EffectiveWordDerivationConfig {
    pub extractor_version: &'static str,
    pub image_normalizer_version: &'static str,
    pub paginator_tag: String,
    pub formula_renderer_version: String,
    pub effective_max_media_bytes: usize,
    pub multimodal_enabled: bool,
}

impl EffectiveWordDerivationConfig {
    #[must_use]
    pub(crate) fn fingerprint(&self) -> String {
        let raw = format!(
            "{}|{}|{}|{}|max_media={}|mm={}",
            self.extractor_version,
            self.image_normalizer_version,
            self.paginator_tag,
            self.formula_renderer_version,
            self.effective_max_media_bytes,
            u8::from(self.multimodal_enabled)
        );
        crate::utils::sha256_hex(raw.as_bytes())
    }
}

/// Outcome of preparing a Word (`.docx`) file: either prepared content or deterministic skip
/// (e.g. encrypted OOXML, legacy `.doc` CFB, or unsupported content type — D21).
#[derive(Clone, Debug)]
pub(crate) enum WordPrepareOutcome {
    Prepared(Box<WordPreparedSource>),
    Skipped {
        warning: String,
        reason: SkippedFileReason,
    },
}

/// Abstract port for asynchronous Word (`.docx`) preparation.
#[async_trait]
pub(crate) trait WordExtractionPort: Send + Sync {
    /// Stable file-level derivation fingerprint component for the effective workspace capabilities.
    fn capability_fingerprint(
        &self,
        multimodal_enabled: bool,
        requested_max_media_bytes: Option<usize>,
    ) -> String;

    /// Parse `.docx`, normalize embedded images, render offline OMML formula PNGs, and
    /// run verifiable pagination with strict per-document failure isolation (T28).
    #[allow(clippy::too_many_lines)]
    async fn prepare(
        &self,
        path: &SourcePath,
        bytes: Vec<u8>,
        multimodal_enabled: bool,
        max_raw_file_bytes: Option<u64>,
        max_media_bytes: Option<usize>,
        signal: CancellationToken,
    ) -> Result<WordPrepareOutcome, EngineError>;

    /// Prepare using an operation-scoped frozen derivation fingerprint snapshot so font
    /// directories are never rescanned per file or allowed to drift mid-operation (D20).
    #[allow(clippy::too_many_arguments)]
    async fn prepare_with_frozen_fingerprint(
        &self,
        path: &SourcePath,
        bytes: Vec<u8>,
        multimodal_enabled: bool,
        max_raw_file_bytes: Option<u64>,
        max_media_bytes: Option<usize>,
        _frozen_derivation_fingerprint: Option<String>,
        signal: CancellationToken,
    ) -> Result<WordPrepareOutcome, EngineError> {
        self.prepare(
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

/// Production Word extraction service backed by `zg-ooxml`, `LatexRustFormulaRenderer`,
/// and `LibreOfficePdfPaginator`.
pub(crate) struct WordExtractionService {
    paginator: Arc<dyn WordPaginatorPort>,
    formula_renderer: Arc<dyn FormulaRendererPort>,
    limits: OoxmlLimits,
    max_media_bytes: usize,
}

impl WordExtractionService {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            paginator: Arc::new(LibreOfficePdfPaginator::new(
                LibreOfficePaginatorConfig::default(),
            )),
            formula_renderer: Arc::new(LatexRustFormulaRenderer::new()),
            limits: OoxmlLimits::default(),
            max_media_bytes: DEFAULT_MAX_MEDIA_BYTES,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_ports(
        paginator: Arc<dyn WordPaginatorPort>,
        formula_renderer: Arc<dyn FormulaRendererPort>,
    ) -> Self {
        Self {
            paginator,
            formula_renderer,
            limits: OoxmlLimits::default(),
            max_media_bytes: DEFAULT_MAX_MEDIA_BYTES,
        }
    }
    #[must_use]
    pub(crate) fn effective_derivation_config(
        &self,
        multimodal_enabled: bool,
        requested_max_media_bytes: Option<usize>,
    ) -> EffectiveWordDerivationConfig {
        let effective_max_media_bytes = requested_max_media_bytes
            .filter(|&b| b > 0)
            .map_or(self.max_media_bytes, |m| m.min(self.max_media_bytes));
        EffectiveWordDerivationConfig {
            extractor_version: WORD_EXTRACTION_VERSION,
            image_normalizer_version: WORD_IMAGE_NORMALIZER_VERSION,
            paginator_tag: self.paginator.fingerprint_tag(),
            formula_renderer_version: self.formula_renderer.version().to_owned(),
            effective_max_media_bytes,
            multimodal_enabled,
        }
    }

    pub(crate) fn capability_fingerprint(
        &self,
        multimodal_enabled: bool,
        requested_max_media_bytes: Option<usize>,
    ) -> String {
        self.effective_derivation_config(multimodal_enabled, requested_max_media_bytes)
            .fingerprint()
    }
}

impl Default for WordExtractionService {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(clippy::too_many_lines)]
#[async_trait]
impl WordExtractionPort for WordExtractionService {
    fn capability_fingerprint(
        &self,
        multimodal_enabled: bool,
        requested_max_media_bytes: Option<usize>,
    ) -> String {
        Self::capability_fingerprint(self, multimodal_enabled, requested_max_media_bytes)
    }

    #[allow(clippy::too_many_lines)]
    async fn prepare(
        &self,
        path: &SourcePath,
        bytes: Vec<u8>,
        multimodal_enabled: bool,
        max_raw_file_bytes: Option<u64>,
        max_media_bytes: Option<usize>,
        signal: CancellationToken,
    ) -> Result<WordPrepareOutcome, EngineError> {
        self.prepare_with_frozen_fingerprint(
            path,
            bytes,
            multimodal_enabled,
            max_raw_file_bytes,
            max_media_bytes,
            None,
            signal,
        )
        .await
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    async fn prepare_with_frozen_fingerprint(
        &self,
        path: &SourcePath,
        bytes: Vec<u8>,
        multimodal_enabled: bool,
        max_raw_file_bytes: Option<u64>,
        requested_max_media_bytes: Option<usize>,
        frozen_derivation_fingerprint: Option<String>,
        signal: CancellationToken,
    ) -> Result<WordPrepareOutcome, EngineError> {
        if signal.is_cancelled() {
            return Err(EngineError::cancelled("Word extraction cancelled"));
        }

        // Propagate explicit `--max-filesize` override into raw package byte cap while keeping
        // internal XML/media safety budgets strictly independent (D21).
        let mut limits = self.limits.clone();
        if let Some(max_raw) = max_raw_file_bytes {
            limits.max_raw_file_bytes = max_raw;
        }
        // D20: Reuse the operation-scoped frozen fingerprint snapshot when provided (avoiding
        // per-file font directory rescans and mid-operation drift), while keeping the effective
        // media byte cap identically derived from `requested_max_media_bytes` and `self.max_media_bytes`.
        let max_media_bytes = requested_max_media_bytes
            .filter(|&b| b > 0)
            .map_or(self.max_media_bytes, |m| m.min(self.max_media_bytes));
        let derivation_fingerprint = frozen_derivation_fingerprint.unwrap_or_else(|| {
            self.effective_derivation_config(multimodal_enabled, requested_max_media_bytes)
                .fingerprint()
        });
        let formula_renderer = Arc::clone(&self.formula_renderer);
        let path_display = path.display().to_string();

        // Parse DOCX + normalize images + render offline formula PNGs on a blocking worker thread.
        let bytes_for_parse = bytes.clone();
        let parsed_step = tokio::task::spawn_blocking(move || {
            let mut parsed = match parse_docx(&bytes_for_parse, &limits) {
                Ok(parsed) => parsed,
                // Deterministic encrypted/legacy/unsupported files become `Skipped` with an
                // explicit skip reason so unchanged files are not retried endlessly (D21).
                Err(
                    err @ (OoxmlError::EncryptedOoxml
                    | OoxmlError::LegacyCfb
                    | OoxmlError::UnsupportedContentType(_)),
                ) => {
                    return Ok::<_, EngineError>(Err((
                        map_ooxml_skip_warning(&path_display, &err),
                        map_ooxml_skip_reason(&err),
                    )));
                }
                Err(err) => return Err(map_ooxml_error(&path_display, err)),
            };

            let mut warnings = Vec::new();
            for diag in &parsed.document.diagnostics {
                warnings.push(format!("{path_display}: {diag}"));
            }

            // Identify media parts carrying semantic metadata (alt text, title, or adjacent caption)
            // so meaningful narrow/tiny visuals are NOT blindly dropped as decorative spacers (D25).
            let semantic_media_parts = collect_semantic_media_parts(&parsed.document);

            // Lazily read & normalize each distinct referenced embedded image part ONCE (dedup!).
            let mut normalized_images = HashMap::new();
            let mut permanent_partial = false;
            let referenced_parts = parsed.document.referenced_media_parts.clone();
            let raw_media_cap = (max_media_bytes as u64).max(32 * 1024 * 1024);
            for part_path in referenced_parts {
                let allow_tiny_semantic = semantic_media_parts.contains(&part_path);
                match parsed.package.read_media_part(&part_path, raw_media_cap) {
                    Ok(Some(raw_bytes)) => {
                        let res = normalize_embedded_image_with_options(
                            &raw_bytes,
                            &part_path,
                            max_media_bytes,
                            allow_tiny_semantic,
                        );
                        if let Err(ref reason) = res
                            && !matches!(reason, ImageSkipReason::DecorativeSpacer { .. })
                        {
                            permanent_partial = true;
                            warnings.push(format!(
                                "{path_display}: image '{part_path}' skipped: {reason:?}"
                            ));
                        }
                        normalized_images.insert(part_path, res);
                    }
                    Ok(None) => {
                        permanent_partial = true;
                        let reason =
                            ImageSkipReason::DecodeError("missing package media part".to_owned());
                        warnings.push(format!("{path_display}: missing image part '{part_path}'"));
                        normalized_images.insert(part_path, Err(reason));
                    }
                    Err(err) => {
                        permanent_partial = true;
                        warnings.push(format!(
                            "{path_display}: failed reading image '{part_path}': {err}"
                        ));
                        normalized_images.insert(
                            part_path,
                            Err(ImageSkipReason::DecodeError(err.to_string())),
                        );
                    }
                }
            }

            // Render every display OMML formula block offline with strict quality gating (v2.2 §5.5).
            let mut formulas = Vec::new();
            collect_formulas(&parsed.document, &mut formulas);
            let mut rendered_formulas = HashMap::new();
            for formula in formulas {
                let res = formula_renderer.render_formula(&formula, max_media_bytes);
                if let Err(ref failure) = res {
                    permanent_partial = true;
                    warnings.push(format!(
                        "{path_display}: formula '{}' PNG rendering degraded locally: {failure:?}",
                        formula.occurrence_id
                    ));
                }
                rendered_formulas.insert(formula.occurrence_id.clone(), res);
            }

            Ok(Ok((
                parsed.document,
                normalized_images,
                rendered_formulas,
                warnings,
                permanent_partial,
            )))
        })
        .await
        .map_err(|err| EngineError::internal(format!("Word extraction task failed: {err}")))??;

        let (document, normalized_images, rendered_formulas, mut warnings, permanent_partial) =
            match parsed_step {
                Ok(prepared) => prepared,
                Err((warning, reason)) => {
                    return Ok(WordPrepareOutcome::Skipped { warning, reason });
                }
            };

        // Run verifiable pagination with strict per-document failure isolation (T28).
        let pagination = self
            .paginator
            .paginate(path, &bytes, &document, signal)
            .await;
        warnings.extend(pagination.warnings.clone());

        let derived_status = if pagination.transient_degraded {
            FileDerivedStatus::TransientDegraded
        } else if permanent_partial {
            FileDerivedStatus::PermanentPartial
        } else {
            FileDerivedStatus::Complete
        };

        Ok(WordPrepareOutcome::Prepared(Box::new(WordPreparedSource {
            document,
            pagination,
            normalized_images,
            rendered_formulas,
            derivation_fingerprint,
            derived_status,
            warnings,
        })))
    }
}

fn collect_formulas(doc: &WordDocument, out: &mut Vec<WordFormulaBlock>) {
    fn visit(blocks: &[WordBlock], out: &mut Vec<WordFormulaBlock>) {
        for b in blocks {
            match b {
                WordBlock::Formula(f) => out.push(f.clone()),
                WordBlock::Table(t) => {
                    for r in &t.rows {
                        for c in &r.cells {
                            if c.merged_master.is_none() {
                                visit(&c.blocks, out);
                            }
                        }
                    }
                }
                WordBlock::TextBox { blocks: inner, .. } => visit(inner, out),
                WordBlock::Paragraph(_) => {}
            }
        }
    }
    visit(&doc.blocks, out);
    for note in doc.footnotes.iter().chain(doc.endnotes.iter()) {
        visit(&note.blocks, out);
    }
}

fn collect_semantic_media_parts(doc: &WordDocument) -> HashSet<String> {
    fn visit(blocks: &[WordBlock], out: &mut HashSet<String>) {
        for (i, b) in blocks.iter().enumerate() {
            match b {
                WordBlock::Paragraph(p) => {
                    if !p.media.is_empty() {
                        let has_adj_caption = i
                            .checked_sub(1)
                            .and_then(|idx| blocks.get(idx))
                            .is_some_and(|prev| {
                                matches!(prev, WordBlock::Paragraph(pp) if super::looks_like_caption(&pp.text))
                            })
                            || blocks.get(i + 1).is_some_and(|next| {
                                matches!(next, WordBlock::Paragraph(np) if super::looks_like_caption(&np.text))
                            });
                        for anchor in &p.media {
                            if !anchor.hidden
                                && !anchor.decorative
                                && (anchor.alt_text.is_some()
                                    || anchor.title.is_some()
                                    || has_adj_caption)
                            {
                                out.insert(anchor.part_path.clone());
                            }
                        }
                    }
                }
                WordBlock::Table(t) => {
                    for r in &t.rows {
                        for c in &r.cells {
                            if c.merged_master.is_none() {
                                visit(&c.blocks, out);
                            }
                        }
                    }
                }
                WordBlock::TextBox { blocks: inner, .. } => visit(inner, out),
                WordBlock::Formula(_) => {}
            }
        }
    }
    let mut out = HashSet::new();
    visit(&doc.blocks, &mut out);
    for note in doc.footnotes.iter().chain(doc.endnotes.iter()) {
        visit(&note.blocks, &mut out);
    }
    out
}

fn map_ooxml_skip_reason(err: &OoxmlError) -> SkippedFileReason {
    match err {
        OoxmlError::EncryptedOoxml => SkippedFileReason::Encrypted,
        OoxmlError::LegacyCfb | OoxmlError::UnsupportedContentType(_) => {
            SkippedFileReason::Unsupported
        }
        _ => SkippedFileReason::Binary,
    }
}

fn map_ooxml_skip_warning(path_display: &str, err: &OoxmlError) -> String {
    match err {
        OoxmlError::EncryptedOoxml => format!(
            "skipped {path_display}: encrypted password-protected Office file is unsupported"
        ),
        OoxmlError::LegacyCfb => format!(
            "skipped {path_display}: legacy binary .doc (CFB) format is not supported in Phase 1"
        ),
        OoxmlError::UnsupportedContentType(msg) => {
            format!("skipped {path_display}: unsupported Office content type ({msg})")
        }
        other => format!("skipped {path_display}: {other}"),
    }
}

fn map_ooxml_error(path_display: &str, err: OoxmlError) -> EngineError {
    match err {
        OoxmlError::EncryptedOoxml => EngineError::unsupported(format!(
            "cannot index {path_display}: encrypted password-protected Office file is unsupported"
        )),
        OoxmlError::LegacyCfb => EngineError::unsupported(format!(
            "cannot index {path_display}: legacy binary .doc (CFB) format is not supported in Phase 1"
        )),
        OoxmlError::UnsupportedContentType(msg) => EngineError::unsupported(format!(
            "cannot index {path_display}: unsupported Office content type ({msg})"
        )),
        OoxmlError::BudgetExceeded {
            kind,
            limit,
            observed,
        } => EngineError::invalid_argument(format!(
            "cannot index {path_display}: Word safety budget exceeded ({kind}: observed {observed} > limit {limit})"
        )),
        OoxmlError::UnsafePath { context, path } => EngineError::invalid_argument(format!(
            "cannot index {path_display}: unsafe archive path in {context}: '{path}'"
        )),
        other => EngineError::invalid_argument(format!(
            "cannot extract Word document {path_display}: {other}"
        )),
    }
}
