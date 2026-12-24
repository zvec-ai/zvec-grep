//! Resident workspace runtimes and native watcher orchestration.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use thiserror::Error;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use zg_daemon_protocol::DaemonContextReply;
use zg_engine::{
    EngineError, ErrorSite, WorkspaceWatch, ZvecGrep,
    api::{
        context::{ContextOptions, ContextResult, options::RefreshPolicy},
        definitions::{DefinitionOptions, DefinitionResult},
        index::{
            IndexOptions, IndexResult,
            options::{ScanRules, ScanRulesUpdate, WorkspaceChange as IndexChange},
        },
        info::{DropResult, InfoOptions, InfoResult, result::IndexStatusSnapshot},
        relationships::{Direction, RelationshipOptions, RelationshipResult},
    },
};
use zg_host_native::{
    HostError, HostErrorSite, TaskControl, WorkspaceChange, WorkspaceWatchSessionPort,
};

use crate::job_scheduler::{
    IndexExecutor, IndexJobScheduler, IndexJobSnapshot, JobReason, JobState, SchedulerConfig,
    SchedulerError, SchedulerSnapshot, has_selection_update,
};
mod lifecycle;
use lifecycle::{RuntimeActivity, RuntimeLifecycle};
use zg_transport_mcp::{
    IndexOperationError, IndexOperationProvider, IndexOperationResult, IndexOperationState,
    IndexRuntimeSnapshot,
};

mod freshness;
use freshness::{Freshness, SearchFreshness, WatchSelection};

#[derive(Clone)]
pub(crate) struct WorkspaceRuntimeManager {
    inner: Arc<RuntimeManagerInner>,
}

struct RuntimeManagerInner {
    executor: Arc<dyn IndexExecutor>,
    scheduler: IndexJobScheduler,
    watcher_factory: Arc<dyn RuntimeWatcherFactory>,
    runtimes: Mutex<HashMap<PathBuf, Arc<WorkspaceRuntime>>>,
    shutdown: CancellationToken,
    closed: AtomicBool,
    idle_ttl: Option<std::time::Duration>,
    maintenance: Mutex<Option<JoinHandle<()>>>,
}

struct WorkspaceRuntime {
    lifecycle: Mutex<RuntimeLifecycle>,
    canonical_root: PathBuf,
    index_template: Mutex<IndexOptions>,
    pending_watcher_configuration: Mutex<Option<(uuid::Uuid, IndexOptions)>>,
    index_status: Mutex<CachedIndexStatus>,
    status_inspection: tokio::sync::Mutex<()>,
    watcher: tokio::sync::Mutex<Option<WatcherHandle>>,
    watcher_active: AtomicBool,
    dirty_revision: AtomicU64,
    indexed_revision: AtomicU64,
    freshness: Mutex<Freshness>,
    refresh: tokio::sync::Mutex<()>,
}

/// The epoch prevents a scan started before a mutation from restoring an invalidated snapshot.
#[derive(Default)]
struct CachedIndexStatus {
    epoch: u64,
    snapshot: Option<IndexStatusSnapshot>,
    /// Full refreshes may use these counts until a mutation or completion makes them obsolete.
    completion_baseline: Option<IndexStatusSnapshot>,
    /// Invalidating a snapshot does not repair the unfinished files it observed.
    needs_repair: bool,
    job: Option<(uuid::Uuid, JobState)>,
    /// Watcher reconciliation can replace the active job before a client polls.
    last_manual_job: Option<uuid::Uuid>,
}

impl CachedIndexStatus {
    fn invalidate(&mut self) -> u64 {
        self.epoch = self.epoch.wrapping_add(1);
        if let Some(snapshot) = self.snapshot.take() {
            self.completion_baseline = Some(snapshot);
        }
        self.epoch
    }

    fn record(
        &mut self,
        epoch: u64,
        info: &InfoResult,
        job: Option<(uuid::Uuid, JobState)>,
    ) -> bool {
        if self.epoch != epoch {
            return false;
        }
        self.job = job;
        let snapshot = IndexStatusSnapshot {
            status: info.index_status(),
            stats: info.status.clone().map(|mut stats| {
                stats.fragments_indexed = None;
                stats
            }),
            checked_epoch_ms: u64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            )
            .unwrap_or(u64::MAX),
        };
        self.needs_repair = matches!(
            snapshot.status,
            zg_engine::api::info::result::IndexStatus::Stale
                | zg_engine::api::info::result::IndexStatus::Failed
        );
        self.completion_baseline = Some(snapshot.clone());
        self.snapshot = Some(snapshot);
        true
    }
}

impl WorkspaceRuntime {
    fn invalidate_status(&self) {
        lock(&self.index_status).invalidate();
    }
}

enum RefreshMode {
    Wait,
    Background,
    // The detached worker waits for admission but can use the caller's consent only once.
    BackgroundRepair,
}

struct WatcherHandle {
    configured_job: Option<uuid::Uuid>,
    barrier: mpsc::Sender<oneshot::Sender<()>>,
    cancellation: CancellationToken,
    session: Arc<dyn WorkspaceWatchSessionPort>,
    task: JoinHandle<()>,
}

impl WatcherHandle {
    async fn close(self) -> Result<(), WorkspaceRuntimeError> {
        self.cancellation.cancel();
        let close_result = self.session.close().await;
        let join_result = self.task.await;
        close_result?;
        join_result.map_err(|error| {
            WorkspaceRuntimeError::Watcher(HostError::internal(format!(
                "workspace watcher orchestration failed: {error}"
            )))
        })?;
        Ok(())
    }
}

async fn wait_for_pending_batches(
    barrier: &mpsc::Sender<oneshot::Sender<()>>,
) -> Result<(), EngineError> {
    let (sender, receiver) = oneshot::channel();
    barrier
        .send(sender)
        .await
        .map_err(|_| EngineError::resource_closed("workspace watcher has stopped"))?;
    receiver
        .await
        .map_err(|_| EngineError::resource_closed("workspace watcher barrier was interrupted"))
}

