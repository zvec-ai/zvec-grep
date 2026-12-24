//! Types used by [`crate::ZvecGrep::context`].

mod projection;

pub use options::ContextOptions;
pub use result::ContextResult;

pub mod stage_trace;

/// Options accepted by [`crate::ZvecGrep::context`].
pub mod options {
    pub use crate::domain::{FileCategory, FileFormat, GlobRule, SymbolType};

    use std::path::PathBuf;

    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct ContextRoute {
        pub mode: ContextRouteMode,
        pub query: String,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ContextRouteMode {
        Fts,
        Vector,
    }

    /// Temporary restrictions on indexed files and entities for one query.
    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(default, deny_unknown_fields)]
    pub struct QueryFilter {
        /// Ripgrep type names, independently of extractor formats.
        pub file_types: Vec<String>,
        pub excluded_file_types: Vec<String>,
        /// Ordered path rules relative to the workspace root.
        pub globs: Vec<GlobRule>,
        /// Included formats matched by the catalog's case-sensitive filename rules;
        /// empty means no inclusion restriction.
        pub included_formats: Vec<FileFormat>,
        /// Excluded filename formats; exclusions take precedence.
        pub excluded_formats: Vec<FileFormat>,
        /// Categories selected through the catalog's filename rules.
        pub categories: Vec<FileCategory>,
        /// Excluded file-name categories; any match takes precedence over included categories.
        pub excluded_categories: Vec<FileCategory>,
        /// Inclusive bounds on the modification time recorded in the index.
        pub modified_after_epoch_ms: Option<u64>,
        pub modified_before_epoch_ms: Option<u64>,
        pub symbol_types: Vec<SymbolType>,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    #[allow(clippy::struct_excessive_bools)]
    pub struct ContextOptions {
        pub query: Option<String>,
        pub queries: Vec<String>,
        pub rg: bool,
        pub rg_options: RgOptions,
        pub rg_paths: Vec<PathBuf>,
        pub routes: Vec<ContextRoute>,
        pub fuse: bool,
        /// Workspace root. `None` uses the process working directory.
        pub root: Option<PathBuf>,
        pub limit: Option<usize>,
        pub auto_update: bool,
        /// Explicit refresh policy; absent preserves the legacy auto-update behavior.
        #[serde(default)]
        pub refresh: Option<RefreshPolicy>,
        /// True when the caller explicitly passed `auto_update` (distinguishes omitted default
        /// `auto_update: true` from an explicit opt-in conflicting with pure-FTS offline mode, T25).
        #[serde(default)]
        pub auto_update_explicit: bool,
        /// Compare the workspace with the queried index and report drift in the result.
        /// In-process only. Resident callers track indexing status separately.
        #[serde(skip)]
        pub inspect_index_status: bool,
        pub trace: bool,
        pub prefer_symbol: bool,
        /// Temporary filter over indexed files; does not alter workspace selection.
        #[serde(default)]
        pub filter: QueryFilter,
        /// Filesystem glob options for the independent rg backend only.
        pub globs: Vec<String>,
        pub insensitive_globs: Vec<String>,
        pub file_types: Vec<String>,
        pub excluded_file_types: Vec<String>,
        pub hidden: bool,
        pub no_ignore: bool,
        pub ignore_files: Vec<PathBuf>,
        pub max_depth: Option<usize>,
        pub max_file_size_bytes: Option<u64>,
        pub follow: bool,
        /// Index-only override for refreshes; query-vector inference uses its own defaults.
        pub embedding_concurrency: Option<usize>,
        /// Maximum time to wait for workspace admission, in milliseconds (default: 30 seconds).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub lock_timeout_ms: Option<u64>,
        /// Allows remote embedding for text/code in this operation without persisting a grant.
        /// Never authorizes `document_media` (embedded images or rendered formulas).
        #[serde(default)]
        pub allow_remote: bool,
        /// Explicitly allows uploading embedded document images and rendered formula PNGs
        /// (`document_media`) for this operation without persisting a workspace grant.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub allow_remote_media: bool,
        /// Exact destinations approved by interactive consent for this operation.
        /// Separate from the explicit blanket `allow_remote` option.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub authorized_remote: Vec<crate::authorization::IndexAuthorization>,
        #[serde(default)]
        pub api_key: Option<String>,
        #[serde(default)]
        pub endpoint: Option<String>,
        /// Model disclosed by an interactive caller; reject a changed index model.
        #[serde(default)]
        pub authorization_model: Option<String>,
        #[serde(default)]
        pub device: Option<crate::api::index::options::Device>,
        #[serde(default)]
        pub model_cache: Option<PathBuf>,
        /// Runtime-only progress for synchronous refreshes.
        #[serde(skip)]
        pub on_progress: Option<crate::api::index::progress::IndexProgressReporter>,
        /// Runtime-only cooperative cancellation for this request.
        #[serde(skip)]
        pub signal: Option<tokio_util::sync::CancellationToken>,
    }

    impl ContextOptions {
        /// Returns `true` when this search request runs strictly in pure-FTS mode
        /// (no `--rg`, no positional/hybrid query, and all explicit routes are FTS).
        #[must_use]
        pub fn is_pure_fts(&self) -> bool {
            !self.rg
                && self.query.is_none()
                && self.queries.is_empty()
                && !self.routes.is_empty()
                && self
                    .routes
                    .iter()
                    .all(|route| route.mode == ContextRouteMode::Fts)
        }

