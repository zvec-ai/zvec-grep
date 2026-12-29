//! Resident workspace runtimes and native watcher orchestration.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use thiserror::Error;
use tokio::{
    sync::{mpsc, oneshot, watch},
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
            options::{ScanRules, WorkspaceChange as IndexChange},
        },
        info::{DropResult, InfoOptions, InfoResult, result::IndexStatusSnapshot},
        relationships::{Direction, RelationshipOptions, RelationshipResult},
    },
};
use zg_host_native::{
    HostError, HostErrorSite, TaskControl, WorkspaceChange, WorkspaceWatchSessionPort,
};

use crate::job_scheduler::{
    IndexExecutor, IndexJobScheduler, IndexJobSnapshot, JobReason, JobState, JobWaitHandle,
    SchedulerConfig, SchedulerError, SchedulerSnapshot,
};
mod lifecycle;
use lifecycle::{RuntimeActivity, RuntimeDropGuard, RuntimeLifecycle};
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
    index_dir: PathBuf,
    pending_watcher_configuration: Mutex<Option<uuid::Uuid>>,
    activations: Mutex<ActivationCoordinator>,
    activation_retry_scheduled: AtomicBool,
    index_status: Mutex<CachedIndexStatus>,
    status_inspection: tokio::sync::Mutex<()>,
    watcher: tokio::sync::Mutex<Option<WatcherHandle>>,
    watcher_active: AtomicBool,
    dirty_revision: AtomicU64,
    indexed_revision: AtomicU64,
    freshness: Mutex<Freshness>,
    refresh: tokio::sync::Mutex<()>,
    #[cfg(test)]
    on_root_idle_pending: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    on_settle_jobs_pending: Arc<tokio::sync::Notify>,
}

struct PendingActivation {
    job_id: uuid::Uuid,
    revision: u64,
    reconfigure: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JobActivationStatus {
    Pending,
    Enqueued(u64),
    Skipped,
}

enum ActivationWait {
    Ready(JobActivationStatus),
    Pending(watch::Receiver<JobActivationStatus>),
}

enum ActivationWork {
    Manual(PendingActivation, u64),
    EnsureWatching,
}

const MAX_ACTIVATION_HISTORY: usize = 256;

/// Coalesces per-job completion continuations and per-root watcher activations
/// so shared jobs share one activation result and repeated retries or watcher
/// batches never pile up unbounded background tasks or `RuntimeActivity` guards.
struct ActivationCoordinator {
    pending_jobs: HashMap<uuid::Uuid, watch::Receiver<JobActivationStatus>>,
    finished_jobs: HashMap<uuid::Uuid, JobActivationStatus>,
    finished_order: VecDeque<uuid::Uuid>,
    watch_jobs: HashMap<uuid::Uuid, bool>,
    pending: Option<PendingActivation>,
    pending_ensure: bool,
    runner_active: bool,
    next_seq: u64,
    completed_tx: watch::Sender<u64>,
}

impl Default for ActivationCoordinator {
    fn default() -> Self {
        let (completed_tx, _) = watch::channel(0);
        Self {
            pending_jobs: HashMap::new(),
            finished_jobs: HashMap::new(),
            finished_order: VecDeque::new(),
            watch_jobs: HashMap::new(),
            pending: None,
            pending_ensure: false,
            runner_active: false,
            next_seq: 0,
            completed_tx,
        }
    }
}

impl ActivationCoordinator {
    fn finish_job(&mut self, job_id: uuid::Uuid, status: JobActivationStatus) {
        self.pending_jobs.remove(&job_id);
        self.finished_jobs.insert(job_id, status);
        self.finished_order.push_back(job_id);
        while self.finished_order.len() > MAX_ACTIVATION_HISTORY {
            if let Some(oldest) = self.finished_order.pop_front() {
                self.finished_jobs.remove(&oldest);
            }
        }
    }
}

struct ExclusiveCancelGuard {
    scheduler: IndexJobScheduler,
    job_id: uuid::Uuid,
    armed: bool,
}

impl ExclusiveCancelGuard {
    fn new(scheduler: IndexJobScheduler, job_id: uuid::Uuid) -> Self {
        Self {
            scheduler,
            job_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ExclusiveCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.scheduler.cancel_exclusive(self.job_id);
        }
    }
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
    // Saved workspace settings are authoritative for watch jobs. Starting from
    // defaults keeps one-operation consent and configuration patches out of them.
    fn watch_options(&self) -> IndexOptions {
        IndexOptions {
            root: Some(self.canonical_root.clone()),
            expected_index_dir: Some(self.index_dir.clone()),
            // Watchers run unattended and can be activated by an MCP request after
            // a status check has already created the workspace runtime.
            configured_endpoints_only: true,
            ..IndexOptions::default()
        }
    }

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
            Self::Scheduler(SchedulerError::Cancelled) => {
                EngineError::cancelled("index request was cancelled")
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
        let signal = wait.then(|| options.signal.clone()).flatten();
        options = zg_engine::workspace_location::prepare_index_request(options).await?;
        // Re-check cancellation after blocking preflight so a disconnected
        // client never mutates runtime state or queued shared jobs.
        if signal.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Err(WorkspaceRuntimeError::Engine(EngineError::cancelled(
                "index request was cancelled",
            )));
        }
        let canonical_root = canonical_root(options.root.as_deref())?;
        options.root = Some(canonical_root.clone());
        let runtime =
            self.runtime_with_storage(canonical_root, options.expected_index_dir.as_deref(), None)?;
        let target_revision = runtime.dirty_revision.load(Ordering::Acquire);
        let submitted =
            runtime.submit_tracked(&self.inner.scheduler, options, JobReason::Manual)?;
        let mut cancel_guard =
            wait.then(|| ExclusiveCancelGuard::new(self.inner.scheduler.clone(), submitted.job.id));
        let (activation_status_rx, activation_completed_rx) = self.schedule_job_activation(
            &runtime,
            submitted.handle.clone(),
            submitted.job.id,
            target_revision,
        );
        if !wait {
            return Ok(RuntimeIndexSubmission {
                job: submitted.job,
                reused: submitted.reused,
                result: None,
            });
        }

        let completed = wait_for_index_signal(
            signal.as_ref(),
            submitted.handle.wait_with_progress(reporter),
        )
        .await?;
        if let Some(guard) = &mut cancel_guard {
            guard.disarm();
        }
        runtime.complete_job(&completed);
        if completed.job.state == JobState::Succeeded {
            wait_for_index_signal(
                signal.as_ref(),
                self.settle_succeeded_index(
                    &runtime,
                    activation_status_rx,
                    activation_completed_rx,
                ),
            )
            .await?;
        }
        Ok(RuntimeIndexSubmission {
            job: completed.job,
            reused: submitted.reused,
            result: completed.result,
        })
    }

    fn schedule_job_activation(
        &self,
        runtime: &RuntimeActivity,
        handle: JobWaitHandle,
        job_id: uuid::Uuid,
        target_revision: u64,
    ) -> (ActivationWait, watch::Receiver<u64>) {
        let mut state = lock(&runtime.activations);
        let completed_rx = state.completed_tx.subscribe();
        if let Some(&status) = state.finished_jobs.get(&job_id) {
            return (ActivationWait::Ready(status), completed_rx);
        }
        if let Some(existing) = state.pending_jobs.get(&job_id) {
            return (ActivationWait::Pending(existing.clone()), completed_rx);
        }
        let (status_tx, status_rx) = watch::channel(JobActivationStatus::Pending);
        state.pending_jobs.insert(job_id, status_rx.clone());
        drop(state);

        let manager = self.clone();
        let activity = runtime.continuation();
        let runtime_ref = Arc::clone(runtime);
        tokio::spawn(async move {
            let completed = handle.wait().await;
            activity.complete_job(&completed);
            let status = if completed.job.state == JobState::Succeeded {
                let reconfigure = handle.reconfigure_watcher();
                let target_seq = manager.enqueue_activation(
                    &runtime_ref,
                    PendingActivation {
                        job_id: completed.job.id,
                        revision: target_revision,
                        reconfigure,
                    },
                );
                JobActivationStatus::Enqueued(target_seq)
            } else {
                JobActivationStatus::Skipped
            };
            lock(&runtime_ref.activations).finish_job(job_id, status);
            let _ = status_tx.send(status);
            // Release this job's continuation activity once the single per-root
            // activation runner owns the watcher activation, so repeated
            // retries never accumulate active runtime guards.
            drop(activity);
        });
        (ActivationWait::Pending(status_rx), completed_rx)
    }

    fn schedule_watch_completion(
        &self,
        activity: RuntimeActivity,
        handle: JobWaitHandle,
        job_id: uuid::Uuid,
        ensure_on_success: bool,
    ) {
        let runtime_ref = Arc::clone(&activity);
        {
            let mut state = lock(&runtime_ref.activations);
            if let Some(flag) = state.watch_jobs.get_mut(&job_id) {
                *flag |= ensure_on_success;
                return;
            }
            state.watch_jobs.insert(job_id, ensure_on_success);
        }
        let manager = self.clone();
        tokio::spawn(async move {
            let completed = handle.wait().await;
            activity.complete_job(&completed);
            let should_ensure = lock(&runtime_ref.activations)
                .watch_jobs
                .remove(&job_id)
                .unwrap_or(false);
            if completed.job.state == JobState::Succeeded && should_ensure {
                manager.enqueue_ensure_watching(&runtime_ref);
            }
            drop(activity);
        });
    }

    fn enqueue_activation(
        &self,
        runtime: &Arc<WorkspaceRuntime>,
        incoming: PendingActivation,
    ) -> u64 {
        let mut state = lock(&runtime.activations);
        state.next_seq = state.next_seq.wrapping_add(1);
        let target_seq = state.next_seq;
        match &mut state.pending {
            Some(existing) => {
                existing.job_id = incoming.job_id;
                existing.revision = existing.revision.max(incoming.revision);
                existing.reconfigure |= incoming.reconfigure;
            }
            None => state.pending = Some(incoming),
        }
        let should_spawn = !state.runner_active;
        if should_spawn {
            state.runner_active = true;
        }
        drop(state);
        if should_spawn {
            self.spawn_activation_runner(runtime);
        }
        target_seq
    }

    fn enqueue_ensure_watching(&self, runtime: &Arc<WorkspaceRuntime>) {
        let mut state = lock(&runtime.activations);
        state.pending_ensure = true;
        let should_spawn = !state.runner_active;
        if should_spawn {
            state.runner_active = true;
        }
        drop(state);
        if should_spawn {
            self.spawn_activation_runner(runtime);
        }
    }

