//! Types used by [`crate::ZvecGrep::context`].

mod projection;

pub use options::ContextOptions;
pub use result::ContextResult;

/// A normalized query retained while a resident coordinator refreshes its index.
/// The original options and normalized input stay together until execution.
pub struct PreparedContext {
    pub(crate) options: ContextOptions,
    pub(crate) request: crate::pipelines::indexed_search::context::NormalizedContextRequest,
}

impl PreparedContext {
    #[must_use]
    pub fn options(&self) -> &ContextOptions {
        &self.options
    }

    /// Check the published collections after earlier writers finish and before
    /// scheduling a refresh that might send workspace contents.
    ///
    /// # Errors
    /// Returns an error for an unavailable collection or incompatible input.
    pub fn validate_refresh_targets(
        &self,
        info: &crate::api::info::InfoResult,
    ) -> crate::EngineResult<()> {
        if !self.options.target_kinds.is_empty() || self.options.query_image.is_some() {
            crate::pipelines::indexed_search::service::validate_existing_targets(
                &info.root,
                &crate::domain::WorkspaceLayout::at(info.home.clone())?,
                &self.options,
                self.request.input(),
            )?;
        }
        Ok(())
    }
}

pub mod stage_trace;

/// Options accepted by [`crate::ZvecGrep::context`].
pub mod options {
    pub use crate::domain::{CollectionKind, FileCategory, FileFormat, GlobRule, SymbolType};

    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Serialize};

    pub(crate) const PDF_PAGE_POOL: usize = 20;

    /// An encoded image supplied independently of the workspace being searched.
    #[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
    pub enum QueryImage {
        /// A file on the engine host. Clients resolve paths before forwarding requests.
        Path { path: PathBuf },
        /// Encoded PNG, JPEG or static WebP. The wire representation uses base64.
        Bytes {
            format: FileFormat,
            #[serde(
                serialize_with = "crate::utils::base64_bytes::serialize",
                deserialize_with = "deserialize_image_bytes"
            )]
            data: Vec<u8>,
        },
    }

    impl std::fmt::Debug for QueryImage {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Path { path } => f.debug_struct("Path").field("path", path).finish(),
                Self::Bytes { format, data } => f
                    .debug_struct("Bytes")
                    .field("format", format)
                    .field("size", &data.len())
                    .finish(),
            }
        }
    }

    impl QueryImage {
        /// Maximum size of an encoded image supplied to a search.
        pub const MAX_BYTES: u64 = crate::extraction::image::MAX_IMAGE_BYTES;

        fn snapshot(file: std::fs::File) -> crate::EngineResult<Self> {
            let data = crate::extraction::image::read_image_bytes(file)?;
            let format = crate::extraction::image::detected_format(&data)?;
            Ok(Self::Bytes { format, data })
        }
    }

    // Resolve in-workspace symlinks first, then don't follow any replacements
    // while opening the checked path. NONBLOCK prevents a FIFO from hanging us.
    #[cfg(unix)]
    fn open_workspace_image(root: &Path, relative: &Path) -> std::io::Result<std::fs::File> {
        use rustix::fs::{Mode, OFlags, open, openat};

        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let mut file = open(root, flags | OFlags::DIRECTORY, Mode::empty())?;
        for name in relative {
            file = openat(&file, name, flags, Mode::empty())?;
        }
        Ok(file.into())
    }

    #[cfg(windows)]
    fn open_workspace_image(root: &Path, relative: &Path) -> std::io::Result<std::fs::File> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };

        // Hold each directory without FILE_SHARE_DELETE until its child is open.
        let mut path = root.to_path_buf();
        let mut parents = Vec::new();
        let mut open = std::fs::File::options();
        open.read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
        let mut names = relative.iter();
        loop {
            let file = open.open(&path)?;
            check_image_handle(&file)?;
            let Some(name) = names.next() else {
                return Ok(file);
            };
            parents.push(file);
            path.push(name);
        }
    }

    #[cfg(windows)]
    #[allow(
        unsafe_code,
        reason = "the standard library does not expose reparse tags"
    )]
    fn check_image_handle(file: &std::fs::File) -> std::io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FileAttributeTagInfo,
            GetFileInformationByHandleEx,
        };

        let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
        // SAFETY: the borrowed handle remains open and the output buffer
        // matches the requested information class in size and alignment.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileAttributeTagInfo,
                (&raw mut info).cast(),
                u32::try_from(size_of_val(&info)).expect("attribute tag size fits DWORD"),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && !is_image_placeholder(info.ReparseTag)
        {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    // Only known placeholders are safe here. Links, mount points and unknown
    // providers must not redirect the path after the workspace root check.
    #[cfg(windows)]
    fn is_image_placeholder(tag: u32) -> bool {
        use windows_sys::Win32::System::SystemServices::{
            IO_REPARSE_TAG_CLOUD, IO_REPARSE_TAG_CLOUD_MASK, IO_REPARSE_TAG_ONEDRIVE,
            IO_REPARSE_TAG_PROJFS,
        };

        matches!(tag, IO_REPARSE_TAG_ONEDRIVE | IO_REPARSE_TAG_PROJFS)
            || tag & !IO_REPARSE_TAG_CLOUD_MASK == IO_REPARSE_TAG_CLOUD
    }

    fn deserialize_image_bytes<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<u8>, D::Error> {
        crate::utils::base64_bytes::deserialize_bounded(deserializer, QueryImage::MAX_BYTES)
    }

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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub query_image: Option<QueryImage>,
        pub queries: Vec<String>,
        pub rg: bool,
        /// Search a Git revision with managed rg. Omit to search the working tree.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub revision: Option<String>,
        pub rg_options: RgOptions,
        pub rg_paths: Vec<PathBuf>,
        pub routes: Vec<ContextRoute>,
        /// Collections to search. An empty list selects all compatible collections.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub target_kinds: Vec<CollectionKind>,
        pub fuse: bool,
        /// Workspace root. `None` uses the process working directory.
        pub root: Option<PathBuf>,
        pub limit: Option<usize>,
        pub auto_update: bool,
        /// Explicit refresh policy; absent preserves the legacy auto-update behavior.
        #[serde(default)]
        pub refresh: Option<RefreshPolicy>,
        /// Compare the workspace with the queried index and report drift in the result.
        /// In-process only. Resident callers track indexing status separately.
        #[serde(skip)]
        pub inspect_index_status: bool,
        pub trace: bool,
        pub prefer_symbol: bool,
        /// Rerank up to 20 distinct PDF pages for one Hybrid query. Limit counts pages.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub pdf_pages: bool,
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
        /// Restrict remote requests to services configured by the operator. Set by MCP.
        #[serde(skip)]
        pub configured_endpoints_only: bool,
        /// Allows remote embedding for this operation without persisting a grant.
        #[serde(default)]
        pub allow_remote: bool,
        /// Destinations approved for the query input. Also applies to refreshes unless scoped below.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub authorized_remote: Vec<crate::authorization::IndexAuthorization>,
        /// When present, only these one-time grants cover workspace content during refresh.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub authorized_refresh: Option<Vec<crate::authorization::IndexAuthorization>>,
        #[serde(default)]
        pub api_key: Option<String>,
        #[serde(default)]
        pub endpoint: Option<String>,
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
        /// Pin a user-selected file before waiting for interactive consent.
        /// MCP must use `snapshot_workspace_query_image` to enforce its root.
        ///
        /// # Errors
        /// Returns an error for unreadable files, unsupported formats or excessive size.
        pub async fn snapshot_query_image(&mut self) -> crate::EngineResult<()> {
            use crate::extraction::image;

            if let Some(QueryImage::Path { path }) = &self.query_image {
                let path = path.clone();
                let snapshot = image::run_image_task(self.signal.clone(), move || {
                    QueryImage::snapshot(image::open_image(&path)?)
                })
                .await?;
                self.query_image = Some(snapshot);
            }
            Ok(())
        }

        /// Pin a workspace-scoped image before authorization. Explicit byte inputs
        /// and queries without images require no filesystem access.
        ///
        /// # Errors
        /// Returns an error for files outside the root or invalid image inputs.
        pub fn snapshot_workspace_query_image(&mut self) -> crate::EngineResult<()> {
            use crate::{EngineError, utils::resolve_directory};

            let Some(QueryImage::Path { path }) = &self.query_image else {
                return Ok(());
            };
            let root = resolve_directory(self.root.as_deref())?;
            let path = path
                .canonicalize()
                .map_err(|error| EngineError::from_io("resolve query image", &error))?;
            let relative = path.strip_prefix(&root).map_err(|_| {
                EngineError::invalid_argument("query image is outside the workspace root")
            })?;
            let file = open_workspace_image(&root, relative)
                .map_err(|error| EngineError::from_io("open query image", &error))?;
            self.query_image = Some(QueryImage::snapshot(file)?);
            self.root = Some(root);
            Ok(())
        }

        /// Whether this input and target selection permit a lexical-only fallback.
        #[must_use]
        pub fn can_use_fts_only(&self) -> bool {
            !self.pdf_pages
                && self.query_image.is_none()
                && (self.target_kinds.is_empty()
                    || self
                        .target_kinds
                        .iter()
                        .any(|kind| *kind != CollectionKind::Image))
        }

        /// Approve exactly the destination and data categories shown by the consent prompt.
        pub fn authorize_once(&mut self, scope: &crate::authorization::QueryAuthorization) {
            let refresh = self
                .authorized_refresh
                .get_or_insert_with(|| self.authorized_remote.clone());
            if scope.workspace_content || scope.workspace_images {
                let mut target = scope.target.clone();
                target.images = scope.workspace_images;
                if !refresh.contains(&target) {
                    refresh.push(target);
                }
            }
            if scope.query_text || scope.query_image {
                let mut target = scope.target.clone();
                target.images = scope.query_image;
                if !self.authorized_remote.contains(&target) {
                    self.authorized_remote.push(target);
                }
            }
        }

        pub(crate) fn waits_for_refresh(&self) -> bool {
            self.refresh
                .map_or(self.auto_update, |policy| policy == RefreshPolicy::Wait)
        }

        /// Destinations authorized to receive file contents during this query's refresh.
        #[must_use]
        pub fn refresh_authorizations(&self) -> &[crate::authorization::IndexAuthorization] {
            self.authorized_refresh
                .as_deref()
                .unwrap_or(&self.authorized_remote)
        }

        /// Pin the input before waiting. A running rebuild can change which
        /// collections and models are available, so check targets after admission.
        ///
        /// # Errors
        /// Returns an error for invalid query options or an unreadable image.
        pub async fn prepare_for_refresh(self) -> crate::EngineResult<super::PreparedContext> {
            let request =
                crate::pipelines::indexed_search::context::prepare_search(&self, None).await?;
            Ok(super::PreparedContext {
                options: self,
                request,
            })
        }

        /// Check the optional page mode before resolving models or requesting consent.
        ///
        /// # Errors
        /// Returns an error for incompatible search options or an invalid page limit.
        pub fn validate_pdf_pages(&self) -> crate::EngineResult<()> {
            if !self.pdf_pages {
                return Ok(());
            }
            if self.rg
                || self.query_image.is_some()
                || self.query.iter().chain(&self.queries).count() != 1
                || !self.routes.is_empty()
                || self.fuse
                || self.prefer_symbol
                || self.trace
                || self.target_kinds.contains(&CollectionKind::Image)
                || !self.filter.symbol_types.is_empty()
            {
                return Err(crate::EngineError::invalid_argument(
                    "PDF pages require a single Hybrid text query without fusion, symbol options, images or trace",
                ));
            }
            if !self.filter.included_formats.is_empty()
                && !self.filter.included_formats.contains(&FileFormat::Pdf)
            {
                return Err(crate::EngineError::invalid_argument(
                    "PDF page mode requires a file format filter that includes PDF",
                ));
            }
            if self
                .limit
                .is_some_and(|n| !(1..=PDF_PAGE_POOL).contains(&n))
            {
                return Err(crate::EngineError::invalid_argument(format!(
                    "PDF page limit must be between 1 and {PDF_PAGE_POOL}"
                )));
            }
            Ok(())
        }

        /// Apply the same PDF restriction during consent, model selection and retrieval.
        pub(crate) fn indexed_filter(&self) -> std::borrow::Cow<'_, QueryFilter> {
            let mut filter = std::borrow::Cow::Borrowed(&self.filter);
            if self.pdf_pages {
                filter.to_mut().included_formats = vec![FileFormat::Pdf];
            }
            filter
        }

        pub(crate) fn validate_file_selection(&self) -> crate::EngineResult<()> {
            self.validate_pdf_pages()?;
            if self.query_image.is_some()
                && (self.query.is_some()
                    || !self.queries.is_empty()
                    || !self.routes.is_empty()
                    || self.rg
                    || self.fuse
                    || self.prefer_symbol)
            {
                return Err(crate::EngineError::invalid_argument(
                    "an image query cannot be combined with text queries, routes, rg, fusion or symbol preference",
                ));
            }
            if self.rg && !self.target_kinds.is_empty() {
                return Err(crate::EngineError::invalid_argument(
                    "collection targets apply to indexed searches only",
                ));
            }
            let mut seen = std::collections::HashSet::new();
            if self.target_kinds.iter().any(|kind| !seen.insert(kind)) {
                return Err(crate::EngineError::invalid_argument(
                    "target kinds must be distinct",
                ));
            }
            if self.revision.is_some() {
                if !self.rg {
                    return Err(crate::EngineError::invalid_argument(
                        "a Git revision requires rg mode",
                    ));
                }
                if self.follow
                    || self.rg_options.one_file_system
                    || !self.ignore_files.is_empty()
                    || self.rg_options.modified_after_epoch_ms.is_some()
                    || self.rg_options.modified_before_epoch_ms.is_some()
                {
                    return Err(crate::EngineError::invalid_argument(
                        "--rev cannot be combined with --follow, --one-file-system, --ignore-file, --modified-after or --modified-before",
                    ));
                }
            }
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
                query_image: None,
                queries: Vec::new(),
                rg: false,
                revision: None,
                rg_options: RgOptions::default(),
                rg_paths: Vec::new(),
                routes: Vec::new(),
                target_kinds: Vec::new(),
                fuse: false,
                root: None,
                limit: None,
                auto_update: true,
                refresh: None,
                inspect_index_status: false,
                trace: false,
                prefer_symbol: false,
                pdf_pages: false,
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
                configured_endpoints_only: false,
                allow_remote: false,
                authorized_remote: Vec::new(),
                authorized_refresh: None,
                api_key: None,
                endpoint: None,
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

        #[cfg(windows)]
        #[test]
        fn workspace_image_accepts_only_known_placeholder_tags() {
            use windows_sys::Win32::System::SystemServices::{
                IO_REPARSE_TAG_CLOUD, IO_REPARSE_TAG_CLOUD_F, IO_REPARSE_TAG_MOUNT_POINT,
                IO_REPARSE_TAG_ONEDRIVE, IO_REPARSE_TAG_PROJFS, IO_REPARSE_TAG_PROJFS_TOMBSTONE,
                IO_REPARSE_TAG_SYMLINK,
            };

            for tag in [
                IO_REPARSE_TAG_CLOUD,
                IO_REPARSE_TAG_CLOUD_F,
                IO_REPARSE_TAG_ONEDRIVE,
                IO_REPARSE_TAG_PROJFS,
            ] {
                assert!(is_image_placeholder(tag));
            }
            for tag in [
                IO_REPARSE_TAG_SYMLINK,
                IO_REPARSE_TAG_MOUNT_POINT,
                IO_REPARSE_TAG_PROJFS_TOMBSTONE,
                IO_REPARSE_TAG_CLOUD | 0x2000_0000,
                0,
                0x8000_ffff,
            ] {
                assert!(!is_image_placeholder(tag));
            }
        }

        #[test]
        fn one_time_image_consent_is_scoped_to_query_or_refresh() {
            use crate::authorization::{IndexAuthorization, QueryAuthorization};

            for (query_image, workspace_images) in [(true, false), (false, true)] {
                let scope = QueryAuthorization {
                    target: IndexAuthorization {
                        root: "/project".into(),
                        workspace_roots: vec!["/project".into()],
                        index_dir: None,
                        model: "vision".into(),
                        endpoint: "https://example.org/embed".into(),
                        endpoint_host: "example.org".into(),
                        images: true,
                    },
                    query_text: !query_image,
                    query_image,
                    workspace_content: true,
                    workspace_images,
                };
                let mut request = ContextOptions::default();
                request.authorize_once(&scope);
                request.authorize_once(&scope);
                assert_eq!(request.authorized_remote.len(), 1);
                assert_eq!(request.authorized_remote[0].images, query_image);
                assert_eq!(request.refresh_authorizations().len(), 1);
                assert_eq!(request.refresh_authorizations()[0].images, workspace_images);
            }
        }

        #[test]
        fn git_revision_is_optional_on_the_wire_and_requires_rg() {
            let mut request = ContextOptions::default();
            let original = serde_json::to_value(&request).expect("serialize");
            assert!(original.get("revision").is_none());
            assert_eq!(
                serde_json::from_value::<ContextOptions>(original).expect("deserialize"),
                request
            );
            request.revision = Some("HEAD~1".into());
            assert!(request.validate_file_selection().is_err());
            request.rg = true;
            assert!(request.validate_file_selection().is_ok());
            let value = serde_json::to_value(&request).expect("serialize");
            assert_eq!(value["revision"], "HEAD~1");
            assert_eq!(
                serde_json::from_value::<ContextOptions>(value).expect("deserialize"),
                request
            );
        }

        #[test]
        fn git_revision_rejects_working_tree_file_selection() {
            for mut request in [
                ContextOptions {
                    follow: true,
                    ..Default::default()
                },
                ContextOptions {
                    rg_options: RgOptions {
                        one_file_system: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ContextOptions {
                    ignore_files: vec!["ignore.txt".into()],
                    ..Default::default()
                },
                ContextOptions {
                    rg_options: RgOptions {
                        modified_after_epoch_ms: Some(0),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ContextOptions {
                    rg_options: RgOptions {
                        modified_before_epoch_ms: Some(0),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ] {
                request.rg = true;
                assert!(request.validate_file_selection().is_ok());
                request.revision = Some("HEAD".into());
                assert!(request.validate_file_selection().is_err());
            }
        }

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
    pub use crate::domain::{CodeMetadata, EntityMetadata, MarkdownMetadata};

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
        /// Ranking groups indexing this query group's own item list.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub result_groups: Vec<IndexResultGroup>,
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
        #[serde(skip)]
        pub images_enabled: bool,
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

    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    pub struct ContextItem {
        pub kind: ContextItemKind,
        /// One-based position in the result group or the ungrouped result list.
        pub rank: usize,
        #[serde(with = "crate::api::native_path")]
        pub absolute_path: PathBuf,
        #[serde(with = "crate::api::native_path")]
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
        /// Stored entity, page-local source excerpt, or lexical context window.
        pub content: String,
        /// Optional structural context supplied with the retrieved source.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub outline: Option<String>,
        pub content_role: Option<ContextContentRole>,
        pub status: ContextItemStatus,
        /// Indexed code hits carry their rule-ranking score. PDF page results fuse the
        /// first contributing entity rank with the page's BM25 rank. Other indexed hits
        /// carry their raw reciprocal rank fusion score. Use `rank` to order mixed results.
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
        /// A single physical page with text from its first supporting entity.
        PdfPage,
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
        /// Contiguous slices of the returned items, each ranked in one score space.
        #[serde(default)]
        pub result_groups: Vec<IndexResultGroup>,
        pub query_groups: Vec<IndexQueryGroupDiagnostics>,
        pub routes: Vec<IndexRouteDiagnostics>,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct IndexResultGroup {
        pub kinds: Vec<super::options::CollectionKind>,
        pub models: Vec<String>,
        pub item_start: usize,
        pub item_count: usize,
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
        /// Requested Git revision, independent of which search strategy ran.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub revision: Option<String>,
        /// Selected Git paths that could not be represented on this platform.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub skipped_non_utf8_paths: Option<std::num::NonZeroUsize>,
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
                Self::File | Self::Pdf { .. } => return None,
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
                Self::File | Self::Byte { .. } | Self::Pdf { .. } => None,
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
                Self::File | Self::Byte { .. } | Self::Pdf { .. } => None,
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
    /// Selected context as UTF-8 ranges relative to `content`, with borrowed text.
    /// Empty `content_windows` selects the complete returned content.
    pub fn visible_content(&self) -> impl Iterator<Item = (std::ops::Range<usize>, &str)> {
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
            Some((start..end, self.content.get(start..end)?))
        })
    }
}

impl result::PdfBox {
    pub(crate) fn from_entity<I>(entity: &crate::domain::Entity<I>) -> Vec<Self> {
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
    pub(crate) fn from_entity<I>(entity: &crate::domain::Entity<I>) -> Self {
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
