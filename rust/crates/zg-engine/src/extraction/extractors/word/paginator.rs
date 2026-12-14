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
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use zg_ooxml::{MediaPlacement, WordBlock, WordDocument, WordMediaAnchor};

use crate::domain::{
    LocalPageLocation, SourcePath, WordDocumentPaginationStatus, WordPageLocatorMethod,
    WordPageUnavailableReason,
};

/// Result of paginating one parsed [`WordDocument`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WordPaginationResult {
    pub document_status: WordDocumentPaginationStatus,
    /// Per-block localized page status keyed by canonical extraction block ID.
    pub block_locations: HashMap<u32, LocalPageLocation>,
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
    /// Explicit override for `soffice` executable path; auto-discovered when `None`.
    pub soffice_path: Option<PathBuf>,
    /// Per-document conversion timeout (default 30s).
    pub timeout: Duration,
    /// Maximum concurrent headless `LibreOffice` conversions (default 2).
    pub max_concurrency: usize,
    /// Opt-in 8-condition `wp:inline` same-page bracket whitelist (default `false` per v2.2 C1!).
    pub enable_inline_bracket: bool,
}

impl Default for LibreOfficePaginatorConfig {
    fn default() -> Self {
        Self {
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
        let discovered_soffice = config
            .soffice_path
            .clone()
            .filter(|p| p.is_file())
            .or_else(discover_soffice_binary);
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
        let engine = self.discovered_soffice.as_deref().map_or("none", |_| "soffice");
        format!(
            "paginator:libreoffice-pdf:v1:engine={engine}:bracket={}",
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
        let out_dir = tmp.path().join("out");
        if let Err(err) = std::fs::create_dir_all(&profile_dir)
            .and_then(|()| std::fs::create_dir_all(&out_dir))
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
            .env("HOME", tmp.path())
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());

        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some(format!("spawn LibreOffice for {}: {err}", path.display())),
                    true,
                );
            }
        };

        let output = tokio::select! {
            () = signal.cancelled() => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some("pagination cancelled".to_owned()),
                    true,
                );
            }
            res = tokio::time::timeout(self.config.timeout, child.wait_with_output()) => {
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
                        let mut result = WordPaginationResult::unavailable(
                            WordPageUnavailableReason::LayoutTimeout,
                            Some(format!(
                                "LibreOffice pagination timed out after {}s",
                                self.config.timeout.as_secs()
                            )),
                            true,
                        );
                        result.warnings.push(format!(
                            "{}: Word layout pagination timed out after {}s; page numbers unavailable",
                            path.display(),
                            self.config.timeout.as_secs()
                        ));
                        return result;
                    }
                }
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutFailed,
                Some(format!(
                    "LibreOffice exited with {}: {}",
                    output.status,
                    stderr.trim()
                )),
                true,
            );
        }

        let pdf_path = out_dir.join("input.pdf");
        let pdf_bytes = match std::fs::read(&pdf_path) {
            Ok(bytes) if !bytes.is_empty() => bytes,
            Ok(_) => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some("LibreOffice emitted an empty PDF".to_owned()),
                    true,
                );
            }
            Err(err) => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some(format!("read generated PDF: {err}")),
                    true,
                );
            }
        };

        let page_texts = match extract_pdf_page_texts(&pdf_bytes) {
            Ok(pages) => pages,
            Err(detail) => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some(detail),
                    true,
                );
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
/// Exposed `pub(crate)` so M2 tests can verify all alignment, ambiguity, cross-page,
/// floating-rejection, and 8-condition inline-bracket contracts deterministically without
/// requiring `LibreOffice` on the host machine!
#[allow(clippy::too_many_lines)]
pub(crate) fn align_document_with_page_texts(
    doc: &WordDocument,
    page_texts: &[String],
    backend_name: &str,
    enable_inline_bracket: bool,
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

    // Collect top-level blocks with deterministic sequential block IDs matching `word/mod.rs`.
    let block_texts = collect_block_alignment_units(doc);
    let non_empty_doc_blocks = block_texts
        .iter()
        .filter(|u| u.norm_text.len() >= 4)
        .count();

    // --- Layer 1: Document-level guard ---
    // If the document has substantial searchable body text yet the rendered PDF extracted
    // zero text, reject the layout result completely.
    if non_empty_doc_blocks > 0 && total_pdf_chars == 0 {
        return WordPaginationResult::unavailable(
            WordPageUnavailableReason::DocumentGuardRejected,
            Some("rendered PDF contains no extractable text despite non-empty document".to_owned()),
            false,
        );
    }

    // Track monotonic anchor progression across uniquely matched body blocks to detect
    // systematic order inversions (Layer 1 document guard).
    let mut block_locations: HashMap<u32, LocalPageLocation> = HashMap::new();
    let mut media_locations: HashMap<String, LocalPageLocation> = HashMap::new();
    let mut last_verified_page = 1u32;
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

        let loc = align_single_unit(&unit.norm_text, &norm_pages, last_verified_page);
        if let LocalPageLocation::VerifiedSpan { ref pages, .. } = loc
            && let Some(&first_p) = pages.first()
        {
            unique_hits += 1;
            if first_p < last_verified_page {
                inversions += 1;
            } else if let Some(&last_p) = pages.last() {
                last_verified_page = last_p;
            }
        }
        block_locations.insert(unit.block_id, loc);
    }

    // Systematic order inversion check: >20% monotonic inversions across ≥5 unique hits
    // invalidates the whole layout alignment (Layer 1 document guard).
    if unique_hits >= 5 && inversions * 5 > unique_hits {
        return WordPaginationResult::unavailable(
            WordPageUnavailableReason::DocumentGuardRejected,
            Some(format!(
                "systematic pagination order inversion ({inversions}/{unique_hits} anchors inverted)"
            )),
            false,
        );
    }

    // --- Layer 2: Media occurrence alignment ---
    // Floating drawings & native display formulas without direct PDF layout evidence
    // stay `Unavailable` (never interpolated across pages!).
    // `wp:inline` images MAY use the strict 8-condition same-page bracket ONLY when
    // `enable_inline_bracket` is explicitly enabled and every single condition holds.
    for unit in &block_texts {
        for anchor in &unit.inline_media {
            let loc = locate_media_anchor(
                anchor,
                &unit.raw_text,
                &norm_pages,
                enable_inline_bracket,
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
        media_locations,
        warnings: Vec::new(),
        transient_degraded: false,
    }
}

struct BlockAlignmentUnit {
    block_id: u32,
    raw_text: String,
    norm_text: String,
    is_floating: bool,
    inline_media: Vec<WordMediaAnchor>,
    formula_occ_ids: Vec<String>,
}

fn collect_block_alignment_units(doc: &WordDocument) -> Vec<BlockAlignmentUnit> {
    fn visit_blocks(
        blocks: &[WordBlock],
        is_floating: bool,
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
                        inline_media: p.media.clone(),
                        formula_occ_ids: Vec::new(),
                    });
                }
                WordBlock::Table(t) => {
                    let bid = *next_block_id;
                    *next_block_id = next_block_id.saturating_add(1);
                    let mut raw = String::new();
                    let mut media = Vec::new();
                    let mut formulas = Vec::new();
                    for row in &t.rows {
                        for cell in &row.cells {
                            if cell.merged_master.is_some() {
                                continue;
                            }
                            collect_cell_text_and_media(&cell.blocks, &mut raw, &mut media, &mut formulas);
                        }
                    }
                    out.push(BlockAlignmentUnit {
                        block_id: bid,
                        norm_text: normalize_for_align(&raw),
                        raw_text: raw,
                        is_floating,
                        inline_media: media,
                        formula_occ_ids: formulas,
                    });
                }
                WordBlock::Formula(f) => {
                    let bid = *next_block_id;
                    *next_block_id = next_block_id.saturating_add(1);
                    out.push(BlockAlignmentUnit {
                        block_id: bid,
                        raw_text: String::new(),
                        norm_text: String::new(),
                        is_floating: false,
                        inline_media: Vec::new(),
                        formula_occ_ids: vec![f.occurrence_id.clone()],
                    });
                }
                WordBlock::TextBox {
                    blocks: inner,
                    is_floating: tbx_floating,
                } => {
                    visit_blocks(inner, is_floating || *tbx_floating, next_block_id, out);
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut next_block_id = 1u32;
    visit_blocks(&doc.blocks, false, &mut next_block_id, &mut out);
    for note in doc.footnotes.iter().chain(doc.endnotes.iter()) {
        visit_blocks(&note.blocks, false, &mut next_block_id, &mut out);
    }
    out
}