        /// Resolve effective refresh policy while enforcing pure-FTS offline mode (v2.2 §7.3 / T25).
        ///
        /// Pure FTS queries (no vector route) ALWAYS run strictly offline across direct, server,
        /// and MCP modes (regardless of local/remote workspace or `allow_remote`):
        /// - Omitted refresh/auto-update defaults to `RefreshPolicy::Off` with zero refresh,
        ///   model initialization, or remote calls.
        /// - Explicit `RefreshPolicy::Wait`, `RefreshPolicy::Background`, or explicit
        ///   `auto_update: true` returns `INVALID_ARGUMENT`.
        ///
        /// # Errors
        /// Returns `INVALID_ARGUMENT` when a pure FTS query explicitly requests refresh or auto-update.
        pub fn effective_refresh_policy(
            &self,
            uses_vectors: bool,
            default_auto_policy: RefreshPolicy,
        ) -> crate::EngineResult<RefreshPolicy> {
            if !uses_vectors {
                let explicit_refresh = matches!(
                    self.refresh,
                    Some(RefreshPolicy::Wait | RefreshPolicy::Background)
                ) || (self.auto_update_explicit && self.auto_update);
                if explicit_refresh {
                    return Err(crate::EngineError::invalid_argument(
                        "pure FTS queries run offline and conflict with explicit refresh/auto-update; omit refresh/auto-update or include a vector route",
                    ));
                }
                return Ok(RefreshPolicy::Off);
            }
            Ok(self.refresh.unwrap_or(if self.auto_update {
                default_auto_policy
            } else {
                RefreshPolicy::Off
            }))
        }

        pub(crate) fn validate_file_selection(&self) -> crate::EngineResult<()> {
            if self.rg {
                if self.filter != QueryFilter::default() {
                    return Err(crate::EngineError::invalid_argument(
                        "indexed file filters cannot be combined with rg; use rg glob and type options",
                    ));
                }
            } else if !self.globs.is_empty()
                || !self.insensitive_globs.is_empty()
                || !self.file_types.is_empty()
                || !self.excluded_file_types.is_empty()
                || self.hidden
                || self.no_ignore
                || self.follow
                || !self.ignore_files.is_empty()
                || self.max_depth.is_some()
                || self.max_file_size_bytes.is_some()
                || !self.rg_paths.is_empty()
                || self.rg_options != RgOptions::default()
            {
                return Err(crate::EngineError::invalid_argument(
                    "rg filesystem options require rg mode; use filter for indexed queries and index to change scanning settings",
                ));
            }
            Ok(())
        }
    }

    impl Default for ContextOptions {
        fn default() -> Self {
            Self {
                query: None,
                queries: Vec::new(),
                rg: false,
                rg_options: RgOptions::default(),
                rg_paths: Vec::new(),
                routes: Vec::new(),
                fuse: false,
                root: None,
                limit: None,
                auto_update: true,
                auto_update_explicit: false,
                refresh: None,
                inspect_index_status: false,
                trace: false,
                prefer_symbol: false,
                filter: QueryFilter::default(),
                globs: Vec::new(),
                insensitive_globs: Vec::new(),
                file_types: Vec::new(),
                excluded_file_types: Vec::new(),
                hidden: false,
                no_ignore: false,
                ignore_files: Vec::new(),
                max_depth: None,
                max_file_size_bytes: None,
                follow: false,
                embedding_concurrency: None,
                lock_timeout_ms: None,
                allow_remote: false,
                allow_remote_media: false,
                authorized_remote: Vec::new(),
                api_key: None,
                endpoint: None,
                authorization_model: None,
                device: None,
                model_cache: None,
                on_progress: None,
                signal: None,
            }
        }
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum RefreshPolicy {
        Background,
        /// Direct queries check disk freshness. Resident queries wait for indexing
        /// of delivered watcher events; later OS notifications need another refresh.
        Wait,
        Off,
    }

    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(default)]
    #[allow(clippy::struct_excessive_bools)]
    pub struct RgOptions {
        pub extra_args: Vec<String>,
        pub pattern_files: Vec<PathBuf>,
        /// Inclusive bounds on the file modification time read during direct search.
        pub modified_after_epoch_ms: Option<u64>,
        pub modified_before_epoch_ms: Option<u64>,
        pub fixed_strings: bool,
        pub ignore_case: bool,
        pub word_regexp: bool,
        pub before_context: usize,
        pub after_context: usize,
        pub smart_case: bool,
        pub line_regexp: bool,
        pub invert_match: bool,
        pub multiline: bool,
        pub multiline_dotall: bool,
        pub crlf: bool,
        pub text: bool,
        pub no_unicode: bool,
        pub stop_on_nonmatch: bool,
        pub max_count: Option<usize>,
        pub threads: Option<usize>,
        pub regex_size_limit: Option<usize>,
        pub dfa_size_limit: Option<usize>,
        pub no_ignore_dot: bool,
        pub no_ignore_files: bool,
        pub no_ignore_global: bool,
        pub no_ignore_parent: bool,
        pub no_ignore_vcs: bool,
        pub one_file_system: bool,
        pub glob_case_insensitive: bool,
        /// CLI glob rules retain their order across -g and --iglob.
        pub glob_rules: Vec<RgGlob>,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct RgGlob {
        pub pattern: String,
        pub case_insensitive: bool,
    }

    #[cfg(test)]
    mod selection_tests {
        use super::*;