#[derive(Clone, Debug)]
pub(crate) struct RuntimeIndexSubmission {
    pub job: IndexJobSnapshot,
    pub reused: bool,
    pub result: Option<IndexResult>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct RuntimeManagerSnapshot {
    pub active_runtimes: usize,
    pub jobs: SchedulerSnapshot,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct WorkspaceRuntimeSnapshot {
    pub watcher_active: bool,
    pub dirty_revision: u64,
    pub indexed_revision: u64,
}

#[derive(Debug, Error)]
pub(crate) enum WorkspaceRuntimeError {
    #[error(transparent)]
    Scheduler(#[from] SchedulerError),
    #[error("workspace watcher failed: {0}")]
    Watcher(#[from] HostError),
    #[error(transparent)]
    Engine(#[from] EngineError),
}

impl WorkspaceRuntimeError {
    pub(crate) fn into_engine_error(self) -> EngineError {
        match self {
            Self::Scheduler(SchedulerError::Closed) => {
                EngineError::resource_closed("daemon index scheduler has been closed")
            }
            Self::Scheduler(SchedulerError::QueueFull) => {
                EngineError::resource_busy("daemon index queue is full")
            }
            Self::Scheduler(SchedulerError::UnknownJob(id)) => {
                EngineError::internal(format!("daemon index job {id} disappeared"))
            }
            Self::Watcher(error) => map_host_error(error),
            Self::Engine(error) => error,
        }
    }
}

struct ZvecGrepIndexExecutor {
    engine: Arc<ZvecGrep>,
}

#[async_trait::async_trait]
impl IndexExecutor for ZvecGrepIndexExecutor {
    async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        let signal = options.signal.clone().unwrap_or_default();
        loop {
            let result = self.engine.index(options.clone()).await;
            if !result
                .as_ref()
                .is_err_and(|error| error.code() == EngineError::RESOURCE_BUSY)
                || tokio::time::Instant::now() >= deadline
            {
                return result;
            }
            // Resident reads may briefly own the lock. Retry only lock contention,
            // retaining cancellation and the original one-operation request.
            tokio::select! {
                () = signal.cancelled() => return Err(EngineError::cancelled("index request was cancelled")),
                () = tokio::time::sleep_until((tokio::time::Instant::now()
                    + std::time::Duration::from_millis(50)).min(deadline)) => {}
            }
        }
    }

    async fn drop_index(&self, options: InfoOptions) -> Result<DropResult, EngineError> {
        self.engine.drop_index(options).await
    }
}

#[async_trait::async_trait]
pub(crate) trait RuntimeWatcherFactory: Send + Sync {
    async fn watch_root(
        &self,
        root: &Path,
        control: &TaskControl,
    ) -> Result<WorkspaceWatch, HostError>;
}

struct EngineWatcherFactory(Arc<ZvecGrep>);

#[async_trait::async_trait]
impl RuntimeWatcherFactory for EngineWatcherFactory {
    async fn watch_root(
        &self,
        root: &Path,
        control: &TaskControl,
    ) -> Result<WorkspaceWatch, HostError> {
        self.0
            .watch_workspace_with_rules(root, control)
            .await
            .map_err(|error| HostError::storage_failure("engine-file-selection", error.to_string()))
    }
}

/// Use the same effective refresh policy for consent and execution.
pub(crate) fn normalize_query_refresh(request: &mut ContextOptions) -> RefreshPolicy {
    let policy = request.refresh.unwrap_or(if request.auto_update {
        RefreshPolicy::Background
    } else {
        RefreshPolicy::Off
    });
    request.auto_update = false;
    request.refresh = Some(policy);
    policy
}

impl WorkspaceRuntimeManager {
    #[cfg(test)]
    pub(crate) fn native(engine: Arc<ZvecGrep>) -> Self {
        Self::native_with_idle_ttl(engine, Some(Self::DEFAULT_IDLE_TTL))
    }

    pub(crate) fn native_with_idle_ttl(
        engine: Arc<ZvecGrep>,
        idle_ttl: Option<std::time::Duration>,
    ) -> Self {
        Self::new_with_idle_ttl(
            Arc::new(ZvecGrepIndexExecutor {
                engine: Arc::clone(&engine),
            }),
            Arc::new(EngineWatcherFactory(engine)),
            SchedulerConfig::default(),
            idle_ttl,
        )
    }

    #[cfg(test)]
    pub(crate) fn new(
        executor: Arc<dyn IndexExecutor>,
        watcher_factory: Arc<dyn RuntimeWatcherFactory>,
        scheduler_config: SchedulerConfig,
    ) -> Self {
        Self::new_with_idle_ttl(
            executor,
            watcher_factory,
            scheduler_config,
            Some(Self::DEFAULT_IDLE_TTL),
        )
    }

    pub(crate) fn new_with_idle_ttl(
        executor: Arc<dyn IndexExecutor>,
        watcher_factory: Arc<dyn RuntimeWatcherFactory>,
        scheduler_config: SchedulerConfig,
        idle_ttl: Option<std::time::Duration>,
    ) -> Self {
        Self {
            inner: Arc::new(RuntimeManagerInner {
                scheduler: IndexJobScheduler::new(Arc::clone(&executor), scheduler_config),
                executor,
                watcher_factory,
                runtimes: Mutex::new(HashMap::new()),
                shutdown: CancellationToken::new(),
                closed: AtomicBool::new(false),
                idle_ttl,
                maintenance: Mutex::new(None),
            }),
        }
    }

    pub(crate) async fn submit_index(
        &self,
        mut options: IndexOptions,
        wait: bool,
    ) -> Result<RuntimeIndexSubmission, WorkspaceRuntimeError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(WorkspaceRuntimeError::Scheduler(SchedulerError::Closed));
        }
        let reporter = options.on_progress.take();
        if options
            .signal
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(WorkspaceRuntimeError::Engine(EngineError::cancelled(
                "index request was cancelled",
            )));
        }
        if !wait {
            // A submitted background job outlives the request that created it.
            options.signal = None;
        }
        options = zg_engine::workspace_location::prepare_index_request(options).await?;
        let canonical_root = canonical_root(options.root.as_deref())?;
        options.root = Some(canonical_root.clone());
        let runtime = self.runtime(canonical_root, &options)?;
        let reconfigure = has_selection_update(&options);
        let template = index_template(&options);
        runtime.require_reconciliation();
        let target_revision = runtime.dirty_revision.load(Ordering::Acquire);
        let submitted =
            runtime.submit_tracked(&self.inner.scheduler, options, JobReason::Manual)?;
        {
            let manager = self.clone();
            let job_id = submitted.job.id;
            let template = template.clone();
            let activity = runtime.continuation();
            tokio::spawn(async move {
                let Ok(completed) = manager.inner.scheduler.wait(job_id).await else {
                    activity.forget_job_proof(job_id);
                    return;
                };
                activity.complete_job(&completed);
                if completed.job.state == JobState::Succeeded {
                    let _ = manager
                        .on_index_succeeded(
                            Arc::clone(&activity),
                            completed.job.id,
                            target_revision,
                            template,
                            reconfigure,
                        )
                        .await;
                }
            });
        }
        if !wait {
            return Ok(RuntimeIndexSubmission {
                job: submitted.job,
                reused: submitted.reused,
                result: None,
            });
        }

        let completed = self
            .inner
            .scheduler
            .wait_with_progress(submitted.job.id, reporter)
            .await?;
        runtime.complete_job(&completed);
        if completed.job.state == JobState::Succeeded
            && let Err(error) = self
                .on_index_succeeded(
                    Arc::clone(&runtime),
                    completed.job.id,
                    target_revision,
                    template,
                    reconfigure,
                )
                .await
        {
            warn!(%error, root = %completed.job.canonical_root.display(), "index succeeded but watcher activation failed");
        }
        if completed.job.state == JobState::Succeeded {
            // Policy installation acknowledges its reconciliation before returning.
            // A caller waiting for indexing must not race that followup writer.
            self.inner
                .scheduler
                .wait_for_root_idle(&runtime.canonical_root)
                .await;
            if let Err(error) = self.ensure_watching(Arc::clone(&runtime)).await {
                warn!(%error, "index completed with pending watcher configuration");
            } else if let Err(error) = self.flush_watcher(&runtime).await {
                warn!(%error, "could not flush pending workspace changes after indexing");
            }
            // A filesystem event buffered during a rebuild can still be waiting for
            // debounce after the manual writer exits. Apply the admitted watch jobs
            // and their status invalidations before the next readiness inspection.
            runtime.settle_jobs(&self.inner.scheduler, None).await;
        }
        Ok(RuntimeIndexSubmission {
            job: completed.job,
            reused: submitted.reused,
            result: completed.result,
        })
    }

    /// Returns whether refresh work was scheduled or is already in flight.
    async fn refresh_index_for_scan(
        &self,
        mut options: IndexOptions,
        wait: bool,
        scan: Option<WatchSelection>,
    ) -> Result<bool, EngineError> {
        let root = canonical_root(options.root.as_deref())
            .map_err(WorkspaceRuntimeError::into_engine_error)?;
        let runtime = self.runtime(root, &options)?;
        options.expected_index_dir = lock(&runtime.index_template).expected_index_dir.clone();
        zg_engine::workspace_location::prepare_index(&mut options)?;
        if let Some(scan) = scan {
            runtime.observe_scan_for_refresh(scan);
        }
        if !wait {
            // A submitted background job outlives the request that created it.
            options.signal = None;
            options.on_progress = None;
            let mut state = lock(&runtime.freshness);
            if state.background_scan_repair {
                return Ok(true);
            }
            if state.pending_scan.is_some() && runtime.watcher_active.load(Ordering::Acquire) {
                state.background_scan_repair = true;
                drop(state);
                let manager = self.clone();
                tokio::spawn(async move {
                    loop {
                        let result = manager
                            .refresh_runtime(&runtime, &mut options, RefreshMode::BackgroundRepair)
                            .await;
                        let mut state = lock(&runtime.freshness);
                        if let Err(error) = result {
                            warn!(%error, root = %runtime.canonical_root.display(), "background watcher repair failed");
                        } else if state.pending_scan.is_some() {
                            continue;
                        }
                        state.background_scan_repair = false;
                        break;
                    }
                });
                return Ok(true);
            }
        }
        let mode = if wait {
            RefreshMode::Wait
        } else {
            RefreshMode::Background
        };
        Box::pin(self.refresh_runtime(&runtime, &mut options, mode)).await
    }

    // Keep admission, draining, and completion in one sequence.
    async fn refresh_runtime(
        &self,
        runtime: &RuntimeActivity,
        options: &mut IndexOptions,
        mode: RefreshMode,
    ) -> Result<bool, EngineError> {
        let root = &runtime.canonical_root;
        let wait = !matches!(mode, RefreshMode::Background);
        let reporter = options.on_progress.take();
        let mut scheduled = false;
        loop {
            let refresh = if wait {
                runtime.refresh.lock().await
            } else {
                let Ok(refresh) = runtime.refresh.try_lock() else {
                    return Ok(true);
                };
                refresh
            };
            if !wait
                && let Some(job) = self.job_for_root(root)
                && matches!(job.state, JobState::Queued | JobState::Running)
            {
                return Ok(true);
            }
            self.ensure_watching(Arc::clone(runtime))
                .await
                .map_err(WorkspaceRuntimeError::into_engine_error)?;
            self.flush_watcher(runtime).await?;
            if !wait
                && let Some(job) = self.job_for_root(root)
                && matches!(job.state, JobState::Queued | JobState::Running)
            {
                return Ok(true);
            }
            // Apply proofs ourselves as well: completion callbacks can be scheduled
            // after scheduler waiters, and must not cause a duplicate reconciliation.
            if !runtime.settle_completed_jobs(&self.inner.scheduler)
                || self.inner.scheduler.has_active_root(root)
            {
                if !wait {
                    return Ok(true);
                }
                // Coordination covers admission only. Every waiting request can
                // subscribe to shared jobs while another request waits for them.
                drop(refresh);
                self.inner
                    .scheduler
                    .wait_for_root_idle_with_progress(root, reporter.clone())
                    .await;
                runtime
                    .settle_jobs(&self.inner.scheduler, reporter.clone())
                    .await;
                // The watcher may have buffered changes during the existing job.
                // Reacquire coordination and drain it before trusting the proof.
                continue;
            }
            if runtime.is_reconciled() {
                return Ok(scheduled);
            }
            runtime.invalidate_status();
            options.changes = vec![IndexChange::Rescan];
            let submitted = runtime
                .submit_tracked(&self.inner.scheduler, options.clone(), JobReason::Watch)
                .map_err(|error| WorkspaceRuntimeError::from(error).into_engine_error())?;
            if matches!(mode, RefreshMode::BackgroundRepair) {
                // Later recovery epochs belong to the watcher, even across worker retries.
                *options = index_template(options);
            }
            scheduled = true;
            {
                let manager = self.clone();
                let runtime = runtime.continuation();
                let job_id = submitted.job.id;
                tokio::spawn(async move {
                    let Ok(completed) = manager.inner.scheduler.wait(job_id).await else {
                        runtime.forget_job_proof(job_id);
                        return;
                    };
                    runtime.complete_job(&completed);
                    if completed.job.state == JobState::Succeeded
                        && let Err(error) = manager.ensure_watching(Arc::clone(&runtime)).await
                    {
                        warn!(%error, "search refresh watcher activation failed");
                    }
                });
            }
            if !wait {
                return Ok(true);
            }
            drop(refresh);
            let completed = self
                .inner
                .scheduler
                .wait_with_progress(submitted.job.id, reporter.clone())
                .await
                .map_err(|error| WorkspaceRuntimeError::from(error).into_engine_error())?;
            runtime.complete_job(&completed);
            ensure_refresh_succeeded(&completed.job)?;
            if completed
                .result
                .as_ref()
                .is_none_or(|result| result.files_failed != 0)
            {
                return Err(EngineError::storage_failure(
                    "index refresh left failed files",
                ));
            }
            // Flush again after indexing to include events that arrived during it.
        }
    }

    async fn flush_watcher(&self, runtime: &WorkspaceRuntime) -> Result<(), EngineError> {
        let watcher = runtime.watcher.lock().await;
        let Some(handle) = watcher.as_ref() else {
            return Err(EngineError::resource_closed(
                "workspace watcher is not active",
            ));
        };
        handle
            .session
            .flush_pending()
            .await
            .map_err(map_host_error)?;
        wait_for_pending_batches(&handle.barrier).await
    }

    /// Explicit inspection always reads disk. The runtime keeps the observation for cheap
    /// runtime snapshots, never as permission to skip a later freshness check.
    pub(crate) async fn info(
        &self,
        engine: &ZvecGrep,
        options: InfoOptions,
    ) -> Result<InfoResult, EngineError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(EngineError::resource_closed(
                "workspace runtimes have been closed",
            ));
        }
        let _activity = self.existing_activity(options.root.as_deref())?;
        if !options.include_status {
            return engine.info(options).await;
        }
        // Resolve a subdirectory to the owning workspace before taking a cache epoch.
        let metadata = engine
            .info(InfoOptions {
                root: options.root.clone(),
                include_status: false,
                include_counts: false,
            })
            .await?;
        let runtime = self.runtime_with_storage(
            metadata.root.clone(),
            &IndexOptions {
                root: Some(metadata.root.clone()),
                ..IndexOptions::default()
            },
            Some(metadata.home.as_path()),
        )?;
        let _inspection = runtime.status_inspection.lock().await;
        let epoch = lock(&runtime.index_status).invalidate();
        let observed_job = self
            .job_for_root(&runtime.canonical_root)
            .map(|job| (job.id, job.state));
        let mut info = engine
            .info(InfoOptions {
                root: Some(metadata.root),
                include_status: true,
                include_counts: options.include_counts,
            })
            .await?;
        let current_job = self.job_for_root(&info.root).map(|job| (job.id, job.state));
        let busy = current_job
            .is_some_and(|(_, state)| matches!(state, JobState::Queued | JobState::Running));
        // Never restore ready after a watcher notification or job transition.
        if busy || current_job != observed_job || !runtime.record_status(epoch, &info, current_job)
        {
            info.status = None;
        }
        Ok(info)
    }

    fn invalidate_status(&self, root: &Path) {
        if let Some(runtime) = lock(&self.inner.runtimes).get(root) {
            runtime.invalidate_status();
        }
    }

    pub(crate) fn snapshot(&self) -> RuntimeManagerSnapshot {
        RuntimeManagerSnapshot {
            active_runtimes: lock(&self.inner.runtimes).len(),
            jobs: self.inner.scheduler.snapshot(),
        }
    }

    pub(crate) fn runtime_snapshot(&self, canonical_root: &Path) -> WorkspaceRuntimeSnapshot {
        lock(&self.inner.runtimes).get(canonical_root).map_or_else(
            WorkspaceRuntimeSnapshot::default,
            |runtime| WorkspaceRuntimeSnapshot {
                watcher_active: runtime.watcher_active.load(Ordering::Acquire),
                dirty_revision: runtime.dirty_revision.load(Ordering::Acquire),
                indexed_revision: runtime.indexed_revision.load(Ordering::Acquire),
            },
        )
    }

    pub(crate) fn job_for_root(&self, canonical_root: &Path) -> Option<IndexJobSnapshot> {
        self.inner
            .scheduler
            .get_by_root(&canonical_root.to_path_buf())
    }

    pub(crate) async fn drop_index(
        &self,
        mut options: InfoOptions,
    ) -> Result<DropResult, WorkspaceRuntimeError> {
        let canonical_root =
            zg_engine::workspace_location::resolve_drop_root(options.root.as_deref())?;
        options.root = Some(canonical_root.clone());
        let _activity = self.activity_for_root(&canonical_root)?;
        self.invalidate_status(&canonical_root);
        self.stop_watching(&canonical_root).await?;
        self.inner.scheduler.cancel_root(&canonical_root);
        self.inner
            .scheduler
            .wait_for_root_idle(&canonical_root)
            .await;
        let removed = self.inner.executor.drop_index(options).await?;
        let retired = {
            let mut runtimes = lock(&self.inner.runtimes);
            let runtime = runtimes.remove(&canonical_root);
            if let Some(runtime) = &runtime {
                runtime.retire();
            }
            self.inner.scheduler.forget_root(&canonical_root);
            runtime
        };
        if let Some(runtime) = retired {
            Self::close_watcher(&runtime).await?;
        }
        Ok(removed)
    }

    pub(crate) async fn shutdown_all(&self) -> Result<(), WorkspaceRuntimeError> {
        self.inner.closed.store(true, Ordering::Release);
        self.inner.shutdown.cancel();
        let maintenance = lock(&self.inner.maintenance).take();
        if let Some(maintenance) = maintenance {
            let _ = maintenance.await;
        }
        let roots = lock(&self.inner.runtimes)
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let mut first_error = None;
        for root in roots {
            if let Err(error) = self.stop_watching(&root).await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        self.inner.scheduler.shutdown().await;
        lock(&self.inner.runtimes).clear();
        if let Some(error) = first_error {
            Err(error)
        } else {
            Ok(())
        }
    }

    fn runtime(
        &self,
        canonical_root: PathBuf,
        options: &IndexOptions,
    ) -> Result<RuntimeActivity, EngineError> {
        self.runtime_with_storage(canonical_root, options, None)
    }

    fn runtime_with_storage(
        &self,
        canonical_root: PathBuf,
        options: &IndexOptions,
        inspected_storage: Option<&Path>,
    ) -> Result<RuntimeActivity, EngineError> {
        let mut runtimes = lock(&self.inner.runtimes);
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(EngineError::resource_closed(
                "workspace runtimes have been closed",
            ));
        }
        let mut storage = match (options.expected_index_dir.as_deref(), inspected_storage) {
            (Some(target), _) | (None, Some(target)) => target.to_path_buf(),
            (None, None) => zg_engine::workspace_location::resolve(&canonical_root)?,
        };
        if let Some(old) = runtimes.get(&canonical_root) {
            let previous = lock(&old.index_template).expected_index_dir.clone();
            if previous
                .as_ref()
                .is_some_and(|previous| previous != &storage)
                && options.expected_index_dir.is_none()
                && inspected_storage.is_some()
            {
                match zg_engine::workspace_location::resolve(&canonical_root) {
                    Ok(current) => storage = current,
                    Err(error) => {
                        if !zg_engine::workspace_location::is_unindexed_global_home(
                            &canonical_root,
                        )? {
                            return Err(error);
                        }
                    }
                }
            }
            if previous
                .as_ref()
                .is_some_and(|previous| previous != &storage)
            {
                // An in-flight initial external build has not published its config.json
                // mapping yet, so status callers without an explicit target see default storage.
                let pending_unregistered = options.expected_index_dir.is_none()
                    && self.inner.scheduler.has_active_root(&canonical_root)
                    && !zg_engine::workspace_location::is_registered(&canonical_root)?;
                if !pending_unregistered {
                    if !old.can_relocate() || self.inner.scheduler.has_active_root(&canonical_root)
                    {
                        return Err(EngineError::resource_busy(
                            "Workspace location changed while its runtime is active",
                        ));
                    }
                    old.retire();
                    let old = runtimes.remove(&canonical_root).expect("existing runtime");
                    self.inner.scheduler.forget_root(&canonical_root);
                    tokio::spawn(async move {
                        let _ = Self::close_watcher(&old).await;
                    });
                }
            }
        }
        let runtime = runtimes.entry(canonical_root.clone()).or_insert_with(|| {
            let mut template = index_template(options);
            template.expected_index_dir = Some(storage);
            Arc::new(WorkspaceRuntime {
                lifecycle: Mutex::new(RuntimeLifecycle::default()),
                canonical_root,
                index_template: Mutex::new(template),
                pending_watcher_configuration: Mutex::new(None),
                index_status: Mutex::new(CachedIndexStatus::default()),
                status_inspection: tokio::sync::Mutex::new(()),
                watcher: tokio::sync::Mutex::new(None),
                watcher_active: AtomicBool::new(false),
                dirty_revision: AtomicU64::new(1),
                indexed_revision: AtomicU64::new(0),
                freshness: Mutex::new(Freshness::default()),
                refresh: tokio::sync::Mutex::new(()),
            })
        });
        let activity = RuntimeActivity::begin(runtime, true)
            .ok_or_else(|| EngineError::resource_busy("workspace runtime is retiring"))?;
        drop(runtimes);
        self.start_maintenance();
        Ok(activity)
    }

    fn existing_activity(
        &self,
        root: Option<&Path>,
    ) -> Result<Option<RuntimeActivity>, EngineError> {
        let root = canonical_root(root).map_err(WorkspaceRuntimeError::into_engine_error)?;
        self.activity_for_root(&root)
    }

    fn activity_for_root(&self, root: &Path) -> Result<Option<RuntimeActivity>, EngineError> {
        let runtimes = lock(&self.inner.runtimes);
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(EngineError::resource_closed(
                "workspace runtimes have been closed",
            ));
        }
        // Queries may name a subdirectory or a symlink to an active workspace.
        Ok(runtimes
            .iter()
            .filter(|(candidate, runtime)| {
                root.starts_with(candidate)
                    && lock(&runtime.index_template)
                        .expected_index_dir
                        .as_ref()
                        .is_none_or(|expected| {
                            zg_engine::workspace_location::resolve(candidate)
                                .as_ref()
                                .ok()
                                == Some(expected)
                        })
            })
            .max_by_key(|(candidate, _)| candidate.components().count())
            .and_then(|(_, runtime)| RuntimeActivity::begin(runtime, true)))
    }

    async fn wait_for_search_jobs(&self, request: &ContextOptions) -> Result<(), EngineError> {
        let requested_root = canonical_root(request.root.as_deref())
            .map_err(WorkspaceRuntimeError::into_engine_error)?;
        let root = lock(&self.inner.runtimes)
            .keys()
            .filter(|root| requested_root.starts_with(root))
            .max_by_key(|root| root.components().count())
            .cloned()
            .unwrap_or(requested_root);
        self.inner
            .scheduler
            .wait_for_root_idle_with_progress(&root, request.on_progress.clone())
            .await;
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) async fn search_with_watcher(
        &self,
        engine: &ZvecGrep,
        mut request: ContextOptions,
    ) -> Result<DaemonContextReply, EngineError> {
        // In-process callers without a request token must still be interruptible at shutdown.
        if request.signal.is_none() {
            request.signal = Some(self.inner.shutdown.child_token());
        }
        if request.rg {
            return Ok(DaemonContextReply {
                result: Box::pin(engine.context(request)).await?,
                watcher_reconciled: false,
            });
        }
        let activity = self.existing_activity(request.root.as_deref())?;
        if request.is_pure_fts() {
            let policy = zg_engine::authorization::resolve_search_refresh_policy(
                &request,
                RefreshPolicy::Background,
            )?;
            request.refresh = Some(policy);
        }
        let policy = normalize_query_refresh(&mut request);
        let options = IndexOptions {
            root: request.root.clone(),
            on_progress: request.on_progress.clone(),
            signal: request.signal.clone(),
            configured_endpoints_only: request.configured_endpoints_only,
            allow_remote: request.allow_remote,
            allow_remote_media: request.allow_remote_media,
            authorized_remote: request.refresh_authorizations().to_vec(),
            embedding_concurrency: request.embedding_concurrency,
            lock_timeout_ms: request.lock_timeout_ms,
            runtime_device: request.device,
            runtime_model_cache: request.model_cache.clone(),
            ..IndexOptions::default()
        };
        if matches!(policy, RefreshPolicy::Off | RefreshPolicy::Background) {
            // Query first so our own refresh cannot lock out the current-index read.
            // A successful query also proves that this operation is not creating an index.
            let before = SearchFreshness::capture(activity.as_ref());
            let mut reply = Box::pin(engine.context(request)).await?;
            let mut options = options;
            options.root = Some(reply.root.clone());
            reply.background_refresh = Some(if policy == RefreshPolicy::Off {
                "off".to_owned()
            } else {
                let scan = reply
                    .workspace_index
                    .as_ref()
                    .and_then(WatchSelection::from_read);
                match self.refresh_index_for_scan(options, false, scan).await {
                    Ok(true) => "scheduled".to_owned(),
                    Ok(false) => "idle".to_owned(),
                    Err(error) => {
                        warn!(%error, "search background refresh could not be scheduled");
                        "failed".to_owned()
                    }
                }
            });
            let result_activity = self.existing_activity(Some(&reply.root))?;
            let after = SearchFreshness::after_read(result_activity.as_ref(), &reply);
            return Ok(self.finalize_search_reply(reply, before, after));
        }
        let prepared = request.prepare_for_refresh().await?;
        let request = prepared.options();
        let refresh_activity = wait_for_search_refresh(request, async {
            let info = wait_for_search_admission(request, async {
                self.wait_for_search_jobs(request).await?;
                // Metadata admission also waits on writers outside this daemon.
                engine
                    .info(InfoOptions {
                        root: request.root.clone(),
                        include_status: false,
                        include_counts: false,
                    })
                    .await
            })
            .await?;
            info.compatibility
                .ensure_compatible()
                .map_err(|error| error.with_workspace_root(&info.root))?;
            if !info.indexed {
                // Preserve the engine's missing-index error without silently creating one.
                return Ok(None);
            }
            prepared.validate_refresh_targets(&info)?;
            let activity = self.runtime(info.root.clone(), &options)?;
            let mut options = options;
            options.root = Some(info.root);
            let scan = info.workspace_index.map(|index| WatchSelection {
                scan: Arc::new(index.scan),
                images_enabled: index.image_embedding.is_some(),
            });
            self.refresh_index_for_scan(options, true, scan).await?;
            Ok(Some(activity))
        })
        .await?;
        // Resident Wait reconciles delivered watcher events. OS notifications
        // still in flight belong to a later refresh, not a second disk scan.
        let before = SearchFreshness::capture(refresh_activity.as_ref());
        let mut reply = Box::pin(engine.prepared_context_after_refresh(prepared)).await?;
        let after = SearchFreshness::after_read(refresh_activity.as_ref(), &reply);
        reply.background_refresh = Some("idle".to_owned());
        Ok(self.finalize_search_reply(reply, before, after))
    }

    fn finalize_search_reply(
        &self,
        mut reply: ContextResult,
        before: SearchFreshness<'_>,
        after: SearchFreshness<'_>,
    ) -> DaemonContextReply {
        set_search_freshness(&mut reply, before, after);
        let manual_update = self.job_for_root(&reply.root).is_some_and(|job| {
            job.reason == JobReason::Manual
                && matches!(job.state, JobState::Queued | JobState::Running)
        });
        let needs_repair = lock(&self.inner.runtimes)
            .get(&reply.root)
            .is_some_and(|runtime| lock(&runtime.index_status).needs_repair);
        reply.indexing = search_indexing_status(
            &reply,
            IndexOperationProvider::runtime_snapshot(self, &reply.root).as_ref(),
            manual_update || needs_repair,
        );
        DaemonContextReply {
            watcher_reconciled: after.watcher_reconciled_since(before, &reply.root),
            result: reply,
        }
    }

    async fn on_index_succeeded(
        &self,
        runtime: Arc<WorkspaceRuntime>,
        job_id: uuid::Uuid,
        revision: u64,
        template: IndexOptions,
        reconfigure: bool,
    ) -> Result<(), WorkspaceRuntimeError> {
        let Some(_activity) = RuntimeActivity::begin(&runtime, false) else {
            return Ok(());
        };
        runtime
            .indexed_revision
            .fetch_max(revision, Ordering::AcqRel);
        let result = if reconfigure {
            self.configure_watcher(Arc::clone(&runtime), Some((job_id, template)))
                .await
        } else {
            *lock(&runtime.index_template) = template;
            self.ensure_watching(Arc::clone(&runtime)).await
        };
        if result.is_err() {
            // A successor may already hold the workspace write lock. Keep the old
            // session alive and retry the pending policy after the writer drains.
            let manager = self.clone();
            tokio::spawn(async move {
                manager
                    .inner
                    .scheduler
                    .wait_for_root_idle(&runtime.canonical_root)
                    .await;
                if let Err(error) = manager.ensure_watching(Arc::clone(&runtime)).await {
                    warn!(%error, "pending watcher configuration could not be activated");
                }
            });
        }
        result
    }

    fn ensure_watching(
        &self,
        runtime: Arc<WorkspaceRuntime>,
    ) -> futures::future::BoxFuture<'_, Result<(), WorkspaceRuntimeError>> {
        // Watch completion may trigger replacement of its own session; erase the
        // future type to break the configure -> watch loop -> configure type cycle.
        Box::pin(self.configure_watcher(runtime, None))
    }

    async fn configure_watcher(
        &self,
        runtime: Arc<WorkspaceRuntime>,
        completed: Option<(uuid::Uuid, IndexOptions)>,
    ) -> Result<(), WorkspaceRuntimeError> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(_activity) = RuntimeActivity::begin(&runtime, false) else {
            return Ok(());
        };
        let mut watcher = runtime.watcher.lock().await;
        if runtime.is_retired() || self.inner.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(completed) = completed {
            *lock(&runtime.pending_watcher_configuration) = Some(completed);
        }
        let pending = lock(&runtime.pending_watcher_configuration).clone();
        let configured_job = pending.as_ref().map(|(id, _)| *id);
        if !runtime.begin_watch_registration(watcher.as_ref(), configured_job) {
            lock(&runtime.pending_watcher_configuration).take();
            return Ok(());
        }
        let cancellation = self.inner.shutdown.child_token();
        let watch = self
            .inner
            .watcher_factory
            .watch_root(
                // The native factory resolves saved engine policy; test factories
                // can still use this request solely as a root identifier.
                &runtime.canonical_root,
                &TaskControl::new(cancellation.clone()),
            )
            .await?;
        let session = Arc::clone(&watch.session);
        if runtime.is_retired() || self.inner.closed.load(Ordering::Acquire) {
            cancellation.cancel();
            session.close().await?;
            return Ok(());
        }
        let (barrier, barriers) = mpsc::channel(1);
        let weak_runtime = Arc::downgrade(&runtime);
        let mut batches = Box::pin(watch_loop(
            Arc::downgrade(&self.inner),
            weak_runtime.clone(),
            Arc::clone(&session),
            cancellation.clone(),
            barriers,
        ));
        // Prepare the new policy before retiring the current session. A failed
        // initialization leaves the previous watcher running.
        let replacing = runtime.watcher_active.load(Ordering::Acquire);
        if replacing
            && let Err(error) =
                initialize_replacement(session.as_ref(), &barrier, &mut batches).await
        {
            cancellation.cancel();
            drop(batches);
            if let Err(close_error) = session.close().await {
                warn!(%close_error, "replacement watcher close failed");
            }
            return Err(error);
        }
        if let Some((_, template)) = pending {
            *lock(&runtime.index_template) = template;
            lock(&runtime.pending_watcher_configuration).take();
        }
        runtime.install_watch(watch, watcher.as_ref());
        let task_cancellation = cancellation.clone();
        let task = tokio::spawn(async move {
            batches.await;
            if let Some(runtime) = weak_runtime.upgrade() {
                // A retiring loop must not invalidate the successor's proof.
                let mut state = lock(&runtime.freshness);
                if !task_cancellation.is_cancelled() {
                    runtime.watcher_stopped(&mut state);
                }
            }
        });
        let previous = watcher.take();
        let handle = watcher.insert(WatcherHandle {
            configured_job,
            barrier,
            cancellation,
            session,
            task,
        });
        if let Some(previous) = previous
            && let Err(error) = previous.close().await
        {
            warn!(%error, "previous watcher close failed during replacement");
        }
        // On first activation the native session is the only source of background
        // recovery. Keep its retry loop running even if the first flush fails.
        if !replacing
            && let Err(error) = reconcile_watcher(handle.session.as_ref(), &handle.barrier).await
        {
            lock(&runtime.freshness).watch = None;
            return Err(error);
        }
        Ok(())
    }

    async fn stop_watching(&self, canonical_root: &Path) -> Result<(), WorkspaceRuntimeError> {
        let runtime = lock(&self.inner.runtimes).get(canonical_root).cloned();
        let Some(runtime) = runtime else {
            return Ok(());
        };
        Self::close_watcher(&runtime).await
    }

    async fn close_watcher(runtime: &WorkspaceRuntime) -> Result<(), WorkspaceRuntimeError> {
        let mut watcher = runtime.watcher.lock().await;
        let Some(handle) = watcher.take() else {
            return Ok(());
        };
        runtime.watcher_stopped(&mut lock(&runtime.freshness));
        handle.close().await
    }
}

