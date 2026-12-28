//! Types used by `info` and `drop_index`.

pub use options::InfoOptions;
pub use result::InfoResult;

/// Outcome of dropping index data and its storage registration.
#[derive(Clone, Debug, Default, serde::Deserialize, Eq, PartialEq, serde::Serialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct DropResult {
    pub removed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed_data: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed_mapping: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missing_source: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_dir: Option<std::path::PathBuf>,
}

impl From<bool> for DropResult {
    fn from(removed: bool) -> Self {
        Self {
            removed,
            removed_data: removed,
            ..Self::default()
        }
    }
}

pub mod options {
    use std::path::PathBuf;

    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
    pub struct InfoOptions {
        /// Workspace to inspect or mutate. `None` uses the working directory.
        pub root: Option<PathBuf>,
        pub include_status: bool,
        /// Explicitly count stored fragments for diagnostic output.
        #[serde(default)]
        pub include_counts: bool,
    }
}

pub mod result {
    use std::path::PathBuf;

    use serde::{Deserialize, Serialize};

    use crate::domain::ScanRules;

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct InfoResult {
        pub root: PathBuf,
        pub indexed: bool,
        pub compatibility: IndexCompatibility,
        pub index_policy: WorkspaceIndexPolicy,
        pub home: PathBuf,
        pub index_path: PathBuf,
        pub source: InfoSource,
        pub workspace_index: Option<WorkspaceIndexInfo>,
        pub status: Option<IndexStats>,
        pub suggestion: Option<String>,
    }

    impl InfoResult {
        /// Health observed by this inspection. Merely opening metadata cannot establish readiness.
        #[must_use]
        pub fn index_status(&self) -> IndexStatus {
            if matches!(
                self.compatibility,
                IndexCompatibility::RebuildRequired { .. }
            ) {
                return IndexStatus::RebuildRequired;
            }
            match self.index_policy {
                WorkspaceIndexPolicy::Disabled => return IndexStatus::Disabled,
                WorkspaceIndexPolicy::Uninitialized => return IndexStatus::Uninitialized,
                WorkspaceIndexPolicy::Enabled => {}
            }
            if !self.indexed {
                return IndexStatus::Missing;
            }
            let Some(stats) = &self.status else {
                return IndexStatus::Unknown;
            };
            if stats.files_failed > 0 {
                IndexStatus::Failed
            } else if stats.files_pending > 0
                || stats.files_added > 0
                || stats.files_modified > 0
                || stats.files_deleted > 0
            {
                IndexStatus::Stale
            } else {
                IndexStatus::Ready
            }
        }
    }

