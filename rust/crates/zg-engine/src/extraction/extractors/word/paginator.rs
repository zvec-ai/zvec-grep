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

use zg_ooxml::{MediaPlacement, WordDocument, WordMediaAnchor};

use crate::domain::{
    LocalPageLocation, SourcePath, WordDocumentPaginationStatus, WordPageLocatorMethod,
    WordPageUnavailableReason,
};

/// Maximum generated PDF byte size accepted from an external pagination subprocess (D08).
const MAX_PAGINATION_PDF_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum stderr bytes captured from an external pagination subprocess (D08).
const MAX_PAGINATION_STDERR_BYTES: u64 = 64 * 1024;
/// Maximum time allowed for `soffice --version` probing when computing derivation fingerprints (D08).
const SOFFICE_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Fixed `LibreOffice` Writer PDF export filter parameters (v2.2 §4.2 / D08 / D20).
const LIBREOFFICE_PDF_EXPORT_FILTER: &str = r#"pdf:writer_pdf_Export:{"ExportBookmarks":{"type":"boolean","value":"true"},"IsSkipEmptyPages":{"type":"boolean","value":"false"}}"#;
/// Maximum font files inspected when computing the installed font environment fingerprint (D20).
const MAX_FONT_FINGERPRINT_FILES: usize = 8_192;
/// Maximum directory depth walked when computing the installed font environment fingerprint (D20).
const MAX_FONT_FINGERPRINT_DEPTH: usize = 4;
/// Minimum normalized character count for an independent sub-span match inside a split block (D01).
const MIN_SUBSPAN_ALIGN_CHARS: usize = 8;
/// Minimum non-whitespace character count for a single-token non-CJK block to align standalone
/// without adjacent same-page neighbor anchors (D01).
const MIN_STANDALONE_ALIGN_CHARS: usize = 6;
/// Minimum non-whitespace character count for a CJK block to align standalone without adjacent
/// same-page neighbor anchors (D01).
const MIN_STANDALONE_CJK_ALIGN_CHARS: usize = 4;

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

type PageCursor = (u32, usize);

#[derive(Clone, Copy, Debug, Default)]
struct UnitCursorSpan {
    first: Option<PageCursor>,
    last: Option<PageCursor>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BlockFlowKind {
    /// Top-level linear document prose (monotonically ordered; eligible for neighbor-bracket pass).
    MainProse,
    /// Table cell inside main document flow (monotonically bounded at block level, not linear across sibling cells).
    MainSubcontainer,
    /// Footnote / endnote / non-floating textbox outside primary reading flow.
    Secondary,
    /// Floating textbox / anchored frame with independent layout placement.
    Floating,
}

impl BlockFlowKind {
    const fn is_floating(self) -> bool {
        matches!(self, Self::Floating)
    }

    const fn is_main_flow(self) -> bool {
        matches!(self, Self::MainProse | Self::MainSubcontainer)
    }

    const fn is_linear_main_prose(self) -> bool {
        matches!(self, Self::MainProse)
    }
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
    /// Independently verified page locations for generated paragraph list markers (`1.`, `•`, etc.)
    /// keyed by canonical block ID (D01: unverified list markers never inherit body text pages).
    pub list_marker_locations: HashMap<u32, LocalPageLocation>,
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
            list_marker_locations: HashMap::new(),
            media_locations: HashMap::new(),
            warnings: Vec::new(),
            transient_degraded,
        }
    }

    pub(crate) fn location_for_list_marker(&self, block_id: u32) -> LocalPageLocation {
        if let Some(loc) = self.list_marker_locations.get(&block_id) {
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
    /// Maximum generated PDF byte size enforced both during conversion and before reading (D08).
    pub max_pdf_bytes: u64,
    /// Hard timeout on `soffice --version` probing during capability fingerprinting (D08).
    pub version_probe_timeout: Duration,
    /// Optional explicit font directory list overriding OS defaults for fingerprinting (D20).
    pub font_dirs_override: Option<Vec<PathBuf>>,
}

impl Default for LibreOfficePaginatorConfig {
    fn default() -> Self {
        let enabled = std::env::var("ZG_WORD_ENABLE_LIBREOFFICE_PAGINATION")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let font_dirs_override = std::env::var_os("ZG_WORD_FONT_DIRS").map(|raw| {
            std::env::split_paths(&raw)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        Self {
            enabled,
            soffice_path: std::env::var_os("ZG_WORD_SOFFICE").map(PathBuf::from),
            timeout: Duration::from_secs(30),
            max_concurrency: 2,
            enable_inline_bracket: false,
            max_pdf_bytes: MAX_PAGINATION_PDF_BYTES,
            version_probe_timeout: SOFFICE_VERSION_PROBE_TIMEOUT,
            font_dirs_override,
        }
    }
}

/// Controlled `LibreOffice` Writer -> PDF -> `liteparse` page-alignment paginator.
pub(crate) struct LibreOfficePdfPaginator {
    config: LibreOfficePaginatorConfig,
    discovered_soffice: Option<PathBuf>,
    soffice_version_tag: std::sync::OnceLock<String>,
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
            soffice_version_tag: std::sync::OnceLock::new(),
            semaphore: Arc::new(Semaphore::new(permits)),
        }
    }

    fn resolve_soffice_version_tag(&self) -> &str {
        self.soffice_version_tag.get_or_init(|| {
            let Some(bin) = self.discovered_soffice.as_deref() else {
                return "none".to_owned();
            };
            probe_soffice_version(bin, self.config.version_probe_timeout)
                .unwrap_or_else(|| format!("bin:{}", bin.display()))
        })
    }

    #[cfg(test)]
    pub(crate) fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }

    #[cfg(test)]
    pub(crate) fn semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.semaphore)
    }
}

