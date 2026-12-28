//! Types used by [`crate::ZvecGrep::index`].

pub use crate::domain::{FtsConfig, FtsConfigUpdate};
pub use options::IndexOptions;
pub use result::IndexResult;

/// Explicit selection of the indexes to build for a workspace.
#[derive(Clone, Copy, Debug, Default, serde::Deserialize, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexTypes {
    Graph,
    #[default]
    #[serde(rename = "fts,vector")]
    FtsVector,
    #[serde(rename = "fts,vector,graph")]
    FtsVectorGraph,
}

impl IndexTypes {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Graph => "graph",
            Self::FtsVector => "fts,vector",
            Self::FtsVectorGraph => "fts,vector,graph",
        }
    }

    pub(crate) const fn with_search(graph: bool) -> Self {
        if graph {
            Self::FtsVectorGraph
        } else {
            Self::FtsVector
        }
    }

    pub(crate) const fn has_graph(self) -> bool {
        !matches!(self, Self::FtsVector)
    }
}

/// Read-only model choices for interactive index creation.
pub mod setup;

/// Workspace analysis and the source of an embedding selection.
pub mod embedding;

/// Input types for [`crate::ZvecGrep::index`].
pub mod options {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use serde::{Deserialize, Serialize};
    use tokio_util::sync::CancellationToken;

