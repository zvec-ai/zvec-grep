//! Word (`.docx`) extraction port and per-document isolated service.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use zg_ooxml::formula::{FormulaRenderFailure, FormulaRendererPort, LatexRustFormulaRenderer, RenderedFormulaPng};
use zg_ooxml::media::{ImageSkipReason, NormalizedImage, normalize_embedded_image};
use zg_ooxml::{OoxmlError, OoxmlLimits, WordBlock, WordDocument, WordFormulaBlock, parse_docx};

use crate::EngineError;
use crate::domain::{FileDerivedStatus, SourcePath};

use super::paginator::{LibreOfficePaginatorConfig, LibreOfficePdfPaginator, WordPaginationResult, WordPaginatorPort};

/// Parser/extractor format version stamped into file-level derivation fingerprints.
pub(crate) const WORD_EXTRACTION_VERSION: &str = "zg-ooxml-docx-v1";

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

/// Abstract port for asynchronous Word (`.docx`) preparation.
#[async_trait]
pub(crate) trait WordExtractionPort: Send + Sync {
    /// Stable file-level derivation fingerprint component for the current engine capabilities.
    fn capability_fingerprint(&self, multimodal_enabled: bool) -> String;

    /// Parse `.docx`, normalize embedded images, render offline OMML formula PNGs, and
    /// run verifiable pagination with strict per-document failure isolation (T28).
    #[allow(clippy::too_many_lines)]
    async fn prepare(
        &self,
        path: &SourcePath,
        bytes: Vec<u8>,
        multimodal_enabled: bool,
        signal: CancellationToken,
    ) -> Result<WordPreparedSource, EngineError>;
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
}

impl Default for WordExtractionService {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(clippy::too_many_lines)]
#[async_trait]
impl WordExtractionPort for WordExtractionService {
    fn capability_fingerprint(&self, multimodal_enabled: bool) -> String {
        let raw = format!(
            "{WORD_EXTRACTION_VERSION}|{}|{}|max_media={}|mm={}",
            self.paginator.fingerprint_tag(),
            self.formula_renderer.version(),
            self.max_media_bytes,
            u8::from(multimodal_enabled)
        );
        crate::utils::sha256_hex(raw.as_bytes())
    }

    #[allow(clippy::too_many_lines)]
    async fn prepare(
        &self,
        path: &SourcePath,
        bytes: Vec<u8>,
        multimodal_enabled: bool,
        signal: CancellationToken,
    ) -> Result<WordPreparedSource, EngineError> {
        if signal.is_cancelled() {
            return Err(EngineError::cancelled("Word extraction cancelled"));
        }

        let limits = self.limits.clone();
        let max_media_bytes = self.max_media_bytes;
        let formula_renderer = Arc::clone(&self.formula_renderer);
        let path_display = path.display().to_string();

        // Parse DOCX + normalize images + render offline formula PNGs on a blocking worker thread.
        let bytes_for_parse = bytes.clone();
        let (document, normalized_images, rendered_formulas, mut warnings, permanent_partial) =
            tokio::task::spawn_blocking(move || {
                let mut parsed = parse_docx(&bytes_for_parse, &limits)
                    .map_err(|err| map_ooxml_error(&path_display, err))?;

                let mut warnings = Vec::new();
                for diag in &parsed.document.diagnostics {
                    warnings.push(format!("{path_display}: {diag}"));
                }

                // Lazily read & normalize each distinct referenced embedded image part ONCE (dedup!).
                let mut normalized_images = HashMap::new();
                let mut permanent_partial = false;
                let referenced_parts = parsed.document.referenced_media_parts.clone();
                let raw_media_cap = (max_media_bytes as u64).max(32 * 1024 * 1024);
                for part_path in referenced_parts {
                    match parsed.package.read_media_part(&part_path, raw_media_cap) {
                        Ok(Some(raw_bytes)) => {
                            let res =
                                normalize_embedded_image(&raw_bytes, &part_path, max_media_bytes);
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
                            warnings.push(format!(
                                "{path_display}: missing image part '{part_path}'"
                            ));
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

                Ok::<_, EngineError>((
                    parsed.document,
                    normalized_images,
                    rendered_formulas,
                    warnings,
                    permanent_partial,
                ))
            })
            .await
            .map_err(|err| EngineError::internal(format!("Word extraction task failed: {err}")))??;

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

        Ok(WordPreparedSource {
            document,
            pagination,
            normalized_images,
            rendered_formulas,
            derivation_fingerprint: self.capability_fingerprint(multimodal_enabled),
            derived_status,
            warnings,
        })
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
