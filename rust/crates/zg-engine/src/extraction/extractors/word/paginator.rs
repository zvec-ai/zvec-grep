//! Verifiable Word (`.docx`) pagination backends (`WordPaginatorPort`).
//!
//! Enforces v2.2 §4.1–§4.2 contracts:
//! - Only verifiable layout results enter formal page numbers (`lastRenderedPageBreak`
//!   is NEVER promoted into formal page numbers).
//! - Two-layer verification: document-level guard + local structural alignment.
//! - 8-condition `wp:inline` same-page bracket whitelist is disabled by default (`enable_inline_bracket = false`).
//! - Per-document timeout / crash returns `Unavailable` with `transient_degraded = true`
//!   without poisoning sibling documents (T28).

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::AsyncReadExt as _;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use zg_ooxml::{MediaPlacement, WordBlock, WordDocument, WordMediaAnchor};

use crate::domain::{
    LocalPageLocation, SourcePath, WordDocumentPaginationStatus, WordPageLocatorMethod,
    WordPageUnavailableReason,
};

/// Maximum generated PDF byte size accepted from an external pagination subprocess (D08).
const MAX_PAGINATION_PDF_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum stderr bytes captured from an external pagination subprocess (D08).
const MAX_PAGINATION_STDERR_BYTES: u64 = 64 * 1024;
/// Minimum normalized character count for an independent sub-span match inside a split block (D01).
const MIN_SUBSPAN_ALIGN_CHARS: usize = 8;

/// Verified or unavailable sub-span inside a single paragraph's raw text (D01 / D02 / T04).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AlignedSubSpan {
    /// Byte span in the owning `WordParagraph::text`.
    pub raw_range: std::ops::Range<usize>,
    pub location: LocalPageLocation,
}

/// Explicit backend proof that a concrete inline media occurrence survived layout rendering
/// onto a specific physical page (D09 / T19 / T20).
///
/// Text-only PDF alignment cannot produce this proof, so `InlineBracket` remains closed
/// unless a layout backend explicitly verifies rendered object survival and occurrence identity.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RenderedMediaProof {
    /// Map from `MediaOccurrence::occurrence_id` -> verified physical 1-based page where the
    /// rendered object was observed in layout output.
    pub surviving_inline_pages: HashMap<String, u32>,
}

/// Result of paginating one parsed [`WordDocument`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WordPaginationResult {
    pub document_status: WordDocumentPaginationStatus,
    /// Per-block localized page status keyed by canonical extraction block ID.
    pub block_locations: HashMap<u32, LocalPageLocation>,
    /// Optional finer-grained per-sub-span page alignments keyed by canonical block ID
    /// (splits cross-page paragraphs into single-page `WordSourcePart`s and isolates unaligned
    /// gaps inside partially matched blocks — D01 / D02).
    pub block_subspans: HashMap<u32, Vec<AlignedSubSpan>>,
    /// Per-occurrence localized page status keyed by `MediaOccurrence::occurrence_id`.
    pub media_locations: HashMap<String, LocalPageLocation>,
    /// Non-fatal pagination warnings (surfaced cleanly in diagnostics, separate from freshness).
    pub warnings: Vec<String>,
    /// True if pagination failed due to a transient per-document fault (timeout/crash) so
    /// subsequent indexing runs retry the document even when bytes are unchanged (T14 / T28).
    pub transient_degraded: bool,
}

impl WordPaginationResult {
    pub(crate) fn unavailable(
        reason: WordPageUnavailableReason,
        detail: Option<String>,
        transient_degraded: bool,
    ) -> Self {
        Self {
            document_status: WordDocumentPaginationStatus::Unavailable { reason, detail },
            block_locations: HashMap::new(),
            block_subspans: HashMap::new(),
            media_locations: HashMap::new(),
            warnings: Vec::new(),
            transient_degraded,
        }
    }

    pub(crate) fn location_for_block(&self, block_id: u32) -> LocalPageLocation {
        if let Some(loc) = self.block_locations.get(&block_id) {
            return loc.clone();
        }
        match &self.document_status {
            WordDocumentPaginationStatus::Verified { .. } => LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed,
            },
            WordDocumentPaginationStatus::Unavailable { reason, .. } => {
                LocalPageLocation::Unavailable { reason: *reason }
            }
        }
    }

    pub(crate) fn subspans_for_block(&self, block_id: u32) -> Option<&[AlignedSubSpan]> {
        self.block_subspans.get(&block_id).map(Vec::as_slice)
    }

    pub(crate) fn location_for_media(&self, occurrence_id: &str) -> LocalPageLocation {
        if let Some(loc) = self.media_locations.get(occurrence_id) {
            return loc.clone();
        }
        match &self.document_status {
            WordDocumentPaginationStatus::Verified { .. } => LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::LocalAlignmentFailed,
            },
            WordDocumentPaginationStatus::Unavailable { reason, .. } => {
                LocalPageLocation::Unavailable { reason: *reason }
            }
        }
    }
}

/// Abstract port for verifiable Word layout pagination.
#[async_trait]
pub(crate) trait WordPaginatorPort: Send + Sync {
    /// Stable backend + version string stamped into file-level derivation fingerprints.
    fn fingerprint_tag(&self) -> String;