fn collect_cell_text_and_media(
    blocks: &[WordBlock],
    raw: &mut String,
    media: &mut Vec<WordMediaAnchor>,
    formulas: &mut Vec<String>,
) {
    for b in blocks {
        match b {
            WordBlock::Paragraph(p) => {
                if !raw.is_empty() {
                    raw.push(' ');
                }
                raw.push_str(&p.text);
                media.extend(p.media.iter().cloned());
            }
            WordBlock::Table(nested) => {
                for r in &nested.rows {
                    for c in &r.cells {
                        if c.merged_master.is_none() {
                            collect_cell_text_and_media(&c.blocks, raw, media, formulas);
                        }
                    }
                }
            }
            WordBlock::Formula(f) => {
                formulas.push(f.occurrence_id.clone());
            }
            WordBlock::TextBox { blocks: inner, .. } => {
                collect_cell_text_and_media(inner, raw, media, formulas);
            }
        }
    }
}

/// Local alignment of one block's normalized text against normalized page texts.
///
/// - Unique match on a single page (and matching ≥1 time total across whole doc OR
///   unambiguously anchored at/after `min_page`) -> `VerifiedSpan`.
/// - Split across two contiguous pages (prefix uniquely on page `p`, suffix uniquely on page `p+1`)
///   -> `CoarseEvidenceOnly { pages: [p, p+1], reason: LocalAlignmentFailed }` (because exact
///   sub-word break point inside the paragraph is coarse unless sub-spans are aligned).
/// - Ambiguous duplicates across multiple pages or zero matches -> `Unavailable(LocalAlignmentFailed)`.
fn align_single_unit(
    norm_text: &str,
    norm_pages: &[String],
    _min_page: u32,
) -> LocalPageLocation {
    if norm_text.len() < 3 {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    }

    let mut matching_pages = Vec::new();
    for (idx, page) in norm_pages.iter().enumerate() {
        if page.contains(norm_text)
            && let Ok(p) = u32::try_from(idx + 1)
        {
            matching_pages.push(p);
        }
    }

    if matching_pages.len() == 1 {
        return LocalPageLocation::VerifiedSpan {
            pages: matching_pages,
            method: WordPageLocatorMethod::DirectLayout,
        };
    }
    if matching_pages.len() > 1 {
        // Repeated identical text across multiple pages without unique structural disambiguation
        // MUST NOT guess a single page (v2.2 §4.2)!
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    }

    // Attempt contiguous cross-page boundary detection via head & tail probes (each ≥ 16 chars).
    let chars: Vec<char> = norm_text.chars().collect();
    if chars.len() >= 32 {
        let probe_len = (chars.len() / 3).clamp(16, 48);
        let head: String = chars[..probe_len].iter().collect();
        let tail: String = chars[chars.len() - probe_len..].iter().collect();

        let head_pages = unique_matching_page(&head, norm_pages);
        let tail_pages = unique_matching_page(&tail, norm_pages);
        if let (Some(hp), Some(tp)) = (head_pages, tail_pages)
            && hp <= tp
            && tp - hp <= 8
        {
            if hp == tp {
                return LocalPageLocation::VerifiedSpan {
                    pages: vec![hp],
                    method: WordPageLocatorMethod::DirectLayout,
                };
            }
            let span_pages: Vec<u32> = (hp..=tp).collect();
            return LocalPageLocation::CoarseEvidenceOnly {
                pages: span_pages,
                reason: WordPageUnavailableReason::LocalAlignmentFailed,
            };
        }
    }

    LocalPageLocation::Unavailable {
        reason: WordPageUnavailableReason::LocalAlignmentFailed,
    }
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

/// Evaluate the strict 8-condition same-page `wp:inline` bracket whitelist (v2.2 C1).
fn locate_media_anchor(
    anchor: &WordMediaAnchor,
    para_raw_text: &str,
    norm_pages: &[String],
    enable_inline_bracket: bool,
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
    // Condition 7: no explicit breaks between anchors.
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
    // Condition 6 & 8: both sides independently have unique direct single-page evidence, AND same page!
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
    if lp == rp {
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

fn normalize_for_align(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_whitespace() || ch == '\u{00AD}' || ch == '\u{200B}' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for low in ch.to_lowercase() {
                out.push(low);
            }
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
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