    /// Whether persisted index data can be used by this engine.
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(tag = "status", rename_all = "snake_case")]
    pub enum IndexCompatibility {
        Unbuilt,
        Compatible {
            version: u32,
        },
        RebuildRequired {
            actual_version: Option<u32>,
            expected_version: u32,
            reason: String,
        },
    }

    impl IndexCompatibility {
        /// Rejects persisted data that requires an explicit rebuild.
        ///
        /// # Errors
        /// Returns an index incompatibility error with rebuild guidance.
        pub fn ensure_compatible(&self) -> Result<(), crate::EngineError> {
            if let Self::RebuildRequired { reason, .. } = self {
                return Err(crate::EngineError::index_incompatible(reason.clone()));
            }
            Ok(())
        }
    }

    /// Observed index health, independent of a build job's queued/running/failed state.
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum IndexStatus {
        Unknown,
        Uninitialized,
        Disabled,
        Missing,
        RebuildRequired,
        Ready,
        Stale,
        Failed,
    }

    impl IndexStatus {
        #[must_use]
        pub const fn as_str(self) -> &'static str {
            match self {
                Self::Unknown => "unknown",
                Self::Uninitialized => "uninitialized",
                Self::Disabled => "disabled",
                Self::Missing => "missing",
                Self::RebuildRequired => "rebuild_required",
                Self::Ready => "ready",
                Self::Stale => "stale",
                Self::Failed => "failed",
            }
        }
    }

    /// Last completed inspection, kept only in memory by a resident workspace runtime.
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct IndexStatusSnapshot {
        pub status: IndexStatus,
        pub stats: Option<IndexStats>,
        pub checked_epoch_ms: u64,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum InfoSource {
        Index,
        Unindexed,
    }

    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum WorkspaceIndexPolicy {
        Enabled,
        Disabled,
        Uninitialized,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct WorkspaceIndexInfo {
        pub path: PathBuf,
        /// The single base directory for every source file in this workspace.
        pub root: PathBuf,
        pub scan: ScanRules,
        pub policy: WorkspaceIndexPolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub index_types: Option<crate::api::index::IndexTypes>,
        /// The workspace's text embedding model.
        pub embedding: Option<WorkspaceIndexEmbedding>,
        /// The saved image indexing policy, independent of the active embedding model.
        #[serde(default)]
        pub image_indexing: crate::api::index::options::ImageIndexing,
        /// Present only when the image collection is active.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub image_embedding: Option<WorkspaceIndexEmbedding>,
        pub fts: Option<WorkspaceIndexFts>,
        pub index_version: Option<u32>,
        pub created_epoch_ms: u64,
        pub updated_epoch_ms: u64,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct WorkspaceIndexEmbedding {
        pub provider: String,
        pub model: String,
        pub dimension: usize,
        pub metric: String,
        /// Configured model and chunk limits, included only in explicit diagnostics.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub input_budget: Option<EmbeddingInputBudget>,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct EmbeddingInputBudget {
        pub max_input_tokens: usize,
        pub unit: String,
        pub rounding: String,
        pub overlap_percent: usize,
        pub normal: ChunkInputBudget,
        pub dense: ChunkInputBudget,
    }

    /// Upper budgets before source boundaries and metadata reduce content length.
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct ChunkInputBudget {
        pub chars_per_100_tokens: usize,
        pub max_length: usize,
        pub overlap: usize,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct WorkspaceIndexFts {
        pub tokenizer: String,
        pub filters: Vec<String>,
        #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
        pub extra_params: serde_json::Map<String, serde_json::Value>,
    }

    /// A file that could not be indexed, recorded independently of successful files.
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub struct FailedFile {
        pub path: PathBuf,
        pub reason: String,
    }

    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
    pub struct IndexStats {
        pub files_scanned: usize,
        pub files_stored: usize,
        pub files_indexed: usize,
        pub entities_indexed: u64,
        /// Persisted searchable fragments, counted only when explicitly requested.
        /// Ordinary status and freshness checks leave this unknown.
        #[serde(default)]
        pub fragments_indexed: Option<u64>,
        /// Total source snapshot bytes for successfully indexed files, excluding index storage.
        pub indexed_size_bytes: u64,
        pub files_pending: usize,
        pub files_failed: usize,
        #[serde(default)]
        pub failed_files: Vec<FailedFile>,
        pub files_added: usize,
        pub files_modified: usize,
        pub files_deleted: usize,
        pub files_unchanged: usize,
    }
}

impl From<&crate::domain::IndexState> for result::WorkspaceIndexPolicy {
    fn from(value: &crate::domain::IndexState) -> Self {
        match value {
            crate::domain::IndexState::Uninitialized => Self::Uninitialized,
            crate::domain::IndexState::Enabled(_) => Self::Enabled,
            crate::domain::IndexState::Disabled => Self::Disabled,
        }
    }
}

impl result::WorkspaceIndexInfo {
    pub(crate) fn from_workspace(workspace: &crate::domain::Workspace) -> Self {
        let descriptor = workspace.index().descriptor();
        Self {
            path: workspace.layout().storage_dir().to_path_buf(),
            root: workspace.source_root().to_path_buf(),
            scan: workspace.scan().clone(),
            policy: workspace.index().into(),
            index_types: descriptor.and_then(crate::domain::IndexDescriptor::index_types),
            embedding: descriptor
                .and_then(crate::domain::IndexDescriptor::text_embedding_model)
                .map(Into::into),
            image_indexing: descriptor
                .map(crate::domain::IndexDescriptor::image_indexing)
                .unwrap_or_default(),
            image_embedding: descriptor
                .and_then(|index| index.embedding_model_for(crate::domain::ContentKind::Image))
                .map(Into::into),
            fts: descriptor
                .filter(|index| index.fts_enabled())
                .map(|index| (&index.fts()).into()),
            index_version: Some(workspace.index_version()),
            created_epoch_ms: workspace.created_epoch_ms(),
            updated_epoch_ms: workspace.updated_epoch_ms(),
        }
    }
}

impl From<&crate::domain::FtsConfig> for result::WorkspaceIndexFts {
    fn from(value: &crate::domain::FtsConfig) -> Self {
        Self {
            tokenizer: value.tokenizer.clone(),
            filters: value.filters.clone(),
            extra_params: value.extra_params.clone(),
        }
    }
}

impl From<&crate::domain::EmbeddingModelInfo> for result::WorkspaceIndexEmbedding {
    fn from(value: &crate::domain::EmbeddingModelInfo) -> Self {
        Self {
            provider: value.model().provider().to_owned(),
            model: value.model().name().to_owned(),
            dimension: value.dimension(),
            metric: match value.metric() {
                crate::domain::EmbeddingMetric::Cosine => "cosine",
                crate::domain::EmbeddingMetric::DotProduct => "dot",
                crate::domain::EmbeddingMetric::Euclidean => "euclidean",
            }
            .to_owned(),
            input_budget: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{InfoOptions, InfoResult, result::*};

    #[test]
    fn stored_counts_require_an_explicit_request() {
        let legacy: InfoOptions = serde_json::from_value(serde_json::json!({
            "root": null,
            "include_status": true
        }))
        .expect("legacy info options");
        assert!(!legacy.include_counts);
        assert!(!InfoOptions::default().include_counts);
        let explicit = InfoOptions {
            include_counts: true,
            ..legacy
        };
        let encoded = serde_json::to_value(&explicit).expect("explicit counts");
        assert_eq!(encoded["include_counts"], true);
        assert_eq!(
            serde_json::from_value::<InfoOptions>(encoded).expect("decoded counts"),
            explicit
        );
    }

    #[test]
    fn input_budget_is_optional_for_legacy_embedding_metadata() {
        let value = serde_json::json!({
            "provider": "local",
            "model": "potion-code-16m-v2",
            "dimension": 256,
            "metric": "cosine"
        });
        let mut embedding: WorkspaceIndexEmbedding =
            serde_json::from_value(value.clone()).expect("legacy embedding metadata");
        assert_eq!(embedding.input_budget, None);
        assert_eq!(
            serde_json::to_value(&embedding).expect("metadata JSON"),
            value
        );
        let budget = serde_json::json!({
            "max_input_tokens": 1024,
            "unit": "utf16_code_units",
            "rounding": "floor",
            "overlap_percent": 15,
            "normal": {"chars_per_100_tokens": 185, "max_length": 1894, "overlap": 284},
            "dense": {"chars_per_100_tokens": 100, "max_length": 1024, "overlap": 153}
        });
        embedding.input_budget = Some(serde_json::from_value(budget.clone()).expect("budget"));
        let encoded = serde_json::to_value(&embedding).expect("diagnostic metadata JSON");
        assert_eq!(encoded["input_budget"], budget);
        assert_eq!(
            serde_json::from_value::<WorkspaceIndexEmbedding>(encoded).expect("metadata roundtrip"),
            embedding
        );
    }

    fn indexed_info() -> InfoResult {
        InfoResult {
            root: "/workspace".into(),
            indexed: true,
            compatibility: IndexCompatibility::Compatible { version: 2 },
            index_policy: WorkspaceIndexPolicy::Enabled,
            home: "/workspace/.zvec-grep".into(),
            index_path: "/workspace/.zvec-grep/index".into(),
            source: InfoSource::Index,
            workspace_index: None,
            status: Some(IndexStats::default()),
            suggestion: None,
        }
    }

    #[test]
    fn fragment_counts_distinguish_legacy_unknown_from_empty_indexes() {
        let mut value = serde_json::to_value(IndexStats::default()).expect("status JSON");
        value
            .as_object_mut()
            .expect("status object")
            .remove("fragments_indexed");
        let legacy: IndexStats = serde_json::from_value(value).expect("legacy status");
        assert_eq!(legacy.fragments_indexed, None);
        assert!(serde_json::to_value(legacy).expect("status JSON")["fragments_indexed"].is_null());

        for count in [0, u64::from(u32::MAX) + 1] {
            let status = IndexStats {
                fragments_indexed: Some(count),
                ..IndexStats::default()
            };
            let encoded = serde_json::to_value(&status).expect("counted status");
            assert_eq!(encoded["fragments_indexed"], count);
            assert_eq!(
                serde_json::from_value::<IndexStats>(encoded).expect("decoded status"),
                status
            );
        }
    }

    #[test]
    fn readiness_requires_a_scan_without_pending_changes_or_failures() {
        let mut info = indexed_info();
        assert_eq!(info.index_status(), IndexStatus::Ready);
        for stats in [
            IndexStats {
                files_added: 1,
                ..IndexStats::default()
            },
            IndexStats {
                files_modified: 1,
                ..IndexStats::default()
            },
            IndexStats {
                files_deleted: 1,
                ..IndexStats::default()
            },
            IndexStats {
                files_pending: 1,
                ..IndexStats::default()
            },
        ] {
            info.status = Some(stats);
            assert_eq!(info.index_status(), IndexStatus::Stale);
        }
        info.status = Some(IndexStats {
            files_failed: 1,
            files_pending: 1,
            ..IndexStats::default()
        });
        assert_eq!(info.index_status(), IndexStatus::Failed);
        info.status = None;
        assert_eq!(info.index_status(), IndexStatus::Unknown);
    }

    #[test]
    fn saved_policy_and_missing_storage_have_distinct_states() {
        let mut info = indexed_info();
        info.indexed = false;
        assert_eq!(info.index_status(), IndexStatus::Missing);
        info.index_policy = WorkspaceIndexPolicy::Disabled;
        assert_eq!(info.index_status(), IndexStatus::Disabled);
        info.index_policy = WorkspaceIndexPolicy::Uninitialized;
        assert_eq!(info.index_status(), IndexStatus::Uninitialized);
    }

    #[test]
    fn incompatibility_takes_precedence_over_policy_and_cached_stats() {
        let mut info = indexed_info();
        info.compatibility = IndexCompatibility::RebuildRequired {
            actual_version: Some(1),
            expected_version: 2,
            reason: "unsupported index version 1; expected 2".into(),
        };
        assert_eq!(info.index_status(), IndexStatus::RebuildRequired);
        info.indexed = false;
        info.index_policy = WorkspaceIndexPolicy::Disabled;
        assert_eq!(info.index_status(), IndexStatus::RebuildRequired);
        let error = info
            .compatibility
            .ensure_compatible()
            .expect_err("rebuild required");
        assert_eq!(error.code(), crate::EngineError::INDEX_INCOMPATIBLE);
        assert_eq!(
            error.message(),
            "This index is incompatible with the current version of zg."
        );
        assert!(
            error
                .help()
                .expect("rebuild guidance")
                .contains("zg --index --rebuild")
        );
        assert!(IndexCompatibility::Unbuilt.ensure_compatible().is_ok());
        assert!(
            IndexCompatibility::Compatible { version: 2 }
                .ensure_compatible()
                .is_ok()
        );
    }

    #[test]
    fn compatibility_serialization_preserves_missing_version_and_rebuild_reason() {
        let compatibility = IndexCompatibility::RebuildRequired {
            actual_version: None,
            expected_version: 2,
            reason: "index version is missing".into(),
        };
        let value = serde_json::to_value(&compatibility).expect("compatibility");
        assert_eq!(value["status"], "rebuild_required");
        assert!(value["actual_version"].is_null());
        assert_eq!(value["expected_version"], 2);
        assert_eq!(
            serde_json::from_value::<IndexCompatibility>(value).expect("round trip"),
            compatibility
        );
    }
}