    use super::IndexTypes;
    use super::progress::IndexProgressReporter;
    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    #[allow(clippy::struct_excessive_bools)]
    pub struct IndexOptions {
        /// Workspace whose index is being updated. `None` uses the working directory.
        pub root: Option<PathBuf>,
        /// Registers the workspace storage directory for future operations.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub index_dir: Option<PathBuf>,
        /// Rejects stale background work instead of moving it to another storage directory.
        #[serde(skip)]
        pub expected_index_dir: Option<PathBuf>,
        /// Build from empty storage and replace the active index only after success.
        pub rebuild: bool,
        /// Selects the indexes to build. Omitted requests keep the saved selection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub index_types: Option<IndexTypes>,
        /// Explicit workspace analysis overrides. Changes require a rebuild.
        #[serde(
            default,
            deserialize_with = "deserialize_fts_update",
            skip_serializing_if = "Option::is_none"
        )]
        pub fts: Option<super::FtsConfigUpdate>,
        /// Prepend the code filter on code-dominant builds unless explicitly disabled.
        /// Only the resulting filter list is persisted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub auto_code_filter: Option<bool>,
        /// Turns walk-time code graph indexing on or off for this workspace.
        ///
        /// Omission keeps the setting from a compatible index. New indexes
        /// default to graph indexing off. Changing the setting requires a rebuild.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub graph_indexing: Option<bool>,
        /// Automatic refreshes require an existing enabled index instead of creating one.
        /// This admission policy is runtime-only and never accepted from transport requests.
        #[serde(skip)]
        pub require_existing_index: bool,
        /// Resets saved scan rules before applying this request's updates.
        pub reset_paths: bool,
        /// Normalized watcher changes for a narrow incremental index operation.
        /// An empty list means normal discovery rather than "no work".
        pub changes: Vec<WorkspaceChange>,
        #[serde(default)]
        pub scan: ScanRulesUpdate,
        /// Default model for all supported collections without an override.
        pub embedding: Option<EmbeddingModelSpec>,
        /// Override for documents and code. `default` restores inheritance.
        /// Omitting a collection setting preserves the saved choice.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub text_embedding: Option<String>,
        /// Override for images. `default` restores inheritance.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub image_embedding: Option<String>,
        /// Omission keeps the saved policy, or uses Auto for a new workspace.
        /// Disabling image indexing clears the saved image model override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub image_indexing: Option<ImageIndexing>,
        /// Caller-resolved default. An explicit or saved model takes precedence,
        /// but first builds can reuse the workspace analysis after model selection.
        /// Daemon clients must check setup capabilities before sending this
        /// optional v2 extension.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub embedding_default: Option<super::embedding::EmbeddingSelection>,
        /// Positive index-only concurrency: llama.cpp contexts, ORT sessions, or remote requests.
        /// Direct mode sizes local pools from this value; ORT caps sessions to hardware concurrency.
        /// Server requests are capped by startup capacity without resizing pools or changing threads.
        /// llama.cpp server capacity: `ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM` (default 1).
        /// Omitted values use `ZVEC_GREP_EMBEDDING_CONCURRENCY`, then (llama.cpp only)
        /// `ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM`, then backend defaults; never persisted.
        pub embedding_concurrency: Option<usize>,
        /// Maximum time to wait for workspace admission, in milliseconds (default: 30 seconds).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub lock_timeout_ms: Option<u64>,
        /// Restrict remote requests to services configured by the operator. Set by MCP.
        #[serde(skip)]
        pub configured_endpoints_only: bool,
        /// Pin an explicit key to the destination resolved before waiting for a writer.
        #[serde(skip)]
        pub expected_key_destination: Option<(String, String)>,
        /// Allows remote embedding for this operation without persisting a grant.
        #[serde(default)]
        pub allow_remote: bool,
        /// Exact destinations approved by interactive consent for this operation.
        /// Separate from the explicit blanket `allow_remote` option.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub authorized_remote: Vec<crate::authorization::IndexAuthorization>,
        /// For explicit storage, save interactive approval only once the index is discoverable.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub save_workspace_grant: bool,
        /// Encrypts and saves a remote API key in the workspace for subsequent operations.
        #[serde(default)]
        pub api_key: Option<String>,
        /// API key override for this operation only; never saved. Takes precedence over `api_key`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub runtime_api_key: Option<String>,
        #[serde(default)]
        pub endpoint: Option<String>,
        /// Updates the workspace's saved device preference when supplied.
        #[serde(default)]
        pub device: Option<crate::api::index::options::Device>,
        /// Device override for this operation only; never written to workspace settings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub runtime_device: Option<crate::api::index::options::Device>,
        /// Updates the workspace's saved model cache directory when supplied.
        #[serde(default)]
        pub model_cache: Option<PathBuf>,
        /// Model cache override for this operation only; never saved.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub runtime_model_cache: Option<PathBuf>,
        /// Receives in-process indexing and model download progress.
        ///
        /// Reporters are runtime-only and are deliberately omitted from serialized
        /// daemon and transport requests.
        #[serde(skip)]
        pub on_progress: Option<IndexProgressReporter>,
        /// Cancels this in-process indexing operation.
        ///
        /// Like progress reporters, cancellation is runtime-only and is never
        /// serialized across the daemon protocol.
        #[serde(skip)]
        pub signal: Option<CancellationToken>,
    }

    impl IndexOptions {
        pub(crate) fn effective_index_types(
            &self,
            saved: Option<IndexTypes>,
        ) -> crate::EngineResult<IndexTypes> {
            use crate::EngineError;

            let current = saved.unwrap_or_default();
            let requested = match (self.index_types, self.graph_indexing, current) {
                (Some(_), Some(_), _) => {
                    return Err(EngineError::invalid_argument(
                        "--index-types conflicts with --graph",
                    ));
                }
                (Some(types), None, _) => types,
                (None, Some(false), IndexTypes::Graph) => {
                    return Err(EngineError::invalid_argument(
                        "--graph=false would leave no index types",
                    )
                    .with_help(
                        "Use `zg --index --rebuild --index-types fts,vector` to enable search.",
                    ));
                }
                (None, Some(enabled), IndexTypes::FtsVector | IndexTypes::FtsVectorGraph) => {
                    IndexTypes::with_search(enabled)
                }
                (None, None, _) | (None, Some(true), IndexTypes::Graph) => current,
            };
            if saved.is_some() && current != requested && !self.rebuild {
                if self.index_types.is_some() {
                    return Err(EngineError::invalid_argument(
                        "changing index types requires --rebuild",
                    )
                    .with_help(format!(
                        "Rebuild the index with `zg --index --rebuild --index-types {}`.",
                        requested.as_str()
                    )));
                }
                let error = if requested.has_graph() {
                    EngineError::invalid_argument(
                        "graph indexing would change from disabled to enabled",
                    )
                    .with_help("Rebuild the index with `zg --index --rebuild --graph`.")
                } else {
                    EngineError::invalid_argument(
                        "graph indexing would change from enabled to disabled",
                    )
                    .with_help("Rebuild the index with `zg --index --rebuild --graph=false`.")
                };
                return Err(error);
            }
            Ok(requested)
        }
    }

    // Omission uses the field default. A present value must be an update object.
    fn deserialize_fts_update<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<super::FtsConfigUpdate>, D::Error> {
        super::FtsConfigUpdate::deserialize(deserializer).map(Some)
    }

    pub use crate::domain::{ContentKind, FileFormat, GlobRule, ImageIndexing, ScanRules};

    /// Changes to filesystem scanning. `null` clears an optional limit.
    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(default, deny_unknown_fields)]
    pub struct ScanRulesUpdate {
        /// Replaces included filename formats; empty means no inclusion restriction.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub included_formats: Option<Vec<FileFormat>>,
        /// Replaces excluded filename formats, which take precedence over inclusions.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub excluded_formats: Option<Vec<FileFormat>>,
        /// Replaces the complete ordered list, including both case categories.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub globs: Option<Vec<GlobRule>>,
        /// Replaces only case-sensitive rules when supplied separately.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub sensitive_globs: Option<Vec<GlobRule>>,
        /// Replaces only case-insensitive rules when supplied separately.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub insensitive_globs: Option<Vec<GlobRule>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub include_hidden: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub use_default_ignores: Option<bool>,
        /// Whether indexing may descend into nested Git repositories and submodules.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub nested_git: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub ignore_files: Option<Vec<PathBuf>>,
        #[serde(
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_optional_update"
        )]
        pub max_depth: Option<Option<usize>>,
        #[serde(
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_optional_update"
        )]
        pub max_file_size_bytes: Option<Option<u64>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub follow_symlinks: Option<bool>,
    }

    impl ScanRulesUpdate {
        /// Prepare requested ignore paths against the already resolved source root.
        /// Saved paths are inherited separately to preserve internal and external entries.
        pub(crate) fn normalize_ignore_paths(&mut self, root: &Path) -> crate::EngineResult<()> {
            let Some(paths) = &mut self.ignore_files else {
                return Ok(());
            };
            *paths = paths
                .iter()
                .map(|path| {
                    let path = root.join(path);
                    if let Ok(relative) = path.strip_prefix(root)
                        && crate::domain::SourcePath::new(relative).is_ok()
                    {
                        return Ok(relative.to_path_buf());
                    }
                    let file_name = path.file_name().ok_or_else(|| {
                        crate::EngineError::invalid_argument(format!(
                            "ignore file path must name a file: {}",
                            path.display(),
                        ))
                    })?;
                    // Keep the file alias so changing its symlink remains observable.
                    let absolute =
                        match fs::canonicalize(path.parent().expect("absolute ignore file parent"))
                        {
                            Ok(parent) => parent.join(file_name),
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => path,
                            Err(error) => {
                                return Err(crate::EngineError::from_io(
                                    "resolve ignore file path",
                                    &error,
                                ));
                            }
                        };
                    Ok(absolute
                        .strip_prefix(root)
                        .map_or_else(|_| absolute.clone(), Path::to_path_buf))
                })
                .collect::<crate::EngineResult<_>>()?;
            Ok(())
        }

        /// Returns new rules with only the supplied fields changed.
        ///
        /// # Errors
        /// Returns an error if an ignore path is not a normalized relative path
        /// or a Unicode absolute path.
        pub fn apply(&self, current: &ScanRules) -> crate::EngineResult<ScanRules> {
            let mut globs = self
                .globs
                .clone()
                .unwrap_or_else(|| current.globs().to_vec());
            if self.sensitive_globs.is_some() || self.insensitive_globs.is_some() {
                let mut rules = self.sensitive_globs.clone().unwrap_or_else(|| {
                    globs
                        .iter()
                        .filter(|rule| !rule.case_insensitive)
                        .cloned()
                        .collect()
                });
                rules.extend(self.insensitive_globs.clone().unwrap_or_else(|| {
                    globs
                        .iter()
                        .filter(|rule| rule.case_insensitive)
                        .cloned()
                        .collect()
                }));
                globs = rules;
            }
            let mut scan = ScanRules::new(
                globs,
                self.included_formats
                    .clone()
                    .unwrap_or_else(|| current.included_formats().to_vec()),
                self.excluded_formats
                    .clone()
                    .unwrap_or_else(|| current.excluded_formats().to_vec()),
                self.include_hidden
                    .unwrap_or_else(|| current.include_hidden()),
                self.follow_symlinks
                    .unwrap_or_else(|| current.follow_symlinks()),
                self.max_depth.unwrap_or_else(|| current.max_depth()),
                self.max_file_size_bytes
                    .unwrap_or_else(|| current.max_file_size_bytes()),
                self.use_default_ignores
                    .unwrap_or_else(|| current.use_default_ignores()),
                self.ignore_files.clone().unwrap_or_default(),
                self.nested_git.unwrap_or_else(|| current.nested_git()),
            )?;
            if self.ignore_files.is_none() {
                scan.inherit_ignore_files(current);
            }
            Ok(scan)
        }
    }

    /// Distinguishes an omitted update from an explicit JSON null.
    ///
    /// # Errors
    ///
    /// Returns the deserializer error for a value of the wrong type.
    pub fn deserialize_optional_update<'de, D, T>(
        deserializer: D,
    ) -> Result<Option<Option<T>>, D::Error>
    where
        D: serde::Deserializer<'de>,
        T: Deserialize<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }

    /// A normalized filesystem change relative to the workspace root.
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case", tag = "kind", content = "path")]
    pub enum WorkspaceChange {
        Upsert(PathBuf),
        Delete(PathBuf),
        RescanDirectory(PathBuf),
        DeletePrefix(PathBuf),
        Rescan,
    }

    pub use crate::domain::model::Device;

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct EmbeddingModelSpec {
        pub reference: String,
        pub revision: Option<String>,
        pub cache_dir: Option<PathBuf>,
        pub endpoint: Option<String>,
        pub device: Device,
    }

    #[cfg(test)]
    mod selection_update_tests {
        use super::*;

        #[test]
        fn fts_request_distinguishes_omission_empty_updates_and_explicit_clears() {
            use serde_json::json;
            let mut request =
                serde_json::to_value(IndexOptions::default()).expect("default request");
            assert!(request.get("fts").is_none());
            let parsed: IndexOptions =
                serde_json::from_value(request.clone()).expect("omitted FTS");
            assert!(parsed.fts.is_none());
            request["fts"] = json!(null);
            assert!(serde_json::from_value::<IndexOptions>(request.clone()).is_err());
            request["fts"] = json!({});
            let error =
                serde_json::from_value::<IndexOptions>(request.clone()).expect_err("empty update");
            assert!(error.to_string().contains("at least one FTS option"));
            for clear in [json!({"filters": []}), json!({"extraParams": {}})] {
                request["fts"] = clear.clone();
                let parsed: IndexOptions =
                    serde_json::from_value(request.clone()).expect("explicit clear");
                assert_eq!(
                    serde_json::to_value(parsed.fts).expect("serialize update"),
                    clear
                );
            }
        }

        #[test]
        fn unrelated_updates_preserve_ignore_paths() {
            let directory = tempfile::tempdir().expect("workspace");
            let root = directory.path().canonicalize().expect("source root");
            let external = root.join("external.ignore");
            let foreign = if cfg!(windows) {
                "/other/rules.ignore"
            } else {
                r"C:\other\rules.ignore"
            };
            let paths = serde_json::json!([
                {"location": "workspace", "path": {"components": ["local.ignore"]}},
                {"location": "external", "path": foreign},
                {"location": "external", "path": external},
                {"location": "workspace", "path": {"components": ["last.ignore"]}}
            ]);
            let scan: ScanRules =
                serde_json::from_value(serde_json::json!({"ignore_files": paths}))
                    .expect("read saved paths");
            let expected = vec![
                root.join("local.ignore"),
                external,
                root.join("last.ignore"),
            ];
            assert_eq!(scan.resolve_ignore_files(&root), expected);
            assert_eq!(
                serde_json::to_value(&scan).expect("saved rules")["ignore_files"],
                paths
            );
            let updated = ScanRulesUpdate {
                include_hidden: Some(true),
                ..Default::default()
            }
            .apply(&scan)
            .expect("update hidden files");
            assert_eq!(updated.resolve_ignore_files(&root), expected);
            assert_eq!(
                serde_json::to_value(&updated).expect("updated rules")["ignore_files"],
                paths
            );
        }

        #[cfg(unix)]
        #[test]
        fn internal_ignore_paths_preserve_file_aliases() {
            use std::os::unix::fs::symlink;

            let directory = tempfile::tempdir().expect("source");
            let root = fs::canonicalize(directory.path()).expect("root");
            let first = root.join("first.ignore");
            let second = root.join("second.ignore");
            fs::write(&first, "first\n").expect("first rules");
            fs::write(&second, "second\n").expect("second rules");
            let alias = root.join("rules.ignore");
            symlink(&first, &alias).expect("file alias");
            let mut update = ScanRulesUpdate {
                ignore_files: Some(vec![alias.clone()]),
                ..Default::default()
            };
            update.normalize_ignore_paths(&root).expect("relative path");
            let scan = update.apply(&ScanRules::default()).expect("scan rules");
            let saved = serde_json::to_string(&scan).expect("save path");
            let restored: ScanRules = serde_json::from_str(&saved).expect("read path");
            fs::remove_file(&alias).expect("remove alias");
            symlink(&second, &alias).expect("replace alias");
            let paths = restored.resolve_ignore_files(&root);
            assert_eq!(
                fs::read_to_string(&paths[0]).expect("read selected alias"),
                "second\n"
            );
        }

        #[cfg(unix)]
        #[test]
        fn internal_ignore_paths_preserve_non_unicode_names() {
            use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

            let directory = tempfile::tempdir().expect("source");
            let root = fs::canonicalize(directory.path()).expect("root");
            let relative = Path::new("config").join(OsStr::from_bytes(b"rules-\xff.ignore"));
            let mut update = ScanRulesUpdate {
                ignore_files: Some(vec![root.join(&relative)]),
                ..Default::default()
            };
            update.normalize_ignore_paths(&root).expect("relative path");
            let scan = update.apply(&ScanRules::default()).expect("scan rules");
            assert_eq!(scan.ignore_files().next(), Some(relative.as_path()));
            let saved = serde_json::to_string(&scan).expect("save native path");
            let restored: ScanRules = serde_json::from_str(&saved).expect("read native path");
            assert_eq!(restored, scan);
        }

        #[test]
        fn complete_glob_updates_replace_old_rules_and_preserve_order() {
            let scan = ScanRulesUpdate {
                globs: Some(vec![GlobRule {
                    pattern: "!secret/**".to_owned(),
                    case_insensitive: true,
                }]),
                ..Default::default()
            }
            .apply(&ScanRules::default())
            .expect("initial rules");
            let replacement = vec![GlobRule::from("secret/**")];
            let scan = ScanRulesUpdate {
                globs: Some(replacement.clone()),
                ..Default::default()
            }
            .apply(&scan)
            .expect("replacement rules");
            assert_eq!(scan.globs(), replacement);
            let scan = ScanRulesUpdate {
                globs: Some(Vec::new()),
                ..Default::default()
            }
            .apply(&scan)
            .expect("clear rules");
            assert!(scan.globs().is_empty());
        }

        #[test]
        fn updates_preserve_omission_and_apply_false_empty_zero_and_null() {
            let defaults: ScanRules = serde_json::from_str("{}").expect("default rules");
            assert_eq!(defaults, ScanRules::default());
            let initial = ScanRulesUpdate {
                globs: Some(vec!["*.rs".into()]),
                include_hidden: Some(true),
                max_depth: Some(Some(3)),
                ..Default::default()
            }
            .apply(&defaults)
            .expect("initial rules");
            let update: ScanRulesUpdate = serde_json::from_str(
                r#"{"include_hidden":false,"nested_git":false,"use_default_ignores":false,"max_depth":null}"#,
            ).expect("valid test fixture");
            assert_eq!(update.max_depth, Some(None));
            assert_eq!(update.follow_symlinks, None);
            let scan = update.apply(&initial).expect("updated rules");
            assert!(!scan.include_hidden());
            assert!(!scan.nested_git());
            assert!(!scan.use_default_ignores());
            assert_eq!(scan.max_depth(), None);
            assert!(initial.include_hidden());
            assert!(initial.use_default_ignores());
            assert_eq!(initial.max_depth(), Some(3));
            let unchanged = ScanRulesUpdate::default()
                .apply(&scan)
                .expect("unchanged rules");
            assert_eq!(unchanged, scan, "omission preserves configured values");
            assert_eq!(scan.globs(), [GlobRule::from("*.rs")]);
            assert_eq!(
                serde_json::to_value(&update).expect("valid test fixture")["max_depth"],
                serde_json::Value::Null
            );
            assert!(
                serde_json::to_value(ScanRulesUpdate::default())
                    .expect("valid test fixture")
                    .get("max_depth")
                    .is_none()
            );
            let zero_limit = ScanRulesUpdate {
                globs: Some(Vec::new()),
                max_file_size_bytes: Some(Some(0)),
                ..Default::default()
            }
            .apply(&scan)
            .expect("zero size limit");
            assert_eq!(zero_limit.max_file_size_bytes(), Some(0));
            let saved = serde_json::to_value(&zero_limit).expect("serialize zero limit");
            assert_eq!(
                serde_json::from_value::<ScanRules>(saved).expect("read zero limit"),
                zero_limit
            );
            let update: ScanRulesUpdate =
                serde_json::from_str(r#"{"globs":[]}"#).expect("valid test fixture");
            let scan = update.apply(&scan).expect("clear rules");
            assert!(scan.globs().is_empty());
        }

        #[test]
        fn format_updates_preserve_replace_and_clear_saved_rules() {
            let update: ScanRulesUpdate = serde_json::from_str(
                r#"{"included_formats":["cpp","rust"],"excluded_formats":["c"]}"#,
            )
            .expect("format update");
            let initial = update.apply(&ScanRules::default()).expect("format rules");
            let saved = serde_json::to_value(&initial).expect("saved rules");
            assert_eq!(
                saved["included_formats"],
                serde_json::json!(["cpp", "rust"])
            );
            assert_eq!(saved["excluded_formats"], serde_json::json!(["c"]));
            let restored: ScanRules = serde_json::from_value(saved).expect("restored rules");
            assert_eq!(restored, initial);
            assert_eq!(
                ScanRulesUpdate::default()
                    .apply(&restored)
                    .expect("no update"),
                initial
            );
            let replaced = ScanRulesUpdate {
                included_formats: Some(vec![FileFormat::Python]),
                ..Default::default()
            }
            .apply(&restored)
            .expect("replacement");
            assert_eq!(replaced.included_formats(), [FileFormat::Python]);
            assert_eq!(replaced.excluded_formats(), [FileFormat::C]);
            let cleared = ScanRulesUpdate {
                included_formats: Some(Vec::new()),
                excluded_formats: Some(Vec::new()),
                ..Default::default()
            }
            .apply(&replaced)
            .expect("clear restrictions");
            assert_eq!(cleared, ScanRules::default());
            for field in ["included_formats", "excluded_formats"] {
                let mut invalid = serde_json::json!({});
                invalid[field] = serde_json::json!(["unsupported-format"]);
                assert!(serde_json::from_value::<ScanRulesUpdate>(invalid.clone()).is_err());
                assert!(serde_json::from_value::<ScanRules>(invalid).is_err());
            }
        }

        #[test]
        fn query_constraints_are_not_accepted_as_scan_updates() {
            for field in [
                "file_types",
                "excluded_file_types",
                "categories",
                "excluded_categories",
                "modified_after_epoch_ms",
                "modified_before_epoch_ms",
            ] {
                let mut value = serde_json::json!({});
                value[field] = serde_json::json!([]);
                assert!(serde_json::from_value::<ScanRulesUpdate>(value).is_err());
            }
        }
    }
}