#[async_trait::async_trait]
impl IndexOperationProvider for WorkspaceRuntimeManager {
    fn supports_background_indexing(&self) -> bool {
        true
    }

    async fn query_authorizations(
        &self,
        mut request: ContextOptions,
    ) -> Result<Vec<zg_engine::authorization::QueryAuthorization>, EngineError> {
        if request.is_pure_fts() {
            zg_engine::authorization::resolve_search_refresh_policy(
                &request,
                RefreshPolicy::Background,
            )?;
            return Ok(Vec::new());
        }
        if !request.rg && normalize_query_refresh(&mut request) == RefreshPolicy::Wait {
            let start = tokio::time::Instant::now();
            wait_for_search_refresh(
                &request,
                wait_for_search_admission(&request, self.wait_for_search_jobs(&request)),
            )
            .await?;
            // The scheduler and writers in other processes share one admission budget.
            let remaining = search_admission_timeout(&request).saturating_sub(start.elapsed());
            request.lock_timeout_ms = Some(remaining.as_millis().try_into().unwrap_or(u64::MAX));
        }
        zg_engine::authorization::preflight_query(request).await
    }

    async fn submit_index(
        &self,
        options: IndexOptions,
        wait: bool,
    ) -> Result<IndexOperationResult, EngineError> {
        let submitted = WorkspaceRuntimeManager::submit_index(self, options, wait)
            .await
            .map_err(WorkspaceRuntimeError::into_engine_error)?;
        Ok(IndexOperationResult {
            root: submitted.job.canonical_root,
            job_id: submitted.job.id.to_string(),
            state: operation_state(submitted.job.state),
            reused: submitted.reused,
            error: submitted.job.error.map(|error| IndexOperationError {
                report: error.report,
                retryable: error.retryable,
            }),
            result: submitted.result,
        })
    }