        #[test]
        fn query_modes_reject_each_others_selection_contract() {
            let indexed = ContextOptions {
                hidden: true,
                ..Default::default()
            };
            assert!(indexed.validate_file_selection().is_err());
            let rg = ContextOptions {
                rg: true,
                filter: QueryFilter {
                    globs: vec!["*.rs".into()],
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(rg.validate_file_selection().is_err());
            let indexed = ContextOptions {
                filter: rg.filter,
                ..Default::default()
            };
            assert!(indexed.validate_file_selection().is_ok());

            let rg_time_filter = RgOptions {
                modified_after_epoch_ms: Some(0),
                ..Default::default()
            };
            let indexed = ContextOptions {
                rg_options: rg_time_filter.clone(),
                ..Default::default()
            };
            assert!(indexed.validate_file_selection().is_err());
            let rg = ContextOptions {
                rg: true,
                rg_options: rg_time_filter,
                ..Default::default()
            };
            assert!(rg.validate_file_selection().is_ok());
        }

        #[test]
        fn query_filter_accepts_partial_fields_and_rejects_nested_or_scan_fields() {
            let filter: QueryFilter = serde_json::from_str(
                r#"{"included_formats":["rust"],"modified_after_epoch_ms":0}"#,
            )
            .expect("partial query filter");
            assert_eq!(filter.included_formats, vec![FileFormat::Rust]);
            assert_eq!(filter.modified_after_epoch_ms, Some(0));
            assert!(filter.globs.is_empty());
            for value in [r#"{"files":{}}"#, r#"{"hidden":true}"#] {
                assert!(serde_json::from_str::<QueryFilter>(value).is_err());
            }
        }
    }
}

/// Values returned by [`crate::ZvecGrep::context`].
pub mod result {
    pub use crate::domain::{
        CodeMetadata, EntityMetadata, LocalPageLocation, MarkdownMetadata, MediaLocation,
        MediaRenderStatus, PageLocateAggregate, WordAttachedMedia, WordDocumentPaginationStatus,
        WordFieldOrigin, WordLocationPart, WordMediaKind, WordMetadata, WordPageCompleteness,
        WordPageLocatorMethod, WordPageUnavailableReason, WordUnitKind,
    };

    use std::path::PathBuf;

    use serde::{Deserialize, Serialize};

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum MatchedBy {
        Fts,
        Vector,
        #[serde(rename = "fts+vector")]
        FtsAndVector,
        Lexical,
    }

    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    pub struct SearchHitTrace {
        pub recall: Vec<SearchRecallTrace>,
        pub fusion: SearchFusionTrace,
        /// Rule scores are not calibrated relevance probabilities.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub ranking: Option<SearchRankingTrace>,
        pub final_selection: SearchFinalTrace,
    }