/// Progress values emitted while [`crate::ZvecGrep::index`] is running.
pub mod progress {
    use std::{
        fmt,
        sync::{Arc, Mutex},
    };

    use serde::{Deserialize, Serialize};

    // These detail values identify lifecycle steps across producers and renderers.
    // Keep their wire values stable; renderers choose the user-facing labels.
    /// Detail identifying index storage optimization.
    pub const DETAIL_FINALIZING_INDEX: &str = "finalizing index";
    /// Detail identifying storage cleanup and manifest publication.
    pub const DETAIL_SAVING_INDEX: &str = "saving index";
    /// Detail identifying successful index completion.
    pub const DETAIL_INDEXING_COMPLETE: &str = "indexing complete";

    /// Thread-safe callback used by the in-process indexing API.
    #[derive(Clone)]
    pub struct IndexProgressReporter(Arc<dyn Fn(IndexProgress) + Send + Sync + 'static>);

    impl IndexProgressReporter {
        #[must_use]
        pub fn new(reporter: impl Fn(IndexProgress) + Send + Sync + 'static) -> Self {
            Self(Arc::new(reporter))
        }

        /// Keeps model preparation visible until ready, then restores indexing progress.
        /// Apply before transport snapshot coalescing so a missed ready event cannot
        /// leave a remote display stuck in the downloading phase.
        #[must_use]
        pub fn prioritize_model_progress(self) -> Self {
            let state = Mutex::new((false, None::<IndexProgress>));
            Self::new(move |progress| {
                // Serialize delivery with state changes across concurrent producers.
                let mut state = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let model_stage = progress.embedding.as_ref().and_then(|value| value.stage);
                match model_stage {
                    Some(IndexEmbeddingStage::Preparing | IndexEmbeddingStage::Downloading) => {
                        state.0 = true;
                    }
                    Some(IndexEmbeddingStage::Skipped) => {
                        state.0 = false;
                        self.report(progress);
                        if let Some(latest) = state.1.take() {
                            self.report(latest);
                        }
                        return;
                    }
                    Some(IndexEmbeddingStage::Ready) => {
                        state.0 = false;
                        self.report(state.1.take().unwrap_or(progress));
                        return;
                    }
                    _ if matches!(
                        progress.phase,
                        IndexProgressPhase::Finalizing | IndexProgressPhase::Done
                    ) =>
                    {
                        state.0 = false;
                        state.1 = None;
                    }
                    None if progress.phase == IndexProgressPhase::Indexing => {
                        state.1 = Some(progress.clone());
                        if state.0 {
                            return;
                        }
                    }
                    _ => {}
                }
                self.report(progress);
            })
        }

        /// Publishes one progress snapshot to the configured observer.
        pub fn report(&self, progress: IndexProgress) {
            (self.0)(progress);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn model_progress_suppresses_interleaved_indexing_and_restores_latest_counts() {
            let events = Arc::new(Mutex::new(Vec::new()));
            let captured = events.clone();
            let reporter = IndexProgressReporter::new(move |event| {
                captured.lock().expect("progress events lock").push(event);
            })
            .prioritize_model_progress();
            let indexing = IndexProgress {
                phase: IndexProgressPhase::Indexing,
                setup_warning: None,
                files_total: Some(10),
                files_indexed: Some(0),
                files_failed: Some(0),
                detail: None,
                embedding: None,
            };
            let model = |stage| IndexProgress {
                embedding: Some(IndexEmbeddingProgress {
                    stage: Some(stage),
                    ..Default::default()
                }),
                ..indexing.clone()
            };
            let preparing = model(IndexEmbeddingStage::Preparing);
            let downloading = model(IndexEmbeddingStage::Downloading);
            let latest = IndexProgress {
                files_indexed: Some(3),
                ..indexing.clone()
            };
            reporter.report(indexing.clone());
            reporter.report(preparing.clone());
            reporter.report(downloading.clone());
            reporter.report(latest.clone());
            assert_eq!(
                *events.lock().expect("progress events lock"),
                [indexing.clone(), preparing.clone(), downloading.clone()]
            );
            reporter.report(model(IndexEmbeddingStage::Ready));
            let next = IndexProgress {
                files_indexed: Some(4),
                ..indexing.clone()
            };
            reporter.report(next.clone());
            assert_eq!(
                *events.lock().expect("progress events lock"),
                [
                    indexing.clone(),
                    preparing.clone(),
                    downloading,
                    latest.clone(),
                    next
                ]
            );
            // Finalization must escape model-priority mode even if no Ready event arrived.
            reporter.report(preparing);
            reporter.report(latest);
            let finalizing = IndexProgress {
                phase: IndexProgressPhase::Finalizing,
                files_indexed: Some(10),
                ..indexing
            };
            let done = IndexProgress {
                phase: IndexProgressPhase::Done,
                ..finalizing.clone()
            };
            reporter.report(finalizing.clone());
            reporter.report(done.clone());
            let events = events.lock().expect("progress events lock");
            assert_eq!(events[events.len() - 2..], [finalizing, done]);
            assert_eq!(
                serde_json::to_value(IndexProgressPhase::Finalizing).expect("phase serializes"),
                "finalizing"
            );
        }
    }

    impl fmt::Debug for IndexProgressReporter {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("IndexProgressReporter(..)")
        }
    }

    impl PartialEq for IndexProgressReporter {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.0, &other.0)
        }
    }

    impl Eq for IndexProgressReporter {}

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum IndexProgressPhase {
        Scanning,
        Indexing,
        Finalizing,
        Done,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum IndexEmbeddingStage {
        Preparing,
        Downloading,
        Ready,
        Warning,
        Skipped,
    }

    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
    pub struct IndexEmbeddingProgress {
        /// Retained across snapshots so transports cannot lose the selection explanation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub selection: Option<super::embedding::EmbeddingSelection>,
        pub concurrency: Option<usize>,
        pub max_concurrency: Option<usize>,
        pub retryable_failures: Option<usize>,
        pub stage: Option<IndexEmbeddingStage>,
        pub model: Option<String>,
        pub downloaded_bytes: Option<u64>,
        pub total_bytes: Option<u64>,
        pub message: Option<String>,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct IndexProgress {
        pub phase: IndexProgressPhase,
        /// A workspace setup notice retained across coalesced progress snapshots.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub setup_warning: Option<Arc<str>>,
        pub files_total: Option<usize>,
        pub files_indexed: Option<usize>,
        pub files_failed: Option<usize>,
        pub detail: Option<String>,
        pub embedding: Option<IndexEmbeddingProgress>,
    }

    impl IndexProgress {
        /// Starts a scan before file counts or setup decisions are available.
        #[must_use]
        pub(crate) fn scanning() -> Self {
            Self {
                phase: IndexProgressPhase::Scanning,
                setup_warning: None,
                files_total: None,
                files_indexed: None,
                files_failed: None,
                detail: None,
                embedding: None,
            }
        }
    }
}

/// Result types returned by [`crate::ZvecGrep::index`].
pub mod result {
    use std::path::PathBuf;

    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
    pub struct IndexResult {
        pub files_scanned: usize,
        pub files_added: usize,
        pub files_modified: usize,
        pub files_pending: usize,
        pub files_deleted: usize,
        pub files_unchanged: usize,
        pub files_failed: usize,
        /// Non-fatal indexing notices, including FTS defaults and PDFs without native text.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub warnings: Vec<String>,
        /// Files that could not be indexed; successful files remain published.
        #[serde(default)]
        pub failed_files: Vec<crate::api::info::result::FailedFile>,
        pub entities_created: usize,
        pub duration_micros: u64,
        pub timings: Vec<TimingEntry>,
        /// Bounded samples of files skipped during scanning or source preparation.
        pub skipped: Vec<SkippedFile>,
        /// Full skip counts, independent of the bounded diagnostic samples.
        #[serde(default)]
        pub skipped_counts: std::collections::BTreeMap<String, usize>,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct SkippedFile {
        pub path: PathBuf,
        pub reason: SkippedFileReason,
        pub size_bytes: Option<u64>,
        pub limit_bytes: Option<u64>,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum SkippedFileReason {
        Empty,
        TooLarge,
        Unsupported,
        /// The bytes hold binary content rather than text.
        Binary,
        PdfPasswordRequired,
        PdfUnsupportedSecurityHandler,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct TimingEntry {
        pub name: String,
        pub duration_micros: u64,
        pub count: Option<u64>,
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;

    use super::{IndexOptions, progress::IndexProgressReporter};

    #[test]
    fn index_progress_reporter_is_runtime_only() {
        let request = IndexOptions {
            root: Some("/workspace".into()),
            on_progress: Some(IndexProgressReporter::new(|_| {})),
            signal: Some(CancellationToken::new()),
            ..IndexOptions::default()
        };

        let encoded = serde_json::to_string(&request).expect("index request should serialize");
        assert!(!encoded.contains("on_progress"));
        assert!(!encoded.contains("signal"));
        let decoded: IndexOptions =
            serde_json::from_str(&encoded).expect("index request should deserialize");
        assert!(decoded.on_progress.is_none());
        assert!(decoded.signal.is_none());
        assert_eq!(decoded.root, request.root);
    }

    #[test]
    fn rejects_removed_content_routing_in_index_requests() {
        for routes in [
            serde_json::json!({}),
            serde_json::json!({"text": "local/model"}),
        ] {
            let mut request = serde_json::to_value(IndexOptions::default()).expect("index request");
            assert!(request.get("embedding_routes").is_none());
            request["embedding_routes"] = routes;
            let error =
                serde_json::from_value::<IndexOptions>(request).expect_err("removed routing");
            assert!(error.to_string().contains("embedding_routes"));
        }
    }

    #[test]
    fn rejects_requests_with_the_removed_roots_field() {
        let mut request = serde_json::to_value(IndexOptions::default()).expect("index request");
        request["roots"] = serde_json::json!([{"path": "src"}]);
        let error = serde_json::from_value::<IndexOptions>(request).expect_err("legacy root list");
        assert!(error.to_string().contains("roots"));
    }
}