    /// Compute verifiable per-block and per-media page locations for `doc`.
    #[allow(clippy::too_many_lines)]
    async fn paginate(
        &self,
        path: &SourcePath,
        docx_bytes: &[u8],
        doc: &WordDocument,
        signal: CancellationToken,
    ) -> WordPaginationResult;
}

/// Paginator that explicitly reports pagination disabled (used in fast/offline unit tests).
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct DisabledWordPaginator;

#[cfg(test)]
#[async_trait]
impl WordPaginatorPort for DisabledWordPaginator {
    fn fingerprint_tag(&self) -> String {
        "paginator:disabled:v1".to_owned()
    }

    #[allow(clippy::too_many_lines)]
    async fn paginate(
        &self,
        _path: &SourcePath,
        _docx_bytes: &[u8],
        _doc: &WordDocument,
        _signal: CancellationToken,
    ) -> WordPaginationResult {
        WordPaginationResult::unavailable(
            WordPageUnavailableReason::PaginationDisabled,
            Some("Word pagination is disabled".to_owned()),
            false,
        )
    }
}

/// Configuration for the controlled `LibreOffice` PDF pagination backend (v2.2 §2.2 & §4.2).
#[derive(Clone, Debug)]
pub(crate) struct LibreOfficePaginatorConfig {
    /// Conservative opt-in gate (default `false` until M0 validates cross-platform sandboxing — D08).
    /// Enable via `ZG_WORD_ENABLE_LIBREOFFICE_PAGINATION=1` or explicit configuration.
    pub enabled: bool,
    /// Explicit override for `soffice` executable path; auto-discovered when `None`.
    pub soffice_path: Option<PathBuf>,
    /// Single-document total budget covering subprocess execution AND PDF text extraction (default 30s).
    pub timeout: Duration,
    /// Maximum concurrent headless `LibreOffice` conversions (default 2).
    pub max_concurrency: usize,
    /// Opt-in 8-condition `wp:inline` same-page bracket whitelist (default `false` per v2.2 C1!).
    pub enable_inline_bracket: bool,
}

impl Default for LibreOfficePaginatorConfig {
    fn default() -> Self {
        let enabled = std::env::var("ZG_WORD_ENABLE_LIBREOFFICE_PAGINATION")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        Self {
            enabled,
            soffice_path: std::env::var_os("ZG_WORD_SOFFICE").map(PathBuf::from),
            timeout: Duration::from_secs(30),
            max_concurrency: 2,
            enable_inline_bracket: false,
        }
    }
}

/// Controlled `LibreOffice` Writer -> PDF -> `liteparse` page-alignment paginator.
pub(crate) struct LibreOfficePdfPaginator {
    config: LibreOfficePaginatorConfig,
    discovered_soffice: Option<PathBuf>,
    semaphore: Arc<Semaphore>,
}

impl LibreOfficePdfPaginator {
    #[must_use]
    pub(crate) fn new(config: LibreOfficePaginatorConfig) -> Self {
        let discovered_soffice = if config.enabled {
            config
                .soffice_path
                .clone()
                .filter(|p| p.is_file())
                .or_else(discover_soffice_binary)
        } else {
            None
        };
        let permits = config.max_concurrency.max(1);
        Self {
            config,
            discovered_soffice,
            semaphore: Arc::new(Semaphore::new(permits)),
        }
    }
}

#[allow(clippy::too_many_lines)]
#[async_trait]
impl WordPaginatorPort for LibreOfficePdfPaginator {
    fn fingerprint_tag(&self) -> String {
        if !self.config.enabled {
            return "paginator:libreoffice-pdf:v2:disabled".to_owned();
        }
        let engine = self.discovered_soffice.as_deref().map_or("none", |_| "soffice");
        format!(
            "paginator:libreoffice-pdf:v2:engine={engine}:bracket={}",
            u8::from(self.config.enable_inline_bracket)
        )
    }