    fn spawn_activation_runner(&self, runtime: &Arc<WorkspaceRuntime>) {
        if let Some(runner_activity) = RuntimeActivity::begin(runtime, false) {
            let manager = self.clone();
            tokio::spawn(async move {
                manager.run_activation_loop(runner_activity).await;
            });
        } else {
            let mut state = lock(&runtime.activations);
            state.runner_active = false;
            state.pending = None;
            state.pending_ensure = false;
            state.completed_tx.send_replace(state.next_seq);
        }
    }

    async fn run_activation_loop(&self, runtime: RuntimeActivity) {
        loop {
            let work = {
                let mut state = lock(&runtime.activations);
                if let Some(next) = state.pending.take() {
                    // Full activation supersedes a standalone ensure_watching request.
                    state.pending_ensure = false;
                    ActivationWork::Manual(next, state.next_seq)
                } else if std::mem::take(&mut state.pending_ensure) {
                    ActivationWork::EnsureWatching
                } else {
                    state.runner_active = false;
                    return;
                }
            };
            match work {
                ActivationWork::Manual(batch, batch_seq) => {
                    if let Err(error) = self
                        .on_index_succeeded(
                            Arc::clone(&runtime),
                            batch.job_id,
                            batch.revision,
                            batch.reconfigure,
                        )
                        .await
                    {
                        warn!(%error, root = %runtime.canonical_root.display(), "index succeeded but watcher activation failed");
                    }
                    let state = lock(&runtime.activations);
                    state.completed_tx.send_replace(batch_seq);
                }
                ActivationWork::EnsureWatching => {
                    if let Err(error) = self.ensure_watching(Arc::clone(&runtime)).await {
                        warn!(%error, root = %runtime.canonical_root.display(), "watch successor could not activate pending configuration");
                    }
                }
            }
        }
    }

    async fn settle_succeeded_index(
        &self,
        runtime: &RuntimeActivity,
        activation_wait: ActivationWait,
        mut completed_rx: watch::Receiver<u64>,
    ) {
        // Wait for the coalesced watcher activation without duplicating
        // `on_index_succeeded` or aborting it mid-install.
        let target_seq = match activation_wait {
            ActivationWait::Ready(JobActivationStatus::Enqueued(seq)) => Some(seq),
            ActivationWait::Ready(JobActivationStatus::Pending | JobActivationStatus::Skipped) => {
                None
            }
            ActivationWait::Pending(mut status_rx) => loop {
                let status = *status_rx.borrow_and_update();
                match status {
                    JobActivationStatus::Pending => {
                        if status_rx.changed().await.is_err() {
                            break None;
                        }
                    }
                    JobActivationStatus::Enqueued(seq) => break Some(seq),
                    JobActivationStatus::Skipped => break None,
                }
            },
        };
        if let Some(target_seq) = target_seq {
            wait_for_activation_seq(&mut completed_rx, target_seq).await;
        }
        // Policy installation acknowledges its reconciliation before returning.
        // A caller waiting for indexing must not race that followup writer.
        let wait_idle = self
            .inner
            .scheduler
            .wait_for_root_idle(&runtime.canonical_root);
        #[cfg(test)]
        let wait_idle = notify_on_pending(wait_idle, &runtime.on_root_idle_pending);
        wait_idle.await;
        if let Err(error) = self.ensure_watching(Arc::clone(runtime)).await {
            warn!(%error, "index completed with pending watcher configuration");
        } else if let Err(error) = self.flush_watcher(runtime).await {
            warn!(%error, "could not flush pending workspace changes after indexing");
        }
        // A filesystem event buffered during a rebuild can still be waiting for
        // debounce after the manual writer exits. Apply the admitted watch jobs
        // and their status invalidations before the next readiness inspection.
        let settle = runtime.settle_jobs(&self.inner.scheduler, None);
        #[cfg(test)]
        let settle = notify_on_pending(settle, &runtime.on_settle_jobs_pending);
        settle.await;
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
        let runtime =
            self.runtime_with_storage(root, options.expected_index_dir.as_deref(), None)?;
        options.expected_index_dir = Some(runtime.index_dir.clone());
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
                *options = runtime.watch_options();
            }
            scheduled = true;
            self.schedule_watch_completion(
                runtime.continuation(),
                submitted.handle.clone(),
                submitted.job.id,
                true,
            );
            if !wait {
                return Ok(true);
            }
            drop(refresh);
            let completed = submitted.handle.wait_with_progress(reporter.clone()).await;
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
        // Abort flush promptly when the watcher session is being closed so
        // `close_watcher` can acquire the watcher mutex and call `session.close()`
        // without deadlocking against a blocked background refresh.
        tokio::select! {
            biased;
            () = handle.cancellation.cancelled() => {
                Err(EngineError::cancelled("workspace watcher closed during flush"))
            }
            result = async {
                handle
                    .session
                    .flush_pending()
                    .await
                    .map_err(map_host_error)?;
                wait_for_pending_batches(&handle.barrier).await
            } => result,
        }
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
        let runtime =
            self.runtime_with_storage(metadata.root.clone(), None, Some(&metadata.home))?;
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
        // Block concurrent or queued watcher activations before releasing the
        // watcher mutex so a pending activation cannot install a fresh watcher
        // while `drop_index` drains canceled jobs.
        let _dropping = lock(&self.inner.runtimes)
            .get(&canonical_root)
            .cloned()
            .map(RuntimeDropGuard::enter);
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

    fn runtime(&self, canonical_root: PathBuf) -> Result<RuntimeActivity, EngineError> {
        self.runtime_with_storage(canonical_root, None, None)
    }