/// Probe `soffice --version` with a strict wall-clock timeout covering BOTH child exit AND
/// bounded stdout capture so a descendant inheriting the stdout pipe can never block forever (D08).
pub(crate) fn probe_soffice_version(bin: &Path, timeout: Duration) -> Option<String> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    const MAX_VERSION_STDOUT_BYTES: usize = 1024;

    let mut child = Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take();
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    if let Some(mut stdout) = stdout {
        // Read stdout on a dedicated helper thread with a hard byte cap so waiting for EOF
        // after `child.try_wait()` stays strictly bounded by `deadline` even if a wrapper
        // spawns a long-lived descendant that inherits the stdout pipe FD.
        let _ = std::thread::Builder::new()
            .name("zg-soffice-version-stdout".to_owned())
            .spawn(move || {
                let mut remaining = MAX_VERSION_STDOUT_BYTES;
                let mut chunk = [0u8; 256];
                while remaining > 0 {
                    let want = chunk.len().min(remaining);
                    match stdout.read(&mut chunk[..want]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            remaining -= n;
                            if tx.send(chunk[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
    } else {
        drop(tx);
    }

    let deadline = std::time::Instant::now() + timeout;
    let mut buf = Vec::new();
    let mut stdout_closed = false;

    let drain_ready = |buf: &mut Vec<u8>, stdout_closed: &mut bool| {
        while !*stdout_closed {
            match rx.try_recv() {
                Ok(chunk) => buf.extend_from_slice(&chunk),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    *stdout_closed = true;
                    break;
                }
            }
        }
    };

    loop {
        drain_ready(&mut buf, &mut stdout_closed);
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                while !stdout_closed && buf.len() < MAX_VERSION_STDOUT_BYTES {
                    let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now())
                    else {
                        return None;
                    };
                    if remaining.is_zero() {
                        return None;
                    }
                    match rx.recv_timeout(remaining) {
                        Ok(chunk) => buf.extend_from_slice(&chunk),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => return None,
                    }
                }
                let text = String::from_utf8_lossy(&buf).trim().to_owned();
                return (!text.is_empty()).then_some(text);
            }
            Ok(None) => {
                let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now())
                else {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                };
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                let slice = Duration::from_millis(15).min(remaining);
                if stdout_closed {
                    std::thread::sleep(slice);
                } else {
                    match rx.recv_timeout(slice) {
                        Ok(chunk) => buf.extend_from_slice(&chunk),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            stdout_closed = true;
                        }
                    }
                }
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Compute a deterministic fingerprint of locale/fontconfig settings AND actual installed font files
/// (sorted paths, sizes, and modification timestamps) so installing or upgrading fonts invalidates
/// Word pagination derivation fingerprints even when env vars & `LibreOffice` version stay unchanged (D20).
pub(crate) fn layout_environment_tag(font_dirs_override: Option<&[PathBuf]>) -> String {
    let mut raw = String::new();
    for key in ["LANG", "LC_ALL", "FONTCONFIG_FILE", "FONTCONFIG_PATH"] {
        if let Ok(val) = std::env::var(key) {
            raw.push_str(key);
            raw.push('=');
            raw.push_str(&val);
            raw.push(';');
        }
    }
    let dirs = match font_dirs_override {
        Some(custom) => custom.to_vec(),
        None => default_font_directories(),
    };
    let mut entries: Vec<(String, u64, u64)> = Vec::new();
    for dir in &dirs {
        collect_font_entries(dir, dir, 0, &mut entries);
        if entries.len() >= MAX_FONT_FINGERPRINT_FILES {
            break;
        }
    }
    entries.sort();
    for (rel, size, mtime) in entries {
        use std::fmt::Write as _;
        let _ = write!(raw, "{rel}:{size}:{mtime};");
    }
    crate::utils::sha256_hex(raw.as_bytes())[..16].to_owned()
}

fn default_font_directories() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(fc_path) = std::env::var_os("FONTCONFIG_PATH") {
        dirs.extend(std::env::split_paths(&fc_path).filter(|p| !p.as_os_str().is_empty()));
    }
    #[cfg(target_os = "macos")]
    {
        dirs.push(PathBuf::from("/System/Library/Fonts"));
        dirs.push(PathBuf::from("/Library/Fonts"));
        if let Some(home) = std::env::var_os("HOME") {
            dirs.push(PathBuf::from(home).join("Library/Fonts"));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        dirs.push(PathBuf::from("/usr/share/fonts"));
        dirs.push(PathBuf::from("/usr/local/share/fonts"));
        if let Some(home) = std::env::var_os("HOME") {
            let home_path = PathBuf::from(home);
            dirs.push(home_path.join(".local/share/fonts"));
            dirs.push(home_path.join(".fonts"));
        }
    }
    #[cfg(windows)]
    {
        if let Some(windir) = std::env::var_os("WINDIR") {
            dirs.push(PathBuf::from(windir).join("Fonts"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join("Microsoft/Windows/Fonts"));
        }
    }
    dirs
}

fn is_font_fingerprint_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "ttf"
                    | "otf"
                    | "ttc"
                    | "otc"
                    | "woff"
                    | "woff2"
                    | "pfb"
                    | "pfa"
                    | "bdf"
                    | "pcf"
                    | "conf"
            )
        })
}

