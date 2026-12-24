use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use crate::{
    EngineError,
    api::{
        context::{ContextOptions, ContextResult},
        definitions::{DefinitionOptions, DefinitionResult},
        index::{IndexOptions, IndexResult},
        info::{DropResult, InfoOptions, InfoResult},
        relationships::{Direction, RelationshipOptions, RelationshipResult},
    },
    models::ModelRuntimeManager,
    pipelines::{
        definitions, direct_search::DirectSearchService, indexed_search,
        indexing::service::WorkspaceIndexService, relationships,
    },
    storage::read_session::ReadSessionCache,
};

#[derive(Clone, Debug)]
pub(crate) struct EngineService {
    direct_search: DirectSearchService,
    indexing: WorkspaceIndexService,
    models: ModelRuntimeManager,
    read_sessions: Arc<Mutex<Option<ReadSessionCache>>>,
    closed: Arc<AtomicBool>,
}

impl EngineService {
    pub(crate) fn enable_server_model_pools(&self) -> Result<(), EngineError> {
        self.ensure_open()?;
        self.models
            .enable_server_mode()
            .map_err(crate::models::ModelError::into_engine_error)
    }

    #[must_use]
    pub(crate) fn new() -> Self {
        let indexing = WorkspaceIndexService::new();
        Self {
            direct_search: DirectSearchService::new().with_writers(indexing.writers.clone()),
            indexing,
            models: ModelRuntimeManager::new(),
            read_sessions: Arc::new(Mutex::new(None)),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Retrieves context from an index or, when `rg` is enabled, embedded ripgrep.
    ///
    /// # Errors
    ///
    /// Returns an engine error when the request is invalid or its selected
    /// retrieval mode is unavailable.
    pub(crate) async fn context(
        &self,
        options: ContextOptions,
    ) -> Result<ContextResult, EngineError> {
        self.context_with_refresh(options, false).await
    }

    pub(crate) async fn context_after_refresh(
        &self,
        options: ContextOptions,
    ) -> Result<ContextResult, EngineError> {
        self.context_with_refresh(options, true).await
    }

    async fn context_with_refresh(
        &self,
        options: ContextOptions,
        refresh_completed: bool,
    ) -> Result<ContextResult, EngineError> {
        self.ensure_open()?;
        options.validate_file_selection()?;
        if options.rg {
            self.direct_search.context(options).await
        } else {
            let cache = self.read_session_cache();
            indexed_search::service::context(
                &self.indexing,
                &self.models,
                &options,
                cache.as_ref(),
                refresh_completed,
            )
            .await
        }
    }

    pub(crate) async fn find_definition(
        &self,
        options: DefinitionOptions,
    ) -> Result<DefinitionResult, EngineError> {
        self.ensure_open()?;
        definitions::service::find_definition(
            &self.indexing,
            self.direct_search.pattern(),
            &options,
            self.read_session_cache().as_ref(),
        )
        .await
    }

    pub(crate) async fn relationships(
        &self,
        direction: Direction,
        options: RelationshipOptions,
    ) -> Result<RelationshipResult, EngineError> {
        self.ensure_open()?;
        relationships::service::query(
            &self.indexing,
            self.direct_search.pattern(),
            &options,
            self.read_session_cache().as_ref(),
            direction,
        )
        .await
    }

    fn read_session_cache(&self) -> Option<ReadSessionCache> {
        self.read_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Creates or refreshes the workspace index.
    ///
    /// # Errors
    ///
    /// Returns an engine error when indexing fails or no storage backend is configured.
    pub(crate) async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
        self.ensure_open()?;
        self.indexing.index(&self.models, options).await
    }

    pub(crate) async fn resolve_index_embedding(
        &self,
        options: IndexOptions,
    ) -> Result<crate::api::index::embedding::EmbeddingSelection, EngineError> {
        self.ensure_open()?;
        crate::pipelines::indexing::service::resolve_index_embedding(options).await
    }

    pub(crate) async fn paths(
        &self,
        options: crate::api::paths::PathsOptions,
    ) -> crate::EngineResult<crate::api::paths::PathsResult> {
        self.ensure_open()?;
        crate::pipelines::path_search::search(options).await
    }

    pub(crate) async fn lookup_path(
        &self,
        options: crate::api::paths::PathsOptions,
    ) -> crate::EngineResult<crate::api::paths::PathLookupResult> {
        self.ensure_open()?;
        crate::pipelines::path_search::lookup(&self.direct_search, options).await
    }

    /// Returns workspace index metadata and status.
    ///
    /// # Errors
    ///
    /// Returns an engine error when workspace metadata or status cannot be read.
    pub(crate) async fn info(&self, options: InfoOptions) -> Result<InfoResult, EngineError> {
        self.ensure_open()?;
        self.indexing.info(options).await
    }

    pub(crate) async fn index_setup(
        &self,
        options: crate::api::index::setup::IndexSetupOptions,
    ) -> Result<crate::api::index::setup::IndexSetup, EngineError> {
        self.ensure_open()?;
        crate::pipelines::indexing::setup::index_setup(options).await
    }

    /// Drops the persisted workspace index.
    ///
    /// # Errors
    ///
    /// Returns an engine error when index removal fails or no storage backend is configured.
    pub(crate) async fn drop_index(&self, options: InfoOptions) -> Result<DropResult, EngineError> {
        self.ensure_open()?;
        self.indexing.drop_index(&options).await
    }

    /// Closes this service and rejects subsequent requests.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(cache) = self
            .read_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            cache.close();
        }
        self.models.close();
    }

    pub(crate) fn enable_read_session_cache(&self) -> Result<(), EngineError> {
        let mut cache = self
            .read_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.ensure_open()?;
        if cache.is_none() {
            *cache = Some(
                ReadSessionCache::new(std::time::Duration::from_secs(60)).map_err(|error| {
                    EngineError::from_io("start index read cache maintenance", &error)
                })?,
            );
        }
        Ok(())
    }

    pub(crate) fn runtime_snapshot(&self) -> crate::EngineRuntimeSnapshot {
        let models = self.models.snapshot();
        crate::EngineRuntimeSnapshot {
            loaded_models: models.cached_runtimes,
            active_model_leases: models.active_leases,
        }
    }

    fn ensure_open(&self) -> Result<(), EngineError> {
        if self.closed.load(Ordering::Acquire) {
            Err(
                EngineError::resource_closed("engine instance has been closed")
                    .with_help("Create a new ZvecGrep instance before sending another request."),
            )
        } else {
            Ok(())
        }
    }
}