    async fn info(
        &self,
        engine: &ZvecGrep,
        options: InfoOptions,
    ) -> Result<InfoResult, EngineError> {
        WorkspaceRuntimeManager::info(self, engine, options).await
    }

    async fn find_definition(
        &self,
        engine: &ZvecGrep,
        mut request: DefinitionOptions,
    ) -> Result<DefinitionResult, EngineError> {
        if request.signal.is_none() {
            request.signal = Some(self.inner.shutdown.child_token());
        }
        let _activity = self.existing_activity(request.root.as_deref())?;
        engine.find_definition(request).await
    }

    async fn relationships(
        &self,
        engine: &ZvecGrep,
        direction: Direction,
        mut request: RelationshipOptions,
    ) -> Result<RelationshipResult, EngineError> {
        if request.signal.is_none() {
            request.signal = Some(self.inner.shutdown.child_token());
        }
        let _activity = self.existing_activity(request.root.as_deref())?;
        engine.relationships(direction, request).await
    }

    async fn search(
        &self,
        engine: &ZvecGrep,
        request: ContextOptions,
    ) -> Result<ContextResult, EngineError> {
        Ok(self.search_with_watcher(engine, request).await?.result)
    }

    async fn drop_index(&self, options: InfoOptions) -> Result<DropResult, EngineError> {
        WorkspaceRuntimeManager::drop_index(self, options)
            .await
            .map_err(WorkspaceRuntimeError::into_engine_error)
    }

    fn index_warnings(&self, root: &Path) -> Option<(String, Vec<String>)> {
        let canonical_root = std::fs::canonicalize(root).ok()?;
        let runtime = lock(&self.inner.runtimes).get(&canonical_root).cloned()?;
        let id = lock(&runtime.index_status).last_manual_job?;
        let warnings = self.inner.scheduler.warnings(id);
        (!warnings.is_empty()).then(|| (id.to_string(), warnings))
    }

    fn runtime_snapshot(&self, root: &Path) -> Option<IndexRuntimeSnapshot> {
        let canonical_root = std::fs::canonicalize(root).ok()?;
        let runtime = lock(&self.inner.runtimes).get(&canonical_root).cloned()?;
        let snapshot = WorkspaceRuntimeManager::runtime_snapshot(self, &canonical_root);
        let job = self.job_for_root(&canonical_root);
        let active = job
            .as_ref()
            .is_some_and(|job| matches!(job.state, JobState::Queued | JobState::Running));
        let index_status = if active {
            None
        } else {
            let cache = lock(&runtime.index_status);
            let current_job = job.as_ref().map(|job| (job.id, job.state));
            (cache.job == current_job)
                .then(|| cache.snapshot.clone())
                .flatten()
        };
        Some(IndexRuntimeSnapshot {
            index_status,
            completion_baseline: active
                .then(|| lock(&runtime.index_status).completion_baseline.clone())
                .flatten(),
            watcher_active: snapshot.watcher_active,
            dirty_revision: snapshot.dirty_revision,
            indexed_revision: snapshot.indexed_revision,
            active_job_id: job.as_ref().map(|job| job.id.to_string()),
            job_state: job.as_ref().map(|job| operation_state(job.state)),
            progress: job.as_ref().and_then(|job| job.progress.clone()),
            error: job.and_then(|job| {
                job.error.map(|error| IndexOperationError {
                    report: error.report,
                    retryable: error.retryable,
                })
            }),
        })
    }
}

fn set_search_freshness(
    reply: &mut ContextResult,
    before: SearchFreshness<'_>,
    after: SearchFreshness<'_>,
) {
    let stale = after.changed_since(before) || reply.has_stale_items();
    reply.freshness = Some(if stale { "possibly_stale" } else { "fresh" }.to_owned());
}

fn search_indexing_status(
    reply: &ContextResult,
    runtime: Option<&IndexRuntimeSnapshot>,
    index_not_ready: bool,
) -> Option<zg_engine::api::context::result::ContextIndexingStatus> {
    use zg_engine::api::context::result::ContextIndexingStatus;

    let stats = runtime
        .and_then(|runtime| {
            runtime
                .index_status
                .as_ref()
                .or(runtime.completion_baseline.as_ref())
        })
        .and_then(|snapshot| snapshot.stats.as_ref());
    if reply.freshness.as_deref() != Some("possibly_stale") && !index_not_ready {
        return None;
    }
    let refresh_state = runtime.and_then(|runtime| runtime.job_state).map_or_else(
        || match reply.background_refresh.as_deref() {
            Some("scheduled") => "queued",
            Some("failed") => "failed",
            _ => "idle",
        },
        |state| match state {
            IndexOperationState::Queued => "queued",
            IndexOperationState::Running => "running",
            IndexOperationState::Succeeded => "succeeded",
            IndexOperationState::Failed => "failed",
            IndexOperationState::Cancelled => "cancelled",
        },
    );
    let mut completion = stats.map(|stats| (stats.files_unchanged, stats.files_scanned));
    if refresh_state == "running"
        && let Some(progress) = runtime.and_then(|runtime| runtime.progress.as_ref())
    {
        let succeeded = progress
            .files_indexed
            .map(|indexed| indexed.saturating_sub(progress.files_failed.unwrap_or(0)));
        completion = match completion {
            Some((completed, total)) => Some((
                completed.saturating_add(succeeded.unwrap_or(0)).min(total),
                total,
            )),
            None => succeeded.zip(progress.files_total),
        };
    }
    Some(ContextIndexingStatus {
        state: refresh_state.to_owned(),
        completed: completion.map(|(completed, _)| completed),
        total: completion.map(|(_, total)| total),
    })
}

async fn wait_for_search_refresh<T>(
    request: &ContextOptions,
    work: impl std::future::Future<Output = Result<T, EngineError>>,
) -> Result<T, EngineError> {
    let cancelled = async {
        match &request.signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        () = cancelled => Err(EngineError::cancelled("search refresh wait was cancelled")),
        result = work => result,
    }
}

fn search_admission_timeout(request: &ContextOptions) -> std::time::Duration {
    std::time::Duration::from_millis(request.lock_timeout_ms.unwrap_or(30_000))
}

async fn wait_for_search_admission<T>(
    request: &ContextOptions,
    work: impl std::future::Future<Output = Result<T, EngineError>>,
) -> Result<T, EngineError> {
    let deadline = tokio::time::Instant::now()
        .checked_add(search_admission_timeout(request))
        .ok_or_else(|| EngineError::invalid_argument("workspace lock timeout is too large"))?;
    tokio::time::timeout_at(deadline, work)
        .await
        .map_err(|_| EngineError::resource_busy("timed out waiting for search refresh admission"))?
}

fn ensure_refresh_succeeded(job: &IndexJobSnapshot) -> Result<(), EngineError> {
    if job.state == JobState::Succeeded {
        Ok(())
    } else {
        Err(job.error.as_ref().map_or_else(
            || EngineError::cancelled("index refresh did not complete successfully"),
            |error| EngineError::from_report(error.report.clone()),
        ))
    }
}