fn collect_font_entries(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<(String, u64, u64)>,
) {
    if depth > MAX_FONT_FINGERPRINT_DEPTH || out.len() >= MAX_FONT_FINGERPRINT_FILES {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = read_dir.filter_map(|e| e.ok().map(|d| d.path())).collect();
    children.sort();
    for path in children {
        if out.len() >= MAX_FONT_FINGERPRINT_FILES {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_font_entries(root, &path, depth + 1, out);
        } else if meta.is_file() && is_font_fingerprint_file(&path) {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
            out.push((format!("{}::{rel}", root.display()), meta.len(), mtime));
        }
    }
}

/// Continuously monitors `out_dir` while `LibreOffice` converts a document and returns the observed
/// byte count the moment it exceeds `max_bytes`, allowing immediate process termination (D08).
async fn watch_output_budget(out_dir: &Path, max_bytes: u64) -> u64 {
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let used = dir_total_bytes(out_dir);
        if used > max_bytes {
            return used;
        }
    }
}

fn dir_total_bytes(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.flatten() {
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Acquire a pagination concurrency permit within the unified single-document `deadline` and
/// cancellation budget so saturated timed-out workers can never starve or hang subsequent docs (D08).
pub(crate) async fn acquire_permit_bounded(
    semaphore: &Arc<Semaphore>,
    deadline: tokio::time::Instant,
    signal: &CancellationToken,
) -> Result<tokio::sync::OwnedSemaphorePermit, &'static str> {
    tokio::select! {
        biased;
        () = signal.cancelled() => Err("cancelled"),
        res = tokio::time::timeout_at(deadline, semaphore.clone().acquire_owned()) => {
            match res {
                Ok(Ok(permit)) => Ok(permit),
                Ok(Err(_)) => Err("closed"),
                Err(_) => Err("timeout"),
            }
        }
    }
}

/// Execute blocking PDF page extraction while keeping `permit` (and scratch dir) owned inside the
/// blocking worker closure so a timeout NEVER prematurely releases concurrency capacity (D08).
pub(crate) async fn run_blocking_with_held_permit<T, F>(
    permit: tokio::sync::OwnedSemaphorePermit,
    deadline: tokio::time::Instant,
    signal: &CancellationToken,
    work: F,
) -> Result<T, &'static str>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    });
    tokio::select! {
        biased;
        () = signal.cancelled() => Err("cancelled"),
        res = tokio::time::timeout_at(deadline, task) => {
            match res {
                Ok(Ok(value)) => Ok(value),
                Ok(Err(_)) => Err("worker_failed"),
                Err(_) => Err("timeout"),
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
#[async_trait]
impl WordPaginatorPort for LibreOfficePdfPaginator {
    fn fingerprint_tag(&self) -> String {
        if !self.config.enabled {
            return "paginator:libreoffice-pdf:v3:disabled".to_owned();
        }
        let version = self.resolve_soffice_version_tag();
        let env_tag = layout_environment_tag(self.config.font_dirs_override.as_deref());
        let filter_tag = &crate::utils::sha256_hex(LIBREOFFICE_PDF_EXPORT_FILTER.as_bytes())[..8];
        format!(
            "paginator:libreoffice-pdf:v3:engine={version}:env={env_tag}:filter={filter_tag}:timeout={}s:maxpdf={}:bracket={}",
            self.config.timeout.as_secs(),
            self.config.max_pdf_bytes,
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

        // Single end-to-end deadline covering permit acquisition, staging, subprocess conversion,
        // AND PDF read/extraction while remaining cancellation-aware throughout (D08).
        let deadline = tokio::time::Instant::now() + self.config.timeout;

        let permit = match acquire_permit_bounded(&self.semaphore, deadline, &signal).await {
            Ok(permit) => permit,
            Err("cancelled") => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some("pagination cancelled".to_owned()),
                    true,
                );
            }
            Err("timeout") => return timeout_unavailable(path, self.config.timeout),
            Err(_) => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some("paginator concurrency semaphore closed".to_owned()),
                    true,
                );
            }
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

        if signal.is_cancelled() {
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutFailed,
                Some("pagination cancelled".to_owned()),
                true,
            );
        }
        if tokio::time::Instant::now() >= deadline {
            return timeout_unavailable(path, self.config.timeout);
        }

        let user_install = format!("-env:UserInstallation={}", file_url(&profile_dir));
        let pdf_filter = LIBREOFFICE_PDF_EXPORT_FILTER;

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
                let _ = child.wait().await;
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some("pagination cancelled".to_owned()),
                    true,
                );
            }
            exceeded = watch_output_budget(&out_dir, self.config.max_pdf_bytes) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some(format!(
                        "generated PDF output ({exceeded}B) exceeded safety limit ({}B) during conversion",
                        self.config.max_pdf_bytes
                    )),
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
                        let _ = child.wait().await;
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
        if pdf_len > self.config.max_pdf_bytes {
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutFailed,
                Some(format!(
                    "generated PDF size ({pdf_len}B) exceeds safety limit ({}B)",
                    self.config.max_pdf_bytes
                )),
                true,
            );
        }

        if signal.is_cancelled() {
            return WordPaginationResult::unavailable(
                WordPageUnavailableReason::LayoutFailed,
                Some("pagination cancelled".to_owned()),
                true,
            );
        }
        if tokio::time::Instant::now() >= deadline {
            return timeout_unavailable(path, self.config.timeout);
        }

        // Enforce remaining total single-document deadline over PDF read + PDFium/liteparse
        // extraction while holding `permit` and `tmp` inside the blocking closure until actual
        // worker completion (D08).
        let page_texts = match run_blocking_with_held_permit(permit, deadline, &signal, move || {
            let _keep_tmp = tmp;
            let pdf_bytes = std::fs::read(&pdf_path)
                .map_err(|err| format!("read generated PDF: {err}"))?;
            extract_pdf_page_texts(&pdf_bytes)
        })
        .await
        {
            Ok(Ok(pages)) => pages,
            Ok(Err(detail)) => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some(detail),
                    true,
                );
            }
            Err("cancelled") => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some("pagination cancelled".to_owned()),
                    true,
                );
            }
            Err("timeout") => return timeout_unavailable(path, self.config.timeout),
            Err(detail) => {
                return WordPaginationResult::unavailable(
                    WordPageUnavailableReason::LayoutFailed,
                    Some(format!("PDF extraction worker failed: {detail}")),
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
    let mut list_marker_locations: HashMap<u32, LocalPageLocation> = HashMap::new();
    let mut media_locations: HashMap<String, LocalPageLocation> = HashMap::new();
    let mut unit_cursors: Vec<UnitCursorSpan> = vec![UnitCursorSpan::default(); block_texts.len()];
    let mut last_verified_cursor: PageCursor = (1, 0);
    let mut last_heading_cursor: PageCursor = (1, 0);
    let mut unique_hits = 0usize;
    let mut inversions = 0usize;

    // --- Pass 1: Align blocks with strong standalone structural identity (D01) ---
    for (unit_idx, unit) in block_texts.iter().enumerate() {
        if unit.flow.is_floating() {
            block_locations.insert(
                unit.block_id,
                LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::FloatingUnlocated,
                },
            );
            continue;
        }
        if unit.norm_text.is_empty() || !has_strong_standalone_identity(&unit.norm_text) {
            block_locations.insert(
                unit.block_id,
                LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::LocalAlignmentFailed,
                },
            );
            continue;
        }

        let min_cursor = unit.flow.is_main_flow().then_some(last_verified_cursor);
        let alignment = align_unit_subspans(&unit.raw_text, &norm_pages, min_cursor);

        // Track structural anchor progression ONLY on primary reading flow (not footnotes/endnotes).
        // Advance `last_verified_cursor` whenever ANY verified sub-span lands in this unit — even if
        // the paragraph prefix failed alignment and `para_start_anchor` is `None` (D01).
        if unit.flow.is_main_flow() {
            if let Some((first_p, first_off)) = alignment.first_verified_anchor {
                unique_hits += 1;
                if unit.is_heading {
                    if (first_p, first_off) < last_heading_cursor {
                        return WordPaginationResult::unavailable(
                            WordPageUnavailableReason::DocumentGuardRejected,
                            Some(format!(
                                "heading anchor order inversion (heading landed on p.{first_p} after p.{})",
                                last_heading_cursor.0
                            )),
                            false,
                        );
                    }
                    last_heading_cursor = (first_p, first_off);
                }
                if let Some(end_cursor) = alignment.last_end_cursor
                    && end_cursor >= last_verified_cursor
                {
                    last_verified_cursor = end_cursor;
                }
            } else if let Some((inv_p, _inv_off)) = alignment.backward_unique_anchor {
                unique_hits += 1;
                inversions += 1;
                if unit.is_heading && inv_p < last_heading_cursor.0 {
                    return WordPaginationResult::unavailable(
                        WordPageUnavailableReason::DocumentGuardRejected,
                        Some(format!(
                            "heading anchor page inversion (heading landed on p.{inv_p} after p.{})",
                            last_heading_cursor.0
                        )),
                        false,
                    );
                }
            }
        }

        unit_cursors[unit_idx] = UnitCursorSpan {
            first: alignment.first_verified_anchor,
            last: alignment.last_end_cursor,
        };

        // Independently verify paragraph list marker right before the verified paragraph-start
        // body anchor (`para_start_anchor`, NEVER a mid-paragraph partial sub-span — D01).
        if let Some(ref marker) = unit.list_marker {
            let marker_loc = verify_list_marker_at_anchor(
                marker,
                alignment.para_start_anchor,
                &norm_pages,
            );
            list_marker_locations.insert(unit.block_id, marker_loc);
        }

        if !alignment.subspans.is_empty() {
            block_subspans.insert(unit.block_id, alignment.subspans);
        }
        block_locations.insert(unit.block_id, alignment.summary);
    }

    // Systematic order inversion check across ≥2 uniquely matched main-flow anchors (D01).
    if unique_hits >= 2 && inversions * 5 > unique_hits {
        return WordPaginationResult::unavailable(
            WordPageUnavailableReason::DocumentGuardRejected,
            Some(format!(
                "systematic pagination order inversion ({inversions}/{unique_hits} anchors inverted)"
            )),
            false,
        );
    }

    // --- Pass 2: Neighbor-bracket verification for short linear main-flow blocks (D01) ---
    // Short text / single CJK chars lack standalone structural identity and may only receive a
    // verified page when uniquely bounded inside the exact same-page byte window strictly between
    // the immediately adjacent verified linear prose blocks.
    for (unit_idx, unit) in block_texts.iter().enumerate() {
        if !unit.flow.is_linear_main_prose()
            || unit.norm_text.is_empty()
            || has_strong_standalone_identity(&unit.norm_text)
        {
            continue;
        }
        let Some(prev_idx) = unit_idx.checked_sub(1) else {
            continue;
        };
        let next_idx = unit_idx + 1;
        let (Some(prev_unit), Some(next_unit)) =
            (block_texts.get(prev_idx), block_texts.get(next_idx))
        else {
            continue;
        };
        if !prev_unit.flow.is_linear_main_prose() || !next_unit.flow.is_linear_main_prose() {
            continue;
        }
        let (Some((prev_p, prev_end)), Some((next_p, next_start))) =
            (unit_cursors[prev_idx].last, unit_cursors[next_idx].first)
        else {
            continue;
        };
        if prev_p != next_p || prev_end > next_start {
            continue;
        }
        let Some(page_text) = prev_p
            .checked_sub(1)
            .and_then(|idx| norm_pages.get(idx as usize))
        else {
            continue;
        };
        if let Some(match_start) =
            find_unique_bounded_in_window(page_text, prev_end, next_start, &unit.norm_text)
        {
            let loc = LocalPageLocation::VerifiedSpan {
                pages: vec![prev_p],
                method: WordPageLocatorMethod::DirectLayout,
            };
            block_locations.insert(unit.block_id, loc.clone());
            block_subspans.insert(
                unit.block_id,
                vec![AlignedSubSpan {
                    raw_range: 0..unit.raw_text.len(),
                    location: loc,
                }],
            );
            if let Some(ref marker) = unit.list_marker {
                let marker_loc = verify_list_marker_at_anchor(
                    marker,
                    Some((prev_p, match_start)),
                    &norm_pages,
                );
                list_marker_locations.insert(unit.block_id, marker_loc);
            }
        }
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
        list_marker_locations,
        media_locations,
        warnings: Vec::new(),
        transient_degraded: false,
    }
}