    #[allow(clippy::too_many_lines)]
    async fn paginate(
        &self,
        path: &SourcePath,
        docx_bytes: &[u8],
        doc: &WordDocument,
        signal: CancellationToken,
    ) -> WordPaginationResult {
        if signal.is_cancelled() {
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutFailed,
                Some("pagination cancelled".to_owned()),
                true,
            );
        }
        if !self.config.enabled {
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::PaginationDisabled,
                Some(
                    "Word layout pagination is disabled by default until M0 sandbox verification; set ZG_WORD_ENABLE_LIBREOFFICE_PAGINATION=1 to opt in"
                        .to_owned(),
                ),
                false,
            );
        }
        let Some(soffice) = &self.discovered_soffice else {
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutEngineUnavailable,
                Some("LibreOffice (soffice) is not installed; Word page numbers unavailable".to_owned()),
                false,
            );
        };

        let Ok(_permit) = self.semaphore.clone().acquire_owned().await else {
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutFailed,
                Some("paginator concurrency semaphore closed".to_owned()),
                true,
            );
        };

        // Single end-to-end deadline covering subprocess conversion AND PDF read/extraction (D08).
        let deadline = tokio::time::Instant::now() + self.config.timeout;

        let tmp = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(err) => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some(format!("create pagination scratch dir: {err}")),
                    true,
                );
            }
        };

        let input_path = tmp.path().join("input.docx");
        let profile_dir = tmp.path().join("lo_profile");
        let profile_user_dir = profile_dir.join("user");
        let out_dir = tmp.path().join("out");
        if let Err(err) = std::fs::create_dir_all(&profile_user_dir)
            .and_then(|()| std::fs::create_dir_all(&out_dir))
            .and_then(|()| write_hardened_libreoffice_profile(&profile_user_dir))
            .and_then(|()| std::fs::write(&input_path, docx_bytes))
        {
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutFailed,
                Some(format!("stage docx for pagination: {err}")),
                true,
            );
        }

        let user_install = format!("-env:UserInstallation={}", file_url(&profile_dir));
        let pdf_filter = r#"pdf:writer_pdf_Export:{"ExportBookmarks":{"type":"boolean","value":"true"},"IsSkipEmptyPages":{"type":"boolean","value":"false"}}"#;

        let mut cmd = tokio::process::Command::new(soffice);
        cmd.arg(user_install)
            .arg("--headless")
            .arg("--norestore")
            .arg("--nolockcheck")
            .arg("--nodefault")
            .arg("--nofirststartwizard")
            .arg("--convert-to")
            .arg(pdf_filter)
            .arg("--outdir")
            .arg(&out_dir)
            .arg(&input_path)
            .current_dir(tmp.path())
            .env("HOME", tmp.path())
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some(format!("spawn LibreOffice for {}: {err}", path.display())),
                    true,
                );
            }
        };

        let stderr_pipe = child.stderr.take();
        let wait_and_stderr = async {
            let stderr_future = async {
                let mut buf = Vec::new();
                if let Some(pipe) = stderr_pipe {
                    let _ = pipe.take(MAX_PAGINATION_STDERR_BYTES).read_to_end(&mut buf).await;
                }
                buf
            };
            let (status_res, stderr_bytes) = tokio::join!(child.wait(), stderr_future);
            status_res.map(|status| (status, stderr_bytes))
        };

        let (status, stderr_bytes) = tokio::select! {
            () = signal.cancelled() => {
                let _ = child.kill().await;
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some("pagination cancelled".to_owned()),
                    true,
                );
            }
            res = tokio::time::timeout_at(deadline, wait_and_stderr) => {
                match res {
                    Ok(Ok(out)) => out,
                    Ok(Err(err)) => {
                        return WordPaginationResult::unavailable(
                            WordPageUnavailableReason::LayoutFailed,
                            Some(format!("wait for LibreOffice on {}: {err}", path.display())),
                            true,
                        );
                    }
                    Err(_) => {
                        let _ = child.kill().await;
                        return timeout_unavailable(path, self.config.timeout);
                    }
                }
            }
        };

        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutFailed,
                Some(format!(
                    "LibreOffice exited with {status}: {}",
                    stderr.trim()
                )),
                true,
            );
        }

        let pdf_path = out_dir.join("input.pdf");
        let pdf_len = match std::fs::metadata(&pdf_path) {
            Ok(meta) => meta.len(),
            Err(err) => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some(format!("stat generated PDF: {err}")),
                    true,
                );
            }
        };
        if pdf_len == 0 {
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutFailed,
                Some("LibreOffice emitted an empty PDF".to_owned()),
                true,
            );
        }
        if pdf_len > MAX_PAGINATION_PDF_BYTES {
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutFailed,
                Some(format!(
                    "generated PDF size ({pdf_len}B) exceeds safety limit ({MAX_PAGINATION_PDF_BYTES}B)"
                )),
                true,
            );
        }

        // Enforce remaining total single-document deadline over PDF read + PDFium/liteparse extraction (D08).
        let extract_fut = tokio::task::spawn_blocking(move || {
            let pdf_bytes = std::fs::read(&pdf_path).map_err(|err| format!("read generated PDF: {err}"))?;
            extract_pdf_page_texts(&pdf_bytes)
        });
        let page_texts = tokio::select! {
            () = signal.cancelled() => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some("pagination cancelled".to_owned()),
                    true,
                );
            }
            res = tokio::time::timeout_at(deadline, extract_fut) => {
                match res {
                    Ok(Ok(Ok(pages))) => pages,
                    Ok(Ok(Err(detail))) => {
                        return WordPaginationResult::unavailable(
                            WordPageUnavailableReason::LayoutFailed,
                            Some(detail),
                            true,
                        );
                    }
                    Ok(Err(join_err)) => {
                        return WordPaginationResult::unavailable(
                            WordPageUnavailableReason::LayoutFailed,
                            Some(format!("PDF extraction worker failed: {join_err}")),
                            true,
                        );
                    }
                    Err(_) => return timeout_unavailable(path, self.config.timeout),
                }
            }
        };

        align_document_with_page_texts(
            doc,
            &page_texts,
            "libreoffice-pdf",
            self.config.enable_inline_bracket,
        )
    }
}

