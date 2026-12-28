//! High-level Rust API for zvec-grep.
//!
//! Create one [`ZvecGrep`] for a process and call its typed methods. Command
//! dispatch, transport envelopes and adapter composition are not part of this
//! public API.

pub mod api;
pub mod authorization;
pub mod config;
mod domain;
mod error;
mod extraction;
mod file_selection;
mod models;
mod pipelines;
mod service;
mod storage;
mod utils;
mod workspace;

use api::{
    context::{ContextOptions, ContextResult, PreparedContext},
    definitions::{DefinitionOptions, DefinitionResult},
    files::{FilesOptions, FilesResult},
    index::{IndexOptions, IndexResult},
    info::{DropResult, InfoOptions, InfoResult},
    paths::{PathLookupResult, PathsOptions, PathsResult},
    relationships::{Direction, GraphEdgeKind, RelationshipOptions, RelationshipResult},
};

pub use error::{EngineError, EngineResult, ErrorReport, ErrorSite};

/// Process-level resource counts used by resident daemon diagnostics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EngineRuntimeSnapshot {
    pub loaded_models: usize,
    pub active_model_leases: usize,
}

/// Reusable zvec-grep engine. One instance may serve multiple workspaces.
#[derive(Clone, Debug)]
pub struct ZvecGrep {
    service: service::EngineService,
}

/// A watch session and the saved selection rules used to register it.
pub struct WorkspaceWatch {
    pub session: std::sync::Arc<dyn zg_host_native::WorkspaceWatchSessionPort>,
    pub scan: api::index::options::ScanRules,
    pub images_enabled: bool,
}

#[allow(clippy::missing_errors_doc)]
impl ZvecGrep {
    #[must_use]
    pub fn new() -> Self {
        Self {
            service: service::EngineService::new(),
        }
    }

    pub async fn context(&self, options: ContextOptions) -> EngineResult<ContextResult> {
        self.service
            .context(options, None)
            .await
            .map_err(|error| error.report_here())
    }

    /// Run the process-level rg interface once, before starting a logger or runtime.
    /// Use [`Self::context`] with `rg` enabled for structured results.
    #[must_use]
    pub fn run_pattern_cli(args: &[std::ffi::OsString]) -> std::process::ExitCode {
        zg_pattern::run_pattern_cli(
            args,
            |root| Ok(workspace::location::storage_exclusions(root)?),
            pipelines::direct_search::register_pdf_source,
        )
    }

    /// Enumerates current files without reading source contents or opening an index.
    pub async fn files(&self, options: FilesOptions) -> EngineResult<FilesResult> {
        pipelines::pattern_search::files::list(options)
            .await
            .map_err(|error| error.report_here())
    }

    /// Looks up current file paths without reading their contents or opening an index.
    pub async fn paths(&self, options: PathsOptions) -> EngineResult<PathsResult> {
        self.service
            .paths(options)
            .await
            .map_err(|error| error.report_here())
    }

    /// Resolves path-shaped queries against current file names, then literal source text.
    pub async fn lookup_path(&self, options: PathsOptions) -> EngineResult<PathLookupResult> {
        self.service
            .lookup_path(options)
            .await
            .map_err(|error| error.report_here())
    }

    /// Queries an index after a resident coordinator has completed its refresh.
    /// The caller must drain delivered watcher events and wait for indexing
    /// before each call. OS notifications still in flight are outside that
    /// guarantee. No disk freshness scan is repeated here; the request's
    /// refresh policy still controls whether an active writer may be borrowed.
    pub async fn context_after_refresh(
        &self,
        options: ContextOptions,
    ) -> EngineResult<ContextResult> {
        if options.rg {
            return self.context(options).await;
        }
        self.prepared_context_after_refresh(options.prepare_for_refresh().await?)
            .await
    }

    /// Run a query prepared with [`ContextOptions::prepare_for_refresh`] before
    /// the coordinator waited for indexing. File inputs are never reopened.
    pub async fn prepared_context_after_refresh(
        &self,
        prepared: PreparedContext,
    ) -> EngineResult<ContextResult> {
        self.service
            .context(prepared.options, Some(prepared.request))
            .await
            .map_err(|error| error.report_here())
    }

    pub async fn index(&self, options: IndexOptions) -> EngineResult<IndexResult> {
        self.service
            .index(options)
            .await
            .map_err(|error| error.report_here())
    }

    /// Resolves an index's model using saved metadata, caller configuration and scan rules.
    /// Does not create an index, acquire models or download files.
    pub async fn resolve_index_embedding(
        &self,
        options: IndexOptions,
    ) -> EngineResult<api::index::embedding::EmbeddingSelection> {
        self.resolve_index_build_embedding(options)
            .await?
            .ok_or_else(|| {
                EngineError::unsupported("vector search is not enabled for this workspace index")
                    .report_here()
            })
    }

    /// Resolves a model for building or refreshing an index that uses embeddings.
    /// Graph-only builds return `None` without loading models or scanning files.
    pub async fn resolve_index_build_embedding(
        &self,
        options: IndexOptions,
    ) -> EngineResult<Option<api::index::embedding::EmbeddingSelection>> {
        self.service
            .resolve_index_build_embedding(options)
            .await
            .map_err(|error| error.report_here())
    }