/// Independently verify that `list_marker` actually appears in the normalized PDF page text
/// immediately preceding the paragraph's verified body text anchor (D01).
fn verify_list_marker_at_anchor(
    marker: &str,
    first_anchor: Option<(u32, usize)>,
    norm_pages: &[String],
) -> LocalPageLocation {
    let norm_marker = normalize_for_align(marker);
    let Some((page_1based, body_off)) = first_anchor else {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    };
    if norm_marker.is_empty() {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    }
    let Some(page_text) = page_1based
        .checked_sub(1)
        .and_then(|idx| norm_pages.get(idx as usize))
    else {
        return LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
    };
    let prefix = page_text[..body_off.min(page_text.len())].trim_end();
    if let Some(before_marker) = prefix.strip_suffix(norm_marker.as_str()) {
        let left_boundary_ok = before_marker.is_empty()
            || before_marker
                .chars()
                .next_back()
                .is_some_and(|ch| !ch.is_alphanumeric());
        if left_boundary_ok {
            return LocalPageLocation::VerifiedSpan {
                pages: vec![page_1based],
                method: WordPageLocatorMethod::DirectLayout,
            };
        }
    }
    LocalPageLocation::Unavailable {
        reason: WordPageUnavailableReason::LocalAlignmentFailed,
    }
}