    /// Explains rule scoring and the state when an entity was selected.
    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    pub struct SearchRankingTrace {
        pub policy: String,
        pub query_features: Vec<String>,
        pub normalized_base: f64,
        pub symbol_match: String,
        pub symbol_bonus: f64,
        pub definition_bonus: f64,
        #[serde(default)]
        pub path_bonus: f64,
        #[serde(default)]
        pub file_support_bonus: f64,
        #[serde(default)]
        pub file_support_count: u32,
        pub path_roles: Vec<String>,
        pub path_overrides: Vec<String>,
        pub path_factor: f64,
        pub static_score: f64,
        /// Strongest covered child's static score, when it raises the enclosing result's score.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub nested_score: Option<f64>,
        pub file_count_at_selection: u32,
        pub diversity_factor: f64,
        pub score: f64,
        pub rank: usize,
    }

    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    pub struct SearchRecallTrace {
        pub path: super::options::ContextRouteMode,
        pub route_id: String,
        pub query: String,
        pub found: bool,
        pub rank: Option<usize>,
        pub score: Option<f64>,
        pub forced: bool,
        pub reason: Option<String>,
    }

    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    pub struct SearchFusionTrace {
        pub rank: usize,
        pub score: f64,
        pub forced: bool,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct SearchFinalTrace {
        pub returned_by_limit: bool,
        pub cutoff_rank: usize,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct TimingEntry {
        pub name: String,
        pub duration_micros: u64,
        pub count: Option<u64>,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct StructureEnrichmentDiagnostics {
        pub source: StructureEnrichmentSource,
        pub file_limit: usize,
        pub matched_files: usize,
        pub parsed_files: usize,
        pub enriched_files: usize,
        pub enriched_items: usize,
        pub skipped_files: usize,
        pub truncated: bool,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum StructureEnrichmentSource {
        StructuralExtraction,
    }

    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    pub struct ContextResult {
        pub query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub freshness: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub background_refresh: Option<String>,
        /// Observed indexing activity for CLI status, independent of file-change freshness.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub indexing: Option<ContextIndexingStatus>,
        pub root: PathBuf,
        pub source: ContextSource,
        pub coverage: ContextCoverage,
        pub workspace_index: Option<ContextWorkspaceIndex>,
        pub items: Vec<ContextItem>,
        pub group_results: Vec<ContextGroupResult>,
        /// Opt-in stage observations for the caller, separate from displayed results.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub stage_traces: Vec<super::stage_trace::StageTrace>,
        pub diagnostics: ContextDiagnostics,
    }

    impl ContextResult {
        /// Returns whether any retrieved item is marked as possibly stale.
        #[must_use]
        pub fn has_stale_items(&self) -> bool {
            self.items
                .iter()
                .any(|item| item.status == ContextItemStatus::PossiblyStale)
        }
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct ContextIndexingStatus {
        pub state: String,
        pub completed: Option<usize>,
        pub total: Option<usize>,
    }

    impl ContextIndexingStatus {
        /// Returns a status only when an inspection found unfinished or changed files.
        #[must_use]
        pub fn from_stats(stats: &crate::api::info::result::IndexStats) -> Option<Self> {
            Self::from_inspection(stats, false)
        }

        pub(crate) fn from_inspection(
            stats: &crate::api::info::result::IndexStats,
            writer_active: bool,
        ) -> Option<Self> {
            (writer_active
                || stats.files_added > 0
                || stats.files_modified > 0
                || stats.files_deleted > 0
                || stats.files_pending > 0
                || stats.files_failed > 0)
                .then(|| Self {
                    state: if writer_active { "running" } else { "idle" }.to_owned(),
                    completed: Some(stats.files_unchanged),
                    total: Some(stats.files_scanned),
                })
        }
    }

    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    pub struct ContextGroupResult {
        pub id: String,
        pub query: String,
        pub role: ContextQueryGroupRole,
        pub items: Vec<ContextItem>,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ContextSource {
        Index,
        Rg,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ContextCoverage {
        RankedSample,
        RgExhaustive,
        RgTruncated,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct ContextWorkspaceIndex {
        pub root: PathBuf,
        pub path: PathBuf,
        /// In-process evidence from the workspace that served this read.
        #[serde(skip)]
        pub scan: Option<std::sync::Arc<crate::api::index::options::ScanRules>>,
    }

    pub use crate::domain::PdfRect;

    /// A source content block with raw top-left page coordinates (points).
    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    pub struct PdfBox {
        pub page: u32,
        pub block: u32,
        pub page_width: f32,
        pub page_height: f32,
        pub bbox: PdfRect,
    }

    /// Content-relative UTF-8 byte interval mapped to its page provenance (S07 / T17).
    ///
    /// Populated only for paged document formats (Word, PDF) so CLI and MCP presentation layers
    /// can project exact `preview_pages` from the final visible preview text after truncation.
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct ContextPageSpan {
        pub start_byte: usize,
        pub end_byte: usize,
        pub location: LocalPageLocation,
    }

    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    pub struct ContextItem {
        pub kind: ContextItemKind,
        /// One-based position in the final result order.
        pub rank: usize,
        pub absolute_path: PathBuf,
        pub relative_path: PathBuf,
        pub range: ContentRange,
        /// Exact matched evidence within the source; does not limit returned content.
        pub excerpt_range: Option<ContentRange>,
        /// Exact source coordinates of `content`, independent of the entity and matched ranges.
        pub content_range: ContentRange,
        /// Individual lexical matches in decoded source coordinates, independent of context lines.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub match_ranges: Vec<ContentRange>,
        /// Visible lexical context windows within `content`; gaps can be omitted
        /// without changing the source coordinates. Empty means all content.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub content_windows: Vec<ContentRange>,
        /// Entity block geometry for detailed PDF presentation.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub pdf_boxes: Vec<PdfBox>,
        /// Content-relative UTF-8 byte spans to page provenance for paged documents (Word/PDF),
        /// enabling exact `preview_pages` projection after CLI/MCP preview truncation (S07 / T17).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub source_page_spans: Vec<ContextPageSpan>,
        /// Resolved media attachments associated with this item (e.g. Word figures & display formulas).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub media: Vec<ContextMediaItem>,
        /// Per-route structured retrieval evidence preserving verified vs coarse page provenance.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub retrieval_evidence: Vec<ContextRetrievalEvidence>,
        /// True when any retrieved fragment had its embedding input truncated by the model.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub embedding_truncated: bool,
        /// Complete stored entity for indexed hits; context window for lexical matches.
        pub content: String,
        /// Optional structural context supplied with the retrieved source.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub outline: Option<String>,
        pub content_role: Option<ContextContentRole>,
        pub status: ContextItemStatus,
        /// Indexed code hits carry their rule-ranking score. Other indexed hits carry their
        /// raw reciprocal rank fusion (RRF) score. Use `rank` to order mixed results.
        pub score: Option<f64>,
        pub matched_by: MatchedBy,
        pub metadata: Option<EntityMetadata>,
        pub entity_id: Option<String>,
        pub container: Option<ContextContainer>,
        pub trace: Option<SearchHitTrace>,
        pub query_groups: Vec<ContextQueryGroupMatch>,
        pub selection_reason: Option<ContextSelectionReason>,
        pub coverage_group: Option<String>,
    }

    /// Media item attached to a [`ContextItem`] (decoupled from blob bytes; carries handle for on-demand reads).
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct ContextMediaItem {
        pub occurrence_id: String,
        pub kind: WordMediaKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub handle: Option<String>,
        /// Canonical root of the workspace that owns and signed this media handle (S05).
        /// Essential when a cross-workspace search (`--rg` from a parent directory) merges items
        /// from multiple independent workspaces so media reads and exports route to the owning root.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace_root: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub blob_sha256: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub mime: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub height: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub byte_size: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub alt_text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caption: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub formula_linear: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub formula_label: Option<String>,
        pub location: MediaLocation,
        pub render_status: MediaRenderStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub projection_status: Option<crate::domain::MediaProjectionStatus>,
    }

    /// Per-route structured retrieval evidence attached to a [`ContextItem`] (v2.2 §7.1).
    ///
    /// Preserves pre-fuse query-group identity, route identity, field origin, and lossless
    /// separation between verbatim verified `matched_pages` and coarse/semantic `evidence_pages`.
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct ContextRetrievalEvidence {
        pub original_query_group_id: String,
        pub route_id: String,
        pub route_mode: super::options::ContextRouteMode,
        pub query: String,
        pub fragment_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub occurrence_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub field_origin: Option<WordFieldOrigin>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub match_ranges: Vec<ContentRange>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub matched_pages: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub evidence_pages: Vec<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub completeness: Option<WordPageCompleteness>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub unavailable_reasons: Vec<WordPageUnavailableReason>,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ContextContentRole {
        Source,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct ContextContainer {
        /// Present when the container is associated with a stored entity.
        pub entity_id: Option<String>,
        pub range: ContentRange,
        pub metadata: Option<EntityMetadata>,
    }

    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    pub struct ContextQueryGroupMatch {
        pub id: String,
        pub query: String,
        pub role: ContextQueryGroupRole,
        pub rank: usize,
        pub matched_by: MatchedBy,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ContextQueryGroupRole {
        Primary,
        Supplemental,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ContextSelectionReason {
        Coverage,
        GlobalFill,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ContextItemKind {
        IndexedEntity,
        LexicalMatch,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ContextItemStatus {
        Fresh,
        PossiblyStale,
    }

    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
    pub struct ContextDiagnostics {
        pub empty_reason: Option<EmptyReason>,
        pub index: Option<IndexDiagnostics>,
        pub rg: Option<RgDiagnostics>,
        pub structure: Option<StructureEnrichmentDiagnostics>,
        pub timings: Vec<TimingEntry>,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct IndexDiagnostics {
        pub hits_returned: usize,
        pub query_groups: Vec<IndexQueryGroupDiagnostics>,
        pub routes: Vec<IndexRouteDiagnostics>,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct IndexQueryGroupDiagnostics {
        pub id: String,
        pub query: String,
        pub role: ContextQueryGroupRole,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct IndexRouteDiagnostics {
        pub id: String,
        pub mode: super::options::ContextRouteMode,
        pub query: String,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum EmptyReason {
        NoMatches,
        NoSearchableFiles,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct RgDiagnostics {
        /// Sources searched as raw files because their extraction index is unavailable.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub unindexed_files: Vec<PathBuf>,
        /// Index access failures that caused raw-file fallback, without hiding the cause.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub index_warnings: Vec<String>,
        pub backend: String,
        pub command: PathBuf,
        pub args: Vec<String>,
        pub ignored_directories: Vec<PathBuf>,
        pub missing_paths: Vec<PathBuf>,
        pub searched_paths: Vec<PathBuf>,
        pub limit: Option<usize>,
        pub truncated: bool,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case", tag = "kind")]
    pub enum ContentRange {
        File,
        /// Physical PDF pages. Offsets refer to the transient assembled Markdown,
        /// allowing excerpts to be located within returned text without exposing
        /// generated Markdown line numbers as PDF source coordinates.
        Pdf {
            /// Sorted physical pages of the selection. Merged lexical matches
            /// can skip unmatched pages within the bounding byte offsets.
            pages: Vec<u32>,
            start_byte_offset: usize,
            end_byte_offset: usize,
        },
        /// Physical/logical Word (`.docx`) page provenance with lossless separation between
        /// verified exact pages, coarse evidence pages, and unavailable reasons.
        Word {
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            verified_pages: Vec<u32>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            coarse_evidence_pages: Vec<u32>,
            completeness: WordPageCompleteness,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            unavailable_reasons: Vec<WordPageUnavailableReason>,
            start_byte_offset: usize,
            end_byte_offset: usize,
        },
        /// Half-open UTF-8 byte offsets and columns; endpoint lines are one-based.
        Text {
            start_line: usize,
            end_line: usize,
            start_byte_offset: usize,
            end_byte_offset: usize,
            start_byte_column: usize,
            end_byte_column: usize,
        },
        Byte {
            start_offset: u64,
            end_offset: u64,
        },
    }

    impl ContentRange {
        pub(crate) fn byte_interval(&self) -> Option<(u64, u64)> {
            let (start, end) = match *self {
                Self::Text {
                    start_byte_offset,
                    end_byte_offset,
                    ..
                } => (
                    start_byte_offset.try_into().ok()?,
                    end_byte_offset.try_into().ok()?,
                ),
                Self::Byte {
                    start_offset,
                    end_offset,
                } => (start_offset, end_offset),
                Self::File | Self::Pdf { .. } | Self::Word { .. } => return None,
            };
            (start < end).then_some((start, end))
        }

        /// Tests containment in either direction for ranges from the same file.
        pub(crate) fn is_nested_with(&self, other: &Self) -> bool {
            let (Some((start, end)), Some((other_start, other_end))) =
                (self.byte_interval(), other.byte_interval())
            else {
                return false;
            };
            (start <= other_start && other_end <= end) || (other_start <= start && end <= other_end)
        }

        /// Starting byte in decoded text, assembled PDF text, or binary content.
        #[must_use]
        pub fn start_byte_offset(&self) -> Option<usize> {
            match self {
                Self::Text {
                    start_byte_offset, ..
                }
                | Self::Pdf {
                    start_byte_offset, ..
                }
                | Self::Word {
                    start_byte_offset, ..
                } => Some(*start_byte_offset),
                Self::Byte { start_offset, .. } => usize::try_from(*start_offset).ok(),
                Self::File => None,
            }
        }
        /// Exclusive ending byte in the same coordinate space as the start.
        #[must_use]
        pub fn end_byte_offset(&self) -> Option<usize> {
            match self {
                Self::Text {
                    end_byte_offset, ..
                }
                | Self::Pdf {
                    end_byte_offset, ..
                }
                | Self::Word {
                    end_byte_offset, ..
                } => Some(*end_byte_offset),
                Self::Byte { end_offset, .. } => usize::try_from(*end_offset).ok(),
                Self::File => None,
            }
        }

        /// Returns the one-based starting line when source line coordinates are available.
        #[must_use]
        pub fn start_line(&self) -> Option<usize> {
            match self {
                Self::Text { start_line, .. } => Some(*start_line),
                Self::File | Self::Byte { .. } | Self::Pdf { .. } | Self::Word { .. } => None,
            }
        }

        /// Returns the last covered line of a half-open text range.
        /// Empty ranges retain their source position, including positions at EOF.
        #[must_use]
        pub fn last_line(&self) -> Option<usize> {
            match self {
                Self::Text {
                    end_line,
                    start_byte_offset,
                    end_byte_offset,
                    end_byte_column,
                    ..
                } => Some(end_line.saturating_sub(usize::from(
                    *end_byte_column == 0 && start_byte_offset < end_byte_offset,
                ))),
                Self::File | Self::Byte { .. } | Self::Pdf { .. } | Self::Word { .. } => None,
            }
        }

        /// Returns the number of covered source lines, or one for an empty text position.
        #[must_use]
        pub fn line_count(&self) -> Option<usize> {
            Some(
                self.last_line()?
                    .saturating_sub(self.start_line()?)
                    .saturating_add(1),
            )
        }
    }
}

impl result::ContextItem {
    /// Selected context windows paired with their projected [`result::ContentRange`], UTF-8 byte
    /// span relative to `content`, and borrowed text slice.
    /// Empty `content_windows` yields a single entry backed by `content_range`.
    pub fn visible_content_windows(
        &self,
    ) -> impl Iterator<Item = (&result::ContentRange, std::ops::Range<usize>, &str)> {
        let origin = self.content_range.start_byte_offset().unwrap_or(0);
        let windows = if self.content_windows.is_empty() {
            std::slice::from_ref(&self.content_range)
        } else {
            &self.content_windows
        };
        windows.iter().filter_map(move |window| {
            let start = window
                .start_byte_offset()
                .unwrap_or(origin)
                .checked_sub(origin)?;
            let end = window
                .end_byte_offset()
                .unwrap_or(origin + self.content.len())
                .checked_sub(origin)?;
            Some((window, start..end, self.content.get(start..end)?))
        })
    }

    /// Selected context as UTF-8 ranges relative to `content`, with borrowed text.
    /// Empty `content_windows` selects the complete returned content.
    pub fn visible_content(&self) -> impl Iterator<Item = (std::ops::Range<usize>, &str)> {
        self.visible_content_windows()
            .map(|(_, range, text)| (range, text))
    }

    /// Project the final visible UTF-8 preview slices inside `self.content` to a lossless
    /// [`result::PageLocateAggregate`] using [`Self::source_page_spans`] (S07 / T17).
    ///
    /// Returns `None` when no page provenance spans are attached or when the visible preview
    /// contains no non-whitespace mapped text (`NoTextEvidence`). Proper sub-spans of atomic
    /// multi-page `VerifiedSpan` parts conservatively downgrade to `CoarseEvidenceOnly`.
    #[must_use]
    pub fn locate_preview_pages(
        &self,
        visible_spans: &[std::ops::Range<usize>],
    ) -> Option<result::PageLocateAggregate> {
        if self.source_page_spans.is_empty() || visible_spans.is_empty() {
            return None;
        }
        let mut combined: Option<result::PageLocateAggregate> = None;
        for span in visible_spans {
            if span.start >= span.end {
                continue;
            }
            let Some(slice) = self.content.get(span.clone()) else {
                continue;
            };
            if slice.trim().is_empty() {
                continue;
            }
            for part in &self.source_page_spans {
                if part.start_byte >= span.end || span.start >= part.end_byte {
                    continue;
                }
                let ov_start = span.start.max(part.start_byte);
                let ov_end = span.end.min(part.end_byte);
                if ov_start >= ov_end {
                    continue;
                }
                let Some(overlap_text) = self.content.get(ov_start..ov_end) else {
                    continue;
                };
                if overlap_text.trim().is_empty() {
                    continue;
                }
                let covers_full_part =
                    span.start <= part.start_byte && span.end >= part.end_byte;
                let effective = match &part.location {
                    result::LocalPageLocation::VerifiedSpan { pages, .. }
                        if pages.len() > 1 && !covers_full_part =>
                    {
                        result::LocalPageLocation::CoarseEvidenceOnly {
                            pages: pages.clone(),
                            reason: result::WordPageUnavailableReason::LocalAlignmentFailed,
                        }
                    }
                    other => other.clone(),
                };
                let agg = effective.to_aggregate();
                match combined.as_mut() {
                    Some(existing) => existing.merge(&agg),
                    None => combined = Some(agg),
                }
            }
        }
        combined
    }
}

impl result::ContextPageSpan {
    pub(crate) fn from_entity(entity: &crate::domain::Entity) -> Vec<Self> {
        if let Some(word_map) = entity.word_source_map() {
            return word_map
                .parts
                .iter()
                .filter(|part| part.origin != result::WordFieldOrigin::SyntheticSeparator)
                .map(|part| Self {
                    start_byte: part.range.start,
                    end_byte: part.range.end,
                    location: part.location.clone(),
                })
                .collect();
        }
        if let Some(pdf_map) = entity.source_map() {
            let mut spans: Vec<Self> = Vec::new();
            for part in &pdf_map.parts {
                let page = part.block.page;
                if let Some(last) = spans.last_mut()
                    && last.end_byte == part.range.start
                    && matches!(
                        &last.location,
                        result::LocalPageLocation::VerifiedSpan { pages, .. }
                            if pages.as_slice() == [page]
                    )
                {
                    last.end_byte = part.range.end;
                } else {
                    spans.push(Self {
                        start_byte: part.range.start,
                        end_byte: part.range.end,
                        location: result::LocalPageLocation::VerifiedSpan {
                            pages: vec![page],
                            method: result::WordPageLocatorMethod::DirectLayout,
                        },
                    });
                }
            }
            return spans;
        }
        Vec::new()
    }

    pub(crate) fn from_entity_slice(
        entity: &crate::domain::Entity,
        slice: std::ops::Range<usize>,
    ) -> Vec<Self> {
        if slice.start >= slice.end {
            return Vec::new();
        }
        Self::from_entity(entity)
            .into_iter()
            .filter_map(|part| {
                let start = part.start_byte.max(slice.start);
                let end = part.end_byte.min(slice.end);
                if start >= end {
                    return None;
                }
                let covers_full = slice.start <= part.start_byte && slice.end >= part.end_byte;
                let location = match part.location {
                    result::LocalPageLocation::VerifiedSpan { pages, .. }
                        if pages.len() > 1 && !covers_full =>
                    {
                        result::LocalPageLocation::CoarseEvidenceOnly {
                            pages,
                            reason: result::WordPageUnavailableReason::LocalAlignmentFailed,
                        }
                    }
                    other => other,
                };
                Some(Self {
                    start_byte: start - slice.start,
                    end_byte: end - slice.start,
                    location,
                })
            })
            .collect()
    }
}

impl result::PdfBox {
    pub(crate) fn from_entity(entity: &crate::domain::Entity) -> Vec<Self> {
        entity
            .source_map()
            .map_or_else(Vec::new, |source| Self::from_source(source))
    }

    pub(crate) fn from_source(source: &crate::domain::PdfSourceMap) -> Vec<Self> {
        source
            .blocks_with_boxes()
            .map(|(block, bbox)| Self {
                page: block.page,
                block: block.id,
                page_width: block.page_width,
                page_height: block.page_height,
                bbox,
            })
            .collect()
    }
}

impl result::ContentRange {
    pub(crate) fn from_entity(entity: &crate::domain::Entity) -> Self {
        let mut range: Self = entity.source_range().into();
        if let (
            Self::Pdf {
                start_byte_offset,
                end_byte_offset,
                ..
            },
            Some(map),
        ) = (&mut range, entity.source_map())
        {
            *start_byte_offset = map.markdown_start;
            *end_byte_offset = map.markdown_start + map.text_len;
        }
        if let (
            Self::Word {
                start_byte_offset,
                end_byte_offset,
                ..
            },
            Some(map),
        ) = (&mut range, entity.word_source_map())
        {
            *start_byte_offset = map.document_start;
            *end_byte_offset = map.document_start + map.text_len;
        }
        range
    }
}

impl From<crate::domain::Range> for result::ContentRange {
    fn from(range: crate::domain::Range) -> Self {
        use crate::domain::Range;
        match range {
            Range::Full => Self::File,
            Range::Pdf(location) => Self::Pdf {
                pages: location.page_numbers(),
                start_byte_offset: 0,
                end_byte_offset: 0,
            },
            Range::Word(location) => Self::Word {
                verified_pages: location.pages.verified_pages.clone(),
                coarse_evidence_pages: location.pages.coarse_evidence_pages.clone(),
                completeness: location.pages.completeness,
                unavailable_reasons: location.pages.unavailable_reasons.clone(),
                start_byte_offset: 0,
                end_byte_offset: 0,
            },
            Range::Text(range) => Self::Text {
                start_line: range.start_line(),
                end_line: range.end_line(),
                start_byte_offset: range.start_byte_offset(),
                end_byte_offset: range.end_byte_offset(),
                start_byte_column: range.start_byte_column(),
                end_byte_column: range.end_byte_column(),
            },
            Range::Byte(range) => Self::Byte {
                start_offset: range.start_offset(),
                end_offset: range.end_offset(),
            },
        }
    }
}

impl From<&crate::domain::Range> for result::ContentRange {
    fn from(range: &crate::domain::Range) -> Self {
        range.clone().into()
    }
}

impl From<crate::domain::TextRange> for result::ContentRange {
    fn from(range: crate::domain::TextRange) -> Self {
        crate::domain::Range::Text(range).into()
    }
}

impl From<&crate::domain::TextRange> for result::ContentRange {
    fn from(range: &crate::domain::TextRange) -> Self {
        (*range).into()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::domain::{ByteRange, Range, TextRange};

    use super::result;

    #[test]
    fn nested_source_uses_nonempty_byte_offsets() {
        let text: result::ContentRange = TextRange::from_coordinates(10, 20, 1, 1, 10, 20)
            .expect("source coordinates")
            .into();
        for (start_offset, end_offset, nested) in [
            (5, 25, true),
            (10, 20, true),
            (10, 15, true),
            (15, 20, true),
            (5, 15, false),
            (20, 25, false),
            (15, 15, false),
        ] {
            let bytes = result::ContentRange::Byte {
                start_offset,
                end_offset,
            };
            assert_eq!(text.is_nested_with(&bytes), nested);
            assert_eq!(bytes.is_nested_with(&text), nested);
        }
        assert!(!result::ContentRange::File.is_nested_with(&text));
        let pdf = result::ContentRange::Pdf {
            pages: vec![1],
            start_byte_offset: 10,
            end_byte_offset: 20,
        };
        assert!(!pdf.is_nested_with(&text));
    }

    #[test]
    fn pdf_boxes_preserve_blocks_and_pages_without_duplicate_or_missing_bounds() {
        use crate::domain::{PdfBlock, PdfSourceMap, PdfSourcePart};
        let bbox = crate::domain::PdfRect {
            x: -0.125,
            y: 20.25,
            width: 640.875,
            height: 15.125,
        };
        let parts = [
            (1, 1, Some(bbox)),
            (1, 1, Some(bbox)),
            (1, 2, Some(bbox)),
            (2, 1, Some(bbox)),
            (2, 2, None),
        ]
        .into_iter()
        .enumerate()
        .map(|(offset, (page, id, bbox))| PdfSourcePart {
            range: offset..offset + 1,
            block: PdfBlock {
                page,
                id,
                page_width: 612.0,
                page_height: 792.0,
                bbox,
            },
        })
        .collect();
        let source = PdfSourceMap {
            markdown_start: 100,
            text_len: 5,
            parts,
        };
        let boxes = result::PdfBox::from_source(&source);
        assert_eq!(
            boxes
                .iter()
                .map(|region| (region.page, region.block))
                .collect::<Vec<_>>(),
            vec![(1, 1), (1, 2), (2, 1)]
        );
        assert!(boxes.iter().all(|region| region.bbox == bbox
            && region.page_width.to_bits() == 612.0_f32.to_bits()
            && region.page_height.to_bits() == 792.0_f32.to_bits()));
    }

    #[test]
    fn search_traces_allow_omitted_ranking() {
        let value = json!({
            "recall": [],
            "fusion": {"rank": 1, "score": 0.01, "forced": false},
            "final_selection": {"returned_by_limit": true, "cutoff_rank": 10}
        });
        let trace: result::SearchHitTrace =
            serde_json::from_value(value.clone()).expect("trace without ranking");
        assert!(trace.ranking.is_none());
        assert_eq!(serde_json::to_value(trace).expect("trace"), value);
    }

    #[test]
    fn source_line_bounds_respect_half_open_and_empty_ranges() {
        for (coordinates, expected) in [
            ((6, 13, 2, 3, 0, 0), (2, 2, 1)),
            ((6, 14, 2, 3, 0, 1), (2, 3, 2)),
            ((13, 13, 3, 3, 0, 0), (3, 3, 1)),
            ((9, 12, 2, 2, 3, 6), (2, 2, 1)),
        ] {
            let (start, end, first, last, start_column, end_column) = coordinates;
            let range: result::ContentRange =
                TextRange::from_coordinates(start, end, first, last, start_column, end_column)
                    .expect("source coordinates")
                    .into();
            assert_eq!(range.start_line(), Some(expected.0));
            assert_eq!(range.last_line(), Some(expected.1));
            assert_eq!(range.line_count(), Some(expected.2));
        }
        for range in [
            result::ContentRange::File,
            result::ContentRange::Byte {
                start_offset: 3,
                end_offset: 8,
            },
        ] {
            assert_eq!(range.start_line(), None);
            assert_eq!(range.last_line(), None);
            assert_eq!(range.line_count(), None);
        }
    }

    #[test]
    fn domain_ranges_preserve_public_wire_coordinates() {
        let file: result::ContentRange = Range::Full.into();
        assert_eq!(
            serde_json::to_value(file).expect("file range"),
            json!({ "kind": "file" })
        );
        let bytes: result::ContentRange =
            Range::Byte(ByteRange::new(12, 24).expect("ordered byte offsets")).into();
        assert_eq!(
            serde_json::to_value(bytes).expect("byte range"),
            json!({ "kind": "byte", "start_offset": 12, "end_offset": 24 })
        );
        let indexed: result::ContentRange = TextRange::from_coordinates(6, 13, 2, 3, 0, 0)
            .expect("indexed range")
            .into();
        assert_eq!(
            serde_json::to_value(indexed).expect("indexed range"),
            json!({
                "kind": "text", "start_line": 2, "end_line": 3,
                "start_byte_offset": 6, "end_byte_offset": 13,
                "start_byte_column": 0, "end_byte_column": 0,
            })
        );
        let lexical: result::ContentRange = TextRange::from_coordinates(9, 12, 2, 2, 3, 6)
            .expect("lexical range")
            .into();
        assert_eq!(
            serde_json::to_value(lexical).expect("lexical range"),
            json!({
                "kind": "text", "start_line": 2, "end_line": 2,
                "start_byte_offset": 9, "end_byte_offset": 12,
                "start_byte_column": 3, "end_byte_column": 6,
            })
        );
    }
}