fn timeout_unavailable(path: &SourcePath, timeout: Duration) -> WordPaginationResult {
    let mut result = WordPaginationResult::unavailable(
        WordPageUnavailableReason::LayoutTimeout,
        Some(format!(
            "LibreOffice pagination timed out after {}s",
            timeout.as_secs()
        )),
        true,
    );
    result.warnings.push(format!(
        "{}: Word layout pagination timed out after {}s; page numbers unavailable",
        path.display(),
        timeout.as_secs()
    ));
    result
}

/// Write a hardened `registrymodifications.xcu` into the isolated `LibreOffice` user profile
/// disabling macro execution, automatic external link updates, and OLE activation (D08).
fn write_hardened_libreoffice_profile(user_dir: &Path) -> std::io::Result<()> {
    let xcu = r#"<?xml version="1.0" encoding="UTF-8"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry" xmlns:xs="http://www.w3.org/2001/XMLSchema">
  <item oor:path="/org.openoffice.Office.Common/Security/Scripting">
    <prop oor:name="DisableMacrosExecution" oor:op="fuse"><value>true</value></prop>
    <prop oor:name="MacroSecurityLevel" oor:op="fuse"><value>3</value></prop>
  </item>
  <item oor:path="/org.openoffice.Office.Writer/Content/Update">
    <prop oor:name="Link" oor:op="fuse"><value>0</value></prop>
    <prop oor:name="Field" oor:op="fuse"><value>false</value></prop>
    <prop oor:name="Chart" oor:op="fuse"><value>false</value></prop>
  </item>
</oor:items>"#;
    std::fs::write(user_dir.join("registrymodifications.xcu"), xcu)
}

/// Extract normalized per-page text from PDF bytes using workspace `zg_pdfium` + `liteparse`.
fn extract_pdf_page_texts(pdf_bytes: &[u8]) -> Result<Vec<String>, String> {
    let parser = liteparse::LiteParse::new(liteparse::LiteParseConfig {
        ocr_enabled: false,
        output_format: liteparse::OutputFormat::Text,
        extract_blocks: false,
        quiet: true,
        max_pages: usize::MAX,
        continue_on_page_error: false,
        ..liteparse::LiteParseConfig::default()
    });
    let library = zg_pdfium::acquire().map_err(|err| format!("load PDFium: {err}"))?;
    let document = library
        .load_document_from_bytes(pdf_bytes, None)
        .map_err(|err| format!("open generated PDF: {err}"))?;
    let expected_pages =
        usize::try_from(document.page_count()).map_err(|err| format!("page count: {err}"))?;
    let outline = liteparse::stages::outline(&document);
    let extracted =
        liteparse::stages::extract(&document, &parser.extract_request(None, usize::MAX))
            .map_err(|err| format!("liteparse extract PDF: {err}"))?;
    if !extracted.page_errors.is_empty() || extracted.pages.len() != expected_pages {
        return Err(format!(
            "incomplete PDF page extraction (expected {expected_pages}, got {}, errors={})",
            extracted.pages.len(),
            extracted.page_errors.len()
        ));
    }
    let mut pages = extracted.pages;
    liteparse::stages::apply_content_filters(&mut pages, &parser.content_filters());
    let parsed = parser.parse_from_pages(pages, outline);
    if parsed.pages.len() != expected_pages || parsed.pages.is_empty() {
        return Err("generated PDF page count mismatch".to_owned());
    }
    Ok(parsed.pages.into_iter().map(|page| page.text).collect())
}

/// Two-layer verifiable alignment between a [`WordDocument`] and extracted physical page texts.
///
/// Text-only page alignment provides NO object-survival proof for embedded images, so even if
/// `enable_inline_bracket` is true, images stay `Unavailable` unless explicit backend proof is
/// supplied via [`align_document_with_page_texts_and_media_proof`] (D09).
pub(crate) fn align_document_with_page_texts(
    doc: &WordDocument,
    page_texts: &[String],
    backend_name: &str,
    enable_inline_bracket: bool,
) -> WordPaginationResult {
    align_document_with_page_texts_and_media_proof(
        doc,
        page_texts,
        backend_name,
        enable_inline_bracket,
        None,
    )
}