struct BlockAlignmentUnit {
    block_id: u32,
    raw_text: String,
    norm_text: String,
    list_marker: Option<String>,
    flow: BlockFlowKind,
    is_heading: bool,
    inline_media: Vec<WordMediaAnchor>,
    formula_occ_ids: Vec<String>,
}

fn collect_block_alignment_units(doc: &WordDocument) -> Vec<BlockAlignmentUnit> {
    // D27: Consume the single canonical block-ID traversal shared with `word/mod.rs`.
    super::traversal::collect_canonical_leaves(doc)
        .into_iter()
        .map(|leaf| match leaf.kind {
            super::traversal::CanonicalLeafKind::Paragraph(p) => {
                let flow = if leaf.is_floating {
                    BlockFlowKind::Floating
                } else if !leaf.is_main_flow {
                    BlockFlowKind::Secondary
                } else if p.in_subcontainer {
                    BlockFlowKind::MainSubcontainer
                } else {
                    BlockFlowKind::MainProse
                };
                BlockAlignmentUnit {
                    block_id: leaf.block_id,
                    raw_text: p.text.clone(),
                    norm_text: normalize_for_align(&p.text),
                    list_marker: p.list_marker.clone(),
                    flow,
                    is_heading: flow.is_linear_main_prose() && p.heading_level.is_some(),
                    inline_media: p.media.clone(),
                    formula_occ_ids: Vec::new(),
                }
            }
            super::traversal::CanonicalLeafKind::Formula(f) => BlockAlignmentUnit {
                block_id: leaf.block_id,
                raw_text: String::new(),
                norm_text: String::new(),
                list_marker: None,
                flow: if leaf.is_main_flow {
                    BlockFlowKind::MainProse
                } else {
                    BlockFlowKind::Secondary
                },
                is_heading: false,
                inline_media: Vec::new(),
                formula_occ_ids: vec![f.occurrence_id.clone()],
            },
        })
        .collect()
}

