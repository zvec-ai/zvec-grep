//! Process-level ownership and reuse of model runtimes.

use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    fmt,
    hash::{Hash, Hasher},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use super::compute::ModelComputeRuntime;
use super::concurrency::{batch_concurrency, is_llama, is_transformers, local_runtime_limit};
use super::llama_config::{LlamaResources, LlamaSettings};
use crate::domain::{
    Content,
    model::{Device, EmbeddingModelInfo, EmbeddingResult, HttpEmbeddingConfig, ModelConfig},
};
use crate::models::{
    backends::{create_embedding_model, create_layout_model},
    spi::{
        EmbeddingConcurrencyDefaults, EmbeddingModel, EmbeddingOptions, EmbeddingPrepareOptions,
        LayoutImage, LayoutModel, LayoutModelConfig, LayoutOptions, LayoutRegion, ModelError,
        ModelExecutionStats, ModelProgressReporter,
    },
};

type ModelFactory = dyn Fn(
        ModelRuntimeRequest,
        ModelComputeRuntime,
        usize,
        Option<Arc<LlamaResources>>,
    ) -> Result<Arc<dyn EmbeddingModel>, ModelError>
    + Send
    + Sync;

/// Shared owner for model runtimes used by one `ZvecGrep` process instance.
#[derive(Clone)]
pub(crate) struct ModelRuntimeManager {
    inner: Arc<ManagerInner>,
}

struct ManagerInner {
    factory: Arc<ModelFactory>,
    compute_runtime: ModelComputeRuntime,
    state: Mutex<ManagerState>,
    policy: CachePolicy,
    default_ort_sessions: usize,
    llama_settings: LlamaSettings,
}

#[derive(Default)]
struct ManagerState {
    closed: bool,
    entries: HashMap<ModelRuntimeKey, CachedRuntime>,
    maintenance: Option<SyncSender<()>>,
    server_ort_sessions: Option<usize>,
    server_llama: Option<Arc<LlamaResources>>,
}

#[derive(Clone, Copy)]
struct CachePolicy {
    idle_timeout: Duration,
    local_embeddings: usize,
    remote_embeddings: usize,
    layouts: usize,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_mins(15),
            local_embeddings: 2,
            remote_embeddings: 2,
            layouts: 1,
        }
    }
}

struct CachedRuntime {
    entry: Arc<ModelRuntimeEntry>,
    // Protected by the manager lock, together with lease acquisition and release.
    idle_since: Option<Instant>,
}

impl CachedRuntime {
    fn evictable_since(&self) -> Option<Instant> {
        self.idle_since.filter(|_| {
            self.entry.leases.load(Ordering::Acquire) == 0
                && self.entry.runtime.active_operations.load(Ordering::Acquire) == 0
        })
    }
}

struct ModelRuntimeEntry {
    runtime: Arc<ModelRuntime>,
    leases: AtomicUsize,
}

struct ModelRuntime {
    model: RuntimeModel,
    active_operations: AtomicUsize,
    // Backends with a local runtime limit share admission across leases.
    batch_permits: Option<Arc<Semaphore>>,
}

enum RuntimeModel {
    Embedding(Arc<dyn EmbeddingModel>),
    Layout(Arc<dyn LayoutModel>),
}

impl RuntimeModel {
    fn embedding(&self) -> &Arc<dyn EmbeddingModel> {
        let Self::Embedding(model) = self else {
            unreachable!("embedding lease owns an embedding backend");
        };
        model
    }