    /// Find exact symbol locations and signatures using the index or an on-demand source scan.
    pub async fn find_definition(
        &self,
        options: DefinitionOptions,
    ) -> EngineResult<DefinitionResult> {
        self.service
            .find_definition(options)
            .await
            .map_err(|error| error.report_here())
    }

    /// Finds incoming calls for matching symbol definitions in an existing index.
    pub async fn callers(
        &self,
        mut options: RelationshipOptions,
    ) -> EngineResult<RelationshipResult> {
        options.kinds = Some(vec![GraphEdgeKind::Calls]);
        self.relationships(Direction::In, options).await
    }

    /// Finds outgoing calls for matching symbol definitions in an existing index.
    pub async fn callees(
        &self,
        mut options: RelationshipOptions,
    ) -> EngineResult<RelationshipResult> {
        options.kinds = Some(vec![GraphEdgeKind::Calls]);
        self.relationships(Direction::Out, options).await
    }

    /// Finds persisted relationships in the requested direction and edge types.
    pub async fn relationships(
        &self,
        direction: Direction,
        options: RelationshipOptions,
    ) -> EngineResult<RelationshipResult> {
        self.service
            .relationships(direction, options)
            .await
            .map_err(|error| error.report_here())
    }

    pub async fn info(&self, options: InfoOptions) -> EngineResult<InfoResult> {
        self.service
            .info(options)
            .await
            .map_err(|error| error.report_here())
    }

    /// Lists index model choices without loading models, downloading or writing state.
    pub async fn index_setup(
        &self,
        options: api::index::setup::IndexSetupOptions,
    ) -> EngineResult<api::index::setup::IndexSetup> {
        self.service
            .index_setup(options)
            .await
            .map_err(|error| error.report_here())
    }

    /// Watches a workspace using its saved, resolved file selection.
    /// The caller owns the returned session and schedules incremental indexing.
    pub async fn watch_workspace(
        &self,
        root: &std::path::Path,
        control: &zg_host_native::TaskControl,
    ) -> EngineResult<std::sync::Arc<dyn zg_host_native::WorkspaceWatchSessionPort>> {
        Ok(self
            .watch_workspace_with_rules(root, control)
            .await?
            .session)
    }

    /// Returns the exact rules supplied to the native watcher with its session.
    pub async fn watch_workspace_with_rules(
        &self,
        root: &std::path::Path,
        control: &zg_host_native::TaskControl,
    ) -> EngineResult<WorkspaceWatch> {
        use zg_host_native::WorkspaceWatcherFactoryPort;

        let info = self
            .info(InfoOptions {
                root: Some(root.to_path_buf()),
                include_status: false,
                include_counts: false,
            })
            .await?;
        info.compatibility
            .ensure_compatible()
            .map_err(|error| error.with_workspace_root(&info.root))?;
        if !info.indexed {
            return Err(EngineError::invalid_argument(
                "workspace must have an index before it can be watched",
            ));
        }
        let workspace = info
            .workspace_index
            .ok_or_else(|| EngineError::invalid_argument("workspace configuration is missing"))?;
        let root = file_selection::ScanPolicy::root_spec(
            &workspace.root,
            &workspace.scan,
            workspace.image_embedding.is_some(),
        )?;
        let session = zg_host_native::NativeWatcherFactory::default()
            .watch(&zg_host_native::WatchRequest { root }, control)
            .await
            .map_err(pipelines::indexing::pipeline::map_host_error)?;
        Ok(WorkspaceWatch {
            session,
            scan: workspace.scan,
            images_enabled: workspace.image_embedding.is_some(),
        })
    }

    pub async fn drop_index(&self, options: InfoOptions) -> EngineResult<DropResult> {
        self.service
            .drop_index(options)
            .await
            .map_err(|error| error.report_here())
    }

    pub fn close(&self) {
        self.service.close();
    }

    /// Freezes resident model pool capacities from the server's environment.
    /// Call before serving requests; client concurrency cannot resize these pools.
    /// Native models and libraries are still loaded only when first used.
    ///
    /// # Errors
    ///
    /// Returns an error if the engine is closed or has already acquired models.
    pub fn enable_server_model_pools(&self) -> EngineResult<()> {
        self.service
            .enable_server_model_pools()
            .map_err(|error| error.report_here())
    }

    /// Reuses index read handles between requests, closing them after 60 idle seconds.
    /// Workspace writes retire cached handles before opening writable storage.
    /// Repeated calls are idempotent; ordinary engine instances remain uncached.
    ///
    /// # Errors
    ///
    /// Returns an error if the engine is closed or cache maintenance cannot start.
    pub fn enable_read_session_cache(&self) -> EngineResult<()> {
        self.service
            .enable_read_session_cache()
            .map_err(|error| error.report_here())
    }

    #[must_use]
    pub fn runtime_snapshot(&self) -> EngineRuntimeSnapshot {
        self.service.runtime_snapshot()
    }
}

impl Default for ZvecGrep {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared storage location resolution and registration for execution adapters.
pub use workspace::location as workspace_location;

#[cfg(test)]
mod tests {
    use super::{EngineRuntimeSnapshot, ZvecGrep};

    #[test]
    fn fresh_engine_reports_an_empty_process_runtime() {
        assert_eq!(
            ZvecGrep::new().runtime_snapshot(),
            EngineRuntimeSnapshot {
                loaded_models: 0,
                active_model_leases: 0,
            }
        );
    }
}