impl Drop for RuntimeManagerInner {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn reconcile_watcher(
    session: &dyn WorkspaceWatchSessionPort,
    barrier: &mpsc::Sender<oneshot::Sender<()>>,
) -> Result<(), WorkspaceRuntimeError> {
    // Cover the interval between indexing and installing a watcher, including
    // first activation. A barrier ensures the daemon has queued the reconciliation.
    session.flush().await?;
    wait_for_pending_batches(barrier).await?;
    Ok(())
}

async fn initialize_replacement(
    session: &dyn WorkspaceWatchSessionPort,
    barrier: &mpsc::Sender<oneshot::Sender<()>>,
    batches: impl Future<Output = ()>,
) -> Result<(), WorkspaceRuntimeError> {
    let check_registration = || {
        // Native registration may be retrying after creation or after a gap during flush.
        if !session.registration_intact() {
            return Err(HostError::storage_failure(
                "workspace watcher",
                "replacement watcher could not register the workspace",
            )
            .into());
        }
        Ok(())
    };
    check_registration()?;
    // Drain the bounded stream during flush, but keep it scoped to this
    // request until the replacement is ready to take over.
    tokio::select! {
        () = batches => Err(EngineError::resource_closed("workspace watcher stopped during registration").into()),
        result = reconcile_watcher(session, barrier) => {
            result?;
            check_registration()
        }
    }
}

async fn watch_loop(
    weak_inner: Weak<RuntimeManagerInner>,
    weak_runtime: Weak<WorkspaceRuntime>,
    session: Arc<dyn WorkspaceWatchSessionPort>,
    cancellation: CancellationToken,
    mut barriers: mpsc::Receiver<oneshot::Sender<()>>,
) {
    let control = TaskControl::new(cancellation);
    let mut initialized = false;
    loop {
        let changes = tokio::select! {
            biased;
            () = control.cancellation.cancelled() => break,
            batch = session.next_changes(&control) => batch,
            Some(acknowledge) = barriers.recv() => {
                initialized = true;
                let _ = acknowledge.send(());
                continue;
            }
        };
        let batch = match changes {
            Ok(batch) => batch,
            Err(HostError::Cancelled { .. } | HostError::ResourceClosed { .. }) => break,
            Err(error) => {
                warn!(%error, "workspace watcher session stopped");
                break;
            }
        };
        if batch.changes.is_empty() {
            continue;
        }
        let (Some(inner), Some(runtime)) = (weak_inner.upgrade(), weak_runtime.upgrade()) else {
            break;
        };
        if inner.closed.load(Ordering::Acquire) {
            break;
        }
        let Some(activity) = RuntimeActivity::begin(&runtime, false) else {
            break;
        };
        {
            let mut cache = lock(&runtime.index_status);
            cache.invalidate();
            cache.completion_baseline = None;
        }
        let revision = runtime.dirty_revision.fetch_add(1, Ordering::AcqRel) + 1;
        if batch.changes.iter().any(|change| {
            matches!(
                change,
                WorkspaceChange::Upsert(_)
                    | WorkspaceChange::Delete(_)
                    | WorkspaceChange::DeletePrefix(_)
            )
        }) {
            runtime.observe_file_changes(revision);
        }
        // One-operation consent must never authorize later watcher jobs.
        let mut options = lock(&runtime.index_template).clone();
        options.root = Some(runtime.canonical_root.clone());
        options.changes = batch.changes.into_iter().map(map_change).collect();
        if options.changes.contains(&IndexChange::Rescan) {
            runtime.require_reconciliation();
        }
        let Ok(submitted) = runtime.submit_tracked(&inner.scheduler, options, JobReason::Watch)
        else {
            continue;
        };
        let manager = WorkspaceRuntimeManager { inner };
        tokio::spawn(async move {
            let runtime = activity;
            let Ok(completed) = manager.inner.scheduler.wait(submitted.job.id).await else {
                runtime.forget_job_proof(submitted.job.id);
                return;
            };
            runtime.complete_job(&completed);
            // Batches before the first barrier belong to registration itself.
            // A failed flush can emit a rescan; it must not retry itself in a loop.
            if completed.job.state != JobState::Succeeded || !initialized {
                return;
            }
            if let Err(error) = manager.ensure_watching(Arc::clone(&runtime)).await {
                warn!(%error, "watch successor could not activate pending configuration");
            }
        });
    }
}

fn canonical_root(root: Option<&Path>) -> Result<PathBuf, WorkspaceRuntimeError> {
    let requested = root.unwrap_or_else(|| Path::new("."));
    std::fs::canonicalize(requested).map_err(|error| {
        let message = format!(
            "failed to resolve workspace root {}: {error}",
            requested.display()
        );
        let error = match error.kind() {
            std::io::ErrorKind::NotFound => EngineError::not_found(message),
            std::io::ErrorKind::PermissionDenied => EngineError::permission_denied(message),
            std::io::ErrorKind::WouldBlock => EngineError::resource_busy(message),
            std::io::ErrorKind::TimedOut => EngineError::deadline_exceeded(message),
            _ => EngineError::storage_failure(message),
        };
        WorkspaceRuntimeError::Engine(error)
    })
}

fn index_template(options: &IndexOptions) -> IndexOptions {
    let mut template = options.clone();
    // Saved workspace settings are authoritative for subsequent watch jobs.
    // Configuration patches and one-operation controls must never be replayed.
    template.index_dir = None;
    template.signal = None;
    template.lock_timeout_ms = None;
    template.on_progress = None;
    template.allow_remote = false;
    template.allow_remote_media = false;
    // Watchers run unattended and can be activated by an MCP request after
    // a status check has already created the workspace runtime.
    template.configured_endpoints_only = true;
    template.authorized_remote.clear();
    template.save_workspace_grant = false;
    template.expected_key_destination = None;
    template.runtime_api_key = None;
    template.runtime_device = None;
    template.runtime_model_cache = None;
    template.model_cache = None;
    template.api_key = None;
    template.endpoint = None;
    template.device = None;
    template.embedding_concurrency = None;
    template.rebuild = false;
    template.reset_paths = false;
    template.changes.clear();
    template.scan = ScanRulesUpdate::default();
    template.graph_indexing = None;
    template.fts = None;
    template.auto_code_filter = None;
    template.embedding = None;
    template.text_embedding = None;
    template.image_embedding = None;
    template.image_indexing = None;
    template.embedding_default = None;
    template
}

fn map_change(change: WorkspaceChange) -> IndexChange {
    match change {
        WorkspaceChange::Upsert(path) => IndexChange::Upsert(path),
        WorkspaceChange::Delete(path) => IndexChange::Delete(path),
        WorkspaceChange::RescanDirectory(path) => IndexChange::RescanDirectory(path),
        WorkspaceChange::DeletePrefix(path) => IndexChange::DeletePrefix(path),
        WorkspaceChange::Rescan => IndexChange::Rescan,
    }
}

fn map_host_error(error: HostError) -> EngineError {
    match error {
        HostError::SourceChanged { message, origin } => {
            host_engine_error(EngineError::resource_busy(message), origin)
        }
        HostError::InvalidArgument { message, origin } => {
            host_engine_error(EngineError::invalid_argument(message), origin)
        }
        HostError::StorageFailure {
            component,
            message,
            origin,
        } => host_engine_error(
            EngineError::storage_failure(format!("{component} failed: {message}")),
            origin,
        ),
        HostError::Cancelled { message, origin } => {
            host_engine_error(EngineError::cancelled(message), origin)
        }
        HostError::DeadlineExceeded { message, origin } => {
            host_engine_error(EngineError::deadline_exceeded(message), origin)
        }
        HostError::ResourceClosed { message, origin } => {
            host_engine_error(EngineError::resource_closed(message), origin)
        }
        HostError::Internal { message, origin } => {
            host_engine_error(EngineError::internal(message), origin)
        }
    }
}

fn host_engine_error(error: EngineError, origin: HostErrorSite) -> EngineError {
    error.with_origin(ErrorSite::new(
        origin.file(),
        origin.line(),
        origin.column(),
    ))
}

const fn operation_state(state: JobState) -> IndexOperationState {
    match state {
        JobState::Queued => IndexOperationState::Queued,
        JobState::Running => IndexOperationState::Running,
        JobState::Succeeded => IndexOperationState::Succeeded,
        JobState::Failed => IndexOperationState::Failed,
        JobState::Cancelled => IndexOperationState::Cancelled,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use std::{
        path::{Path, PathBuf},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use async_trait::async_trait;
    use tempfile::tempdir;
    use tokio::sync::mpsc;
    use zg_engine::{
        EngineError,
        api::index::{
            IndexOptions, IndexResult,
            options::{ScanRules, WorkspaceChange as IndexChange},
        },
        api::info::{DropResult, InfoOptions},
    };
    use zg_host_native::{
        AllowAllPaths, HostError, RootSpec, TaskControl, WatchRequest, WorkspaceChange,
        WorkspaceChangeBatch, WorkspaceWatchSessionPort, WorkspaceWatcherFactoryPort,
    };

    use crate::job_scheduler::{IndexExecutor, SchedulerConfig};

    use super::WorkspaceRuntimeManager;

    impl WorkspaceRuntimeManager {
        async fn refresh_index(
            &self,
            options: IndexOptions,
            wait: bool,
        ) -> Result<bool, EngineError> {
            self.refresh_index_for_scan(options, wait, None).await
        }
    }

    #[test]
    fn watch_template_does_not_replay_model_configuration() {
        use zg_engine::api::index::options::{Device, EmbeddingModelSpec};

        let template = super::index_template(&IndexOptions {
            auto_code_filter: Some(false),
            text_embedding: Some("default".into()),
            image_embedding: Some("qwen/qwen3-vl-embedding".into()),
            image_indexing: Some(zg_engine::api::index::options::ImageIndexing::Enabled),
            api_key: Some("one-operation-key".into()),
            endpoint: Some("https://example.test/embeddings".into()),
            device: Some(Device::Cpu),
            model_cache: Some("saved-cache".into()),
            runtime_api_key: Some("temporary-key".into()),
            runtime_device: Some(Device::Auto),
            runtime_model_cache: Some("temporary-cache".into()),
            embedding_default: Some(zg_engine::api::index::embedding::EmbeddingSelection {
                model: "local/bekko-256-int8".into(),
                source: zg_engine::api::index::embedding::EmbeddingSelectionSource::Automatic,
                analysis: None,
            }),
            embedding: Some(EmbeddingModelSpec {
                reference: "local/potion-code-16m-v2".into(),
                revision: None,
                cache_dir: Some("local-model-cache".into()),
                endpoint: None,
                device: Device::Cpu,
            }),
            ..IndexOptions::default()
        });
        assert!(template.configured_endpoints_only);
        assert!(template.runtime_api_key.is_none());
        assert!(template.runtime_device.is_none());
        assert!(template.runtime_model_cache.is_none());
        assert!(template.model_cache.is_none());
        assert!(template.api_key.is_none());
        assert!(template.endpoint.is_none());
        assert!(template.embedding.is_none());
        assert!(template.text_embedding.is_none());
        assert!(template.image_embedding.is_none());
        assert!(template.image_indexing.is_none());
        assert!(template.embedding_default.is_none());
        assert!(template.auto_code_filter.is_none());
        assert!(template.device.is_none());
    }

    #[derive(Default)]
    struct RecordingExecutor {
        calls: Mutex<Vec<IndexOptions>>,
        drops: AtomicUsize,
        fail: AtomicBool,
    }

    struct FailingExecutor;

    #[async_trait]
    impl IndexExecutor for FailingExecutor {
        async fn index(&self, _options: IndexOptions) -> Result<IndexResult, EngineError> {
            Err(EngineError::internal("fixture index failed"))
        }
    }

    #[async_trait]
    impl IndexExecutor for RecordingExecutor {
        async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
            self.calls
                .lock()
                .expect("calls should be writable")
                .push(options);
            if self.fail.load(Ordering::Acquire) {
                return Err(EngineError::internal("fixture index failed"));
            }
            Ok(IndexResult::default())
        }

        async fn drop_index(&self, _options: InfoOptions) -> Result<DropResult, EngineError> {
            self.drops.fetch_add(1, Ordering::AcqRel);
            Ok(true.into())
        }
    }

    struct ManualWatcherFactory {
        receiver: Arc<tokio::sync::Mutex<mpsc::Receiver<WorkspaceChangeBatch>>>,
        watches: Mutex<Vec<WatchRequest>>,
        closes: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl<T: WorkspaceWatcherFactoryPort> super::RuntimeWatcherFactory for T {
        async fn watch_root(
            &self,
            root: &Path,
            control: &TaskControl,
        ) -> Result<super::WorkspaceWatch, HostError> {
            let request = WatchRequest {
                root: RootSpec::new(root.to_owned(), Arc::new(AllowAllPaths)),
            };
            let session = self.watch(&request, control).await?;
            Ok(super::WorkspaceWatch {
                images_enabled: false,
                session,
                scan: ScanRules::default(),
            })
        }
    }

    struct ManualWatchSession {
        receiver: Arc<tokio::sync::Mutex<mpsc::Receiver<WorkspaceChangeBatch>>>,
        closes: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl WorkspaceWatcherFactoryPort for ManualWatcherFactory {
        async fn watch(
            &self,
            request: &WatchRequest,
            _control: &TaskControl,
        ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
            self.watches
                .lock()
                .expect("watches should be writable")
                .push(request.clone());
            Ok(Arc::new(ManualWatchSession {
                receiver: Arc::clone(&self.receiver),
                closes: Arc::clone(&self.closes),
            }))
        }
    }

    #[async_trait]
    impl WorkspaceWatchSessionPort for ManualWatchSession {
        fn registration_intact(&self) -> bool {
            true
        }

        async fn next_changes(
            &self,
            control: &TaskControl,
        ) -> Result<WorkspaceChangeBatch, HostError> {
            let mut receiver = self.receiver.lock().await;
            tokio::select! {
                () = control.cancellation.cancelled() => Err(HostError::cancelled(
                    "workspace watcher operation was cancelled",
                )),
                batch = receiver.recv() => batch.ok_or_else(|| HostError::resource_closed(
                    "workspace watcher change stream has been closed",
                )),
            }
        }

        async fn close(&self) -> Result<(), HostError> {
            self.closes.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    struct BusyWatcherFactory {
        inner: ManualWatcherFactory,
        busy: AtomicBool,
        blocked: tokio::sync::Notify,
    }

    #[async_trait]
    impl WorkspaceWatcherFactoryPort for BusyWatcherFactory {
        async fn watch(
            &self,
            request: &WatchRequest,
            control: &TaskControl,
        ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
            if self.busy.load(Ordering::Acquire) {
                self.blocked.notify_one();
                return Err(HostError::storage_failure(
                    "engine-file-selection",
                    "workspace is locked by successor",
                ));
            }
            self.inner.watch(request, control).await
        }
    }

    struct GatedExecutor {
        started: mpsc::UnboundedSender<IndexOptions>,
        release: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl IndexExecutor for GatedExecutor {
        async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
            self.started.send(options).expect("job should be observed");
            self.release
                .acquire()
                .await
                .expect("gate should stay open")
                .forget();
            Ok(IndexResult::default())
        }
    }

    fn inspected_info() -> zg_engine::api::info::InfoResult {
        use zg_engine::api::info::result::{
            IndexCompatibility, IndexStats, InfoSource, WorkspaceIndexPolicy,
        };
        zg_engine::api::info::InfoResult {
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
    fn invalidating_status_keeps_only_the_completion_baseline() {
        let mut cached = super::CachedIndexStatus::default();
        let mut info = inspected_info();
        let stats = info.status.as_mut().expect("index status");
        stats.files_scanned = 1001;
        stats.files_unchanged = 1000;
        stats.fragments_indexed = Some(2000);
        let epoch = cached.invalidate();
        assert!(cached.record(epoch, &info, None));
        cached.invalidate();
        assert!(cached.snapshot.is_none());
        let stats = cached
            .completion_baseline
            .as_ref()
            .and_then(|baseline| baseline.stats.as_ref())
            .expect("completion baseline");
        assert_eq!((stats.files_unchanged, stats.files_scanned), (1000, 1001));
        assert_eq!(stats.fragments_indexed, None);
        assert_eq!(
            info.status.expect("original response").fragments_indexed,
            Some(2000)
        );
    }

    #[test]
    fn invalidation_rejects_a_scan_that_started_before_a_change() {
        use zg_engine::api::info::result::IndexStatus;
        let mut cache = super::CachedIndexStatus::default();
        assert!(cache.snapshot.is_none());
        let scan = cache.invalidate();
        cache.invalidate(); // A watcher notification or write arrives while scanning.
        assert!(!cache.record(scan, &inspected_info(), None));
        assert!(cache.snapshot.is_none());
        let new_scan = cache.invalidate();
        assert!(cache.record(new_scan, &inspected_info(), None));
        let snapshot = cache.snapshot.as_ref().expect("fresh inspection");
        assert_eq!(snapshot.status, IndexStatus::Ready);
        assert!(snapshot.checked_epoch_ms > 0);
        assert!(snapshot.stats.is_some());
        cache.invalidate();
        assert!(cache.snapshot.is_none());
    }

    #[tokio::test]
    async fn inspection_populates_runtime_memory_and_drop_removes_it() {
        use zg_engine::api::info::result::IndexStatus;
        use zg_transport_mcp::IndexOperationProvider;
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let engine = zg_engine::ZvecGrep::new();
        let manager = WorkspaceRuntimeManager::native(Arc::new(zg_engine::ZvecGrep::new()));
        let options = InfoOptions {
            root: Some(root.clone()),
            include_status: true,
            include_counts: false,
        };
        assert!(IndexOperationProvider::runtime_snapshot(&manager, &root).is_none());
        let reply = manager
            .info(&engine, options.clone())
            .await
            .expect("inspection");
        assert_eq!(reply.index_status(), IndexStatus::Uninitialized);
        let snapshot = IndexOperationProvider::runtime_snapshot(&manager, &root).expect("runtime");
        assert_eq!(
            snapshot.index_status.expect("inspection").status,
            IndexStatus::Uninitialized
        );
        assert!(!snapshot.watcher_active);
        assert!(
            !root.join(".zvec-grep").exists(),
            "inspection must not create storage"
        );
        manager.drop_index(options).await.expect("drop");
        assert!(IndexOperationProvider::runtime_snapshot(&manager, &root).is_none());
        manager.shutdown_all().await.expect("shutdown");
        engine.close();
    }

    #[tokio::test]
    async fn failed_rebuild_invalidates_the_previous_status() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (_sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(FailingExecutor),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        let runtime = manager
            .runtime(root.clone(), &IndexOptions::default())
            .expect("runtime");
        let epoch = super::lock(&runtime.index_status).invalidate();
        assert!(super::lock(&runtime.index_status).record(epoch, &inspected_info(), None));
        let submitted = manager
            .submit_index(
                IndexOptions {
                    root: Some(root),
                    rebuild: true,
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("job result");
        assert_eq!(submitted.job.state, crate::job_scheduler::JobState::Failed);
        assert!(super::lock(&runtime.index_status).snapshot.is_none());
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn wait_refresh_propagates_job_failure() {
        let workspace = tempdir().expect("workspace");
        let (_sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(FailingExecutor),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        let error = manager
            .refresh_index(
                IndexOptions {
                    root: Some(workspace.path().to_path_buf()),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect_err("failed refresh cannot report freshness");
        assert_eq!(error.code(), EngineError::INTERNAL);
        assert_eq!(error.message(), "fixture index failed");
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn search_refresh_execution_can_exceed_lock_timeout() {
        let request = zg_engine::api::context::ContextOptions {
            lock_timeout_ms: Some(1),
            ..Default::default()
        };
        super::wait_for_search_refresh(&request, async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(())
        })
        .await
        .expect("admitted work is not bounded by the lock timeout");
    }

    #[tokio::test]
    async fn search_refresh_can_cancel_non_resolving_work() {
        let signal = tokio_util::sync::CancellationToken::new();
        let request = zg_engine::api::context::ContextOptions {
            signal: Some(signal.clone()),
            ..Default::default()
        };
        let waiter = tokio::spawn(async move {
            super::wait_for_search_refresh::<()>(&request, std::future::pending()).await
        });
        tokio::task::yield_now().await;
        signal.cancel();
        let error = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("cancel stuck work")
            .expect("waiter")
            .expect_err("cancelled");
        assert_eq!(error.code(), EngineError::CANCELLED);
    }

    #[tokio::test]
    async fn waiting_search_bounds_external_workspace_lock_admission() {
        use zg_engine::{
            ZvecGrep,
            api::context::{ContextOptions, options::RefreshPolicy},
        };
        use zg_transport_mcp::IndexOperationProvider;
        let workspace = tempdir().expect("workspace");
        let home = workspace.path().join(".zvec-grep");
        std::fs::create_dir_all(home.join("locks")).expect("lock directory");
        std::fs::write(home.join("manifest.json"), "{}").expect("manifest marker");
        let writer = std::fs::File::create(home.join("locks/home")).expect("writer lock");
        writer.lock().expect("exclusive workspace lock");
        let engine = Arc::new(ZvecGrep::new());
        let manager = WorkspaceRuntimeManager::native(engine.clone());
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            manager.search(
                &engine,
                ContextOptions {
                    root: Some(workspace.path().to_path_buf()),
                    query: Some("orchard".into()),
                    refresh: Some(RefreshPolicy::Wait),
                    lock_timeout_ms: Some(25),
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("request timeout must cover the external file lock");
        assert_eq!(
            result.expect_err("writer is still active").code(),
            EngineError::RESOURCE_BUSY
        );
        drop(writer);
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn background_refresh_returns_before_indexing_finishes() {
        let workspace = tempdir().expect("workspace");
        let (started, mut jobs) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        tokio::time::timeout(
            Duration::from_secs(2),
            manager.refresh_index(
                IndexOptions {
                    root: Some(workspace.path().to_path_buf()),
                    ..IndexOptions::default()
                },
                false,
            ),
        )
        .await
        .expect("background must return without a permit")
        .expect("scheduled");
        let refresh = jobs.recv().await.expect("refresh should start");
        assert_eq!(
            refresh.expected_index_dir,
            Some(
                workspace
                    .path()
                    .canonicalize()
                    .expect("root")
                    .join(".zvec-grep")
            )
        );
        drop(refresh);
        assert_eq!(manager.snapshot().jobs.running, 1);
        executor.release.add_permits(1);
        manager
            .inner
            .scheduler
            .wait_for_root_idle(&workspace.path().canonicalize().expect("root"))
            .await;
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn waiting_search_can_cancel_or_time_out_behind_a_running_job() {
        use zg_engine::{
            ZvecGrep,
            api::context::{ContextOptions, options::RefreshPolicy},
        };
        use zg_transport_mcp::IndexOperationProvider;
        let workspace = tempdir().expect("workspace");
        let (started, mut jobs) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        let root = workspace.path().canonicalize().expect("root");
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("submit writer");
        let running = jobs.recv().await.expect("writer running");
        let (progress, mut updates) = mpsc::unbounded_channel();
        let reporter = zg_engine::api::index::progress::IndexProgressReporter::new(move |event| {
            let _ = progress.send(event);
        });
        let signal = tokio_util::sync::CancellationToken::new();
        let request = ContextOptions {
            root: Some(root.clone()),
            query: Some("orchard".into()),
            refresh: Some(RefreshPolicy::Wait),
            signal: Some(signal.clone()),
            on_progress: Some(reporter),
            ..ContextOptions::default()
        };
        let waiting = tokio::spawn({
            let manager = manager.clone();
            async move { manager.search(&ZvecGrep::new(), request).await }
        });
        running.on_progress.expect("scheduler reporter").report(
            zg_engine::api::index::progress::IndexProgress {
                phase: zg_engine::api::index::progress::IndexProgressPhase::Indexing,
                setup_warning: None,
                files_total: Some(7),
                files_indexed: Some(2),
                files_failed: Some(0),
                detail: None,
                embedding: None,
            },
        );
        let event = tokio::time::timeout(Duration::from_secs(2), updates.recv())
            .await
            .expect("public Wait receives live progress")
            .expect("progress event");
        assert_eq!(event.files_total, Some(7));
        signal.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("cancel promptly")
            .expect("search task")
            .expect_err("cancelled search");
        assert_eq!(error.code(), EngineError::CANCELLED);
        let error = manager
            .search(
                &ZvecGrep::new(),
                ContextOptions {
                    root: Some(root.clone()),
                    query: Some("orchard".into()),
                    refresh: Some(RefreshPolicy::Wait),
                    lock_timeout_ms: Some(10),
                    ..ContextOptions::default()
                },
            )
            .await
            .expect_err("bounded wait");
        assert_eq!(error.code(), EngineError::RESOURCE_BUSY);
        assert_eq!(
            manager.snapshot().jobs.running,
            1,
            "other callers' job remains active"
        );
        executor.release.add_permits(1);
        manager.inner.scheduler.wait_for_root_idle(&root).await;
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn wait_refresh_drains_running_and_watcher_successor_jobs() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (started, mut jobs) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        let options = IndexOptions {
            root: Some(root.clone()),
            ..IndexOptions::default()
        };
        manager
            .submit_index(options.clone(), false)
            .await
            .expect("initial job");
        jobs.recv().await.expect("initial job started");
        let waiting_manager = manager.clone();
        let waiting =
            tokio::spawn(async move { waiting_manager.refresh_index(options, true).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !manager.runtime_snapshot(&root).watcher_active {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("refresh waits for the running job after flushing its watcher");
        assert!(!waiting.is_finished());
        executor.release.add_permits(1);
        let refresh = jobs.recv().await.expect("refresh started");
        assert_eq!(refresh.changes, [IndexChange::Rescan]);
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert(PathBuf::from("late.rs"))],
            })
            .await
            .expect("watcher event");
        tokio::time::timeout(Duration::from_secs(2), async {
            while manager.snapshot().jobs.queued == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watcher successor should queue");
        executor.release.add_permits(1);
        jobs.recv().await.expect("watcher successor started");
        assert!(
            !waiting.is_finished(),
            "wait must include watcher successors"
        );
        executor.release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("wait finishes")
            .expect("task")
            .expect("fresh");
        assert_eq!(manager.snapshot().jobs.running, 0);
        assert_eq!(manager.snapshot().jobs.queued, 0);
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn successful_index_starts_one_watcher_and_changes_submit_a_narrow_job() {
        let workspace = tempdir().expect("workspace should be created");
        let canonical_root = std::fs::canonicalize(workspace.path()).expect("root should resolve");
        let executor = Arc::new(RecordingExecutor::default());
        let (sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers.clone(),
            SchedulerConfig::default(),
        );

        let indexed = manager
            .submit_index(
                IndexOptions {
                    root: Some(workspace.path().to_path_buf()),
                    embedding_concurrency: Some(8),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("index should complete");
        assert_eq!(indexed.job.canonical_root, canonical_root);
        assert_eq!(manager.snapshot().active_runtimes, 1);
        assert!(manager.runtime_snapshot(&canonical_root).watcher_active);
        let runtime = manager
            .runtime(canonical_root.clone(), &IndexOptions::default())
            .expect("runtime");
        assert_eq!(
            watchers
                .watches
                .lock()
                .expect("watches should be readable")
                .len(),
            1
        );

        let epoch = super::lock(&runtime.index_status).invalidate();
        assert!(super::lock(&runtime.index_status).record(epoch, &inspected_info(), None));

        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert(PathBuf::from("src/lib.rs"))],
            })
            .await
            .expect("watch change should be delivered");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while executor
                .calls
                .lock()
                .expect("calls should be readable")
                .len()
                < 2
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watch index should run");
        assert!(super::lock(&runtime.index_status).snapshot.is_none());
        {
            let calls = executor.calls.lock().expect("calls should be readable");
            assert_eq!(calls[0].embedding_concurrency, Some(8));
            assert_eq!(calls[1].embedding_concurrency, None);
            assert_eq!(
                calls[1].changes,
                [IndexChange::Upsert(PathBuf::from("src/lib.rs"))]
            );
        }

        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Rescan],
            })
            .await
            .expect("reconcile should be delivered");
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while executor
                .calls
                .lock()
                .expect("calls should be readable")
                .len()
                < 3
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reconcile index should run");
        {
            let calls = executor.calls.lock().expect("calls should be readable");
            assert_eq!(calls[2].changes, [IndexChange::Rescan]);
            assert_eq!(calls[2].embedding_concurrency, None);
        }
    }

    async fn assert_nested_index_after_parent_query(rebuild: bool) {
        use zg_engine::{
            ZvecGrep,
            api::{
                context::{ContextOptions, options::RefreshPolicy},
                index::options::{Device, EmbeddingModelSpec, ScanRulesUpdate},
            },
        };
        use zg_transport_mcp::IndexOperationProvider;

        let directory = tempdir().expect("nested workspaces");
        let root = std::fs::canonicalize(directory.path()).expect("parent root");
        let child = root.join("sub");
        std::fs::create_dir(root.join("docs")).expect("parent sources");
        std::fs::create_dir_all(child.join("src")).expect("child sources");
        let engine = Arc::new(ZvecGrep::new());
        let mut options = IndexOptions {
            root: Some(root.clone()),
            embedding: Some(EmbeddingModelSpec {
                reference: "local/potion-retrieval-32m".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Cpu,
            }),
            scan: ScanRulesUpdate {
                globs: Some(vec!["docs/**".into()]),
                ..ScanRulesUpdate::default()
            },
            ..IndexOptions::default()
        };
        engine.index(options.clone()).await.expect("parent index");
        // Isolate root routing from native events that can legitimately refresh
        // the parent manifest's timestamp while the child index is being built.
        let (_sender, receiver) = mpsc::channel(4);
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(super::ZvecGrepIndexExecutor {
                engine: Arc::clone(&engine),
            }),
            Arc::new(ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            }),
            SchedulerConfig::default(),
        );
        let result = IndexOperationProvider::search(
            &manager,
            &engine,
            ContextOptions {
                root: Some(child.clone()),
                query: Some("needle".into()),
                refresh: Some(RefreshPolicy::Wait),
                auto_update: false,
                ..ContextOptions::default()
            },
        )
        .await
        .expect("query discovers and refreshes parent index");
        assert_eq!(result.root, root);
        assert_eq!(manager.snapshot().active_runtimes, 1);
        let parent_manifest = root.join(".zvec-grep/manifest.json");
        let before = std::fs::read(&parent_manifest).expect("parent manifest");

        options.root = Some(child.clone());
        options.embedding.as_mut().expect("child model").reference =
            "local/potion-code-16m-v2".into();
        options.scan.globs = Some(vec!["src/**".into()]);
        options.rebuild = rebuild;
        let indexed = manager
            .submit_index(options, true)
            .await
            .expect("child submission");
        assert_eq!(
            indexed.job.state,
            super::JobState::Succeeded,
            "{:?}",
            indexed.job.error
        );
        assert_eq!(indexed.job.canonical_root, child);
        assert!(child.join(".zvec-grep/manifest.json").is_file());
        assert_eq!(
            std::fs::read(parent_manifest).expect("parent manifest unchanged"),
            before
        );
        assert_eq!(
            engine
                .info(InfoOptions {
                    root: Some(child.clone()),
                    include_status: false,
                    include_counts: false,
                })
                .await
                .expect("child info")
                .root,
            child
        );
        assert_eq!(manager.snapshot().active_runtimes, 2);
        manager.shutdown_all().await.expect("runtime shutdown");
        engine.close();
    }

    #[tokio::test]
    async fn nested_index_after_parent_query_uses_child_root() {
        assert_nested_index_after_parent_query(false).await;
    }

    #[tokio::test]
    async fn nested_index_rebuild_after_parent_query_keeps_parent() {
        assert_nested_index_after_parent_query(true).await;
    }

    #[tokio::test]
    async fn failed_index_keeps_the_runtime_visible_without_starting_a_watcher() {
        let workspace = tempdir().expect("workspace should be created");
        let (_sender, receiver) = mpsc::channel(1);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(FailingExecutor),
            watchers.clone(),
            SchedulerConfig::default(),
        );

        let failed = manager
            .submit_index(
                IndexOptions {
                    root: Some(workspace.path().to_path_buf()),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("failed job should remain inspectable");

        assert_eq!(failed.job.state, crate::job_scheduler::JobState::Failed);
        assert_eq!(manager.snapshot().active_runtimes, 1);
        assert!(
            watchers
                .watches
                .lock()
                .expect("watches should be readable")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn drop_stops_the_watcher_releases_the_runtime_and_then_drops_storage() {
        let workspace = tempdir().expect("workspace should be created");
        let executor = Arc::new(RecordingExecutor::default());
        let (_sender, receiver) = mpsc::channel(1);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers.clone(),
            SchedulerConfig::default(),
        );
        let indexed = manager
            .submit_index(
                IndexOptions {
                    root: Some(workspace.path().to_path_buf()),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("index should activate the runtime");

        let removed = manager
            .drop_index(InfoOptions {
                root: Some(workspace.path().to_path_buf()),
                include_status: false,
                include_counts: false,
            })
            .await
            .expect("drop should complete");

        assert!(removed.removed);
        assert_eq!(watchers.closes.load(Ordering::Acquire), 1);
        assert_eq!(executor.drops.load(Ordering::Acquire), 1);
        assert_eq!(manager.snapshot().active_runtimes, 0);
        assert!(manager.job_for_root(&indexed.job.canonical_root).is_none());
        assert!(matches!(
            manager.inner.scheduler.wait(indexed.job.id).await,
            Err(crate::job_scheduler::SchedulerError::UnknownJob(_))
        ));
    }

    #[tokio::test]
    async fn shutdown_closes_all_watchers_and_rejects_later_jobs() {
        use zg_engine::{
            ZvecGrep,
            api::relationships::{Direction, RelationshipOptions},
        };
        use zg_transport_mcp::IndexOperationProvider;
        let workspace = tempdir().expect("workspace should be created");
        let executor = Arc::new(RecordingExecutor::default());
        let (_sender, receiver) = mpsc::channel(1);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager =
            WorkspaceRuntimeManager::new(executor, watchers.clone(), SchedulerConfig::default());
        let options = IndexOptions {
            root: Some(workspace.path().to_path_buf()),
            ..IndexOptions::default()
        };
        manager
            .submit_index(options.clone(), true)
            .await
            .expect("index should activate a watcher");

        manager.shutdown_all().await.expect("shutdown should drain");

        assert_eq!(watchers.closes.load(Ordering::Acquire), 1);
        assert_eq!(manager.snapshot().active_runtimes, 0);
        assert!(manager.submit_index(options.clone(), false).await.is_err());
        let engine = ZvecGrep::new();
        for direction in [Direction::In, Direction::Out] {
            let error = manager
                .relationships(
                    &engine,
                    direction,
                    RelationshipOptions {
                        root: options.root.clone(),
                        symbol: "run".into(),
                        ..RelationshipOptions::default()
                    },
                )
                .await
                .expect_err("closed runtimes reject reads");
            assert_eq!(error.code(), EngineError::RESOURCE_CLOSED);
        }
    }
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn manual_updates_replace_the_watcher_once_without_replaying_configuration() {
        use zg_engine::api::index::{FtsConfigUpdate, options::ScanRulesUpdate};
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let fts = FtsConfigUpdate::new(Some("standard".into()), None, None).expect("FTS update");
        let executor = Arc::new(RecordingExecutor::default());
        let (sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers.clone(),
            SchedulerConfig::default(),
        );
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("initial index");
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    rebuild: true,
                    reset_paths: true,
                    allow_remote: true,
                    allow_remote_media: true,
                    embedding_concurrency: Some(8),
                    save_workspace_grant: true,
                    authorized_remote: vec![zg_engine::authorization::IndexAuthorization {
                        images: false,
                        index_dir: None,
                        root: root.clone(),
                        workspace_roots: vec![root.clone()],
                        model: "qwen/text-embedding-v4".into(),
                        endpoint: "https://once.example.test/embedding".into(),
                        endpoint_host: "once.example.test".into(),
                        data_scopes: vec![
                            zg_engine::authorization::AuthorizationDataScope::TextCode,
                        ],
                    }],
                    scan: ScanRulesUpdate {
                        globs: Some(vec!["*.rs".into()]),
                        include_hidden: Some(false),
                        max_depth: Some(None),
                        ..ScanRulesUpdate::default()
                    },
                    fts: Some(fts.clone()),
                    graph_indexing: Some(true),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("manual reconfiguration");
        assert_eq!(watchers.watches.lock().expect("watches").len(), 2);
        assert_eq!(watchers.closes.load(Ordering::Acquire), 1);
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert("changed.rs".into())],
            })
            .await
            .expect("watch change");
        tokio::time::timeout(Duration::from_secs(2), async {
            while executor.calls.lock().expect("calls").len() < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watch job starts");
        manager.inner.scheduler.wait_for_root_idle(&root).await;
        {
            let calls = executor.calls.lock().expect("calls");
            assert_eq!(calls[1].embedding_concurrency, Some(8));
            assert_eq!(calls[1].fts.as_ref(), Some(&fts));
            let watched = &calls[2];
            assert!(watched.fts.is_none());
            assert_eq!(watched.embedding_concurrency, None);
            assert_eq!(watched.scan, ScanRulesUpdate::default());
            assert_eq!(watched.graph_indexing, None);
            assert!(!watched.rebuild);
            assert!(!watched.reset_paths);
            assert!(!watched.allow_remote);
            assert!(!watched.allow_remote_media);
            assert!(watched.authorized_remote.is_empty());
            assert!(!watched.save_workspace_grant);
            assert_eq!(
                watched.changes,
                vec![IndexChange::Upsert("changed.rs".into())]
            );
        }
        assert_eq!(
            watchers.watches.lock().expect("watches").len(),
            2,
            "watch completion must not restart its own session"
        );
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn pending_policy_retries_after_a_busy_successor_without_losing_the_old_watcher() {
        use zg_engine::api::index::options::ScanRulesUpdate;
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (started, mut calls) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(BusyWatcherFactory {
            inner: ManualWatcherFactory {
                receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
                watches: Mutex::new(Vec::new()),
                closes: Arc::new(AtomicUsize::new(0)),
            },
            busy: AtomicBool::new(false),
            blocked: tokio::sync::Notify::new(),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers.clone(),
            SchedulerConfig::default(),
        );
        let runtime = manager
            .runtime(root.clone(), &IndexOptions::default())
            .expect("runtime");
        manager
            .ensure_watching(Arc::clone(&runtime))
            .await
            .expect("old watcher");
        watchers.busy.store(true, Ordering::Release);
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    embedding_concurrency: Some(5),
                    scan: ScanRulesUpdate {
                        include_hidden: Some(true),
                        ..ScanRulesUpdate::default()
                    },
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("manual reconfiguration");
        calls.recv().await.expect("manual writer starts");
        let successor = manager
            .inner
            .scheduler
            .submit(
                root.clone(),
                IndexOptions {
                    root: Some(root.clone()),
                    changes: vec![IndexChange::Rescan],
                    ..IndexOptions::default()
                },
                crate::job_scheduler::JobReason::Watch,
            )
            .expect("watch successor");
        executor.release.add_permits(1);
        calls.recv().await.expect("successor starts");
        tokio::time::timeout(Duration::from_secs(2), watchers.blocked.notified())
            .await
            .expect("policy refresh observes busy writer");
        assert_eq!(watchers.inner.closes.load(Ordering::Acquire), 0);
        assert!(super::lock(&runtime.pending_watcher_configuration).is_some());
        watchers.busy.store(false, Ordering::Release);
        executor.release.add_permits(1);
        manager
            .inner
            .scheduler
            .wait(successor.job.id)
            .await
            .expect("successor completes");
        tokio::time::timeout(Duration::from_secs(2), async {
            while watchers.inner.watches.lock().expect("watches").len() < 2
                || super::lock(&runtime.pending_watcher_configuration).is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pending policy is retried after idle");
        assert_eq!(watchers.inner.closes.load(Ordering::Acquire), 1);
        assert_eq!(
            super::lock(&runtime.index_template).embedding_concurrency,
            None
        );
        assert!(super::lock(&runtime.pending_watcher_configuration).is_none());
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn failed_manual_update_preserves_the_live_watcher_and_execution_template() {
        use zg_engine::api::index::options::ScanRulesUpdate;
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let executor = Arc::new(RecordingExecutor::default());
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers.clone(),
            SchedulerConfig::default(),
        );
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    embedding_concurrency: Some(2),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("initial index");
        executor.fail.store(true, Ordering::Release);
        let failed = manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    embedding_concurrency: Some(99),
                    scan: ScanRulesUpdate {
                        include_hidden: Some(true),
                        ..ScanRulesUpdate::default()
                    },
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("failed result");
        assert_eq!(failed.job.state, crate::job_scheduler::JobState::Failed);
        assert_eq!(watchers.watches.lock().expect("watches").len(), 1);
        assert_eq!(watchers.closes.load(Ordering::Acquire), 0);
        let runtime = manager
            .runtime(root.clone(), &IndexOptions::default())
            .expect("runtime");
        assert_eq!(
            super::lock(&runtime.index_template).embedding_concurrency,
            None
        );
        assert!(manager.runtime_snapshot(&root).watcher_active);
        {
            let calls = executor.calls.lock().expect("calls");
            assert_eq!(calls[0].embedding_concurrency, Some(2));
            assert_eq!(calls[1].embedding_concurrency, Some(99));
        }
        manager.shutdown_all().await.expect("shutdown");
    }

    fn crc32_ieee(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn adler32(bytes: &[u8]) -> u32 {
        let mut s1 = 1u32;
        let mut s2 = 0u32;
        for &b in bytes {
            s1 = (s1 + u32::from(b)) % 65_521;
            s2 = (s2 + s1) % 65_521;
        }
        (s2 << 16) | s1
    }

    fn test_four_color_png_16x16() -> Vec<u8> {
        let mut raw = Vec::with_capacity(16 * (1 + 16 * 3));
        for y in 0..16u8 {
            raw.push(0); // filter = None
            for x in 0..16u8 {
                let rgb = match (x < 8, y < 8) {
                    (true, true) => [220, 40, 40],
                    (false, true) => [40, 200, 40],
                    (true, false) => [40, 80, 220],
                    (false, false) => [230, 200, 30],
                };
                raw.extend_from_slice(&rgb);
            }
        }
        let mut zlib = Vec::with_capacity(2 + 5 + raw.len() + 4);
        zlib.extend_from_slice(&[0x78, 0x01, 0x01]);
        let len = u16::try_from(raw.len()).expect("raw png len");
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(&raw);
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

        let write_chunk = |out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]| {
            out.extend_from_slice(&u32::try_from(data.len()).expect("chunk len").to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(data);
            let mut crc_input = Vec::with_capacity(4 + data.len());
            crc_input.extend_from_slice(tag);
            crc_input.extend_from_slice(data);
            out.extend_from_slice(&crc32_ieee(&crc_input).to_be_bytes());
        };

        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&16u32.to_be_bytes());
        ihdr.extend_from_slice(&16u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        write_chunk(&mut png, b"IHDR", &ihdr);
        write_chunk(&mut png, b"IDAT", &zlib);
        write_chunk(&mut png, b"IEND", &[]);
        png
    }

    fn build_store_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, data) in entries {
            let offset = u32::try_from(out.len()).expect("zip offset");
            let crc = crc32_ieee(data);
            let size = u32::try_from(data.len()).expect("zip size");
            let name_bytes = name.as_bytes();
            let name_len = u16::try_from(name_bytes.len()).expect("name len");

            out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&name_len.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = u32::try_from(out.len()).expect("cd offset");
        let cd_size = u32::try_from(cd.len()).expect("cd size");
        let count = u16::try_from(entries.len()).expect("entry count");
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn s02_r3_real_daemon_watcher_blocks_unauthorized_docx_image_and_formula_with_zero_image_uploads()
     {
        use axum::{Json, Router, extract::State, routing::post};
        use zg_engine::api::index::options::{Device, EmbeddingModelSpec};
        use zg_engine::authorization::{AuthorizationDataScope, grant_with_scopes};

        struct MockQwenCounters {
            text_inputs: AtomicUsize,
            image_inputs: AtomicUsize,
        }

        type ObservedIndexOutcome = Result<(), (String, String)>;

        struct ObservingZvecGrepExecutor {
            inner: super::ZvecGrepIndexExecutor,
            outcomes: Arc<Mutex<Vec<ObservedIndexOutcome>>>,
        }

        #[async_trait]
        impl IndexExecutor for ObservingZvecGrepExecutor {
            async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
                let res = self.inner.index(options).await;
                let summary = match &res {
                    Ok(_) => Ok(()),
                    Err(err) => Err((err.code().to_owned(), err.message().to_owned())),
                };
                self.outcomes.lock().expect("outcomes").push(summary);
                res
            }
        }

        async fn handle_embed(
            State(counters): State<Arc<MockQwenCounters>>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            let dim = usize::try_from(body["parameters"]["dimension"].as_u64().unwrap_or(1024))
                .unwrap_or(1024);
            let contents = body["input"]["contents"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let embeddings: Vec<serde_json::Value> = contents
                .iter()
                .enumerate()
                .map(|(idx, item)| {
                    if item.get("image").is_some() {
                        counters.image_inputs.fetch_add(1, Ordering::SeqCst);
                    } else {
                        counters.text_inputs.fetch_add(1, Ordering::SeqCst);
                    }
                    serde_json::json!({
                        "index": idx,
                        "embedding": vec![0.25f32; dim],
                    })
                })
                .collect();
            Json(serde_json::json!({ "output": { "embeddings": embeddings } }))
        }

        // Watchers only use locally configured endpoints and credentials.
        // Isolate the mock service from the user's config and other tests.
        const CHILD: &str = "ZG_TEST_DOCX_WATCHER_HOME";
        let Some(home) = std::env::var_os(CHILD) else {
            let home = tempdir().expect("home");
            let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args(["--exact", "workspace_runtime::tests::s02_r3_real_daemon_watcher_blocks_unauthorized_docx_image_and_formula_with_zero_image_uploads", "--nocapture"])
                .env(CHILD, home.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("ZVEC_GREP_HOME", home.path())
                .env("ZVEC_GREP_API_KEY", "test-api-key")
                .env_remove("ZVEC_GREP_ENDPOINT")
                .status().expect("isolated watcher test");
            assert!(status.success());
            return;
        };

        let counters = Arc::new(MockQwenCounters {
            text_inputs: AtomicUsize::new(0),
            image_inputs: AtomicUsize::new(0),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock qwen");
        let addr = listener.local_addr().expect("addr");
        let endpoint = format!("http://{addr}/embeddings");
        let app = Router::new()
            .route("/embeddings", post(handle_embed))
            .with_state(Arc::clone(&counters));
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let png = test_four_color_png_16x16();

        let ct = br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
        let root_rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;
        let pure_docx = build_store_zip(&[
            ("[Content_Types].xml", ct),
            ("_rels/.rels", root_rels),
            (
                "word/document.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Pure text GeoMath specification without media.</w:t></w:r></w:p></w:body></w:document>"#,
            ),
            ("word/media/unused.png", &png),
        ]);
        std::fs::write(root.join("pure.docx"), &pure_docx).expect("write pure docx");

        let model_ref = "qwen/qwen3-vl-embedding";
        let config = PathBuf::from(home).join(".zvec-grep");
        std::fs::create_dir_all(&config).expect("config directory");
        std::fs::write(
            config.join("config.json"),
            serde_json::json!({"version": 1, "models": { (model_ref): {"endpoint": endpoint} }})
                .to_string(),
        )
        .expect("configure mock endpoint");
        // Persist a TEXT-ONLY workspace grant (NO `document_media`!).
        grant_with_scopes(
            &root,
            Some(model_ref),
            Some(&endpoint),
            &[AuthorizationDataScope::TextCode],
        )
        .expect("text-only grant");

        let engine = Arc::new(zg_engine::ZvecGrep::new());
        let outcomes = Arc::new(Mutex::new(Vec::new()));
        let executor = Arc::new(ObservingZvecGrepExecutor {
            inner: super::ZvecGrepIndexExecutor { engine },
            outcomes: Arc::clone(&outcomes),
        });
        let (sender, receiver) = mpsc::channel(8);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager =
            WorkspaceRuntimeManager::new(executor, watchers.clone(), SchedulerConfig::default());

        // Step 1: Initial manual index succeeds (even with one-time `allow_remote_media: true`,
        // which `index_template` MUST strip before the watcher starts!).
        let initial = manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    embedding: Some(EmbeddingModelSpec {
                        reference: model_ref.to_owned(),
                        revision: None,
                        cache_dir: None,
                        endpoint: Some(endpoint.clone()),
                        device: Device::Auto,
                    }),
                    api_key: Some("test-api-key".to_owned()),
                    allow_remote: true,
                    allow_remote_media: true,
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("initial submit");
        assert_eq!(
            initial.job.state,
            crate::job_scheduler::JobState::Succeeded,
            "initial pure-text index must succeed: {:?}",
            initial.job.error
        );
        assert!(counters.text_inputs.load(Ordering::SeqCst) >= 1);
        assert_eq!(counters.image_inputs.load(Ordering::SeqCst), 0);

        // Step 2: Drop an embedded-image DOCX while watcher is running -> REAL WorkspaceIndexService
        // automatically constructs RemoteMediaAuthGate and blocks upload with ZERO image requests!
        let img_docx = build_store_zip(&[
            ("[Content_Types].xml", ct),
            ("_rels/.rels", root_rels),
            (
                "word/_rels/document.xml.rels",
                br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/fig1.png"/></Relationships>"#,
            ),
            (
                "word/document.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body><w:p><w:r><w:t>Figure 1: System topology.</w:t></w:r></w:p><w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="Fig1" descr="Topology"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg1"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#,
            ),
            ("word/media/fig1.png", &png),
        ]);
        std::fs::write(root.join("added_img.docx"), &img_docx).expect("write img docx");
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert("added_img.docx".into())],
            })
            .await
            .expect("send img change");
        tokio::time::timeout(Duration::from_secs(10), async {
            while outcomes.lock().expect("outcomes").len() < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("watcher image job finishes");
        manager.inner.scheduler.wait_for_root_idle(&root).await;
        {
            let guard = outcomes.lock().expect("outcomes");
            let (code, message) = guard[1]
                .as_ref()
                .expect_err("S02-R3: watcher MUST reject unauthorized embedded image DOCX");
            assert_eq!(code.as_str(), EngineError::PERMISSION_DENIED);
            assert!(
                message.contains("document_media"),
                "expected document_media consent error, got: {message}"
            );
        }
        assert_eq!(
            counters.image_inputs.load(Ordering::SeqCst),
            0,
            "S02-R3: ZERO image payloads may be sent to remote server by unauthorized watcher!"
        );

        // Step 3: Drop an OMML formula DOCX while watcher is running -> rendered formula PNG is
        // ALSO blocked by REAL WorkspaceIndexService's RemoteMediaAuthGate with ZERO image uploads!
        let formula_docx = build_store_zip(&[
            ("[Content_Types].xml", ct),
            ("_rels/.rels", root_rels),
            (
                "word/document.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math"><w:body><w:p><m:oMathPara><m:oMath><m:r><m:t>E=m</m:t></m:r><m:sSup><m:e><m:r><m:t>c</m:t></m:r></m:e><m:sup><m:r><m:t>2</m:t></m:r></m:sup></m:sSup></m:oMath></m:oMathPara></w:p></w:body></w:document>"#,
            ),
        ]);
        std::fs::write(root.join("added_formula.docx"), &formula_docx).expect("write formula docx");
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert("added_formula.docx".into())],
            })
            .await
            .expect("send formula change");
        tokio::time::timeout(Duration::from_secs(10), async {
            while outcomes.lock().expect("outcomes").len() < 3 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("watcher formula job finishes");
        manager.inner.scheduler.wait_for_root_idle(&root).await;
        {
            let guard = outcomes.lock().expect("outcomes");
            let (code, message) = guard[2]
                .as_ref()
                .expect_err("S02-R3: watcher MUST reject unauthorized OMML formula PNG");
            assert_eq!(code.as_str(), EngineError::PERMISSION_DENIED);
            assert!(
                message.contains("document_media"),
                "expected document_media consent error for formula, got: {message}"
            );
        }
        assert_eq!(
            counters.image_inputs.load(Ordering::SeqCst),
            0,
            "S02-R3: ZERO formula PNG payloads may be sent before DocumentMedia consent!"
        );

        // Step 4: Explicitly grant `DocumentMedia`, then deliver watcher update -> BOTH upload!
        grant_with_scopes(
            &root,
            Some(model_ref),
            Some(&endpoint),
            &[
                AuthorizationDataScope::TextCode,
                AuthorizationDataScope::DocumentMedia,
            ],
        )
        .expect("grant media scope");
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![
                    WorkspaceChange::Upsert("added_img.docx".into()),
                    WorkspaceChange::Upsert("added_formula.docx".into()),
                ],
            })
            .await
            .expect("send authorized media changes");
        tokio::time::timeout(Duration::from_secs(10), async {
            while outcomes.lock().expect("outcomes").len() < 4 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("authorized watcher job finishes");
        manager.inner.scheduler.wait_for_root_idle(&root).await;
        {
            let guard = outcomes.lock().expect("outcomes");
            assert!(
                guard[3].is_ok(),
                "authorized watcher job must succeed after DocumentMedia grant: {:?}",
                guard[3]
            );
        }
        assert!(
            counters.image_inputs.load(Ordering::SeqCst) >= 2,
            "expected both image and rendered formula PNG to embed after DocumentMedia grant, got {}",
            counters.image_inputs.load(Ordering::SeqCst)
        );

        manager.shutdown_all().await.expect("shutdown");
        server_task.abort();
    }

    #[tokio::test]
    async fn home_status_inspection_succeeds_with_centralized_storage() {
        const CHILD: &str = "ZG_TEST_DAEMON_CENTRALIZED_HOME";
        let Some(home) = std::env::var_os(CHILD) else {
            let home = tempdir().expect("home");
            let mut command =
                std::process::Command::new(std::env::current_exe().expect("test binary"));
            command
                .args([
                    "--exact",
                    "workspace_runtime::tests::home_status_inspection_succeeds_with_centralized_storage",
                    "--nocapture",
                ])
                .env(CHILD, home.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path());
            for key in [
                "ZVEC_GREP_MODE",
                "ZVEC_GREP_EMBEDDING",
                "ZVEC_GREP_DEVICE",
                "ZVEC_GREP_API_KEY",
                "ZVEC_GREP_ENDPOINT",
                "ZVEC_GREP_MODEL_CACHE",
            ] {
                command.env_remove(key);
            }
            let output = command.output().expect("isolated daemon test");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };
        let home = PathBuf::from(home).canonicalize().expect("canonical home");
        let project = home.join("projects/app");
        let unrelated = home.join("work/unindexed");
        std::fs::create_dir_all(&project).expect("project");
        std::fs::create_dir_all(&unrelated).expect("unrelated");
        let storage = home.join(".zvec-grep/indexes/app");
        let engine = Arc::new(zg_engine::ZvecGrep::new());
        engine
            .index(IndexOptions {
                root: Some(project.clone()),
                index_dir: Some(storage.clone()),
                ..IndexOptions::default()
            })
            .await
            .expect("centralized external index");

        let manager = WorkspaceRuntimeManager::native(Arc::clone(&engine));
        for dir in [&home, &unrelated] {
            let info = manager
                .info(
                    &engine,
                    InfoOptions {
                        root: Some(dir.clone()),
                        include_status: true,
                        include_counts: false,
                    },
                )
                .await
                .expect("server status inspection under centralized HOME");
            assert_eq!(
                info.index_status(),
                zg_engine::api::info::result::IndexStatus::Uninitialized
            );
        }

        assert_stale_inspected_storage_rechecks_live_runtime(&manager, &home, &project, &storage);

        manager.shutdown_all().await.expect("shutdown");
        engine.close();
    }

    fn assert_stale_inspected_storage_rechecks_live_runtime(
        manager: &WorkspaceRuntimeManager,
        home: &Path,
        project: &Path,
        storage: &Path,
    ) {
        // A stale pre-registration metadata snapshot must reuse the live external runtime.
        let live = manager
            .runtime(
                project.to_path_buf(),
                &IndexOptions {
                    root: Some(project.to_path_buf()),
                    expected_index_dir: Some(storage.to_path_buf()),
                    ..IndexOptions::default()
                },
            )
            .expect("live external runtime");
        let reused = manager
            .runtime_with_storage(
                project.to_path_buf(),
                &IndexOptions {
                    root: Some(project.to_path_buf()),
                    ..IndexOptions::default()
                },
                Some(project.join(".zvec-grep").as_path()),
            )
            .expect("stale inspected snapshot rechecks current registration");
        assert!(Arc::ptr_eq(&live, &reused));
        assert_eq!(
            super::lock(&reused.index_template)
                .expected_index_dir
                .as_deref(),
            Some(storage)
        );
        drop(reused);
        drop(live);

        // When resolution fails for an unavailable registered external dir, propagate the error
        // without retiring the live runtime based on a stale snapshot.
        let offline = home.join(".zvec-grep/indexes/app-offline");
        std::fs::rename(storage, &offline).expect("temporarily move external storage offline");
        let err = manager
            .runtime_with_storage(
                project.to_path_buf(),
                &IndexOptions {
                    root: Some(project.to_path_buf()),
                    ..IndexOptions::default()
                },
                Some(project.join(".zvec-grep").as_path()),
            )
            .err()
            .expect("unavailable registered storage must not silently retire live runtime");
        assert_eq!(err.code(), zg_engine::EngineError::NOT_FOUND);
        assert!(
            super::lock(&manager.inner.runtimes).contains_key(project),
            "live runtime must remain registered when resolve fails"
        );
        std::fs::rename(&offline, storage).expect("restore external storage");
    }

    mod freshness;
    mod lifecycle;
}