    fn runtime_with_storage(
        &self,
        canonical_root: PathBuf,
        expected_index_dir: Option<&Path>,
        inspected_storage: Option<&Path>,
    ) -> Result<RuntimeActivity, EngineError> {
        let mut runtimes = lock(&self.inner.runtimes);
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(EngineError::resource_closed(
                "workspace runtimes have been closed",
            ));
        }
        let mut storage = match (expected_index_dir, inspected_storage) {
            (Some(target), _) | (None, Some(target)) => target.to_path_buf(),
            (None, None) => zg_engine::workspace_location::resolve(&canonical_root)?,
        };
        if let Some(old) = runtimes.get(&canonical_root) {
            if old.index_dir != storage
                && expected_index_dir.is_none()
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
            if old.index_dir != storage {
                // An in-flight initial external build has not published its config.json
                // mapping yet, so status callers without an explicit target see default storage.
                let pending_unregistered = expected_index_dir.is_none()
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
            Arc::new(WorkspaceRuntime {
                lifecycle: Mutex::new(RuntimeLifecycle::default()),
                canonical_root,
                index_dir: storage,
                pending_watcher_configuration: Mutex::new(None),
                activations: Mutex::new(ActivationCoordinator::default()),
                activation_retry_scheduled: AtomicBool::new(false),
                index_status: Mutex::new(CachedIndexStatus::default()),
                status_inspection: tokio::sync::Mutex::new(()),
                watcher: tokio::sync::Mutex::new(None),
                watcher_active: AtomicBool::new(false),
                dirty_revision: AtomicU64::new(1),
                indexed_revision: AtomicU64::new(0),
                freshness: Mutex::new(Freshness::default()),
                refresh: tokio::sync::Mutex::new(()),
                #[cfg(test)]
                on_root_idle_pending: Arc::new(tokio::sync::Notify::new()),
                #[cfg(test)]
                on_settle_jobs_pending: Arc::new(tokio::sync::Notify::new()),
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
                    && zg_engine::workspace_location::resolve(candidate)
                        .is_ok_and(|current| current == runtime.index_dir)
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
            let activity = self.runtime(info.root.clone())?;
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
        reconfigure: bool,
    ) -> Result<(), WorkspaceRuntimeError> {
        let Some(_activity) = RuntimeActivity::begin(&runtime, false) else {
            return Ok(());
        };
        runtime
            .indexed_revision
            .fetch_max(revision, Ordering::AcqRel);
        let result = self
            .configure_watcher(Arc::clone(&runtime), reconfigure.then_some(job_id))
            .await;
        if result.is_err()
            && !self.inner.closed.load(Ordering::Acquire)
            && !runtime.is_dropping()
            && !runtime
                .activation_retry_scheduled
                .swap(true, Ordering::AcqRel)
        {
            // A successor may already hold the workspace write lock. Keep the old
            // session alive and retry the pending policy once after the writer drains.
            let manager = self.clone();
            tokio::spawn(async move {
                let drained = tokio::select! {
                    biased;
                    () = manager.inner.shutdown.cancelled() => false,
                    () = manager
                        .inner
                        .scheduler
                        .wait_for_root_idle(&runtime.canonical_root) => true,
                };
                runtime
                    .activation_retry_scheduled
                    .store(false, Ordering::Release);
                if drained && let Err(error) = manager.ensure_watching(Arc::clone(&runtime)).await {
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

    fn watcher_configuration_blocked(&self, runtime: &WorkspaceRuntime) -> bool {
        runtime.is_retired() || runtime.is_dropping() || self.inner.closed.load(Ordering::Acquire)
    }

    async fn configure_watcher(
        &self,
        runtime: Arc<WorkspaceRuntime>,
        completed: Option<uuid::Uuid>,
    ) -> Result<(), WorkspaceRuntimeError> {
        if self.watcher_configuration_blocked(&runtime) {
            return Ok(());
        }
        let Some(_activity) = RuntimeActivity::begin(&runtime, false) else {
            return Ok(());
        };
        let mut watcher = runtime.watcher.lock().await;
        if self.watcher_configuration_blocked(&runtime) {
            return Ok(());
        }
        if let Some(completed) = completed {
            *lock(&runtime.pending_watcher_configuration) = Some(completed);
        }
        let configured_job = *lock(&runtime.pending_watcher_configuration);
        if !runtime.begin_watch_registration(watcher.as_ref(), configured_job) {
            lock(&runtime.pending_watcher_configuration).take();
            return Ok(());
        }
        let cancellation = self.inner.shutdown.child_token();
        // Dropping this future before installation must cancel in-flight watch
        // initialization or replacement batches rather than leaking them.
        let cancel_on_drop = cancellation.clone().drop_guard();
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
        if self.watcher_configuration_blocked(&runtime) {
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
        if replacing && self.watcher_configuration_blocked(&runtime) {
            cancellation.cancel();
            drop(batches);
            session.close().await?;
            return Ok(());
        }
        lock(&runtime.pending_watcher_configuration).take();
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
        // `WatcherHandle` now owns `cancellation` for the session's lifetime.
        cancel_on_drop.disarm();
        if let Some(previous) = previous
            && let Err(error) = previous.close().await
        {
            warn!(%error, "previous watcher close failed during replacement");
        }
        // On first activation the native session is the only source of background
        // recovery. Keep its retry loop running even if the first flush fails,
        // but abort reconciliation on shutdown so `close_watcher` can acquire the
        // watcher mutex and call `session.close()` without deadlocking.
        if !replacing && let Err(error) = reconcile_initial_watcher(handle).await {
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

async fn wait_for_index_signal<T>(
    signal: Option<&CancellationToken>,
    work: impl std::future::Future<Output = T>,
) -> Result<T, WorkspaceRuntimeError> {
    let cancelled = async {
        match signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        () = cancelled => Err(WorkspaceRuntimeError::Engine(EngineError::cancelled(
            "index request was cancelled",
        ))),
        result = work => Ok(result),
    }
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

#[cfg(test)]
async fn notify_on_pending<F: std::future::Future>(
    future: F,
    entered_pending: &tokio::sync::Notify,
) -> F::Output {
    let mut notified = false;
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| match future.as_mut().poll(cx) {
        std::task::Poll::Ready(output) => std::task::Poll::Ready(output),
        std::task::Poll::Pending => {
            if !notified {
                notified = true;
                entered_pending.notify_waiters();
            }
            std::task::Poll::Pending
        }
    })
    .await
}

async fn wait_for_activation_seq(seq_rx: &mut watch::Receiver<u64>, target_seq: u64) {
    while *seq_rx.borrow_and_update() < target_seq {
        if seq_rx.changed().await.is_err() {
            break;
        }
    }
}

async fn reconcile_initial_watcher(handle: &WatcherHandle) -> Result<(), WorkspaceRuntimeError> {
    tokio::select! {
        biased;
        () = handle.cancellation.cancelled() => {
            Err(EngineError::cancelled("workspace watcher closed during initial reconciliation").into())
        }
        result = reconcile_watcher(handle.session.as_ref(), &handle.barrier) => result,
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
        let options = IndexOptions {
            changes: batch.changes.into_iter().map(map_change).collect(),
            ..runtime.watch_options()
        };
        if options.changes.contains(&IndexChange::Rescan) {
            runtime.require_reconciliation();
        }
        let Ok(submitted) = runtime.submit_tracked(&inner.scheduler, options, JobReason::Watch)
        else {
            continue;
        };
        let manager = WorkspaceRuntimeManager { inner };
        // Batches before the first barrier belong to registration itself.
        // A failed flush can emit a rescan; it must not retry itself in a loop.
        manager.schedule_watch_completion(
            activity,
            submitted.handle,
            submitted.job.id,
            initialized,
        );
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
            FtsConfigUpdate, IndexOptions, IndexResult,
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

    async fn deliver(
        manager: &WorkspaceRuntimeManager,
        sender: &mpsc::Sender<WorkspaceChangeBatch>,
        root: &std::path::Path,
        change: WorkspaceChange,
    ) {
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![change],
            })
            .await
            .expect("event");
        let runtime = manager.runtime(root.to_path_buf()).expect("runtime");
        manager.flush_watcher(&runtime).await.expect("flush");
        runtime.settle_jobs(&manager.inner.scheduler, None).await;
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
        let runtime = manager.runtime(root.clone()).expect("runtime");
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
        let runtime = manager.runtime(canonical_root.clone()).expect("runtime");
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
    fn watcher_fixture(
        executor: Arc<dyn IndexExecutor>,
    ) -> (
        WorkspaceRuntimeManager,
        Arc<ManualWatcherFactory>,
        mpsc::Sender<WorkspaceChangeBatch>,
    ) {
        let (sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager =
            WorkspaceRuntimeManager::new(executor, watchers.clone(), SchedulerConfig::default());
        (manager, watchers, sender)
    }

    fn manual_reconfiguration_options(root: &Path, fts: FtsConfigUpdate) -> IndexOptions {
        use zg_engine::api::index::{
            embedding::{EmbeddingSelection, EmbeddingSelectionSource},
            options::{Device, EmbeddingModelSpec, ImageIndexing, ScanRulesUpdate},
        };

        IndexOptions {
            root: Some(root.to_path_buf()),
            rebuild: true,
            reset_paths: true,
            allow_remote: true,
            allow_remote_media: true,
            save_workspace_grant: true,
            embedding_concurrency: Some(8),
            lock_timeout_ms: Some(500),
            api_key: Some("saved-key".into()),
            runtime_api_key: Some("one-operation-key".into()),
            endpoint: Some("https://once.example.test/embedding".into()),
            device: Some(Device::Cpu),
            runtime_device: Some(Device::Auto),
            model_cache: Some("saved-cache".into()),
            runtime_model_cache: Some("temporary-cache".into()),
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Cpu,
            }),
            text_embedding: Some("default".into()),
            image_embedding: Some("local/embeddinggemma-2".into()),
            image_indexing: Some(ImageIndexing::Enabled),
            embedding_default: Some(EmbeddingSelection {
                model: "local/bekko-256-int8".into(),
                source: EmbeddingSelectionSource::Automatic,
                analysis: None,
            }),
            authorized_remote: vec![zg_engine::authorization::IndexAuthorization {
                images: false,
                index_dir: None,
                root: root.to_path_buf(),
                workspace_roots: vec![root.to_path_buf()],
                model: "qwen/text-embedding-v4".into(),
                endpoint: "https://once.example.test/embedding".into(),
                endpoint_host: "once.example.test".into(),
                data_scopes: vec![zg_engine::authorization::AuthorizationDataScope::TextCode],
            }],
            scan: ScanRulesUpdate {
                globs: Some(vec!["*.rs".into()]),
                include_hidden: Some(false),
                max_depth: Some(None),
                ..ScanRulesUpdate::default()
            },
            fts: Some(fts),
            auto_code_filter: Some(false),
            graph_indexing: Some(true),
            ..IndexOptions::default()
        }
    }

    #[tokio::test]
    async fn manual_updates_replace_the_watcher_once_without_replaying_configuration() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let fts = FtsConfigUpdate::new(Some("standard".into()), None, None).expect("FTS update");
        let executor = Arc::new(RecordingExecutor::default());
        let (manager, watchers, sender) = watcher_fixture(executor.clone());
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
            .submit_index(manual_reconfiguration_options(&root, fts.clone()), true)
            .await
            .expect("manual reconfiguration");
        assert_eq!(watchers.watches.lock().expect("watches").len(), 2);
        assert_eq!(watchers.closes.load(Ordering::Acquire), 1);
        deliver(
            &manager,
            &sender,
            &root,
            WorkspaceChange::Upsert("changed.rs".into()),
        )
        .await;
        {
            let calls = executor.calls.lock().expect("calls");
            assert_eq!(calls[1].embedding_concurrency, Some(8));
            assert_eq!(calls[1].fts.as_ref(), Some(&fts));
            assert_eq!(calls[1].auto_code_filter, Some(false));
            assert!(calls[1].allow_remote_media);
            let watched = &calls[2];
            assert_eq!(
                watched,
                &IndexOptions {
                    expected_index_dir: Some(root.join(".zvec-grep")),
                    root: Some(root),
                    changes: vec![IndexChange::Upsert("changed.rs".into())],
                    require_existing_index: true,
                    configured_endpoints_only: true,
                    // The scheduler attaches progress and cancellation to every job.
                    on_progress: watched.on_progress.clone(),
                    signal: watched.signal.clone(),
                    ..IndexOptions::default()
                },
                "watch jobs must not replay manual settings or one-operation consent"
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
        let runtime = manager.runtime(root.clone()).expect("runtime");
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
        assert!(super::lock(&runtime.pending_watcher_configuration).is_none());
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn failed_manual_update_leaves_the_existing_watcher_processing_changes() {
        use zg_engine::api::index::options::ScanRulesUpdate;
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let executor = Arc::new(RecordingExecutor::default());
        let (manager, watchers, sender) = watcher_fixture(executor.clone());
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
        assert!(manager.runtime_snapshot(&root).watcher_active);
        executor.fail.store(false, Ordering::Release);
        deliver(
            &manager,
            &sender,
            &root,
            WorkspaceChange::Upsert("changed.rs".into()),
        )
        .await;
        {
            let calls = executor.calls.lock().expect("calls");
            assert_eq!(calls[0].embedding_concurrency, Some(2));
            assert_eq!(calls[1].embedding_concurrency, Some(99));
            assert_eq!(calls[2].embedding_concurrency, None);
            assert_eq!(calls[2].scan, ScanRulesUpdate::default());
            assert_eq!(calls[2].changes, [IndexChange::Upsert("changed.rs".into())]);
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

        // Step 1: The initial manual index uses one-time media consent.
        // Subsequent watcher requests must start with fresh options.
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
            .runtime_with_storage(project.to_path_buf(), Some(storage), None)
            .expect("live external runtime");
        let reused = manager
            .runtime_with_storage(
                project.to_path_buf(),
                None,
                Some(project.join(".zvec-grep").as_path()),
            )
            .expect("stale inspected snapshot rechecks current registration");
        assert!(Arc::ptr_eq(&live, &reused));
        assert_eq!(
            reused.watch_options().expected_index_dir.as_deref(),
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
                None,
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

    struct BlockingWatchFactory {
        started: tokio::sync::Notify,
    }

    #[async_trait]
    impl WorkspaceWatcherFactoryPort for BlockingWatchFactory {
        async fn watch(
            &self,
            _request: &WatchRequest,
            control: &TaskControl,
        ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
            self.started.notify_one();
            control.cancellation.cancelled().await;
            Err(HostError::cancelled("watch init cancelled"))
        }
    }

    struct BlockingFlushWatcher {
        flush_pending_started: tokio::sync::Notify,
    }

    #[async_trait]
    impl WorkspaceWatchSessionPort for BlockingFlushWatcher {
        async fn flush_pending(&self) -> Result<(), HostError> {
            self.flush_pending_started.notify_one();
            std::future::pending().await
        }

        async fn next_changes(
            &self,
            control: &TaskControl,
        ) -> Result<WorkspaceChangeBatch, HostError> {
            control.cancellation.cancelled().await;
            Err(HostError::cancelled("stopped"))
        }

        async fn close(&self) -> Result<(), HostError> {
            Ok(())
        }
    }

    struct BlockingFlushFactory(Arc<BlockingFlushWatcher>);

    #[async_trait]
    impl WorkspaceWatcherFactoryPort for BlockingFlushFactory {
        async fn watch(
            &self,
            _request: &WatchRequest,
            _control: &TaskControl,
        ) -> Result<Arc<dyn WorkspaceWatchSessionPort>, HostError> {
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn submit_index_cancels_while_waiting_for_watcher_activation() {
        let workspace = tempdir().expect("workspace");
        let factory = Arc::new(BlockingWatchFactory {
            started: tokio::sync::Notify::new(),
        });
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(RecordingExecutor::default()),
            factory.clone(),
            SchedulerConfig::default(),
        );
        let signal = tokio_util::sync::CancellationToken::new();
        let request = tokio::spawn({
            let manager = manager.clone();
            let root = workspace.path().to_path_buf();
            let signal = signal.clone();
            async move {
                manager
                    .submit_index(
                        IndexOptions {
                            root: Some(root),
                            signal: Some(signal),
                            ..IndexOptions::default()
                        },
                        true,
                    )
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), factory.started.notified())
            .await
            .expect("watcher activation started");
        signal.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .expect("cancelled submit_index returns promptly")
            .expect("join")
            .expect_err("cancelled");
        assert_eq!(error.into_engine_error().code(), EngineError::CANCELLED);
        tokio::time::timeout(Duration::from_secs(2), manager.shutdown_all())
            .await
            .expect("shutdown completes promptly")
            .expect("shutdown");
    }

    #[tokio::test]
    async fn submit_index_cancels_while_waiting_for_flush_watcher() {
        let workspace = tempdir().expect("workspace");
        let watcher = Arc::new(BlockingFlushWatcher {
            flush_pending_started: tokio::sync::Notify::new(),
        });
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(RecordingExecutor::default()),
            Arc::new(BlockingFlushFactory(Arc::clone(&watcher))),
            SchedulerConfig::default(),
        );
        let signal = tokio_util::sync::CancellationToken::new();
        let request = tokio::spawn({
            let manager = manager.clone();
            let root = workspace.path().to_path_buf();
            let signal = signal.clone();
            async move {
                manager
                    .submit_index(
                        IndexOptions {
                            root: Some(root),
                            signal: Some(signal),
                            ..IndexOptions::default()
                        },
                        true,
                    )
                    .await
            }
        });
        tokio::time::timeout(
            Duration::from_secs(2),
            watcher.flush_pending_started.notified(),
        )
        .await
        .expect("flush_watcher started");
        signal.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .expect("cancelled flush_watcher returns promptly")
            .expect("join")
            .expect_err("cancelled");
        assert_eq!(error.into_engine_error().code(), EngineError::CANCELLED);
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn submit_index_cancels_while_waiting_on_shared_running_job() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (started, mut calls) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager =
            WorkspaceRuntimeManager::new(executor.clone(), watchers, SchedulerConfig::default());

        // Start a background job first; a foreground caller reusing it must cancel
        // promptly without cancelling the shared background job's executor token.
        let background = manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("background job");
        let running_options = calls.recv().await.expect("background job running");
        let job_token = running_options
            .signal
            .expect("executor must receive cancellation token");

        let shared_signal = tokio_util::sync::CancellationToken::new();
        let shared_waiter = tokio::spawn({
            let manager = manager.clone();
            let root = root.clone();
            let signal = shared_signal.clone();
            async move {
                manager
                    .submit_index(
                        IndexOptions {
                            root: Some(root),
                            signal: Some(signal),
                            ..IndexOptions::default()
                        },
                        true,
                    )
                    .await
            }
        });
        // Wait deterministically until the foreground request actually joined
        // the running job and marked it shared.
        tokio::time::timeout(Duration::from_secs(2), async {
            while !manager.inner.scheduler.is_shared(background.job.id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("foreground joined running job");

        shared_signal.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), shared_waiter)
            .await
            .expect("shared waiter cancels promptly")
            .expect("join")
            .expect_err("cancelled");
        assert_eq!(error.into_engine_error().code(), EngineError::CANCELLED);
        assert!(
            !job_token.is_cancelled(),
            "cancelling one shared waiter must not cancel the shared running job"
        );
        executor.release.add_permits(1);
        let finished = manager
            .inner
            .scheduler
            .wait(background.job.id)
            .await
            .expect("shared job still finishes");
        assert_eq!(
            finished.job.state,
            crate::job_scheduler::JobState::Succeeded
        );
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn submit_index_cancels_exclusive_running_job_synchronously() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (started, mut calls) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager =
            WorkspaceRuntimeManager::new(executor.clone(), watchers, SchedulerConfig::default());

        let signal = tokio_util::sync::CancellationToken::new();
        let request = tokio::spawn({
            let manager = manager.clone();
            let root = root.clone();
            let signal = signal.clone();
            async move {
                manager
                    .submit_index(
                        IndexOptions {
                            root: Some(root),
                            signal: Some(signal),
                            ..IndexOptions::default()
                        },
                        true,
                    )
                    .await
            }
        });
        let running = calls.recv().await.expect("exclusive job started");
        let job_token = running.signal.expect("executor token");
        signal.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .expect("returns promptly")
            .expect("join")
            .expect_err("cancelled");
        assert_eq!(error.into_engine_error().code(), EngineError::CANCELLED);
        assert!(
            job_token.is_cancelled(),
            "exclusive running job token must be cancelled synchronously before returning"
        );
        executor.release.add_permits(1);
        manager.inner.scheduler.wait_for_root_idle(&root).await;
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn submit_index_drop_cancels_exclusive_followup_and_blocks_shared_upgrade() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (started, mut calls) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager =
            WorkspaceRuntimeManager::new(executor.clone(), watchers, SchedulerConfig::default());

        let _blocker = manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("blocker");
        let _ = calls.recv().await.expect("blocker started");

        // Dropping the submit_index future (e.g. HTTP disconnect) cancels an
        // exclusive queued job synchronously.
        let drop_signal = tokio_util::sync::CancellationToken::new();
        let mut dropped_future = Box::pin(manager.submit_index(
            IndexOptions {
                root: Some(root.clone()),
                reset_paths: true,
                signal: Some(drop_signal),
                ..IndexOptions::default()
            },
            true,
        ));
        let _ = tokio::time::timeout(Duration::from_millis(30), &mut dropped_future).await;
        assert_eq!(manager.snapshot().jobs.queued, 1);
        drop(dropped_future);
        assert_eq!(
            manager.snapshot().jobs.queued,
            0,
            "dropping submit_index must synchronously cancel and remove exclusive queued followup"
        );

        // Even if a queued exclusive job's signal cancels before drop/forwarder,
        // a concurrent submit must not upgrade it to shared or absorb its reset_paths.
        let cancelled_signal = tokio_util::sync::CancellationToken::new();
        let _submitted = manager
            .inner
            .scheduler
            .submit(
                root.clone(),
                IndexOptions {
                    root: Some(root.clone()),
                    reset_paths: true,
                    signal: Some(cancelled_signal.clone()),
                    ..IndexOptions::default()
                },
                crate::job_scheduler::JobReason::Manual,
            )
            .expect("queued exclusive");
        cancelled_signal.cancel();
        let concurrent = manager
            .inner
            .scheduler
            .submit(
                root.clone(),
                IndexOptions {
                    root: Some(root),
                    ..IndexOptions::default()
                },
                crate::job_scheduler::JobReason::Manual,
            )
            .expect("concurrent submit");
        assert!(
            !manager.inner.scheduler.is_shared(concurrent.job.id),
            "concurrent submit must create a fresh job instead of upgrading cancelled exclusive job"
        );
        executor.release.add_permits(4);
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn submit_index_cancels_while_waiting_for_root_idle() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (started, mut calls) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(1),
        });
        let (sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager =
            WorkspaceRuntimeManager::new(executor.clone(), watchers, SchedulerConfig::default());

        // Seed the workspace runtime so the watcher is already active.
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("seed index");
        calls.recv().await.expect("seed job ran");
        assert!(manager.runtime_snapshot(&root).watcher_active);

        // Start a manual job, queue a watch followup behind it, let the manual
        // job succeed, and wait deterministically until foreground enters
        // `wait_for_root_idle` (`Poll::Pending`) before cancelling.
        let runtime = super::lock(&manager.inner.runtimes)
            .get(&root)
            .cloned()
            .expect("runtime");
        let entered_root_idle = runtime.on_root_idle_pending.notified();
        tokio::pin!(entered_root_idle);
        entered_root_idle.as_mut().enable();

        let settle_signal = tokio_util::sync::CancellationToken::new();
        let foreground = tokio::spawn({
            let manager = manager.clone();
            let root = root.clone();
            let signal = settle_signal.clone();
            async move {
                manager
                    .submit_index(
                        IndexOptions {
                            root: Some(root),
                            signal: Some(signal),
                            ..IndexOptions::default()
                        },
                        true,
                    )
                    .await
            }
        });
        calls.recv().await.expect("foreground job started");
        sender
            .send(WorkspaceChangeBatch {
                changes: vec![WorkspaceChange::Upsert("changed.rs".into())],
            })
            .await
            .expect("emit watch batch");
        tokio::time::timeout(Duration::from_secs(2), async {
            while manager.snapshot().jobs.queued == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watch followup queued");
        executor.release.add_permits(1);
        calls.recv().await.expect("followup watch job started");
        tokio::time::timeout(Duration::from_secs(2), entered_root_idle)
            .await
            .expect("foreground entered wait_for_root_idle pending state");
        settle_signal.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), foreground)
            .await
            .expect("foreground cancels while waiting for root idle")
            .expect("join")
            .expect_err("cancelled");
        assert_eq!(error.into_engine_error().code(), EngineError::CANCELLED);
        executor.release.add_permits(1);
        manager.shutdown_all().await.expect("shutdown");
    }

    struct FlushInjectingWatchSession {
        receiver: tokio::sync::Mutex<mpsc::Receiver<WorkspaceChangeBatch>>,
        inject: mpsc::Sender<WorkspaceChangeBatch>,
        injected: AtomicBool,
        flush_pending_called: Arc<tokio::sync::Notify>,
        close: tokio_util::sync::CancellationToken,
    }

    #[async_trait]
    impl WorkspaceWatchSessionPort for FlushInjectingWatchSession {
        fn registration_intact(&self) -> bool {
            true
        }
        async fn flush(&self) -> Result<(), HostError> {
            Ok(())
        }
        async fn flush_pending(&self) -> Result<(), HostError> {
            if !self.injected.swap(true, Ordering::AcqRel) {
                let _ = self
                    .inject
                    .send(WorkspaceChangeBatch {
                        changes: vec![WorkspaceChange::Upsert("buffered.rs".into())],
                    })
                    .await;
                self.flush_pending_called.notify_one();
            }
            Ok(())
        }
        async fn next_changes(
            &self,
            control: &TaskControl,
        ) -> Result<WorkspaceChangeBatch, HostError> {
            let mut receiver = self.receiver.lock().await;
            tokio::select! {
                () = self.close.cancelled() => Err(HostError::resource_closed("closed")),
                () = control.cancellation.cancelled() => Err(HostError::cancelled("cancelled")),
                batch = receiver.recv() => batch.ok_or_else(|| HostError::resource_closed("closed")),
            }
        }
        async fn close(&self) -> Result<(), HostError> {
            self.close.cancel();
            Ok(())
        }
    }

    struct FlushInjectingWatcherFactory {
        session: Arc<FlushInjectingWatchSession>,
    }

    #[async_trait]
    impl super::RuntimeWatcherFactory for FlushInjectingWatcherFactory {
        async fn watch_root(
            &self,
            _root: &Path,
            _control: &TaskControl,
        ) -> Result<super::WorkspaceWatch, HostError> {
            Ok(super::WorkspaceWatch {
                session: Arc::clone(&self.session) as Arc<dyn WorkspaceWatchSessionPort>,
                scan: ScanRules::default(),
                images_enabled: false,
            })
        }
    }

    #[tokio::test]
    async fn submit_index_cancels_while_waiting_in_settle_jobs() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (tx, rx) = mpsc::channel(4);
        let flush_called = Arc::new(tokio::sync::Notify::new());
        let session = Arc::new(FlushInjectingWatchSession {
            receiver: tokio::sync::Mutex::new(rx),
            inject: tx,
            injected: AtomicBool::new(true),
            flush_pending_called: Arc::clone(&flush_called),
            close: tokio_util::sync::CancellationToken::new(),
        });
        let (started, mut calls) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(1),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            Arc::new(FlushInjectingWatcherFactory {
                session: Arc::clone(&session),
            }),
            SchedulerConfig::default(),
        );

        // Install active watcher via background job, then arm flush_pending
        // injection and wait deterministically for `settle_jobs` Poll::Pending.
        let bg = manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("bg seed");
        calls.recv().await.expect("bg seed ran");
        manager.inner.scheduler.wait(bg.job.id).await.expect("bg");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !manager.runtime_snapshot(&root).watcher_active {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watcher active");

        let runtime = super::lock(&manager.inner.runtimes)
            .get(&root)
            .cloned()
            .expect("runtime");
        let entered_settle_jobs = runtime.on_settle_jobs_pending.notified();
        tokio::pin!(entered_settle_jobs);
        entered_settle_jobs.as_mut().enable();
        session.injected.store(false, Ordering::Release);
        executor.release.add_permits(1);
        let signal = tokio_util::sync::CancellationToken::new();
        let foreground = tokio::spawn({
            let manager = manager.clone();
            let opts = IndexOptions {
                root: Some(root.clone()),
                signal: Some(signal.clone()),
                ..IndexOptions::default()
            };
            async move { manager.submit_index(opts, true).await }
        });
        calls.recv().await.expect("manual job started");
        tokio::time::timeout(Duration::from_secs(2), flush_called.notified())
            .await
            .expect("flush_pending injected watch batch");
        calls.recv().await.expect("injected watch job started");
        tokio::time::timeout(Duration::from_secs(2), entered_settle_jobs)
            .await
            .expect("foreground entered settle_jobs pending state");
        signal.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), foreground)
            .await
            .expect("cancels promptly inside settle_jobs")
            .expect("join")
            .expect_err("cancelled");
        assert_eq!(error.into_engine_error().code(), EngineError::CANCELLED);

        executor.release.add_permits(1);
        manager.inner.scheduler.wait_for_root_idle(&root).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while runtime.pending_proofs() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("freshness proofs cleaned up");
        let snapshot = manager.runtime_snapshot(&root);
        assert_eq!(snapshot.indexed_revision, snapshot.dirty_revision);
        manager.shutdown_all().await.expect("shutdown");
    }

    struct ReleasedBlockingWatchFactory {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        watch_calls: Arc<AtomicUsize>,
        senders: Mutex<Vec<mpsc::Sender<WorkspaceChangeBatch>>>,
    }

    #[async_trait]
    impl super::RuntimeWatcherFactory for ReleasedBlockingWatchFactory {
        async fn watch_root(
            &self,
            _root: &Path,
            control: &TaskControl,
        ) -> Result<super::WorkspaceWatch, HostError> {
            self.watch_calls.fetch_add(1, Ordering::AcqRel);
            self.started.notify_waiters();
            tokio::select! {
                () = control.cancellation.cancelled() => return Err(HostError::cancelled("cancelled")),
                () = self.release.notified() => {}
            }
            let (tx, rx) = mpsc::channel(4);
            super::lock(&self.senders).push(tx);
            Ok(super::WorkspaceWatch {
                session: Arc::new(ManualWatchSession {
                    receiver: Arc::new(tokio::sync::Mutex::new(rx)),
                    closes: Arc::new(AtomicUsize::new(0)),
                }),
                scan: ScanRules::default(),
                images_enabled: false,
            })
        }
    }

    #[tokio::test]
    async fn repeated_cancelled_retries_while_watch_root_blocks_coalesce_background_activation() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let watch_calls = Arc::new(AtomicUsize::new(0));
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(RecordingExecutor::default()),
            Arc::new(ReleasedBlockingWatchFactory {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
                watch_calls: Arc::clone(&watch_calls),
                senders: Mutex::new(Vec::new()),
            }),
            SchedulerConfig::default(),
        );

        for iter in 0..5_u64 {
            let signal = tokio_util::sync::CancellationToken::new();
            let request = tokio::spawn({
                let manager = manager.clone();
                let root = root.clone();
                let signal = signal.clone();
                async move {
                    manager
                        .submit_index(
                            IndexOptions {
                                root: Some(root),
                                signal: Some(signal),
                                ..IndexOptions::default()
                            },
                            true,
                        )
                        .await
                }
            });
            if iter == 0 {
                tokio::time::timeout(Duration::from_secs(2), started.notified())
                    .await
                    .expect("watch_root started");
            } else {
                let runtime = super::lock(&manager.inner.runtimes)
                    .get(&root)
                    .cloned()
                    .expect("runtime");
                tokio::time::timeout(Duration::from_secs(2), async {
                    while super::lock(&runtime.activations).next_seq < iter + 1 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("retry coalesced into pending activation");
            }
            signal.cancel();
            let error = tokio::time::timeout(Duration::from_secs(2), request)
                .await
                .expect("cancelled promptly")
                .expect("join")
                .expect_err("cancelled");
            assert_eq!(error.into_engine_error().code(), EngineError::CANCELLED);
        }

        let runtime = super::lock(&manager.inner.runtimes)
            .get(&root)
            .cloned()
            .expect("runtime");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !super::lock(&runtime.activations).pending_jobs.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all job continuations exited");
        assert_eq!(watch_calls.load(Ordering::Acquire), 1);
        assert!(
            !runtime.can_relocate(),
            "the single active runner holds runtime activity while watch_root blocks"
        );

        release.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !runtime.can_relocate() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("runtime activity released cleanly after coalesced activation finished");
        assert_eq!(watch_calls.load(Ordering::Acquire), 1);
        assert!(manager.runtime_snapshot(&root).watcher_active);
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn shutdown_all_does_not_deadlock_when_initial_reconcile_flush_blocks_until_close() {
        struct FlushBlocksUntilCloseSession {
            flush_started: Arc<tokio::sync::Notify>,
            closed: Arc<tokio::sync::Notify>,
            close: tokio_util::sync::CancellationToken,
            close_calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl WorkspaceWatchSessionPort for FlushBlocksUntilCloseSession {
            fn registration_intact(&self) -> bool {
                true
            }
            async fn flush(&self) -> Result<(), HostError> {
                self.flush_started.notify_one();
                // Mirrors native watcher flush waiting for batch drain or session.close().
                self.closed.notified().await;
                Err(HostError::resource_closed("closed"))
            }
            async fn next_changes(
                &self,
                control: &TaskControl,
            ) -> Result<WorkspaceChangeBatch, HostError> {
                tokio::select! {
                    () = self.close.cancelled() => Err(HostError::resource_closed("closed")),
                    () = control.cancellation.cancelled() => Err(HostError::cancelled("cancelled")),
                }
            }
            async fn close(&self) -> Result<(), HostError> {
                self.close_calls.fetch_add(1, Ordering::AcqRel);
                self.close.cancel();
                self.closed.notify_waiters();
                Ok(())
            }
        }

        struct Factory(Arc<FlushBlocksUntilCloseSession>);
        #[async_trait]
        impl super::RuntimeWatcherFactory for Factory {
            async fn watch_root(
                &self,
                _root: &Path,
                _control: &TaskControl,
            ) -> Result<super::WorkspaceWatch, HostError> {
                Ok(super::WorkspaceWatch {
                    session: Arc::clone(&self.0) as Arc<dyn WorkspaceWatchSessionPort>,
                    scan: ScanRules::default(),
                    images_enabled: false,
                })
            }
        }

        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let flush_started = Arc::new(tokio::sync::Notify::new());
        let close_calls = Arc::new(AtomicUsize::new(0));
        let session = Arc::new(FlushBlocksUntilCloseSession {
            flush_started: Arc::clone(&flush_started),
            closed: Arc::new(tokio::sync::Notify::new()),
            close: tokio_util::sync::CancellationToken::new(),
            close_calls: Arc::clone(&close_calls),
        });
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(RecordingExecutor::default()),
            Arc::new(Factory(session)),
            SchedulerConfig::default(),
        );
        let _ = manager
            .submit_index(
                IndexOptions {
                    root: Some(root),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("submit");
        tokio::time::timeout(Duration::from_secs(2), flush_started.notified())
            .await
            .expect("initial reconcile flush started");
        tokio::time::timeout(Duration::from_secs(2), manager.shutdown_all())
            .await
            .expect("shutdown_all must not deadlock on initial reconcile flush")
            .expect("shutdown ok");
        assert_eq!(close_calls.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn shared_job_with_merged_reconfigure_waits_for_watcher_replacement() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let other = tempdir().expect("other");
        let other_root = other.path().canonicalize().expect("other root");
        let (started, mut calls) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(1),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers.clone(),
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
            },
        );

        // Seed active watcher, then occupy the single worker slot with another root.
        let seed_opts = IndexOptions {
            root: Some(root.clone()),
            ..IndexOptions::default()
        };
        manager
            .submit_index(seed_opts.clone(), true)
            .await
            .expect("seed");
        calls.recv().await.expect("seed ran");
        assert_eq!(super::lock(&watchers.watches).len(), 1);
        manager
            .submit_index(
                IndexOptions {
                    root: Some(other_root),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("blocker");
        calls.recv().await.expect("blocker running");

        let req_a = tokio::spawn({
            let manager = manager.clone();
            let opts = seed_opts.clone();
            async move { manager.submit_index(opts, true).await }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while manager.snapshot().jobs.queued == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("A queued");

        // B merges a scan selection update into A's queued job.
        let req_b = tokio::spawn({
            let manager = manager.clone();
            let mut opts = seed_opts;
            opts.scan.include_hidden = Some(true);
            async move { manager.submit_index(opts, true).await }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            let job = manager.inner.scheduler.get_by_root(&root).expect("job");
            while !manager.inner.scheduler.is_shared(job.id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("B merged into A");

        executor.release.add_permits(4);
        req_a.await.expect("join A").expect("A succeeded");
        let root_watches = super::lock(&watchers.watches)
            .iter()
            .filter(|watch| watch.root.path == root)
            .count();
        assert_eq!(
            root_watches, 2,
            "shared job merged with reconfigure=true must replace watcher before caller A returns"
        );
        req_b.await.expect("join B").expect("B succeeded");
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn job_wait_handle_survives_finished_history_eviction() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(RecordingExecutor::default()),
            watchers,
            SchedulerConfig {
                concurrency: 4,
                queue_capacity: 64,
            },
        );
        let submitted = manager
            .inner
            .scheduler
            .submit(
                root.clone(),
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                crate::job_scheduler::JobReason::Manual,
            )
            .expect("submit first job");
        // Finish 270 unrelated jobs so the first job is evicted from the
        // bounded 256-entry finished-job history map.
        for index in 0..270 {
            let other = root.join(format!("evict-{index}"));
            let next = manager
                .inner
                .scheduler
                .submit(
                    other,
                    IndexOptions::default(),
                    crate::job_scheduler::JobReason::Manual,
                )
                .expect("eviction job");
            next.handle.wait().await;
        }
        assert!(
            manager
                .inner
                .scheduler
                .wait(submitted.job.id)
                .await
                .is_err(),
            "old job id should have been evicted from bounded history"
        );
        let completed = submitted.handle.wait().await;
        assert_eq!(
            completed.job.state,
            crate::job_scheduler::JobState::Succeeded,
            "JobWaitHandle must still return completion after history eviction"
        );
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn cancelled_submit_does_not_mutate_queued_shared_job() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let other = tempdir().expect("other");
        let other_root = other.path().canonicalize().expect("other root");
        let (started, mut calls) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            executor.clone(),
            watchers,
            SchedulerConfig {
                concurrency: 1,
                queue_capacity: 8,
            },
        );
        let plain = |dir: &Path| IndexOptions {
            root: Some(dir.to_path_buf()),
            ..IndexOptions::default()
        };

        // Block the single worker slot on `other_root`, then queue a plain job for `root`.
        manager
            .submit_index(plain(&other_root), false)
            .await
            .expect("blocker");
        calls.recv().await.expect("blocker started");
        let queued = manager
            .submit_index(plain(&root), false)
            .await
            .expect("queued");
        assert_eq!(manager.snapshot().jobs.queued, 1);

        // Use the exact same storage target so the request would coalesce if not cancelled.
        let runtime = super::lock(&manager.inner.runtimes)
            .get(&root)
            .cloned()
            .expect("runtime");
        let expected_index_dir = runtime.watch_options().expected_index_dir;
        assert!(expected_index_dir.is_some());
        let epoch_before = runtime.required_epoch();

        let mergeable_opts = IndexOptions {
            root: Some(root.clone()),
            expected_index_dir,
            rebuild: true,
            scan: zg_engine::api::index::options::ScanRulesUpdate {
                include_hidden: Some(true),
                ..Default::default()
            },
            ..IndexOptions::default()
        };
        let cancelled = tokio_util::sync::CancellationToken::new();
        cancelled.cancel();
        let mut cancelled_opts = mergeable_opts.clone();
        cancelled_opts.signal = Some(cancelled);
        let err = runtime
            .submit_tracked(
                &manager.inner.scheduler,
                cancelled_opts,
                crate::job_scheduler::JobReason::Manual,
            )
            .expect_err("cancelled request must be rejected");
        assert!(matches!(
            err,
            crate::job_scheduler::SchedulerError::Cancelled
        ));
        assert!(!manager.inner.scheduler.is_shared(queued.job.id));
        assert_eq!(runtime.required_epoch(), epoch_before);

        executor.release.add_permits(2);
        let ran = calls.recv().await.expect("queued job ran");
        assert!(!ran.rebuild && ran.scan.include_hidden.is_none());
        manager.inner.scheduler.wait_for_root_idle(&root).await;

        // Positive control: identical uncancelled options coalesce on the same storage target.
        manager
            .submit_index(plain(&other_root), false)
            .await
            .expect("blocker 2");
        calls.recv().await.expect("blocker 2 started");
        let queued2 = manager
            .submit_index(plain(&root), false)
            .await
            .expect("queued 2");
        let epoch_before_merge = runtime.required_epoch();
        let merged = runtime
            .submit_tracked(
                &manager.inner.scheduler,
                mergeable_opts,
                crate::job_scheduler::JobReason::Manual,
            )
            .expect("uncancelled matching request coalesces");
        assert!(merged.reused && merged.job.id == queued2.job.id);
        assert!(manager.inner.scheduler.is_shared(queued2.job.id));
        assert_eq!(runtime.required_epoch(), epoch_before_merge + 1);
        executor.release.add_permits(2);
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn late_activation_waiter_observes_completion_after_all_receivers_dropped() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(RecordingExecutor::default()),
            watchers,
            SchedulerConfig::default(),
        );

        // Background submit drops its `completed_rx` immediately, so activation
        // finishes with zero active receivers on `completed_tx`.
        let bg = manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("bg submit");
        let runtime = super::lock(&manager.inner.runtimes)
            .get(&root)
            .cloned()
            .expect("runtime");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !manager.runtime_snapshot(&root).watcher_active || !runtime.can_relocate() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background activation finished with no subscribers");

        // A late foreground joiner subscribing after completion must observe the
        // stored sequence number immediately via `send_replace` instead of hanging.
        let activity = manager.runtime(root).expect("activity");
        let handle = manager
            .inner
            .scheduler
            .submit(
                activity.canonical_root.clone(),
                IndexOptions::default(),
                crate::job_scheduler::JobReason::Manual,
            )
            .expect("dummy handle")
            .handle;
        let (wait, completed_rx) = manager.schedule_job_activation(&activity, handle, bg.job.id, 1);
        assert!(matches!(
            wait,
            super::ActivationWait::Ready(super::JobActivationStatus::Enqueued(1))
        ));
        assert_eq!(*completed_rx.borrow(), 1);
        tokio::time::timeout(
            Duration::from_secs(2),
            manager.settle_succeeded_index(&activity, wait, completed_rx),
        )
        .await
        .expect("late waiter returns promptly");
        drop(activity);
        manager.shutdown_all().await.expect("shutdown");
    }

    #[tokio::test]
    async fn cancelled_followups_behind_long_running_job_stay_bounded_in_activation_history() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (started, mut calls) = mpsc::unbounded_channel();
        let executor = Arc::new(GatedExecutor {
            started,
            release: tokio::sync::Semaphore::new(0),
        });
        let (_sender, receiver) = mpsc::channel(4);
        let watchers = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(receiver)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager =
            WorkspaceRuntimeManager::new(executor.clone(), watchers, SchedulerConfig::default());

        // Long-running job stays Pending while 300 exclusive followups cancel.
        let _long_job = manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("long running job");
        calls.recv().await.expect("long job started");

        for _ in 0..300 {
            let signal = tokio_util::sync::CancellationToken::new();
            let mut fut = Box::pin(manager.submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    reset_paths: true,
                    signal: Some(signal),
                    ..IndexOptions::default()
                },
                true,
            ));
            let _ = tokio::time::timeout(Duration::from_millis(5), &mut fut).await;
            drop(fut);
        }

        let runtime = super::lock(&manager.inner.runtimes)
            .get(&root)
            .cloned()
            .expect("runtime");
        tokio::time::timeout(Duration::from_secs(2), async {
            while super::lock(&runtime.activations).pending_jobs.len() > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled followups drained from pending_jobs");
        {
            let activations = super::lock(&runtime.activations);
            assert_eq!(activations.pending_jobs.len(), 1);
            assert!(
                activations.finished_jobs.len() <= super::MAX_ACTIVATION_HISTORY,
                "finished activation history must stay bounded at {}, got {}",
                super::MAX_ACTIVATION_HISTORY,
                activations.finished_jobs.len()
            );
            assert!(activations.finished_order.len() <= super::MAX_ACTIVATION_HISTORY);
        }

        executor.release.add_permits(2);
        manager.shutdown_all().await.expect("shutdown");
    }

    struct FlushPendingBlocksUntilCloseSession {
        flush_pending_started: Arc<tokio::sync::Notify>,
        close: tokio_util::sync::CancellationToken,
        close_calls: AtomicUsize,
        flush_pending_calls: AtomicUsize,
    }

    #[async_trait]
    impl WorkspaceWatchSessionPort for FlushPendingBlocksUntilCloseSession {
        fn registration_intact(&self) -> bool {
            true
        }
        async fn flush(&self) -> Result<(), HostError> {
            Ok(())
        }
        async fn flush_pending(&self) -> Result<(), HostError> {
            self.flush_pending_calls.fetch_add(1, Ordering::AcqRel);
            self.flush_pending_started.notify_one();
            self.close.cancelled().await;
            Err(HostError::resource_closed("closed"))
        }
        async fn next_changes(
            &self,
            control: &TaskControl,
        ) -> Result<WorkspaceChangeBatch, HostError> {
            tokio::select! {
                () = self.close.cancelled() => Err(HostError::resource_closed("closed")),
                () = control.cancellation.cancelled() => Err(HostError::cancelled("cancelled")),
            }
        }
        async fn close(&self) -> Result<(), HostError> {
            self.close_calls.fetch_add(1, Ordering::AcqRel);
            self.close.cancel();
            Ok(())
        }
    }

    struct FlushPendingBlockingFactory {
        flush_pending_started: Arc<tokio::sync::Notify>,
        sessions: Mutex<Vec<Arc<FlushPendingBlocksUntilCloseSession>>>,
    }

    impl FlushPendingBlockingFactory {
        fn new(flush_pending_started: Arc<tokio::sync::Notify>) -> Self {
            Self {
                flush_pending_started,
                sessions: Mutex::new(Vec::new()),
            }
        }

        fn sessions(&self) -> Vec<Arc<FlushPendingBlocksUntilCloseSession>> {
            super::lock(&self.sessions).clone()
        }
    }

    #[async_trait]
    impl super::RuntimeWatcherFactory for FlushPendingBlockingFactory {
        async fn watch_root(
            &self,
            _root: &Path,
            _control: &TaskControl,
        ) -> Result<super::WorkspaceWatch, HostError> {
            let session = Arc::new(FlushPendingBlocksUntilCloseSession {
                flush_pending_started: Arc::clone(&self.flush_pending_started),
                close: tokio_util::sync::CancellationToken::new(),
                close_calls: AtomicUsize::new(0),
                flush_pending_calls: AtomicUsize::new(0),
            });
            super::lock(&self.sessions).push(Arc::clone(&session));
            Ok(super::WorkspaceWatch {
                session: session as Arc<dyn WorkspaceWatchSessionPort>,
                scan: ScanRules::default(),
                images_enabled: false,
            })
        }
    }

    #[tokio::test]
    async fn shutdown_all_does_not_deadlock_when_background_flush_blocks_until_close() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let flush_pending_started = Arc::new(tokio::sync::Notify::new());
        let factory = Arc::new(FlushPendingBlockingFactory::new(Arc::clone(
            &flush_pending_started,
        )));
        let manager = WorkspaceRuntimeManager::new(
            Arc::new(RecordingExecutor::default()),
            Arc::clone(&factory) as Arc<dyn super::RuntimeWatcherFactory>,
            SchedulerConfig::default(),
        );

        // Install active watcher via background submit (`flush()` succeeds).
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("seed submit");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !manager.runtime_snapshot(&root).watcher_active {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("watcher active");

        // Trigger BackgroundRepair (no request signal) which replaces the
        // watcher (closing session #1) and then enters `flush_watcher` on
        // session #2 while holding `runtime.watcher.lock()`.
        manager
            .refresh_index_for_scan(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                false,
                Some(super::WatchSelection {
                    scan: Arc::new(ScanRules::default()),
                    images_enabled: true,
                }),
            )
            .await
            .expect("background repair scheduled");
        tokio::time::timeout(Duration::from_secs(2), flush_pending_started.notified())
            .await
            .expect("background repair entered flush_pending");

        let sessions = factory.sessions();
        assert_eq!(
            sessions.len(),
            2,
            "initial watch and replacement watch must create two distinct sessions"
        );
        let initial = &sessions[0];
        let replacement = &sessions[1];
        assert!(
            !Arc::ptr_eq(initial, replacement),
            "replacement watch must use a fresh session"
        );
        assert_eq!(
            initial.close_calls.load(Ordering::Acquire),
            1,
            "watcher replacement must close session #1 once"
        );
        assert!(initial.close.is_cancelled());
        assert_eq!(initial.flush_pending_calls.load(Ordering::Acquire), 0);
        assert!(
            !replacement.close.is_cancelled(),
            "closing session #1 must not cancel session #2"
        );
        assert_eq!(
            replacement.close_calls.load(Ordering::Acquire),
            0,
            "session #2 must remain open while blocked in flush_pending"
        );
        assert_eq!(replacement.flush_pending_calls.load(Ordering::Acquire), 1);

        let runtime = super::lock(&manager.inner.runtimes)
            .get(&root)
            .cloned()
            .expect("runtime");

        tokio::time::timeout(Duration::from_secs(2), manager.shutdown_all())
            .await
            .expect("shutdown_all must not deadlock on background flush_pending")
            .expect("shutdown ok");
        assert_eq!(
            initial.close_calls.load(Ordering::Acquire),
            1,
            "session #1 must still have been closed only once"
        );
        assert_eq!(
            replacement.close_calls.load(Ordering::Acquire),
            1,
            "shutdown must close the replacement session that was blocked in flush_pending"
        );
        assert!(replacement.close.is_cancelled());
        assert!(
            runtime.watcher.try_lock().is_ok(),
            "watcher mutex must be released cleanly after shutdown"
        );
    }

    struct ReplaceBlockingWatchFactory {
        calls: AtomicUsize,
        first_receiver: Arc<tokio::sync::Mutex<mpsc::Receiver<WorkspaceChangeBatch>>>,
        replace_started: Arc<tokio::sync::Notify>,
        replace_release: Arc<tokio::sync::Notify>,
        senders: Mutex<Vec<mpsc::Sender<WorkspaceChangeBatch>>>,
    }

    #[async_trait]
    impl super::RuntimeWatcherFactory for ReplaceBlockingWatchFactory {
        async fn watch_root(
            &self,
            _root: &Path,
            control: &TaskControl,
        ) -> Result<super::WorkspaceWatch, HostError> {
            let call = self.calls.fetch_add(1, Ordering::AcqRel);
            if call == 0 {
                return Ok(super::WorkspaceWatch {
                    session: Arc::new(ManualWatchSession {
                        receiver: Arc::clone(&self.first_receiver),
                        closes: Arc::new(AtomicUsize::new(0)),
                    }),
                    scan: ScanRules::default(),
                    images_enabled: false,
                });
            }
            self.replace_started.notify_waiters();
            tokio::select! {
                () = control.cancellation.cancelled() => return Err(HostError::cancelled("cancelled")),
                () = self.replace_release.notified() => {}
            }
            let (tx, rx) = mpsc::channel(4);
            super::lock(&self.senders).push(tx);
            Ok(super::WorkspaceWatch {
                session: Arc::new(ManualWatchSession {
                    receiver: Arc::new(tokio::sync::Mutex::new(rx)),
                    closes: Arc::new(AtomicUsize::new(0)),
                }),
                scan: ScanRules::default(),
                images_enabled: false,
            })
        }
    }

    #[tokio::test]
    async fn old_watcher_batches_during_blocked_replacement_do_not_accumulate_runtime_activity() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let (old_tx, old_rx) = mpsc::channel(64);
        let replace_started = Arc::new(tokio::sync::Notify::new());
        let replace_release = Arc::new(tokio::sync::Notify::new());
        let factory = Arc::new(ReplaceBlockingWatchFactory {
            calls: AtomicUsize::new(0),
            first_receiver: Arc::new(tokio::sync::Mutex::new(old_rx)),
            replace_started: Arc::clone(&replace_started),
            replace_release: Arc::clone(&replace_release),
            senders: Mutex::new(Vec::new()),
        });
        let executor = Arc::new(RecordingExecutor::default());
        let manager =
            WorkspaceRuntimeManager::new(executor.clone(), factory, SchedulerConfig::default());

        // Seed initial active watcher.
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    ..IndexOptions::default()
                },
                true,
            )
            .await
            .expect("seed");
        assert!(manager.runtime_snapshot(&root).watcher_active);

        // Trigger watcher replacement that blocks inside `watch_root` while holding `watcher` mutex.
        manager
            .submit_index(
                IndexOptions {
                    root: Some(root.clone()),
                    scan: zg_engine::api::index::options::ScanRulesUpdate {
                        include_hidden: Some(true),
                        ..Default::default()
                    },
                    ..IndexOptions::default()
                },
                false,
            )
            .await
            .expect("reconfigure");
        tokio::time::timeout(Duration::from_secs(2), replace_started.notified())
            .await
            .expect("replacement watch_root blocked");
        let runtime = super::lock(&manager.inner.runtimes)
            .get(&root)
            .cloned()
            .expect("runtime");
        let baseline_active = runtime.active_count();
        let initial_calls = super::lock(&executor.calls).len();

        // Send 30 batches from the still-running old watcher while replacement
        // stays blocked, waiting for each batch to be observed, executed, and
        // completed so all 30 actually run before checking `active_count`.
        for index in 0..30 {
            let rev_before = manager.runtime_snapshot(&root).dirty_revision;
            let calls_before = super::lock(&executor.calls).len();
            old_tx
                .send(WorkspaceChangeBatch {
                    changes: vec![WorkspaceChange::Upsert(
                        format!("changed_{index}.rs").into(),
                    )],
                })
                .await
                .expect("send old watcher batch");
            tokio::time::timeout(Duration::from_secs(2), async {
                while manager.runtime_snapshot(&root).dirty_revision <= rev_before
                    || super::lock(&executor.calls).len() <= calls_before
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("old watcher batch observed and executed");
            manager.inner.scheduler.wait_for_root_idle(&root).await;
            tokio::time::timeout(Duration::from_secs(2), async {
                while !super::lock(&runtime.activations).watch_jobs.is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("watch job completion exited");
        }
        assert_eq!(
            super::lock(&executor.calls).len(),
            initial_calls + 30,
            "all 30 old-watcher batches must execute while replacement stays blocked"
        );

        // Only the single per-root activation runner may hold runtime activity
        // while `watch_root` blocks — never 30+ piled-up per-batch guards.
        assert_eq!(
            runtime.active_count(),
            baseline_active,
            "30 old-watcher batches must not accumulate runtime activity beyond the single blocked runner"
        );

        replace_release.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !runtime.can_relocate() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("runtime activity released once replacement finishes");
        assert_eq!(runtime.active_count(), 0);
        manager.shutdown_all().await.expect("shutdown");
    }

    #[derive(Default)]
    struct DropRaceExecutor {
        rescan_calls: AtomicUsize,
        rescan_started: tokio::sync::Notify,
        rescan_cancelled: tokio::sync::Notify,
        release_cancelled_rescan: tokio::sync::Notify,
    }

    #[async_trait]
    impl IndexExecutor for DropRaceExecutor {
        async fn index(&self, options: IndexOptions) -> Result<IndexResult, EngineError> {
            if options.changes.is_empty() {
                return Ok(IndexResult::default());
            }
            let call = self.rescan_calls.fetch_add(1, Ordering::AcqRel);
            if call == 0 {
                self.rescan_started.notify_waiters();
                if let Some(signal) = options.signal.as_ref() {
                    signal.cancelled().await;
                }
                self.rescan_cancelled.notify_waiters();
                self.release_cancelled_rescan.notified().await;
                return Err(EngineError::cancelled("rescan cancelled during drop"));
            }
            Ok(IndexResult::default())
        }

        async fn drop_index(&self, _options: InfoOptions) -> Result<DropResult, EngineError> {
            Ok(true.into())
        }
    }

    #[derive(Default)]
    struct DropRaceFlushGates {
        entered: tokio::sync::Notify,
        send_rescan: tokio::sync::Notify,
        before_return: tokio::sync::Notify,
        release_return: tokio::sync::Notify,
    }

    struct DropRaceWatchSession {
        call_index: usize,
        tx: mpsc::Sender<WorkspaceChangeBatch>,
        rx: tokio::sync::Mutex<mpsc::Receiver<WorkspaceChangeBatch>>,
        close: tokio_util::sync::CancellationToken,
        gates: Arc<DropRaceFlushGates>,
    }

    #[async_trait]
    impl WorkspaceWatchSessionPort for DropRaceWatchSession {
        async fn flush(&self) -> Result<(), HostError> {
            if self.call_index == 0 {
                self.gates.entered.notify_waiters();
                self.gates.send_rescan.notified().await;
            }
            let _ = self
                .tx
                .send(WorkspaceChangeBatch {
                    changes: vec![WorkspaceChange::Rescan],
                })
                .await;
            if self.call_index == 0 {
                self.gates.before_return.notify_waiters();
                self.gates.release_return.notified().await;
            }
            Ok(())
        }

        async fn next_changes(
            &self,
            control: &TaskControl,
        ) -> Result<WorkspaceChangeBatch, HostError> {
            let mut rx = self.rx.lock().await;
            tokio::select! {
                () = self.close.cancelled() => Err(HostError::resource_closed("closed")),
                () = control.cancellation.cancelled() => Err(HostError::cancelled("cancelled")),
                batch = rx.recv() => batch.ok_or_else(|| HostError::resource_closed("closed")),
            }
        }

        async fn close(&self) -> Result<(), HostError> {
            self.close.cancel();
            Ok(())
        }
    }

    #[derive(Default)]
    struct DropRaceWatchFactory {
        watch_calls: AtomicUsize,
        gates: Arc<DropRaceFlushGates>,
    }

    #[async_trait]
    impl super::RuntimeWatcherFactory for DropRaceWatchFactory {
        async fn watch_root(
            &self,
            _root: &Path,
            _control: &TaskControl,
        ) -> Result<super::WorkspaceWatch, HostError> {
            let call_index = self.watch_calls.fetch_add(1, Ordering::AcqRel);
            let (tx, rx) = mpsc::channel(4);
            let session = Arc::new(DropRaceWatchSession {
                call_index,
                tx,
                rx: tokio::sync::Mutex::new(rx),
                close: tokio_util::sync::CancellationToken::new(),
                gates: Arc::clone(&self.gates),
            });
            Ok(super::WorkspaceWatch {
                session: session as Arc<dyn WorkspaceWatchSessionPort>,
                scan: ScanRules::default(),
                images_enabled: false,
            })
        }
    }

    async fn wait_for_condition(mut ready: impl FnMut() -> bool, label: &str) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect(label);
    }

    fn root_index_options(root: &Path) -> IndexOptions {
        IndexOptions {
            root: Some(root.to_path_buf()),
            ..IndexOptions::default()
        }
    }

    fn root_drop_options(root: &Path) -> InfoOptions {
        InfoOptions {
            root: Some(root.to_path_buf()),
            ..InfoOptions::default()
        }
    }

    #[tokio::test]
    async fn pending_activation_does_not_restart_watcher_during_drop_index() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let executor = Arc::new(DropRaceExecutor::default());
        let factory = Arc::new(DropRaceWatchFactory::default());
        let manager = WorkspaceRuntimeManager::new(
            Arc::clone(&executor) as Arc<dyn IndexExecutor>,
            Arc::clone(&factory) as Arc<dyn super::RuntimeWatcherFactory>,
            SchedulerConfig::default(),
        );

        // Index #1 finishes and holds `runtime.watcher.lock()` inside initial flush.
        manager
            .submit_index(root_index_options(&root), false)
            .await
            .expect("first background index");
        tokio::time::timeout(Duration::from_secs(2), factory.gates.entered.notified())
            .await
            .expect("initial watcher flush paused");
        let runtime = super::lock(&manager.inner.runtimes)
            .get(&root)
            .cloned()
            .expect("runtime");

        // Index #2 completes while watcher #1 holds the mutex, queuing into `state.pending`.
        let mut second = root_index_options(&root);
        second.scan.include_hidden = Some(true);
        manager
            .submit_index(second, false)
            .await
            .expect("second background index");
        wait_for_condition(
            || super::lock(&runtime.activations).pending.is_some(),
            "second activation queued in state.pending",
        )
        .await;

        // Emit watcher #1's initial rescan into the executor while still holding `watcher.lock()`.
        let rescan_started = executor.rescan_started.notified();
        let flush_before_return = factory.gates.before_return.notified();
        factory.gates.send_rescan.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), rescan_started)
            .await
            .expect("first rescan running in executor");
        tokio::time::timeout(Duration::from_secs(2), flush_before_return)
            .await
            .expect("initial watcher flush paused before unlock");

        // Start `drop_index`: it marks the runtime dropping and queues ahead of `state.pending`.
        let drop_manager = manager.clone();
        let drop_root = root.clone();
        let drop_task =
            tokio::spawn(
                async move { drop_manager.drop_index(root_drop_options(&drop_root)).await },
            );
        wait_for_condition(
            || runtime.is_dropping(),
            "drop_index marked runtime as dropping",
        )
        .await;

        // Release flush so `drop_index` closes watcher #1, cancels rescan #1, and waits
        // in `wait_for_root_idle` while `run_activation_loop` drains `state.pending`.
        let rescan_cancelled = executor.rescan_cancelled.notified();
        factory.gates.release_return.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), rescan_cancelled)
            .await
            .expect("first rescan cancelled by drop_index");
        wait_for_condition(
            || {
                let state = super::lock(&runtime.activations);
                !state.runner_active && state.pending.is_none()
            },
            "activation loop drained pending activation",
        )
        .await;

        assert_eq!(factory.watch_calls.load(Ordering::Acquire), 1);
        assert_eq!(executor.rescan_calls.load(Ordering::Acquire), 1);

        executor.release_cancelled_rescan.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), drop_task)
            .await
            .expect("drop_index finished")
            .expect("drop task joined")
            .expect("drop_index succeeded");
        assert!(runtime.is_retired());
        assert!(!runtime.is_dropping());
        assert_eq!(factory.watch_calls.load(Ordering::Acquire), 1);
        assert_eq!(executor.rescan_calls.load(Ordering::Acquire), 1);
        manager.shutdown_all().await.expect("shutdown");
    }

    struct ControllableDropExecutor {
        fail_drop: AtomicBool,
        block_drop: AtomicBool,
        drop_started: Arc<tokio::sync::Notify>,
        drop_release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl IndexExecutor for ControllableDropExecutor {
        async fn index(&self, _options: IndexOptions) -> Result<IndexResult, EngineError> {
            Ok(IndexResult::default())
        }

        async fn drop_index(&self, _options: InfoOptions) -> Result<DropResult, EngineError> {
            self.drop_started.notify_waiters();
            if self.block_drop.load(Ordering::Acquire) {
                self.drop_release.notified().await;
            }
            if self.fail_drop.load(Ordering::Acquire) {
                return Err(EngineError::storage_failure("drop_index fixture failed"));
            }
            Ok(true.into())
        }
    }

    #[tokio::test]
    async fn drop_guard_clears_when_drop_index_fails_or_is_cancelled() {
        let workspace = tempdir().expect("workspace");
        let root = workspace.path().canonicalize().expect("root");
        let drop_started = Arc::new(tokio::sync::Notify::new());
        let drop_release = Arc::new(tokio::sync::Notify::new());
        let executor = Arc::new(ControllableDropExecutor {
            fail_drop: AtomicBool::new(true),
            block_drop: AtomicBool::new(false),
            drop_started: Arc::clone(&drop_started),
            drop_release: Arc::clone(&drop_release),
        });
        let (_tx, rx) = mpsc::channel(4);
        let factory = Arc::new(ManualWatcherFactory {
            receiver: Arc::new(tokio::sync::Mutex::new(rx)),
            watches: Mutex::new(Vec::new()),
            closes: Arc::new(AtomicUsize::new(0)),
        });
        let manager = WorkspaceRuntimeManager::new(
            Arc::clone(&executor) as Arc<dyn IndexExecutor>,
            factory,
            SchedulerConfig::default(),
        );

        let index_options = || IndexOptions {
            root: Some(root.clone()),
            ..IndexOptions::default()
        };
        let drop_options = || InfoOptions {
            root: Some(root.clone()),
            ..InfoOptions::default()
        };

        manager
            .submit_index(index_options(), true)
            .await
            .expect("seed index");
        assert!(manager.runtime_snapshot(&root).watcher_active);
        let runtime = super::lock(&manager.inner.runtimes)
            .get(&root)
            .cloned()
            .expect("runtime");

        // 1. Failed drop_index clears the dropping guard so a later index reinstalls the watcher.
        let err = manager
            .drop_index(drop_options())
            .await
            .expect_err("drop_index fails");
        assert!(err.to_string().contains("drop_index fixture failed"));
        assert!(!runtime.is_dropping());
        assert!(!runtime.is_retired());
        assert!(!manager.runtime_snapshot(&root).watcher_active);

        manager
            .submit_index(index_options(), true)
            .await
            .expect("re-index after failed drop");
        assert!(manager.runtime_snapshot(&root).watcher_active);

        // 2. Cancelled (dropped) drop_index future also clears the dropping guard.
        executor.fail_drop.store(false, Ordering::Release);
        executor.block_drop.store(true, Ordering::Release);
        let drop_started_wait = drop_started.notified();
        {
            let mut drop_fut = Box::pin(manager.drop_index(drop_options()));
            tokio::select! {
                _ = &mut drop_fut => panic!("blocked drop_index should not complete"),
                () = drop_started_wait => {}
            }
            assert!(runtime.is_dropping());
        }
        assert!(!runtime.is_dropping());
        assert!(!runtime.is_retired());

        manager
            .submit_index(index_options(), true)
            .await
            .expect("re-index after cancelled drop");
        assert!(manager.runtime_snapshot(&root).watcher_active);
        manager.shutdown_all().await.expect("shutdown");
    }

    mod freshness;
    mod lifecycle;
}