    fn operation_limits(
        &self,
        reference: &str,
        requested: Option<usize>,
        local_limit: Option<usize>,
    ) -> (usize, usize) {
        let Self::Embedding(model) = self else {
            return (1, 1);
        };
        let requested = resolve_embedding_concurrency(
            local_runtime_limit(reference, requested).or(requested),
            model.concurrency_defaults(),
        );
        let concurrency = model.execution_concurrency(requested).max(1);
        let admission = if local_limit.is_some() {
            batch_concurrency(reference, local_limit).unwrap_or(concurrency)
        } else {
            model.admission_concurrency(concurrency)
        }
        .clamp(1, Semaphore::MAX_PERMITS);
        (concurrency, admission)
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum RuntimeKind {
    LocalEmbedding,
    RemoteEmbedding,
    Layout,
}

impl CachePolicy {
    fn capacity(self, kind: RuntimeKind) -> usize {
        match kind {
            RuntimeKind::LocalEmbedding => self.local_embeddings,
            RuntimeKind::RemoteEmbedding => self.remote_embeddings,
            RuntimeKind::Layout => self.layouts,
        }
    }
}

/// Configuration that determines whether two callers may share one model.
pub(crate) struct ModelRuntimeRequest {
    reference: String,
    options: ModelConfig,
    cache_dir: Option<PathBuf>,
    embedding_concurrency: Option<usize>,
}

impl ModelRuntimeRequest {
    pub(crate) fn new(
        reference: impl Into<String>,
        options: ModelConfig,
        embedding_concurrency: Option<usize>,
    ) -> Self {
        Self {
            reference: reference.into(),
            options,
            cache_dir: None,
            embedding_concurrency,
        }
    }

    pub(crate) fn with_cache_dir(mut self, cache_dir: Option<PathBuf>) -> Self {
        self.cache_dir = cache_dir;
        self
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct ModelRuntimeKey {
    kind: RuntimeKind,
    reference: String,
    api_key_fingerprint: Option<u64>,
    headers_fingerprint: Option<u64>,
    endpoint: Option<String>,
    http: Option<HttpEmbeddingConfig>,
    model_cache_dir: Option<PathBuf>,
    device: Option<Device>,
    local_limit: Option<usize>,
    ort_sessions: Option<usize>,
    llama_contexts: Option<usize>,
}

/// Embedding operations on a counted runtime handle.
pub(crate) struct ModelRuntimeLease {
    inner: RuntimeLease,
}

/// Task-independent runtime ownership and admission. It exposes no model methods.
struct RuntimeLease {
    key: ModelRuntimeKey,
    entry: Arc<ModelRuntimeEntry>,
    manager: Weak<ManagerInner>,
    operation: Arc<OperationConcurrency>,
}

/// Layout inference shares runtime ownership and admission with embedding,
/// while exposing only the page-image/region contract.
pub(crate) struct LayoutRuntimeLease {
    inner: RuntimeLease,
}

struct OperationConcurrency {
    scope: Arc<()>,
    /// Native execution budget passed to the backend.
    limit: usize,
    /// Active plus prepared/queued requests admitted by this operation.
    admission: usize,
    permits: Arc<Semaphore>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ModelRuntimeSnapshot {
    pub(crate) cached_runtimes: usize,
    pub(crate) active_leases: usize,
    pub(crate) active_embeddings: usize,
}

impl ModelRuntimeManager {
    pub(crate) fn new() -> Self {
        Self::with_factory(|request, compute, sessions, llama| {
            create_embedding_model(
                &request.reference,
                Some(request.options),
                request.cache_dir,
                compute,
                sessions,
                llama,
            )
        })
    }

    fn with_factory(
        factory: impl Fn(
            ModelRuntimeRequest,
            ModelComputeRuntime,
            usize,
            Option<Arc<LlamaResources>>,
        ) -> Result<Arc<dyn EmbeddingModel>, ModelError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self::with_policy(Arc::new(factory), CachePolicy::default())
    }

    fn with_policy(factory: Arc<ModelFactory>, policy: CachePolicy) -> Self {
        let compute_runtime = ModelComputeRuntime::shared();
        // Freeze process compute settings before a daemon accepts requests, but
        // keep native library loading lazy (including retrieve-only installs).
        super::ort_config::thread_budget();
        Self {
            inner: Arc::new(ManagerInner {
                factory,
                compute_runtime,
                state: Mutex::new(ManagerState::default()),
                policy,
                default_ort_sessions: super::ort_config::default_sessions(),
                llama_settings: LlamaSettings::capture(),
            }),
        }
    }

    /// Resident callers share fixed model pools captured from the server's
    /// startup environment. Request concurrency only limits execution.
    pub(crate) fn enable_server_mode(&self) -> Result<(), ModelError> {
        self.set_server_pool_capacity(self.inner.default_ort_sessions)
    }

    fn set_server_pool_capacity(&self, sessions: usize) -> Result<(), ModelError> {
        let sessions = super::ort_config::session_count(sessions);
        let mut state = self.lock_state();
        if state.closed {
            return Err(manager_closed());
        }
        if state.server_ort_sessions == Some(sessions) {
            return Ok(());
        }
        if !state.entries.is_empty() {
            return Err(ModelError::invalid_argument(
                "Server model pools must be configured before acquiring models",
            ));
        }
        state.server_ort_sessions = Some(sessions.max(1));
        let settings = self.inner.llama_settings;
        state.server_llama = Some(settings.resources(settings.server_contexts));
        Ok(())
    }

    /// Returns a counted lease, reusing an existing runtime with the same key.
    pub(crate) fn acquire(
        &self,
        request: ModelRuntimeRequest,
    ) -> Result<ModelRuntimeLease, ModelError> {
        let key = ModelRuntimeKey::for_embedding(&request);
        self.acquire_runtime(request, key)
            .map(|inner| ModelRuntimeLease { inner })
    }

    pub(crate) fn acquire_layout(
        &self,
        config: LayoutModelConfig,
    ) -> Result<LayoutRuntimeLease, ModelError> {
        let request = ModelRuntimeRequest::new(
            crate::models::catalog::layout::PP_S_REFERENCE,
            ModelConfig {
                device: Some(Device::Cpu),
                ..ModelConfig::default()
            },
            Some(1),
        )
        .with_cache_dir(config.cache_dir);
        let key = ModelRuntimeKey::new(&request, RuntimeKind::Layout);
        self.acquire_runtime(request, key)
            .map(|inner| LayoutRuntimeLease { inner })
    }

    fn acquire_runtime(
        &self,
        request: ModelRuntimeRequest,
        mut key: ModelRuntimeKey,
    ) -> Result<RuntimeLease, ModelError> {
        let embedding_concurrency = request.embedding_concurrency;
        validate_embedding_concurrency(embedding_concurrency)?;
        if key.kind == RuntimeKind::Layout {
            key.local_limit = Some(1);
        }
        // Declare retired handles before the guard so even an error releases the
        // manager lock before running native model destructors.
        let mut retired = Vec::new();
        let mut state = self.lock_state();
        if state.closed {
            return Err(manager_closed());
        }
        if is_transformers(&key.reference) {
            key.ort_sessions = Some(state.server_ort_sessions.unwrap_or_else(|| {
                super::ort_config::session_count(
                    embedding_concurrency.unwrap_or(self.inner.default_ort_sessions),
                )
            }));
        }
        let llama = is_llama(&key.reference)
            .then(|| self.inner.llama_resources(&state, embedding_concurrency));
        key.llama_contexts = llama.as_ref().map(|resources| resources.contexts);
        self.inner.start_maintenance(&mut state)?;
        retired.extend(state.retire_idle(self.inner.policy, Instant::now()));

        let entry = if let Some(cached) = state.entries.get_mut(&key) {
            cached.idle_since = None;
            Arc::clone(&cached.entry)
        } else {
            // Model construction is intentionally performed while holding the
            // short-lived manager lock. Backends load heavy resources lazily,
            // so this guarantees a single instance without blocking on I/O.
            let model = match key.kind {
                RuntimeKind::LocalEmbedding | RuntimeKind::RemoteEmbedding => {
                    RuntimeModel::Embedding((self.inner.factory)(
                        request,
                        self.inner.compute_runtime.clone(),
                        key.ort_sessions.unwrap_or(1),
                        llama,
                    )?)
                }
                RuntimeKind::Layout => RuntimeModel::Layout(create_layout_model(
                    &key.reference,
                    LayoutModelConfig {
                        cache_dir: request.cache_dir,
                    },
                    self.inner.compute_runtime.clone(),
                )?),
            };
            let entry = Arc::new(ModelRuntimeEntry {
                runtime: Arc::new(ModelRuntime {
                    model,
                    active_operations: AtomicUsize::new(0),
                    batch_permits: key.local_limit.is_some().then(|| {
                        Arc::new(Semaphore::new(
                            batch_concurrency(&key.reference, key.local_limit).unwrap_or(1),
                        ))
                    }),
                }),
                leases: AtomicUsize::new(0),
            });
            state.entries.insert(
                key.clone(),
                CachedRuntime {
                    entry: Arc::clone(&entry),
                    idle_since: None,
                },
            );
            entry
        };
        let (concurrency, admission) = entry.runtime.model.operation_limits(
            &key.reference,
            embedding_concurrency,
            key.local_limit,
        );
        if embedding_concurrency.is_some_and(|value| value != concurrency) {
            tracing::info!(
                model = key.reference,
                requested = embedding_concurrency,
                effective = concurrency,
                "Embedding concurrency capped by backend resources"
            );
        }
        entry.leases.fetch_add(1, Ordering::AcqRel);
        retired.extend(state.retire_idle(self.inner.policy, Instant::now()));
        state.wake_maintenance();
        let permits = entry.runtime.batch_permits.clone().unwrap_or_else(|| {
            // Preserve the requested budget without overflowing Tokio's permit counter.
            Arc::new(Semaphore::new(admission))
        });
        let lease = RuntimeLease {
            key,
            entry,
            manager: Arc::downgrade(&self.inner),
            operation: Arc::new(OperationConcurrency {
                scope: Arc::new(()),
                limit: concurrency,
                admission,
                permits,
            }),
        };
        drop(state);
        drop(retired);
        Ok(lease)
    }

    /// Stops new acquisitions and retires runtimes without active leases.
    pub(crate) fn close(&self) {
        let mut state = self.lock_state();
        state.closed = true;
        // Disconnecting the channel stops maintenance without retaining the manager
        // or waiting for model destructors while holding its state lock.
        state.maintenance.take();
        let retired = state.retire_idle(self.inner.policy, Instant::now());
        drop(state);
        drop(retired);
    }

    pub(crate) fn snapshot(&self) -> ModelRuntimeSnapshot {
        let state = self.lock_state();
        ModelRuntimeSnapshot {
            cached_runtimes: state.entries.len(),
            active_leases: state
                .entries
                .values()
                .map(|cached| cached.entry.leases.load(Ordering::Acquire))
                .sum(),
            active_embeddings: state
                .entries
                .values()
                .filter(|cached| matches!(cached.entry.runtime.model, RuntimeModel::Embedding(_)))
                .map(|cached| {
                    cached
                        .entry
                        .runtime
                        .active_operations
                        .load(Ordering::Acquire)
                })
                .sum(),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, ManagerState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl ManagerState {
    fn retire_idle(&mut self, policy: CachePolicy, now: Instant) -> Vec<Arc<ModelRuntimeEntry>> {
        let mut candidates = self
            .entries
            .iter()
            .filter_map(|(key, cached)| {
                cached
                    .evictable_since()
                    .map(|idle_since| (key.clone(), idle_since))
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable_by_key(|(_, idle_since)| *idle_since);
        let mut retired = Vec::new();
        for (key, idle_since) in candidates {
            if !self.closed
                && now.saturating_duration_since(idle_since) < policy.idle_timeout
                && self
                    .entries
                    .keys()
                    .filter(|candidate| candidate.kind == key.kind)
                    .count()
                    <= policy.capacity(key.kind)
            {
                continue;
            }
            if let Some(cached) = self.entries.remove(&key) {
                retired.push(cached.entry);
            }
        }
        retired
    }

    fn next_idle_deadline(&self, policy: CachePolicy) -> Option<Instant> {
        self.entries
            .values()
            .filter_map(CachedRuntime::evictable_since)
            .map(|idle_since| idle_since + policy.idle_timeout)
            .min()
    }

    fn wake_maintenance(&self) {
        if let Some(sender) = &self.maintenance {
            // One pending wakeup is sufficient; release/acquire must never block.
            let _ = sender.try_send(());
        }
    }
}

impl ManagerInner {
    fn llama_resources(
        &self,
        state: &ManagerState,
        requested: Option<usize>,
    ) -> Arc<LlamaResources> {
        state
            .server_llama
            .clone()
            .unwrap_or_else(|| self.llama_settings.resources(requested.unwrap_or(1)))
    }

    fn start_maintenance(self: &Arc<Self>, state: &mut ManagerState) -> Result<(), ModelError> {
        if state.maintenance.is_none() {
            let (sender, receiver) = mpsc::sync_channel(1);
            let weak = Arc::downgrade(self);
            // A native waiter also works for synchronous callers and engines used
            // across multiple Tokio runtimes. It owns no strong manager reference.
            std::thread::Builder::new()
                .name("model-cache".into())
                .spawn(move || maintain_cache(&weak, &receiver))
                .map_err(|error| {
                    ModelError::internal("Unable to start model cache maintenance")
                        .with_cause(error)
                })?;
            state.maintenance = Some(sender);
        }
        Ok(())
    }
}

fn maintain_cache(manager: &Weak<ManagerInner>, receiver: &Receiver<()>) {
    loop {
        let Some(inner) = manager.upgrade() else {
            return;
        };
        let mut state = inner.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return;
        }
        let retired = state.retire_idle(inner.policy, Instant::now());
        // Native work may outlive its last caller. Its completion wakes maintenance;
        // an expired idle timestamp must not keep polling an ineligible entry.
        let deadline = state.next_idle_deadline(inner.policy);
        drop(state);
        drop(inner);
        drop(retired);
        // With no idle model there is no timer. Closing or dropping the manager
        // disconnects the channel and wakes this thread immediately.
        match deadline {
            Some(deadline) => {
                match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            None => {
                if receiver.recv().is_err() {
                    return;
                }
            }
        }
    }
}

impl Default for ModelRuntimeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for ModelRuntimeManager {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelRuntimeManager")
            .field("snapshot", &self.snapshot())
            .finish_non_exhaustive()
    }
}

impl ModelRuntimeLease {
    /// Endpoint supplied when acquiring this runtime, after caller-side resolution.
    #[cfg(test)]
    pub(crate) fn configured_endpoint(&self) -> Option<&str> {
        self.inner.key.endpoint.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn configured_http(&self) -> Option<&HttpEmbeddingConfig> {
        self.inner.key.http.as_ref()
    }

    pub(crate) fn matches_query_request(&self, request: &ModelRuntimeRequest) -> bool {
        // Queries may borrow writer storage while using a separate native budget.
        let mut key = ModelRuntimeKey::for_embedding(request);
        key.local_limit = self.inner.key.local_limit;
        key.ort_sessions = self.inner.key.ort_sessions;
        key.llama_contexts = self.inner.key.llama_contexts;
        self.inner.key == key
    }

    pub(crate) fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
        self.inner
            .entry
            .runtime
            .model
            .embedding()
            .concurrency_defaults()
    }

    pub(crate) fn execution_concurrency(&self) -> usize {
        self.inner.operation.limit
    }

    pub(crate) fn admission_concurrency(&self) -> usize {
        self.inner.operation.admission
    }

    pub(crate) fn execution_stats(&self) -> Option<ModelExecutionStats> {
        self.inner.entry.runtime.model.embedding().execution_stats()
    }

    pub(crate) fn index_batch_concurrency(&self, requested: Option<usize>) -> Option<usize> {
        if is_transformers(&self.inner.key.reference) || is_llama(&self.inner.key.reference) {
            Some(self.admission_concurrency())
        } else {
            batch_concurrency(&self.inner.key.reference, requested)
        }
    }

    pub(crate) fn info(&self) -> &EmbeddingModelInfo {
        self.inner.entry.runtime.model.embedding().info()
    }

    pub(crate) async fn prepare(
        &self,
        mut options: EmbeddingPrepareOptions,
        progress: Option<ModelProgressReporter>,
    ) -> Result<(), ModelError> {
        options.execution_lease = Some(Arc::new(ActiveOperationGuard::new(
            Arc::clone(&self.inner.entry.runtime),
            self.inner.manager.clone(),
            None,
        )));
        if let Some(reporter) = progress {
            let model_progress = options.on_progress.take();
            let concurrency = self.inner.operation.limit;
            options.on_progress = Some(Arc::new(move |progress| {
                if let Some(model_progress) = &model_progress {
                    model_progress(progress.clone());
                }
                reporter.report(progress, concurrency);
            }));
        }
        self.inner
            .entry
            .runtime
            .model
            .embedding()
            .prepare(options)
            .await?;
        tracing::debug!(
            model = self.inner.key.reference,
            execution_concurrency = self.execution_concurrency(),
            admission_concurrency = self.admission_concurrency(),
            stats = ?self.execution_stats(),
            "Prepared embedding runtime"
        );
        Ok(())
    }

    pub(crate) async fn embed(
        &self,
        inputs: &[Vec<Content>],
        mut options: EmbeddingOptions,
        progress: Option<ModelProgressReporter>,
    ) -> Result<EmbeddingResult, ModelError> {
        let permit = self
            .inner
            .acquire_operation_permit(options.signal.as_ref())
            .await?;
        options.execution_lease = Some(Arc::new(ActiveOperationGuard::new(
            Arc::clone(&self.inner.entry.runtime),
            self.inner.manager.clone(),
            Some(permit),
        )));
        options.execution_concurrency = self.execution_concurrency();
        options.execution_scope = Some(Arc::clone(&self.inner.operation.scope));
        if let Some(reporter) = progress {
            let model_progress = options.on_progress.take();
            let operation = Arc::clone(&self.inner.operation);
            options.on_progress = Some(Arc::new(move |progress| {
                if let Some(model_progress) = &model_progress {
                    model_progress(progress.clone());
                }
                reporter.report(progress, operation.limit);
            }));
        }
        self.inner
            .entry
            .runtime
            .model
            .embedding()
            .embed(inputs, options)
            .await
    }
}

impl RuntimeLease {
    async fn acquire_operation_permit(
        &self,
        signal: Option<&CancellationToken>,
    ) -> Result<OwnedSemaphorePermit, ModelError> {
        if let Some(signal) = signal {
            tokio::select! {
                biased;
                () = signal.cancelled() => {
                    Err(ModelError::cancelled(
                        "Model execution was cancelled while waiting for compute capacity",
                    ))
                }
                permit = Arc::clone(&self.operation.permits).acquire_owned() => {
                    permit.map_err(|error| {
                        ModelError::internal(
                            "model concurrency limiter closed unexpectedly",
                        )
                            .with_cause(error)
                    })
                }
            }
        } else {
            Arc::clone(&self.operation.permits)
                .acquire_owned()
                .await
                .map_err(|error| {
                    ModelError::internal("model concurrency limiter closed unexpectedly")
                        .with_cause(error)
                })
        }
    }
}

impl Drop for RuntimeLease {
    fn drop(&mut self) {
        let Some(manager) = self.manager.upgrade() else {
            let previous = self.entry.leases.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(previous > 0, "model runtime lease count underflow");
            return;
        };
        let mut state = manager.state.lock().unwrap_or_else(PoisonError::into_inner);
        // Serialize the final release with acquisition and eviction so an old
        // release cannot mark a newly acquired model idle or retire its replacement.
        let previous = self.entry.leases.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0, "model runtime lease count underflow");
        if previous != 1 {
            return;
        }
        if let Some(cached) = state.entries.get_mut(&self.key)
            && Arc::ptr_eq(&cached.entry, &self.entry)
        {
            cached.idle_since = Some(Instant::now());
        }
        let retired = state.retire_idle(manager.policy, Instant::now());
        state.wake_maintenance();
        drop(state);
        drop(retired);
    }
}

impl LayoutRuntimeLease {
    fn model(&self) -> &Arc<dyn LayoutModel> {
        let RuntimeModel::Layout(model) = &self.inner.entry.runtime.model else {
            unreachable!("layout lease owns a layout backend");
        };
        model
    }

    pub(crate) async fn prepare(&self, mut options: LayoutOptions) -> Result<(), ModelError> {
        options.execution_lease = Some(Arc::new(ActiveOperationGuard::new(
            Arc::clone(&self.inner.entry.runtime),
            self.inner.manager.clone(),
            None,
        )));
        self.model().prepare(options).await
    }

    pub(crate) async fn detect(
        &self,
        image: LayoutImage,
        mut options: LayoutOptions,
    ) -> Result<Vec<LayoutRegion>, ModelError> {
        let permit = self
            .inner
            .acquire_operation_permit(options.signal.as_ref())
            .await?;
        options.execution_lease = Some(Arc::new(ActiveOperationGuard::new(
            Arc::clone(&self.inner.entry.runtime),
            self.inner.manager.clone(),
            Some(permit),
        )));
        self.model().detect(image, options).await
    }
}

struct ActiveOperationGuard {
    runtime: Arc<ModelRuntime>,
    manager: Weak<ManagerInner>,
    _permit: Option<OwnedSemaphorePermit>,
}

impl ActiveOperationGuard {
    fn new(
        runtime: Arc<ModelRuntime>,
        manager: Weak<ManagerInner>,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Self {
        runtime.active_operations.fetch_add(1, Ordering::AcqRel);
        Self {
            runtime,
            manager,
            _permit: permit,
        }
    }
}

impl Drop for ActiveOperationGuard {
    fn drop(&mut self) {
        self.runtime
            .active_operations
            .fetch_sub(1, Ordering::AcqRel);
        if let Some(manager) = self.manager.upgrade() {
            let retired = {
                let mut state = manager.state.lock().unwrap_or_else(PoisonError::into_inner);
                let retired = state.retire_idle(manager.policy, Instant::now());
                state.wake_maintenance();
                retired
            };
            drop(retired);
        }
    }
}

impl ModelRuntimeKey {
    fn for_embedding(request: &ModelRuntimeRequest) -> Self {
        let kind = if request.reference.starts_with("local/") {
            RuntimeKind::LocalEmbedding
        } else {
            RuntimeKind::RemoteEmbedding
        };
        Self::new(request, kind)
    }

    fn new(request: &ModelRuntimeRequest, kind: RuntimeKind) -> Self {
        let options = &request.options;
        Self {
            kind,
            reference: request.reference.clone(),
            api_key_fingerprint: options.api_key.as_deref().map(secret_fingerprint),
            headers_fingerprint: headers_fingerprint(options.headers.header_map()),
            endpoint: options.endpoint.clone(),
            http: options.http.clone(),
            // Remote clients have no local model artifacts.
            model_cache_dir: match kind {
                RuntimeKind::RemoteEmbedding => None,
                RuntimeKind::LocalEmbedding | RuntimeKind::Layout => request.cache_dir.clone(),
            },
            device: options.device,
            local_limit: (!is_transformers(&request.reference))
                .then(|| local_runtime_limit(&request.reference, request.embedding_concurrency))
                .flatten(),
            ort_sessions: None,
            llama_contexts: None,
        }
    }
}

fn secret_fingerprint(secret: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    "zvec-grep-model-runtime-api-key".hash(&mut hasher);
    secret.hash(&mut hasher);
    hasher.finish()
}

/// Header values may be credentials, so the key keeps only a fingerprint.
fn headers_fingerprint(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    if headers.is_empty() {
        return None;
    }
    let mut entries = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_bytes()))
        .collect::<Vec<_>>();
    entries.sort_unstable();
    let mut hasher = DefaultHasher::new();
    "zvec-grep-model-runtime-http-headers".hash(&mut hasher);
    entries.hash(&mut hasher);
    Some(hasher.finish())
}

fn validate_embedding_concurrency(concurrency: Option<usize>) -> Result<(), ModelError> {
    if concurrency == Some(0) {
        return Err(ModelError::new(
            crate::EngineError::INVALID_ARGUMENT,
            "Embedding concurrency must be greater than zero",
            None,
        ));
    }
    Ok(())
}

fn resolve_embedding_concurrency(
    requested: Option<usize>,
    defaults: EmbeddingConcurrencyDefaults,
) -> usize {
    requested.unwrap_or(defaults.initial).max(1)
}

fn manager_closed() -> ModelError {
    ModelError::new(
        crate::EngineError::RESOURCE_CLOSED,
        "embedding model runtime manager has been closed",
        None,
    )
}

#[cfg(test)]
mod tests;