/// Two-layer verifiable alignment with optional backend-supplied [`RenderedMediaProof`] (D01/D02/D09).
#[allow(clippy::too_many_lines)]
pub(crate) fn align_document_with_page_texts_and_media_proof(
    doc: &WordDocument,
    page_texts: &[String],
    backend_name: &str,
    enable_inline_bracket: bool,
    media_proof: Option<&RenderedMediaProof>,
) -> WordPaginationResult {
    let Ok(page_count) = u32::try_from(page_texts.len()) else {
        return WordPaginationResult::unavailable(
            WordPageUnavailableReason::DocumentGuardRejected,
            Some("page count overflow".to_owned()),
            false,
        );
    };
    if page_count == 0 {
        return WordPaginationResult::unavailable(
            WordPageUnavailableReason::DocumentGuardRejected,
            Some("layout produced zero pages".to_owned()),
            false,
        );
    }

    // Normalize each page's text once for deterministic substring alignment.
    let norm_pages: Vec<String> = page_texts.iter().map(|t| normalize_for_align(t)).collect();
    let total_pdf_chars: usize = norm_pages.iter().map(String::len).sum();

    // Collect every canonical paragraph/formula with deterministic sequential block IDs
    // matching `word/mod.rs` (including per-cell paragraphs inside tables — D04 / D27).
    let block_texts = collect_block_alignment_units(doc);
    let non_empty_doc_blocks = block_texts
        .iter()
        .filter(|u| u.norm_text.len() >= 4)
        .count();

    // --- Layer 1: Document-level guard ---
    if non_empty_doc_blocks > 0 && total_pdf_chars == 0 {
        return WordPaginationResult::unavailable(
            WordPageUnavailableReason::DocumentGuardRejected,
            Some("rendered PDF contains no extractable text despite non-empty document".to_owned()),
            false,
        );
    }

    let mut block_locations: HashMap<u32, LocalPageLocation> = HashMap::new();
    let mut block_subspans: HashMap<u32, Vec<AlignedSubSpan>> = HashMap::new();
    let mut media_locations: HashMap<String, LocalPageLocation> = HashMap::new();
    let mut last_verified_page = 1u32;
    let mut last_heading_page = 1u32;
    let mut unique_hits = 0usize;
    let mut inversions = 0usize;

    for unit in &block_texts {
        if unit.is_floating {
            block_locations.insert(
                unit.block_id,
                LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::FloatingUnlocated,
                },
            );
            continue;
        }
        if unit.norm_text.is_empty() {
            block_locations.insert(
                unit.block_id,
                LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::LocalAlignmentFailed,
                },
            );
            continue;
        }

        let (loc, subspans) = align_unit_subspans(
            &unit.raw_text,
            &norm_pages,
            if unit.is_main_flow {
                last_verified_page
            } else {
                1
            },
        );
        // Track structural anchor progression ONLY on primary reading flow (not footnotes/endnotes).
        if unit.is_main_flow
            && let Some(first_p) = first_verified_page(&loc, &subspans)
        {
            unique_hits += 1;
            if unit.is_heading {
                // Layer 1 structural heading anchor consistency guard (D01):
                // inverted top-level heading order immediately invalidates document alignment!
                if first_p < last_heading_page {
                    return WordPaginationResult::unavailable(
                        WordPageUnavailableReason::DocumentGuardRejected,
                        Some(format!(
                            "heading anchor page inversion (heading landed on p.{first_p} after p.{last_heading_page})"
                        )),
                        false,
                    );
                }
                last_heading_page = first_p;
            }
            if first_p < last_verified_page {
                inversions += 1;
            } else if let Some(last_p) = last_verified_page_of(&loc, &subspans) {
                last_verified_page = last_p;
            }
        }
        if !subspans.is_empty() {
            block_subspans.insert(unit.block_id, subspans);
        }
        block_locations.insert(unit.block_id, loc);
    }

    // Systematic order inversion check across ≥3 uniquely matched body anchors (D01).
    if unique_hits >= 3 && inversions * 5 > unique_hits {
        return WordPaginationResult::unavailable(
            WordPageUnavailableReason::DocumentGuardRejected,
            Some(format!(
                "systematic pagination order inversion ({inversions}/{unique_hits} anchors inverted)"
            )),
            false,
        );
    }

    // --- Layer 2: Media occurrence alignment ---
    for unit in &block_texts {
        for anchor in &unit.inline_media {
            let loc = locate_media_anchor(
                anchor,
                &unit.raw_text,
                &norm_pages,
                enable_inline_bracket,
                media_proof,
            );
            media_locations.insert(anchor.occurrence_id.clone(), loc);
        }
        for formula_occ_id in &unit.formula_occ_ids {
            // Native OMML display formulas do not inherit `wp:inline` semantics (v2.2 C1).
            media_locations.insert(
                formula_occ_id.clone(),
                LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::LocalAlignmentFailed,
                },
            );
        }
    }

    WordPaginationResult {
        document_status: WordDocumentPaginationStatus::Verified {
            page_count,
            backend: backend_name.to_owned(),
        },
        block_locations,
        block_subspans,
        media_locations,
        warnings: Vec::new(),
        transient_degraded: false,
    }
}

fn first_verified_page(loc: &LocalPageLocation, subspans: &[AlignedSubSpan]) -> Option<u32> {
    if let LocalPageLocation::VerifiedSpan { pages, .. } = loc
        && let Some(&p) = pages.first()
    {
        return Some(p);
    }
    subspans.iter().find_map(|s| match &s.location {
        LocalPageLocation::VerifiedSpan { pages, .. } => pages.first().copied(),
        _ => None,
    })
}

fn last_verified_page_of(loc: &LocalPageLocation, subspans: &[AlignedSubSpan]) -> Option<u32> {
    if let LocalPageLocation::VerifiedSpan { pages, .. } = loc
        && let Some(&p) = pages.last()
    {
        return Some(p);
    }
    subspans.iter().rev().find_map(|s| match &s.location {
        LocalPageLocation::VerifiedSpan { pages, .. } => pages.last().copied(),
        _ => None,
    })
}