struct UnitAlignmentOutcome {
    summary: LocalPageLocation,
    subspans: Vec<AlignedSubSpan>,
    /// Start `(page_1based, page_byte_offset)` ONLY when character 0 of the paragraph aligned
    /// directly without a leading gap (used exclusively for list-marker verification — D01).
    para_start_anchor: Option<(u32, usize)>,
    /// Start `(page_1based, page_byte_offset)` of the earliest accepted direct match anywhere in
    /// this unit (including partial alignments where the paragraph prefix failed — D01).
    first_verified_anchor: Option<(u32, usize)>,
    /// End `(page_1based, page_byte_offset_end)` of the latest accepted direct match in this unit.
    last_end_cursor: Option<(u32, usize)>,
    /// Set when a globally unique occurrence was rejected locally because it preceded `min_cursor` (D01).
    backward_unique_anchor: Option<(u32, usize)>,
}

/// Whether `norm_text` carries sufficient character-level structural identity to align standalone
/// without adjacent same-page neighbor anchors (D01).
fn has_strong_standalone_identity(norm_text: &str) -> bool {
    let mut non_ws_chars = 0usize;
    let mut cjk_chars = 0usize;
    for ch in norm_text.chars() {
        if !ch.is_whitespace() {
            non_ws_chars += 1;
            if is_cjk_char(ch) {
                cjk_chars += 1;
            }
        }
    }
    if non_ws_chars >= MIN_STANDALONE_ALIGN_CHARS {
        return true;
    }
    if cjk_chars >= MIN_STANDALONE_CJK_ALIGN_CHARS {
        return true;
    }
    let token_count = norm_text.split_whitespace().count();
    token_count >= 2 && non_ws_chars >= 5
}

/// Align one paragraph's raw text against normalized physical page texts with reversible
/// UTF-8 byte mapping, intra-page offset tracking, and strict local monotonicity (D01 & D02).
///
/// Strict guarantees:
/// 1. Full globally unique occurrence (unique page AND unique intra-page offset) at `>= min_cursor`
///    -> single `VerifiedSpan([p])`.
/// 2. Multi-page OR same-page duplicate occurrences -> `Unavailable(LocalAlignmentFailed)`.
/// 3. Candidate occurring strictly BEFORE `min_cursor` (e.g. missing body present only in TOC on p.2)
///    -> rejected locally as `Unavailable(LocalAlignmentFailed)` and reported to Layer 1 inversion guard.
/// 4. Split / partial matches verify contiguous token runs with identical global uniqueness and
///    strict local `(page, byte_offset)` monotonicity; unmatched gaps stay strictly `Unavailable`.
#[allow(clippy::too_many_lines)]
fn align_unit_subspans(
    raw_text: &str,
    norm_pages: &[String],
    min_cursor: Option<(u32, usize)>,
) -> UnitAlignmentOutcome {
    let unavailable_outcome = |backward: Option<(u32, usize)>| {
        let loc = LocalPageLocation::Unavailable {
            reason: WordPageUnavailableReason::LocalAlignmentFailed,
        };
        UnitAlignmentOutcome {
            summary: loc.clone(),
            subspans: vec![AlignedSubSpan {
                raw_range: 0..raw_text.len(),
                location: loc,
            }],
            para_start_anchor: None,
            first_verified_anchor: None,
            last_end_cursor: None,
            backward_unique_anchor: backward,
        }
    };

    let (norm_text, norm_char_bytes, raw_spans) = normalize_with_raw_map(raw_text);
    if !has_strong_standalone_identity(&norm_text) || raw_spans.is_empty() {
        return unavailable_outcome(None);
    }

    let occurrences = find_occurrences(&norm_text, norm_pages);
    if occurrences.len() == 1 {
        let (page, offset) = occurrences[0];
        if let Some(min_c) = min_cursor
            && (page, offset) < min_c
        {
            // Locally reject backward-only occurrence (e.g. body missing on p.9, TOC copy on p.2 — D01)!
            return unavailable_outcome(Some((page, offset)));
        }
        let loc = LocalPageLocation::VerifiedSpan {
            pages: vec![page],
            method: WordPageLocatorMethod::DirectLayout,
        };
        return UnitAlignmentOutcome {
            summary: loc.clone(),
            subspans: vec![AlignedSubSpan {
                raw_range: 0..raw_text.len(),
                location: loc,
            }],
            para_start_anchor: Some((page, offset)),
            first_verified_anchor: Some((page, offset)),
            last_end_cursor: Some((page, offset.saturating_add(norm_text.len()))),
            backward_unique_anchor: None,
        };
    }
    if occurrences.len() > 1 {
        // Repeated identical text (across pages OR multiple times on the same page) without unique
        // structural disambiguation MUST NOT guess a position (v2.2 §4.2 / D01)!
        return unavailable_outcome(None);
    }

    // Full text did not match any single page -> verify contiguous sub-spans greedily on token
    // boundaries so cross-page splits get exact per-page VerifiedSpans AND missing middle text
    // (D01 anti-example) stays strictly Unavailable!
    let norm_chars: Vec<char> = norm_text.chars().collect();
    let tokens = split_align_tokens(&norm_chars);
    if tokens.is_empty() {
        return unavailable_outcome(None);
    }

    let mut subspans: Vec<AlignedSubSpan> = Vec::new();
    let mut verified_page_set: BTreeSet<u32> = BTreeSet::new();
    let mut any_unaligned = false;
    let mut prev_page: Option<u32> = None;
    let mut cur_cursor: Option<(u32, usize)> = min_cursor;
    let mut para_start_anchor: Option<(u32, usize)> = None;
    let mut first_verified_anchor: Option<(u32, usize)> = None;
    let mut last_end_cursor: Option<(u32, usize)> = None;
    let mut backward_unique_anchor: Option<(u32, usize)> = None;
    let mut pending_gap: Option<std::ops::Range<usize>> = None;

    let mut tok_idx = 0usize;
    while tok_idx < tokens.len() {
        let start_char = tokens[tok_idx].0;
        let start_byte = norm_char_bytes[start_char];

        // Binary-search for the longest contiguous token run starting at `tok_idx` that occurs
        // on at least one PDF page at a valid token boundary.
        let mut lo = tok_idx;
        let mut hi = tokens.len();
        let mut best_end_tok: Option<usize> = None;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let end_char = tokens[mid].1;
            let end_byte = norm_char_bytes[end_char];
            let candidate = &norm_text[start_byte..end_byte];
            if page_contains_any_bounded(candidate, norm_pages) {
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
            let occs = find_occurrences(candidate, norm_pages);
            if occs.len() != 1 {
                return None;
            }
            let (p, off) = occs[0];
            // Enforce strict local `(page, byte_offset)` monotonicity against prior anchors (D01).
            if let Some(min_c) = cur_cursor
                && (p, off) < min_c
            {
                if backward_unique_anchor.is_none() && prev_page.is_none() {
                    backward_unique_anchor = Some((p, off));
                }
                return None;
            }
            if let Some(prev) = prev_page
                && p > prev.saturating_add(2)
            {
                return None;
            }
            Some((end_tok, end_char, p, off, candidate.len()))
        });

        if let Some((end_tok, end_char, page, off, cand_len)) = accepted {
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
            if para_start_anchor.is_none() && !any_unaligned && start_char == 0 {
                para_start_anchor = Some((page, off));
            }
            if first_verified_anchor.is_none() {
                first_verified_anchor = Some((page, off));
            }
            let end_c = (page, off.saturating_add(cand_len));
            last_end_cursor = Some(end_c);
            prev_page = Some(page);
            cur_cursor = Some(end_c);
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
        return unavailable_outcome(backward_unique_anchor);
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
    UnitAlignmentOutcome {
        summary: summary_loc,
        subspans,
        para_start_anchor,
        first_verified_anchor,
        last_end_cursor,
        backward_unique_anchor: None,
    }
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

fn is_bounded_match(page: &str, start: usize, end: usize) -> bool {
    let needle = &page[start..end];
    let first_is_alnum = needle.chars().next().is_some_and(char::is_alphanumeric);
    let last_is_alnum = needle.chars().next_back().is_some_and(char::is_alphanumeric);
    let left_ok = !first_is_alnum
        || start == 0
        || !page[..start]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
    let right_ok = !last_is_alnum
        || end == page.len()
        || !page[end..]
            .chars()
            .next()
            .is_some_and(char::is_alphanumeric);
    left_ok && right_ok
}

fn find_unique_bounded_in_window(
    page: &str,
    win_start: usize,
    win_end: usize,
    needle: &str,
) -> Option<usize> {
    if needle.is_empty() || win_start > win_end || win_end > page.len() {
        return None;
    }
    if !page.is_char_boundary(win_start) || !page.is_char_boundary(win_end) {
        return None;
    }
    let slice = &page[win_start..win_end];
    let mut found: Option<usize> = None;
    for (rel_start, _) in slice.match_indices(needle) {
        let abs_start = win_start + rel_start;
        let abs_end = abs_start + needle.len();
        if is_bounded_match(page, abs_start, abs_end) {
            if found.is_some() {
                return None;
            }
            found = Some(abs_start);
        }
    }
    found
}

fn page_contains_any_bounded(needle: &str, norm_pages: &[String]) -> bool {
    if needle.is_empty() {
        return false;
    }
    for page in norm_pages {
        for (start, _) in page.match_indices(needle) {
            if is_bounded_match(page, start, start + needle.len()) {
                return true;
            }
        }
    }
    false
}

/// Find all bounded `(page_1based, page_byte_offset)` occurrences of `needle` across `norm_pages`,
/// preserving duplicate occurrences on the same page so ambiguous repeats are rejected (D01).
fn find_occurrences(needle: &str, norm_pages: &[String]) -> Vec<(u32, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (idx, page) in norm_pages.iter().enumerate() {
        let Ok(p) = u32::try_from(idx + 1) else {
            continue;
        };
        for (start, _) in page.match_indices(needle) {
            if is_bounded_match(page, start, start + needle.len()) {
                out.push((p, start));
                // Once >= 2 global occurrences exist, uniqueness is already falsified; stop scanning early.
                if out.len() >= 2 {
                    return out;
                }
            }
        }
    }
    out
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
    let occs = find_occurrences(probe, norm_pages);
    (occs.len() == 1).then(|| occs[0].0)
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