struct BlockAlignmentUnit {
    block_id: u32,
    raw_text: String,
    norm_text: String,
    is_floating: bool,
    is_heading: bool,
    is_main_flow: bool,
    inline_media: Vec<WordMediaAnchor>,
    formula_occ_ids: Vec<String>,
}

fn collect_block_alignment_units(doc: &WordDocument) -> Vec<BlockAlignmentUnit> {
    fn visit_blocks(
        blocks: &[WordBlock],
        is_floating: bool,
        is_main_flow: bool,
        next_block_id: &mut u32,
        out: &mut Vec<BlockAlignmentUnit>,
    ) {
        for block in blocks {
            match block {
                WordBlock::Paragraph(p) => {
                    let bid = *next_block_id;
                    *next_block_id = next_block_id.saturating_add(1);
                    out.push(BlockAlignmentUnit {
                        block_id: bid,
                        raw_text: p.text.clone(),
                        norm_text: normalize_for_align(&p.text),
                        is_floating,
                        is_heading: is_main_flow && !p.in_subcontainer && p.heading_level.is_some(),
                        is_main_flow,
                        inline_media: p.media.clone(),
                        formula_occ_ids: Vec::new(),
                    });
                }
                WordBlock::Table(t) => {
                    // Traverse each non-merged cell's blocks individually so each cell paragraph
                    // receives its OWN verifiable per-page location (D04 / T07), matching `word/mod.rs`!
                    for row in &t.rows {
                        for cell in &row.cells {
                            if cell.merged_master.is_none() {
                                visit_blocks(
                                    &cell.blocks,
                                    is_floating,
                                    is_main_flow,
                                    next_block_id,
                                    out,
                                );
                            }
                        }
                    }
                }
                WordBlock::Formula(f) => {
                    let bid = *next_block_id;
                    *next_block_id = next_block_id.saturating_add(1);
                    out.push(BlockAlignmentUnit {
                        block_id: bid,
                        raw_text: String::new(),
                        norm_text: String::new(),
                        is_floating: false,
                        is_heading: false,
                        is_main_flow,
                        inline_media: Vec::new(),
                        formula_occ_ids: vec![f.occurrence_id.clone()],
                    });
                }
                WordBlock::TextBox {
                    blocks: inner,
                    is_floating: tbx_floating,
                } => {
                    visit_blocks(
                        inner,
                        is_floating || *tbx_floating,
                        false,
                        next_block_id,
                        out,
                    );
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut next_block_id = 1u32;
    visit_blocks(&doc.blocks, false, true, &mut next_block_id, &mut out);
    for note in doc.footnotes.iter().chain(doc.endnotes.iter()) {
        visit_blocks(&note.blocks, false, false, &mut next_block_id, &mut out);
    }
    out
}

/// Align one paragraph's raw text against normalized physical page texts with reversible
/// UTF-8 byte mapping (D01 & D02).
///
/// Strict guarantees:
/// 1. Full unique single-page match -> single `VerifiedSpan([p])`.
/// 2. Ambiguous multi-page duplicate of the full text -> `Unavailable(LocalAlignmentFailed)`.
/// 3. Split / partial matches NEVER promote head+tail probes to cover unmatched middle text:
///    only contiguous token runs that actually match a unique page receive `VerifiedSpan([p])`,
///    while any unmatched interior/edge gap stays `Unavailable(LocalAlignmentFailed)`!
#[allow(clippy::too_many_lines)]
fn align_unit_subspans(
    raw_text: &str,
    norm_pages: &[String],
    min_page: u32,
) -> (LocalPageLocation, Vec<AlignedSubSpan>) {
    let (norm_text, norm_char_bytes, raw_spans) = normalize_with_raw_map(raw_text);
    if norm_text.len() < 3 || raw_spans.is_empty() {
        let loc = LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
        return (
            loc.clone(),
            vec![AlignedSubSpan {
                raw_range: 0..raw_text.len(),
                location: loc,
            }],
        );
    }

    let matching_pages = find_matching_pages(&norm_text, norm_pages);
    if matching_pages.len() == 1 {
        let loc = LocalPageLocation::VerifiedSpan {
            pages: matching_pages,
            method: WordPageLocatorMethod::DirectLayout,
        };
        return (
            loc.clone(),
            vec![AlignedSubSpan {
                raw_range: 0..raw_text.len(),
                location: loc,
            }],
        );
    }
    if matching_pages.len() > 1 {
        // Repeated identical text across multiple pages without unique structural disambiguation
        // MUST NOT guess a single page (v2.2 §4.2)!
        let loc = LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
        return (
            loc.clone(),
            vec![AlignedSubSpan {
                raw_range: 0..raw_text.len(),
                location: loc,
            }],
        );
    }

    // Full text did not match any single page -> verify contiguous sub-spans greedily on token
    // boundaries so cross-page splits get exact per-page VerifiedSpans AND missing middle text
    // (D01 anti-example) stays strictly Unavailable!
    let norm_chars: Vec<char> = norm_text.chars().collect();
    let tokens = split_align_tokens(&norm_chars);
    if tokens.is_empty() {
        let loc = LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
        return (
            loc.clone(),
            vec![AlignedSubSpan {
                raw_range: 0..raw_text.len(),
                location: loc,
            }],
        );
    }

    let mut subspans: Vec<AlignedSubSpan> = Vec::new();
    let mut verified_page_set: BTreeSet<u32> = BTreeSet::new();
    let mut any_unaligned = false;
    let mut prev_page: Option<u32> = None;
    let mut cur_min_page = min_page;
    let mut pending_gap: Option<std::ops::Range<usize>> = None;

    let mut tok_idx = 0usize;
    while tok_idx < tokens.len() {
        let start_char = tokens[tok_idx].0;
        let start_byte = norm_char_bytes[start_char];

        // Binary-search for the longest contiguous token run starting at `tok_idx` that occurs
        // in at least one PDF page.
        let mut lo = tok_idx;
        let mut hi = tokens.len();
        let mut best_end_tok: Option<usize> = None;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let end_char = tokens[mid].1;
            let end_byte = norm_char_bytes[end_char];
            let candidate = &norm_text[start_byte..end_byte];
            if page_contains_any(candidate, norm_pages) {
                best_end_tok = Some(mid);
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }

        let accepted = best_end_tok.and_then(|end_tok| {
            let end_char = tokens[end_tok].1;
            let char_len = end_char - start_char;
            if char_len < MIN_SUBSPAN_ALIGN_CHARS {
                return None;
            }
            let end_byte = norm_char_bytes[end_char];
            let candidate = &norm_text[start_byte..end_byte];
            let pages = find_matching_pages(candidate, norm_pages);
            if pages.len() != 1 {
                return None;
            }
            let p = pages[0];
            // Enforce monotonic contiguous progression inside a split paragraph.
            if let Some(prev) = prev_page {
                if p < prev || p > prev.saturating_add(2) {
                    return None;
                }
            } else if p < cur_min_page && cur_min_page > 1 {
                // Allow first anchor to report inversion up to Layer 1 only if entire paragraph
                // has no forward candidate; still verify page is globally unique above.
            }
            Some((end_tok, end_char, p))
        });

        if let Some((end_tok, end_char, page)) = accepted {
            let seg_raw_start = raw_spans[start_char].0;
            let seg_raw_end = raw_spans[end_char - 1].1;
            if let Some(gap) = pending_gap.take() {
                any_unaligned = true;
                push_merged_subspan(
                    &mut subspans,
                    AlignedSubSpan {
                        raw_range: gap,
                        location: LocalPageLocation::Unavailable {
                            reason: WordPageUnavailableReason::LocalAlignmentFailed,
                        },
                    },
                );
            }
            verified_page_set.insert(page);
            prev_page = Some(page);
            cur_min_page = page;
            push_merged_subspan(
                &mut subspans,
                AlignedSubSpan {
                    raw_range: seg_raw_start..seg_raw_end,
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![page],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
            );
            tok_idx = end_tok + 1;
        } else {
            let tok_raw_start = raw_spans[tokens[tok_idx].0].0;
            let tok_raw_end = raw_spans[tokens[tok_idx].1 - 1].1;
            match pending_gap.as_mut() {
                Some(gap) => gap.end = gap.end.max(tok_raw_end),
                None => pending_gap = Some(tok_raw_start..tok_raw_end),
            }
            tok_idx += 1;
        }
    }

    if let Some(gap) = pending_gap.take() {
        any_unaligned = true;
        push_merged_subspan(
            &mut subspans,
            AlignedSubSpan {
                raw_range: gap,
                location: LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::LocalAlignmentFailed,
                },
            },
        );
    }

    if verified_page_set.is_empty() {
        let loc = LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
        return (
            loc.clone(),
            vec![AlignedSubSpan {
                raw_range: 0..raw_text.len(),
                location: loc,
            }],
        );
    }

    let pages: Vec<u32> = verified_page_set.into_iter().collect();
    let summary_loc = if !any_unaligned && pages.len() == 1 {
        LocalPageLocation::VerifiedSpan {
            pages,
            method: WordPageLocatorMethod::DirectLayout,
        }
    } else {
        LocalPageLocation::CoarseEvidenceOnly {
            pages,
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        }
    };
    (summary_loc, subspans)
}

fn push_merged_subspan(out: &mut Vec<AlignedSubSpan>, next: AlignedSubSpan) {
    if let Some(prev) = out.last_mut()
        && prev.location == next.location
    {
        prev.raw_range.end = prev.raw_range.end.max(next.raw_range.end);
        return;
    }
    out.push(next);
}

fn page_contains_any(needle: &str, norm_pages: &[String]) -> bool {
    norm_pages.iter().any(|p| p.contains(needle))
}

fn find_matching_pages(needle: &str, norm_pages: &[String]) -> Vec<u32> {
    let mut matching_pages = Vec::new();
    for (idx, page) in norm_pages.iter().enumerate() {
        if page.contains(needle)
            && let Ok(p) = u32::try_from(idx + 1)
        {
            matching_pages.push(p);
        }
    }
    matching_pages
}

fn split_align_tokens(chars: &[char]) -> Vec<(usize, usize)> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == ' ' {
            i += 1;
            continue;
        }
        if is_cjk_char(chars[i]) {
            tokens.push((i, i + 1));
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && chars[i] != ' ' && !is_cjk_char(chars[i]) {
            i += 1;
        }
        tokens.push((start, i));
    }
    tokens
}

const fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

fn unique_matching_page(probe: &str, norm_pages: &[String]) -> Option<u32> {
    let mut found = BTreeSet::new();
    for (idx, page) in norm_pages.iter().enumerate() {
        if page.contains(probe)
            && let Ok(p) = u32::try_from(idx + 1)
        {
            found.insert(p);
        }
    }
    (found.len() == 1).then(|| *found.iter().next().expect("single match"))
}

/// Evaluate the strict 8-condition same-page `wp:inline` bracket whitelist (v2.2 C1 / D09).
///
/// Requires explicit `media_proof` proving that this concrete `anchor.occurrence_id` survived
/// rendering on the bracketed page; text-only PDF alignment cannot satisfy Condition 1 and
/// therefore conservatively returns `Unavailable` even when `enable_inline_bracket = true`.
fn locate_media_anchor(
    anchor: &WordMediaAnchor,
    para_raw_text: &str,
    norm_pages: &[String],
    enable_inline_bracket: bool,
    media_proof: Option<&RenderedMediaProof>,
) -> LocalPageLocation {
    if anchor.placement == MediaPlacement::FloatingAnchor {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::FloatingUnlocated,
        };
    }
    if !enable_inline_bracket {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    }
    // Condition 1 (D09): backend MUST prove object survival & occurrence identity in rendered layout!
    let Some(proved_page) = media_proof
        .and_then(|proof| proof.surviving_inline_pages.get(&anchor.occurrence_id))
        .copied()
    else {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    };
    // Condition 1 & 2 & 4: visible, `wp:inline`, NOT inside textbox/table-header/footnote.
    if anchor.hidden
        || anchor.placement != MediaPlacement::Inline
        || anchor.in_independent_container
    {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    }
    // Condition 3 & 5: immediate left and right text sub-spans in the SAME paragraph.
    let offset = anchor.para_byte_offset.min(para_raw_text.len());
    if !para_raw_text.is_char_boundary(offset) {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    }
    let left_raw = &para_raw_text[..offset];
    let right_raw = &para_raw_text[offset..];
    // Condition 7: no explicit page/column breaks (`\u{000C}`) between anchors and object.
    if left_raw.contains('\u{000C}') || right_raw.contains('\u{000C}') {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    }
    let left_norm = normalize_for_align(left_raw);
    let right_norm = normalize_for_align(right_raw);
    if left_norm.len() < 8 || right_norm.len() < 8 {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    }
    // Condition 6 & 8: both sides independently have unique direct single-page evidence,
    // same page, AND agree with the backend object-survival proof!
    let Some(lp) = unique_matching_page(&left_norm, norm_pages) else {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    };
    let Some(rp) = unique_matching_page(&right_norm, norm_pages) else {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    };
    if lp == rp && lp == proved_page {
        LocalPageLocation::VerifiedSpan {
            pages: vec![lp],
            method: WordPageLocatorMethod::InlineBracket,
        }
    } else {
        LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        }
    }
}

/// Normalize `raw` for alignment while preserving an exact reversible map from each emitted char
/// index in the normalized string back to its `(raw_start_byte, raw_end_byte)` span in `raw` (D01/D02).
fn normalize_with_raw_map(raw: &str) -> (String, Vec<usize>, Vec<(usize, usize)>) {
    let mut out = String::with_capacity(raw.len());
    let mut norm_char_bytes = Vec::with_capacity(raw.len() + 1);
    let mut raw_spans: Vec<(usize, usize)> = Vec::with_capacity(raw.len());
    let mut prev_space = true;

    for (byte_idx, ch) in raw.char_indices() {
        let byte_end = byte_idx + ch.len_utf8();
        if ch.is_whitespace() || ch == '\u{00AD}' || ch == '\u{200B}' {
            if !prev_space {
                norm_char_bytes.push(out.len());
                out.push(' ');
                raw_spans.push((byte_idx, byte_end));
                prev_space = true;
            }
        } else {
            for low in ch.to_lowercase() {
                norm_char_bytes.push(out.len());
                out.push(low);
                raw_spans.push((byte_idx, byte_end));
            }
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
        norm_char_bytes.pop();
        raw_spans.pop();
    }
    norm_char_bytes.push(out.len());
    (out, norm_char_bytes, raw_spans)
}

fn normalize_for_align(s: &str) -> String {
    normalize_with_raw_map(s).0
}

fn discover_soffice_binary() -> Option<PathBuf> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for bin in ["soffice", "libreoffice"] {
                let candidate = dir.join(bin);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mac_path = PathBuf::from("/Applications/LibreOffice.app/Contents/MacOS/soffice");
        if mac_path.is_file() {
            return Some(mac_path);
        }
    }
    None
}

fn file_url(path: &Path) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    if normalized.starts_with('/') {
        format!("file://{normalized}")
    } else {
        format!("file:///{normalized}")
    }
}
