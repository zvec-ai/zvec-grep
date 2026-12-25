use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use tokio::sync::{Barrier, Semaphore as TokioSemaphore};

use crate::domain::model::EmbeddingMetric;

use super::*;
use crate::domain::model::EmbeddingPurpose;

#[test]
fn layout_leases_share_sessions_without_evicting_the_embedding_slot() {
    let cache = tempfile::tempdir().expect("isolated cache");
    let manager =
        ModelRuntimeManager::with_factory(|_, _, _, _| Ok(Arc::new(ConcurrentFixtureModel::new())));
    let embedding = manager
        .acquire(ModelRuntimeRequest::new(
            "local/fixture",
            ModelConfig::default(),
            None,
        ))
        .expect("embedding");
    let config = LayoutModelConfig {
        cache_dir: Some(cache.path().to_owned()),
    };
    let first = manager.acquire_layout(config.clone()).expect("layout");
    let second = manager.acquire_layout(config.clone()).expect("same layout");
    assert!(Arc::ptr_eq(&first.inner.entry, &second.inner.entry));
    assert!(!Arc::ptr_eq(&embedding.inner.entry, &first.inner.entry));
    let weak = Arc::downgrade(&first.inner.entry);
    drop(first);
    drop(second);
    drop(embedding);
    assert!(
        weak.upgrade().is_some(),
        "an idle embedding runtime does not evict the layout model"
    );
    assert_eq!(manager.snapshot().cached_runtimes, 2);
    let lease = manager.acquire_layout(config).expect("reuse");
    assert!(Arc::ptr_eq(
        &weak.upgrade().expect("cached"),
        &lease.inner.entry
    ));
    drop(lease);
    let other_cache = tempfile::tempdir().expect("other layout cache");
    let other = manager
        .acquire_layout(LayoutModelConfig {
            cache_dir: Some(other_cache.path().to_owned()),
        })
        .expect("different layout");
    assert!(weak.upgrade().is_none(), "only one layout slot");
    assert_eq!(manager.snapshot().cached_runtimes, 2);
    drop(other);
    manager.close();
    assert!(
        std::fs::read_dir(cache.path())
            .expect("cache")
            .next()
            .is_none(),
        "acquisition does not download or load models"
    );
}

#[tokio::test]
async fn layout_cancellation_and_failure_release_execution_ownership() {
    let cache = tempfile::tempdir().expect("isolated cache");
    let manager = ModelRuntimeManager::new();
    let lease = manager
        .acquire_layout(LayoutModelConfig {
            cache_dir: Some(cache.path().to_owned()),
        })
        .expect("layout");
    let signal = CancellationToken::new();
    signal.cancel();
    let error = lease
        .prepare(LayoutOptions {
            signal: Some(signal.clone()),
            ..LayoutOptions::default()
        })
        .await
        .expect_err("cancelled preparation");
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
    let invalid = LayoutImage {
        width: 0,
        height: 0,
        rgb: Arc::from([]),
    };
    let error = lease
        .detect(invalid.clone(), LayoutOptions::default())
        .await
        .expect_err("invalid image");
    assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
    let permit = lease
        .inner
        .acquire_operation_permit(None)
        .await
        .expect("permit");
    let error = lease
        .detect(
            invalid,
            LayoutOptions {
                signal: Some(signal),
                ..LayoutOptions::default()
            },
        )
        .await
        .expect_err("cancelled admission");
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
    drop(permit);
    assert_eq!(lease.inner.operation.permits.available_permits(), 1);
    assert_eq!(
        lease
            .inner
            .entry
            .runtime
            .active_operations
            .load(Ordering::Acquire),
        0
    );
    assert!(
        std::fs::read_dir(cache.path())
            .expect("cache")
            .next()
            .is_none()
    );
    manager.close();
    drop(lease);
    assert_eq!(manager.snapshot().cached_runtimes, 0);
}

#[tokio::test]
async fn layout_native_completion_retires_runtime_after_last_caller() {
    let cache = tempfile::tempdir().expect("isolated cache");
    let manager = ModelRuntimeManager::new();
    let lease = manager
        .acquire_layout(LayoutModelConfig {
            cache_dir: Some(cache.path().to_owned()),
        })
        .expect("layout");
    let model = Arc::downgrade(lease.model());
    let permits = Arc::clone(&lease.inner.operation.permits);
    let permit = lease
        .inner
        .acquire_operation_permit(None)
        .await
        .expect("permit");
    let native_work = ActiveOperationGuard::new(
        Arc::clone(&lease.inner.entry.runtime),
        lease.inner.manager.clone(),
        Some(permit),
    );
    drop(lease);
    manager.close();
    assert_eq!(manager.snapshot().cached_runtimes, 1);
    assert!(model.upgrade().is_some());
    assert_eq!(permits.available_permits(), 0);
    drop(native_work);
    assert_eq!(manager.snapshot().cached_runtimes, 0);
    assert!(model.upgrade().is_none());
    assert_eq!(permits.available_permits(), 1);
}

struct ConcurrentFixtureModel {
    info: EmbeddingModelInfo,
    barrier: Barrier,
    active: AtomicUsize,
    maximum_active: AtomicUsize,
}

impl ConcurrentFixtureModel {
    fn new() -> Self {
        Self {
            info: EmbeddingModelInfo::new(
                crate::domain::model::ModelInfo::new(
                    "local".to_owned(),
                    "fixture".to_owned(),
                    [
                        crate::domain::ContentKind::Text,
                        crate::domain::ContentKind::Code,
                        crate::domain::ContentKind::Image,
                    ],
                    8,
                )
                .expect("valid model metadata"),
                1,
                EmbeddingMetric::Cosine,
                Some(32),
                None,
            )
            .expect("valid embedding metadata"),
            barrier: Barrier::new(2),
            active: AtomicUsize::new(0),
            maximum_active: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl EmbeddingModel for ConcurrentFixtureModel {
    fn info(&self) -> &EmbeddingModelInfo {
        &self.info
    }

    fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
        EmbeddingConcurrencyDefaults {
            initial: 2,
            maximum: 2,
        }
    }

    async fn embed(
        &self,
        inputs: &[Vec<Content>],
        _options: EmbeddingOptions,
    ) -> Result<EmbeddingResult, ModelError> {
        let active = self.active.fetch_add(1, Ordering::AcqRel) + 1;
        self.maximum_active.fetch_max(active, Ordering::AcqRel);
        self.barrier.wait().await;
        self.active.fetch_sub(1, Ordering::AcqRel);
        Ok(EmbeddingResult {
            vectors: inputs.iter().map(|_| vec![1.0]).collect(),
            truncated: Vec::new(),
        })
    }
}

struct ProgressFixtureModel {
    info: EmbeddingModelInfo,
}

struct RetainedWorkModel {
    info: EmbeddingModelInfo,
    work: StdMutex<Option<Arc<dyn Send + Sync>>>,
    fail: bool,
}

#[async_trait]
impl EmbeddingModel for RetainedWorkModel {
    fn info(&self) -> &EmbeddingModelInfo {
        &self.info
    }

    fn admission_concurrency(&self, _execution: usize) -> usize {
        1
    }

    async fn embed(
        &self,
        _inputs: &[Vec<Content>],
        options: EmbeddingOptions,
    ) -> Result<EmbeddingResult, ModelError> {
        *self.work.lock().expect("work lock") = options.execution_lease;
        if self.fail {
            return Err(ModelError::internal("native fixture failed"));
        }
        if let Some(signal) = options.signal {
            signal.cancelled().await;
            Err(ModelError::cancelled("caller cancelled native fixture"))
        } else {
            std::future::pending().await
        }
    }
}

#[tokio::test]
async fn native_work_retains_admission_and_runtime_after_caller_is_dropped() {
    let fixture = Arc::new(RetainedWorkModel {
        info: ConcurrentFixtureModel::new().info,
        work: StdMutex::default(),
        fail: false,
    });
    let manager = ModelRuntimeManager::with_factory({
        let fixture = Arc::clone(&fixture);
        move |_, _, _sessions, _llama| Ok(Arc::clone(&fixture) as Arc<dyn EmbeddingModel>)
    });
    let lease = manager
        .acquire(ModelRuntimeRequest::new(
            "local/all-minilm-l6-v2",
            ModelConfig::default(),
            Some(1),
        ))
        .expect("runtime");
    let permits = Arc::clone(&lease.inner.operation.permits);
    let inputs = [vec![Content::Text("fixture".into())]];
    let mut pending = Box::pin(lease.embed(&inputs, EmbeddingOptions::default(), None));
    assert!(futures_util::poll!(&mut pending).is_pending());
    drop(pending);
    drop(lease);
    manager.close();
    assert_eq!(manager.snapshot().active_embeddings, 1);
    assert_eq!(manager.snapshot().cached_runtimes, 1);
    assert_eq!(permits.available_permits(), 0);
    let work = fixture.work.lock().expect("work lock").take();
    drop(work);
    assert_eq!(manager.snapshot().active_embeddings, 0);
    assert_eq!(manager.snapshot().cached_runtimes, 0);
    assert_eq!(permits.available_permits(), 1);
}

#[tokio::test]
async fn native_work_retains_admission_after_cancellation_or_failure_until_settled() {
    for (reference, requested, fail) in [
        ("local/all-minilm-l6-v2", 1, false),
        ("local/all-minilm-l6-v2", 1, true),
        ("local/embeddinggemma-300m", 8, false),
        ("local/embeddinggemma-300m", 8, true),
    ] {
        let fixture = Arc::new(RetainedWorkModel {
            info: ConcurrentFixtureModel::new().info,
            work: StdMutex::default(),
            fail,
        });
        let manager = ModelRuntimeManager::with_factory({
            let fixture = Arc::clone(&fixture);
            move |_, _, _sessions, _llama| Ok(Arc::clone(&fixture) as Arc<dyn EmbeddingModel>)
        });
        let lease = manager
            .acquire(ModelRuntimeRequest::new(
                reference,
                ModelConfig::default(),
                Some(requested),
            ))
            .expect("runtime");
        assert_eq!(lease.execution_concurrency(), requested);
        assert_eq!(lease.admission_concurrency(), 1);
        let permits = Arc::clone(&lease.inner.operation.permits);
        let inputs = [vec![Content::Text("fixture".into())]];
        let signal = CancellationToken::new();
        let mut pending = Box::pin(lease.embed(
            &inputs,
            EmbeddingOptions {
                signal: Some(signal.clone()),
                ..EmbeddingOptions::default()
            },
            None,
        ));
        if !fail {
            assert!(futures_util::poll!(&mut pending).is_pending());
            signal.cancel();
        }
        let error = pending.await.expect_err("caller sees terminal result");
        assert_eq!(
            error.code(),
            if fail {
                crate::EngineError::INTERNAL
            } else {
                crate::EngineError::CANCELLED
            }
        );
        assert_eq!(permits.available_permits(), 0);
        assert_eq!(manager.snapshot().active_embeddings, 1);
        drop(lease);
        manager.close();
        assert_eq!(manager.snapshot().cached_runtimes, 1);
        drop(fixture.work.lock().expect("work lock").take());
        assert_eq!(permits.available_permits(), 1);
        assert_eq!(manager.snapshot().active_embeddings, 0);
        assert_eq!(manager.snapshot().cached_runtimes, 0);
    }
}

struct GatedFixtureModel {
    info: EmbeddingModelInfo,
    active: AtomicUsize,
    maximum_active: AtomicUsize,
    started: AtomicUsize,
    release: TokioSemaphore,
}

impl GatedFixtureModel {
    fn new() -> Self {
        let model = ConcurrentFixtureModel::new();
        Self {
            info: model.info,
            active: AtomicUsize::new(0),
            maximum_active: AtomicUsize::new(0),
            started: AtomicUsize::new(0),
            release: TokioSemaphore::new(0),
        }
    }
}

#[async_trait]
impl EmbeddingModel for GatedFixtureModel {
    fn info(&self) -> &EmbeddingModelInfo {
        &self.info
    }

    async fn embed(
        &self,
        inputs: &[Vec<Content>],
        _options: EmbeddingOptions,
    ) -> Result<EmbeddingResult, ModelError> {
        let active = self.active.fetch_add(1, Ordering::AcqRel) + 1;
        self.maximum_active.fetch_max(active, Ordering::AcqRel);
        self.started.fetch_add(1, Ordering::AcqRel);
        let permit = self
            .release
            .acquire()
            .await
            .map_err(|error| ModelError::internal(error.to_string()))?;
        permit.forget();
        self.active.fetch_sub(1, Ordering::AcqRel);
        Ok(EmbeddingResult {
            vectors: inputs.iter().map(|_| vec![1.0]).collect(),
            truncated: Vec::new(),
        })
    }
}

struct PrefetchFixtureModel {
    gated: GatedFixtureModel,
    budgets: StdMutex<Vec<usize>>,
    scopes: StdMutex<Vec<Option<Arc<()>>>>,
    fail_next: AtomicBool,
}

impl PrefetchFixtureModel {
    fn new() -> Self {
        Self {
            gated: GatedFixtureModel::new(),
            budgets: StdMutex::default(),
            scopes: StdMutex::default(),
            fail_next: AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl EmbeddingModel for PrefetchFixtureModel {
    fn info(&self) -> &EmbeddingModelInfo {
        &self.gated.info
    }

    fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
        EmbeddingConcurrencyDefaults {
            initial: 2,
            maximum: 4,
        }
    }

    fn execution_concurrency(&self, requested: usize) -> usize {
        requested.clamp(1, 4)
    }

    fn admission_concurrency(&self, execution: usize) -> usize {
        execution + 2
    }

    fn execution_stats(&self) -> Option<ModelExecutionStats> {
        Some(ModelExecutionStats {
            actual_provider: "fixture",
            session_count: 1,
            native_runs: self.gated.started.load(Ordering::Acquire) as u64,
            ..ModelExecutionStats::default()
        })
    }

    async fn embed(
        &self,
        inputs: &[Vec<Content>],
        options: EmbeddingOptions,
    ) -> Result<EmbeddingResult, ModelError> {
        self.scopes
            .lock()
            .expect("scope lock")
            .push(options.execution_scope.clone());
        self.budgets
            .lock()
            .expect("budget lock")
            .push(options.execution_concurrency);
        if self.fail_next.swap(false, Ordering::AcqRel) {
            return Err(ModelError::internal("fixture inference failed"));
        }
        self.gated.embed(inputs, options).await
    }
}

fn prefetch_fixture() -> (ModelRuntimeManager, Arc<PrefetchFixtureModel>) {
    let fixture = Arc::new(PrefetchFixtureModel::new());
    let manager = ModelRuntimeManager::with_factory({
        let fixture = Arc::clone(&fixture);
        move |_, _, _sessions, _llama| Ok(Arc::clone(&fixture) as Arc<dyn EmbeddingModel>)
    });
    manager.set_server_pool_capacity(4).expect("server pool");
    (manager, fixture)
}

#[tokio::test]
async fn prefetch_admission_is_independent_of_execution_and_releases_on_success() {
    let (manager, fixture) = prefetch_fixture();
    let lease = manager
        .acquire(ModelRuntimeRequest::new(
            "local/all-minilm-l6-v2",
            ModelConfig::default(),
            Some(1),
        ))
        .expect("prefetch runtime");
    assert_eq!(lease.execution_concurrency(), 1);
    assert_eq!(lease.admission_concurrency(), 3);
    assert_eq!(lease.index_batch_concurrency(Some(1)), Some(3));
    lease
        .prepare(EmbeddingPrepareOptions::default(), None)
        .await
        .expect("preparation");
    let inputs = [vec![Content::Text("fixture".into())]];
    let mut pending = (0..4)
        .map(|_| Box::pin(lease.embed(&inputs, EmbeddingOptions::default(), None)))
        .collect::<Vec<_>>();
    for embedding in &mut pending {
        assert!(futures_util::poll!(embedding).is_pending());
    }
    assert_eq!(fixture.gated.started.load(Ordering::Acquire), 3);
    assert_eq!(manager.snapshot().active_embeddings, 3);
    assert_eq!(lease.inner.operation.permits.available_permits(), 0);
    assert_eq!(*fixture.budgets.lock().expect("budget lock"), [1; 3]);
    let scopes = fixture.scopes.lock().expect("scope lock").clone();
    assert!(scopes.iter().all(|scope| {
        scope
            .as_ref()
            .is_some_and(|scope| Arc::ptr_eq(scope, &lease.inner.operation.scope))
    }));
    let stats = lease.execution_stats().expect("backend statistics");
    assert_eq!(stats.actual_provider, "fixture");
    assert_eq!(stats.session_count, 1);
    assert_eq!(stats.native_runs, 3);

    fixture.gated.release.add_permits(4);
    for result in futures_util::future::join_all(pending).await {
        assert_eq!(result.expect("embedding").vectors, [[1.0]]);
    }
    assert_eq!(fixture.gated.started.load(Ordering::Acquire), 4);
    assert_eq!(manager.snapshot().active_embeddings, 0);
    assert_eq!(lease.inner.operation.permits.available_permits(), 3);
}

#[tokio::test]
async fn prefetch_cancellation_and_failure_release_admission_for_recovery() {
    let (manager, fixture) = prefetch_fixture();
    let lease = manager
        .acquire(ModelRuntimeRequest::new(
            "local/all-minilm-l6-v2",
            ModelConfig::default(),
            Some(1),
        ))
        .expect("prefetch runtime");
    let inputs = [vec![Content::Text("fixture".into())]];
    let occupied = Arc::clone(&lease.inner.operation.permits)
        .acquire_many_owned(3)
        .await
        .expect("occupy admission");
    let signal = CancellationToken::new();
    let mut pending = Box::pin(lease.embed(
        &inputs,
        EmbeddingOptions {
            signal: Some(signal.clone()),
            ..EmbeddingOptions::default()
        },
        None,
    ));
    assert!(futures_util::poll!(&mut pending).is_pending());
    signal.cancel();
    assert_eq!(
        pending.await.expect_err("cancel queued request").code(),
        crate::EngineError::CANCELLED
    );
    drop(occupied);
    assert_eq!(fixture.gated.started.load(Ordering::Acquire), 0);
    assert_eq!(lease.inner.operation.permits.available_permits(), 3);

    let error = lease
        .embed(
            &inputs,
            EmbeddingOptions {
                signal: Some(signal),
                ..EmbeddingOptions::default()
            },
            None,
        )
        .await
        .expect_err("cancel before available admission");
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
    assert!(fixture.budgets.lock().expect("budget lock").is_empty());

    fixture.fail_next.store(true, Ordering::Release);
    assert!(
        lease
            .embed(&inputs, EmbeddingOptions::default(), None)
            .await
            .is_err()
    );
    assert_eq!(manager.snapshot().active_embeddings, 0);
    assert_eq!(lease.inner.operation.permits.available_permits(), 3);
    fixture.gated.release.add_permits(1);
    lease
        .embed(&inputs, EmbeddingOptions::default(), None)
        .await
        .expect("recovery after failure");
    assert_eq!(fixture.gated.started.load(Ordering::Acquire), 1);
    assert_eq!(lease.inner.operation.permits.available_permits(), 3);
}

#[test]
fn transformer_default_and_explicit_limits_are_resolved_by_the_backend() {
    let (manager, _) = prefetch_fixture();
    for (requested, execution, admission) in
        [(None, 2, 4), (Some(3), 3, 5), (Some(usize::MAX), 4, 6)]
    {
        let lease = manager
            .acquire(ModelRuntimeRequest::new(
                "local/all-minilm-l6-v2",
                ModelConfig::default(),
                requested,
            ))
            .expect("backend resolves budget");
        assert_eq!(lease.execution_concurrency(), execution);
        assert_eq!(lease.admission_concurrency(), admission);
        assert_eq!(lease.index_batch_concurrency(requested), Some(admission));
    }
}

#[tokio::test]
async fn different_operation_budgets_share_model_but_keep_their_admission_and_execution() {
    let (manager, fixture) = prefetch_fixture();
    let acquire = |limit| {
        manager
            .acquire(ModelRuntimeRequest::new(
                "local/all-minilm-l6-v2",
                ModelConfig::default(),
                Some(limit),
            ))
            .expect("operation runtime")
    };
    let first = acquire(1);
    let second = acquire(4);
    assert!(Arc::ptr_eq(&first.inner.entry, &second.inner.entry));
    assert!(!Arc::ptr_eq(
        &first.inner.operation.permits,
        &second.inner.operation.permits
    ));
    let inputs = [vec![Content::Text("fixture".into())]];
    let mut first_pending = Box::pin(first.embed(&inputs, EmbeddingOptions::default(), None));
    let mut second_pending = Box::pin(second.embed(&inputs, EmbeddingOptions::default(), None));
    assert!(futures_util::poll!(&mut first_pending).is_pending());
    assert!(futures_util::poll!(&mut second_pending).is_pending());
    assert_eq!(*fixture.budgets.lock().expect("budget lock"), [1, 4]);
    let scopes = fixture.scopes.lock().expect("scope lock").clone();
    assert!(!Arc::ptr_eq(
        scopes[0].as_ref().expect("first scope"),
        scopes[1].as_ref().expect("second scope")
    ));
    assert_eq!(first.inner.operation.permits.available_permits(), 2);
    assert_eq!(second.inner.operation.permits.available_permits(), 5);
    assert_eq!(manager.snapshot().cached_runtimes, 1);
    assert_eq!(manager.snapshot().active_embeddings, 2);

    drop(first_pending);
    assert_eq!(first.inner.operation.permits.available_permits(), 3);
    assert_eq!(second.inner.operation.permits.available_permits(), 5);
    assert_eq!(manager.snapshot().active_embeddings, 1);
    fixture.gated.release.add_permits(1);
    second_pending.await.expect("other operation finishes");
    assert_eq!(second.inner.operation.permits.available_permits(), 6);
    assert_eq!(manager.snapshot().active_embeddings, 0);
}

impl ProgressFixtureModel {
    fn new() -> Self {
        let model = ConcurrentFixtureModel::new();
        Self { info: model.info }
    }
}

#[async_trait]
impl EmbeddingModel for ProgressFixtureModel {
    fn info(&self) -> &EmbeddingModelInfo {
        &self.info
    }

    async fn prepare(&self, options: EmbeddingPrepareOptions) -> Result<(), ModelError> {
        if let Some(on_progress) = options.on_progress {
            on_progress(crate::domain::model::ModelProgress::Preparing {
                model_ref: self.info.model().reference(),
            });
            on_progress(crate::domain::model::ModelProgress::Downloading {
                model_ref: self.info.model().reference(),
                downloaded_bytes: Some(4),
                total_bytes: Some(8),
            });
            on_progress(crate::domain::model::ModelProgress::Warning {
                model_ref: self.info.model().reference(),
                message: "fixture warning".to_owned(),
            });
            on_progress(crate::domain::model::ModelProgress::Ready {
                model_ref: self.info.model().reference(),
            });
        }
        Ok(())
    }

    async fn embed(
        &self,
        inputs: &[Vec<Content>],
        _options: EmbeddingOptions,
    ) -> Result<EmbeddingResult, ModelError> {
        Ok(EmbeddingResult {
            vectors: inputs.iter().map(|_| vec![1.0]).collect(),
            truncated: Vec::new(),
        })
    }
}

fn fixture_cache(policy: CachePolicy) -> (ModelRuntimeManager, Arc<AtomicUsize>) {
    let creations = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&creations);
    let manager = ModelRuntimeManager::with_policy(
        Arc::new(move |_, _, _sessions, _llama| {
            count.fetch_add(1, Ordering::AcqRel);
            Ok(Arc::new(ProgressFixtureModel::new()))
        }),
        policy,
    );
    (manager, creations)
}

fn acquire_fixture(manager: &ModelRuntimeManager, reference: &str) -> ModelRuntimeLease {
    manager
        .acquire(ModelRuntimeRequest::new(
            reference,
            ModelConfig::default(),
            None,
        ))
        .expect("fixture lease")
}

fn reap_at(manager: &ModelRuntimeManager, now: Instant) {
    let retired = manager.lock_state().retire_idle(manager.inner.policy, now);
    drop(retired);
}

fn idle_since(manager: &ModelRuntimeManager, reference: &str) -> Instant {
    let key = ModelRuntimeKey::for_embedding(&ModelRuntimeRequest::new(
        reference,
        ModelConfig::default(),
        None,
    ));
    manager.lock_state().entries[&key]
        .idle_since
        .expect("idle model")
}

#[test]
fn idle_ttl_starts_at_final_release_and_reacquisition_resets_it() {
    let (manager, creations) = fixture_cache(CachePolicy::default());
    let first = acquire_fixture(&manager, "first");
    let model = Arc::downgrade(first.inner.entry.runtime.model.embedding());
    let second = acquire_fixture(&manager, "first");
    let ttl = manager.inner.policy.idle_timeout;
    reap_at(&manager, Instant::now() + ttl);
    drop(first);
    reap_at(&manager, Instant::now() + ttl);
    assert!(
        model.upgrade().is_some(),
        "a remaining lease prevents eviction"
    );
    drop(second);
    let first_idle = idle_since(&manager, "first");
    reap_at(
        &manager,
        first_idle + ttl.saturating_sub(Duration::from_nanos(1)),
    );
    assert!(model.upgrade().is_some());
    let reacquired = acquire_fixture(&manager, "first");
    assert_eq!(creations.load(Ordering::Acquire), 1);
    reap_at(&manager, first_idle + ttl);
    assert!(
        model.upgrade().is_some(),
        "the previous deadline cannot evict a new lease"
    );
    drop(reacquired);
    let last_idle = idle_since(&manager, "first");
    reap_at(
        &manager,
        last_idle + ttl.saturating_sub(Duration::from_nanos(1)),
    );
    assert!(model.upgrade().is_some());
    reap_at(&manager, last_idle + ttl);
    assert!(model.upgrade().is_none());
    let replacement = acquire_fixture(&manager, "first");
    assert_eq!(creations.load(Ordering::Acquire), 2);
    drop(replacement);
    manager.close();
}

#[test]
fn maintenance_waits_for_native_completion_instead_of_polling_its_idle_deadline() {
    for expired in [false, true] {
        let (manager, _) = fixture_cache(CachePolicy::default());
        let lease = acquire_fixture(&manager, "native");
        let model = Arc::downgrade(lease.inner.entry.runtime.model.embedding());
        let work = ActiveOperationGuard::new(
            Arc::clone(&lease.inner.entry.runtime),
            Arc::downgrade(&manager.inner),
            None,
        );
        drop(lease);
        let ttl = manager.inner.policy.idle_timeout;
        let idle = idle_since(&manager, "native");
        let now = idle + if expired { ttl } else { ttl / 2 };
        {
            let mut state = manager.lock_state();
            assert!(state.retire_idle(manager.inner.policy, now).is_empty());
            assert_eq!(state.next_idle_deadline(manager.inner.policy), None);
        }
        assert!(model.upgrade().is_some(), "native work retains the model");

        // Ineligible entries must not mask another model's real eviction timer.
        drop(acquire_fixture(&manager, "ready"));
        let ready_deadline = idle_since(&manager, "ready") + ttl;
        assert_eq!(
            manager
                .lock_state()
                .next_idle_deadline(manager.inner.policy),
            Some(ready_deadline)
        );

        // Completion makes the original timer eligible; advance the eviction
        // clock explicitly instead of waiting for the real 15-minute timeout.
        drop(work);
        assert_eq!(manager.snapshot().active_embeddings, 0);
        assert_eq!(
            manager
                .lock_state()
                .next_idle_deadline(manager.inner.policy),
            Some(idle + ttl)
        );
        reap_at(&manager, now);
        assert_eq!(model.upgrade().is_none(), expired);
        assert_eq!(
            manager
                .lock_state()
                .next_idle_deadline(manager.inner.policy),
            Some(if expired { ready_deadline } else { idle + ttl })
        );
        manager.close();
    }
}

#[test]
fn capacity_is_soft_for_active_models_and_trims_on_acquisition_and_release() {
    let (manager, creations) = fixture_cache(CachePolicy {
        remote_embeddings: 1,
        ..CachePolicy::default()
    });
    let first = acquire_fixture(&manager, "first");
    let first_model = Arc::downgrade(first.inner.entry.runtime.model.embedding());
    let second = acquire_fixture(&manager, "second");
    let second_model = Arc::downgrade(second.inner.entry.runtime.model.embedding());
    assert_eq!(manager.snapshot().cached_runtimes, 2);
    assert_eq!(manager.snapshot().active_leases, 2);
    drop(first);
    assert!(first_model.upgrade().is_none());
    assert!(second_model.upgrade().is_some());
    assert_eq!(manager.snapshot().cached_runtimes, 1);
    drop(second);
    let hit = acquire_fixture(&manager, "second");
    assert_eq!(creations.load(Ordering::Acquire), 2);
    drop(hit);
    let third = acquire_fixture(&manager, "third");
    assert!(
        second_model.upgrade().is_none(),
        "a new model evicts the idle cached model"
    );
    assert_eq!(manager.snapshot().cached_runtimes, 1);
    drop(third);
    manager.close();
}

#[test]
fn local_and_remote_embeddings_have_independent_capacity() {
    let (manager, creations) = fixture_cache(CachePolicy::default());
    let local = ["local/potion-code-16m-v2", "local/embeddinggemma-2"];
    let remote = ["qwen/qwen3-vl-embedding", "http/company"];
    for _ in 0..2 {
        for (text, image) in local.into_iter().zip(remote) {
            let text = acquire_fixture(&manager, text);
            let image = acquire_fixture(&manager, image);
            drop((text, image));
        }
    }
    assert_eq!(creations.load(Ordering::Acquire), 4, "all four are reused");

    // Keep one model active to make the eviction victim unambiguous.
    let active_remote = acquire_fixture(&manager, remote[0]);
    drop(acquire_fixture(&manager, "qwen/text-embedding-v4"));
    for model in local {
        drop(acquire_fixture(&manager, model));
    }
    assert_eq!(
        creations.load(Ordering::Acquire),
        5,
        "both local models survived"
    );
    drop(active_remote);
    let active_local = acquire_fixture(&manager, local[0]);
    drop(acquire_fixture(&manager, "local/all-minilm-l6-v2"));
    for model in [remote[0], "qwen/text-embedding-v4"] {
        drop(acquire_fixture(&manager, model));
    }
    assert_eq!(
        creations.load(Ordering::Acquire),
        6,
        "both remote clients survived"
    );
    assert_eq!(manager.snapshot().cached_runtimes, 4);
    drop(active_local);
    reap_at(&manager, Instant::now() + Duration::from_mins(15));
    assert_eq!(manager.snapshot().cached_runtimes, 0);
}

#[test]
fn capacity_retires_the_least_recently_used_idle_model() {
    let (manager, _) = fixture_cache(CachePolicy::default());
    let first = acquire_fixture(&manager, "first");
    let first_model = Arc::downgrade(first.inner.entry.runtime.model.embedding());
    drop(first);
    let second = acquire_fixture(&manager, "second");
    let second_model = Arc::downgrade(second.inner.entry.runtime.model.embedding());
    drop(second);
    let hit = acquire_fixture(&manager, "first");
    drop(hit);
    let third = acquire_fixture(&manager, "third");
    assert!(first_model.upgrade().is_some());
    assert!(second_model.upgrade().is_none());
    assert_eq!(manager.snapshot().cached_runtimes, 2);
    drop(third);
    manager.close();
}

#[test]
fn shared_lease_owners_remain_protected_until_the_last_owner_releases() {
    for policy in [
        CachePolicy {
            idle_timeout: Duration::ZERO,
            ..CachePolicy::default()
        },
        CachePolicy {
            remote_embeddings: 0,
            ..CachePolicy::default()
        },
    ] {
        let (manager, _) = fixture_cache(policy);
        // Writer sessions share their owning Arc with borrowed queries.
        let writer = Arc::new(acquire_fixture(&manager, "shared"));
        let borrower = Arc::clone(&writer);
        let model = Arc::downgrade(writer.inner.entry.runtime.model.embedding());
        drop(writer);
        reap_at(&manager, Instant::now() + Duration::from_secs(3600));
        assert!(model.upgrade().is_some());
        manager.close();
        assert!(model.upgrade().is_some());
        drop(borrower);
        assert!(model.upgrade().is_none());
        assert_eq!(manager.snapshot(), ModelRuntimeSnapshot::default());
    }
}

struct DisposalFixture {
    inner: ProgressFixtureModel,
    on_drop: Box<dyn Fn() + Send + Sync>,
}

#[async_trait]
impl EmbeddingModel for DisposalFixture {
    fn info(&self) -> &EmbeddingModelInfo {
        self.inner.info()
    }

    async fn embed(
        &self,
        inputs: &[Vec<Content>],
        options: EmbeddingOptions,
    ) -> Result<EmbeddingResult, ModelError> {
        self.inner.embed(inputs, options).await
    }
}

impl Drop for DisposalFixture {
    fn drop(&mut self) {
        (self.on_drop)();
    }
}

#[test]
fn maintenance_expires_idle_models_without_another_request_or_tokio_runtime() {
    let (disposed, observed) = mpsc::channel();
    let manager = ModelRuntimeManager::with_policy(
        Arc::new(move |_, _, _sessions, _llama| {
            let disposed = disposed.clone();
            Ok(Arc::new(DisposalFixture {
                inner: ProgressFixtureModel::new(),
                on_drop: Box::new(move || {
                    let _ = disposed.send(());
                }),
            }))
        }),
        CachePolicy {
            idle_timeout: Duration::from_millis(20),
            ..CachePolicy::default()
        },
    );
    let lease = acquire_fixture(&manager, "first");
    let model = Arc::downgrade(lease.inner.entry.runtime.model.embedding());
    assert!(
        observed.recv_timeout(Duration::from_millis(50)).is_err(),
        "active model survives its TTL"
    );
    drop(lease);
    observed
        .recv_timeout(Duration::from_secs(2))
        .expect("background expiration");
    assert!(model.upgrade().is_none());
    assert_eq!(manager.snapshot(), ModelRuntimeSnapshot::default());
    manager.close();
}

#[test]
fn dropping_the_manager_releases_idle_models_without_waiting_for_the_ttl() {
    let (disposed, observed) = mpsc::channel();
    let manager = ModelRuntimeManager::with_factory(move |_, _, _sessions, _llama| {
        let disposed = disposed.clone();
        Ok(Arc::new(DisposalFixture {
            inner: ProgressFixtureModel::new(),
            on_drop: Box::new(move || {
                let _ = disposed.send(());
            }),
        }))
    });
    drop(acquire_fixture(&manager, "first"));
    let weak = Arc::downgrade(&manager.inner);
    drop(manager);
    observed
        .recv_timeout(Duration::from_secs(2))
        .expect("manager drop releases cached model");
    assert!(
        weak.upgrade().is_none(),
        "maintenance must not retain its owner"
    );
}

#[test]
fn slow_model_disposal_does_not_hold_the_cache_lock() {
    let (entered, observed) = mpsc::channel();
    let (release, wait_for_release) = mpsc::channel();
    let gate = Arc::new(Mutex::new(wait_for_release));
    let manager = ModelRuntimeManager::with_factory(move |request, _, _sessions, _llama| {
        let entered = entered.clone();
        let gate = Arc::clone(&gate);
        let blocks = request.reference == "first";
        Ok(Arc::new(DisposalFixture {
            inner: ProgressFixtureModel::new(),
            on_drop: Box::new(move || {
                if blocks {
                    let _ = entered.send(());
                    let _ = gate
                        .lock()
                        .expect("gate")
                        .recv_timeout(Duration::from_secs(5));
                }
            }),
        }))
    });
    let _active = acquire_fixture(&manager, "active");
    drop(acquire_fixture(&manager, "first"));
    let evicting = manager.clone();
    let eviction = std::thread::spawn(move || acquire_fixture(&evicting, "second"));
    observed
        .recv_timeout(Duration::from_secs(2))
        .expect("disposal starts");
    let (acquired, hit) = mpsc::channel();
    let acquiring = manager.clone();
    let acquisition = std::thread::spawn(move || {
        let lease = acquire_fixture(&acquiring, "second");
        acquired.send(lease).expect("send hit");
    });
    let result = hit.recv_timeout(Duration::from_secs(2));
    release.send(()).expect("unblock disposal");
    acquisition.join().expect("acquisition thread");
    let first = eviction.join().expect("eviction thread");
    let second = result.expect("cache hit must not wait for disposal");
    assert!(Arc::ptr_eq(&first.inner.entry, &second.inner.entry));
    drop((first, second));
    manager.close();
}

#[test]
fn concurrent_final_releases_cannot_mark_new_leases_idle() {
    let (manager, _) = fixture_cache(CachePolicy::default());
    for _ in 0..64 {
        let previous = acquire_fixture(&manager, "first");
        let barrier = std::sync::Barrier::new(2);
        let replacement = std::thread::scope(|scope| {
            let acquisition = scope.spawn(|| {
                barrier.wait();
                acquire_fixture(&manager, "first")
            });
            barrier.wait();
            drop(previous);
            acquisition.join().expect("acquisition")
        });
        reap_at(&manager, Instant::now() + Duration::from_secs(3600));
        let shared = acquire_fixture(&manager, "first");
        assert!(Arc::ptr_eq(&replacement.inner.entry, &shared.inner.entry));
        assert_eq!(manager.snapshot().active_leases, 2);
        drop((replacement, shared));
    }
    manager.close();
}

#[test]
fn invalid_model_info_is_rejected_before_caching_or_leasing() {
    for field in [
        "provider",
        "name",
        "dimension",
        "max_batch_size",
        "max_input_tokens",
        "max_image_bytes",
    ] {
        let creations = Arc::new(AtomicUsize::new(0));
        let observed_creations = Arc::clone(&creations);
        let manager = ModelRuntimeManager::with_factory(move |_, _, _sessions, _llama| {
            let mut model = ConcurrentFixtureModel::new();
            if observed_creations.fetch_add(1, Ordering::AcqRel) == 0 {
                let mut data = serde_json::to_value(&model.info).expect("metadata");
                match field {
                    "provider" => data["model"]["provider"] = serde_json::json!(" "),
                    "name" => data["model"]["name"] = serde_json::json!(""),
                    "dimension" => data["dimension"] = serde_json::json!(0),
                    "max_batch_size" => data["model"]["maxBatchSize"] = serde_json::json!(0),
                    "max_input_tokens" => data["maxInputTokens"] = serde_json::json!(0),
                    "max_image_bytes" => data["maxImageBytes"] = serde_json::json!(0),
                    _ => unreachable!(),
                }
                model.info = serde_json::from_value(data).map_err(|error| {
                    ModelError::internal("Embedding model returned invalid metadata")
                        .with_cause(error)
                })?;
            }
            Ok(Arc::new(model))
        });
        let request = || ModelRuntimeRequest::new("local/fixture", ModelConfig::default(), None);
        let error = manager.acquire(request()).err().expect("invalid metadata");
        assert_eq!(error.code(), crate::EngineError::INTERNAL);
        assert!(error.cause().expect("validation detail").contains(field));
        assert_eq!(manager.snapshot(), ModelRuntimeSnapshot::default());
        let lease = manager
            .acquire(request())
            .expect("retry constructs a valid model");
        assert_eq!(creations.load(Ordering::Acquire), 2);
        assert_eq!(manager.snapshot().active_leases, 1);
        assert_eq!(lease.info().model().reference(), "local/fixture");
    }
}

#[tokio::test]
async fn reuses_one_runtime_and_allows_shared_concurrent_embeddings() {
    let creations = Arc::new(AtomicUsize::new(0));
    let fixture = Arc::new(ConcurrentFixtureModel::new());
    let manager = ModelRuntimeManager::with_factory({
        let creations = Arc::clone(&creations);
        let fixture = Arc::clone(&fixture);
        move |_request, _compute, _sessions, _llama| {
            creations.fetch_add(1, Ordering::AcqRel);
            Ok(Arc::clone(&fixture) as Arc<dyn EmbeddingModel>)
        }
    });

    let first_manager = manager.clone();
    let second_manager = manager.clone();
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(move || {
            first_manager.acquire(ModelRuntimeRequest::new(
                "local/fixture",
                ModelConfig::default(),
                None,
            ))
        });
        let second = scope.spawn(move || {
            second_manager.acquire(ModelRuntimeRequest::new(
                "local/fixture",
                ModelConfig::default(),
                None,
            ))
        });
        (
            first.join().expect("first acquisition should not panic"),
            second.join().expect("second acquisition should not panic"),
        )
    });
    let first = first.expect("first runtime should be acquired");
    let second = second.expect("second runtime should be acquired");

    assert_eq!(creations.load(Ordering::Acquire), 1);
    assert!(Arc::ptr_eq(
        &first.inner.entry.runtime,
        &second.inner.entry.runtime
    ));
    assert_eq!(first.info().model().reference(), "local/fixture");
    assert_eq!(
        manager.snapshot(),
        ModelRuntimeSnapshot {
            cached_runtimes: 1,
            active_leases: 2,
            active_embeddings: 0,
        }
    );

    let first_contents = vec![vec![Content::Text("first".to_owned())]];
    let second_contents = vec![vec![Content::Text("second".to_owned())]];
    let first_embedding = first.embed(
        &first_contents,
        EmbeddingOptions {
            purpose: EmbeddingPurpose::Query,
            ..EmbeddingOptions::default()
        },
        None,
    );
    let second_embedding = second.embed(&second_contents, EmbeddingOptions::default(), None);
    let (first_result, second_result) = tokio::join!(first_embedding, second_embedding);
    assert_eq!(
        first_result
            .expect("first embedding should complete")
            .vectors,
        [[1.0]]
    );
    assert_eq!(
        second_result
            .expect("second embedding should complete")
            .vectors,
        [[1.0]]
    );
    assert_eq!(fixture.maximum_active.load(Ordering::Acquire), 2);
    assert_eq!(manager.snapshot().active_embeddings, 0);

    drop(first);
    assert_eq!(manager.snapshot().active_leases, 1);
    assert_eq!(manager.snapshot().cached_runtimes, 1);

    manager.close();
    assert_eq!(manager.snapshot().active_leases, 1);
    assert_eq!(manager.snapshot().cached_runtimes, 1);
    drop(second);
    assert_eq!(manager.snapshot().active_leases, 0);
    assert_eq!(manager.snapshot().cached_runtimes, 0);
    let error = manager
        .acquire(ModelRuntimeRequest::new(
            "local/fixture",
            ModelConfig::default(),
            None,
        ))
        .err()
        .expect("closed manager should reject acquisition");
    assert_eq!(error.code(), crate::EngineError::RESOURCE_CLOSED);
}

#[tokio::test]
async fn forwards_preparation_progress_to_both_callbacks_with_effective_concurrency() {
    use crate::domain::model::ModelProgress;

    let fixture = Arc::new(ProgressFixtureModel::new());
    let manager =
        ModelRuntimeManager::with_factory(move |_request, _compute, _sessions, _llama| {
            Ok(Arc::clone(&fixture) as Arc<dyn EmbeddingModel>)
        });
    let lease = manager
        .acquire(ModelRuntimeRequest::new(
            "local/fixture",
            ModelConfig::default(),
            Some(1),
        ))
        .expect("fixture runtime should be acquired");
    let model_events = Arc::new(StdMutex::new(Vec::new()));
    let captured_model_events = Arc::clone(&model_events);
    let reported_events = Arc::new(StdMutex::new(Vec::new()));
    let captured_reported_events = Arc::clone(&reported_events);
    lease
        .prepare(
            EmbeddingPrepareOptions {
                on_progress: Some(Arc::new(move |progress| {
                    captured_model_events
                        .lock()
                        .expect("model event lock should not be poisoned")
                        .push(progress);
                })),
                ..EmbeddingPrepareOptions::default()
            },
            Some(ModelProgressReporter::new(move |progress, concurrency| {
                captured_reported_events
                    .lock()
                    .expect("reported event lock should not be poisoned")
                    .push((progress, concurrency));
            })),
        )
        .await
        .expect("fixture preparation should complete");

    let model_events = model_events
        .lock()
        .expect("model event lock should not be poisoned");
    assert_eq!(
        *model_events,
        [
            ModelProgress::Preparing {
                model_ref: "local/fixture".to_owned(),
            },
            ModelProgress::Downloading {
                model_ref: "local/fixture".to_owned(),
                downloaded_bytes: Some(4),
                total_bytes: Some(8),
            },
            ModelProgress::Warning {
                model_ref: "local/fixture".to_owned(),
                message: "fixture warning".to_owned(),
            },
            ModelProgress::Ready {
                model_ref: "local/fixture".to_owned(),
            },
        ]
    );
    let reported_events = reported_events
        .lock()
        .expect("reported event lock should not be poisoned");
    assert_eq!(
        *reported_events,
        model_events
            .iter()
            .cloned()
            .map(|event| (event, 1))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn native_batches_share_admission_across_independent_leases() {
    for (reference, requested, allowed) in [("local/bekko-256-int8", 1, 1)] {
        let fixture = Arc::new(GatedFixtureModel::new());
        let manager = ModelRuntimeManager::with_factory({
            let fixture = Arc::clone(&fixture);
            move |_, _, _sessions, _llama| Ok(Arc::clone(&fixture) as Arc<dyn EmbeddingModel>)
        });
        let request =
            || ModelRuntimeRequest::new(reference, ModelConfig::default(), Some(requested));
        let first = manager.acquire(request()).expect("first operation");
        let second = manager.acquire(request()).expect("second operation");
        assert!(Arc::ptr_eq(&first.inner.entry, &second.inner.entry));
        assert_eq!(first.admission_concurrency(), allowed);
        let inputs = [vec![Content::Text("fixture".into())]];
        let embeddings = async {
            tokio::join!(
                first.embed(&inputs, EmbeddingOptions::default(), None),
                first.embed(&inputs, EmbeddingOptions::default(), None),
                second.embed(&inputs, EmbeddingOptions::default(), None),
                second.embed(&inputs, EmbeddingOptions::default(), None),
            )
        };
        let observe = async {
            while fixture.started.load(Ordering::Acquire) < allowed {
                tokio::task::yield_now().await;
            }
            assert_eq!(fixture.started.load(Ordering::Acquire), allowed);
            assert_eq!(first.inner.operation.permits.available_permits(), 0);
            assert!(Arc::ptr_eq(
                &first.inner.operation.permits,
                &second.inner.operation.permits
            ));
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            assert_eq!(
                second
                    .embed(
                        &inputs,
                        EmbeddingOptions {
                            signal: Some(cancelled),
                            ..EmbeddingOptions::default()
                        },
                        None
                    )
                    .await
                    .expect_err("cancelled waiting batch")
                    .code(),
                crate::EngineError::CANCELLED
            );
            fixture.release.add_permits(4);
        };
        let ((a, b, c, d), ()) = tokio::join!(embeddings, observe);
        for result in [a, b, c, d] {
            result.expect("embedding batch");
        }
        assert_eq!(fixture.maximum_active.load(Ordering::Acquire), allowed);
    }
}

#[test]
fn ort_server_leases_share_one_runtime_across_budgets() {
    let (manager, creations) = fixture_cache(CachePolicy::default());
    manager.set_server_pool_capacity(4).expect("server pool");
    let request =
        |limit| ModelRuntimeRequest::new("local/all-minilm-l6-v2", ModelConfig::default(), limit);
    let index = manager.acquire(request(Some(24))).expect("index");
    let query = manager.acquire(request(None)).expect("query");
    let other = manager
        .acquire(request(Some(4)))
        .expect("different index budget");
    assert!(Arc::ptr_eq(&index.inner.entry, &query.inner.entry));
    assert!(Arc::ptr_eq(&index.inner.entry, &other.inner.entry));
    assert_eq!(index.inner.operation.limit, 24);
    assert_eq!(query.inner.operation.limit, 1);
    assert_eq!(other.inner.operation.limit, 4);
    assert_eq!(creations.load(Ordering::Acquire), 1);
    drop(index);
    drop(query);
    drop(other);
    manager.close();
    assert_eq!(manager.snapshot().cached_runtimes, 0);
}

#[tokio::test]
async fn user_concurrency_limits_tasks_without_splitting_the_shared_runtime() {
    let fixture = Arc::new(GatedFixtureModel::new());
    let manager = ModelRuntimeManager::with_factory({
        let fixture = Arc::clone(&fixture);
        move |_request, _compute, _sessions, _llama| {
            Ok(Arc::clone(&fixture) as Arc<dyn EmbeddingModel>)
        }
    });
    let lease = manager
        .acquire(ModelRuntimeRequest::new(
            "local/fixture",
            ModelConfig::default(),
            Some(2),
        ))
        .expect("fixture runtime should be acquired");
    let inputs = [vec![Content::Text("fixture".to_owned())]];

    let embeddings = async {
        futures_util::future::join_all(
            (0..4).map(|_| lease.embed(&inputs, EmbeddingOptions::default(), None)),
        )
        .await
    };
    let observe_limit = async {
        while fixture.started.load(Ordering::Acquire) < 2 {
            tokio::task::yield_now().await;
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(fixture.started.load(Ordering::Acquire), 2);
        assert_eq!(fixture.maximum_active.load(Ordering::Acquire), 2);
        let first = acquire_fixture(&manager, "local/second");
        let second = acquire_fixture(&manager, "local/third");
        reap_at(&manager, Instant::now() + Duration::from_secs(3600));
        assert_eq!(manager.snapshot().cached_runtimes, 3);
        assert_eq!(manager.snapshot().active_embeddings, 2);
        drop(first);
        assert_eq!(manager.snapshot().cached_runtimes, 2);
        drop(second);
        reap_at(&manager, Instant::now() + Duration::from_secs(3600));
        assert_eq!(manager.snapshot().cached_runtimes, 1);
        fixture.release.add_permits(4);
    };
    let (results, ()) = tokio::join!(embeddings, observe_limit);

    assert!(results.into_iter().all(|result| result.is_ok()));
    assert_eq!(fixture.started.load(Ordering::Acquire), 4);
    assert_eq!(fixture.maximum_active.load(Ordering::Acquire), 2);
    assert_eq!(manager.snapshot().cached_runtimes, 1);
}

#[tokio::test]
async fn cancelled_task_does_not_wait_for_an_operation_permit() {
    let fixture = Arc::new(GatedFixtureModel::new());
    let manager = ModelRuntimeManager::with_factory({
        let fixture = Arc::clone(&fixture);
        move |_request, _compute, _sessions, _llama| {
            Ok(Arc::clone(&fixture) as Arc<dyn EmbeddingModel>)
        }
    });
    let lease = manager
        .acquire(ModelRuntimeRequest::new(
            "local/fixture",
            ModelConfig::default(),
            Some(1),
        ))
        .expect("fixture runtime should be acquired");
    let inputs = [vec![Content::Text("fixture".to_owned())]];
    let signal = CancellationToken::new();

    let first = lease.embed(&inputs, EmbeddingOptions::default(), None);
    let cancelled = async {
        while fixture.started.load(Ordering::Acquire) < 1 {
            tokio::task::yield_now().await;
        }
        signal.cancel();
        let result = lease
            .embed(
                &inputs,
                EmbeddingOptions {
                    signal: Some(signal),
                    ..EmbeddingOptions::default()
                },
                None,
            )
            .await;
        fixture.release.add_permits(1);
        result
    };
    let (first_result, cancelled_result) = tokio::join!(first, cancelled);

    assert!(first_result.is_ok());
    let error = cancelled_result.expect_err("queued embedding should be cancelled");
    assert!(error.to_string().contains("cancelled"));
    assert_eq!(fixture.started.load(Ordering::Acquire), 1);
}

#[tokio::test]
async fn dropping_an_embedding_future_releases_activity_but_keeps_its_model_lease() {
    let fixture = Arc::new(GatedFixtureModel::new());
    let manager = ModelRuntimeManager::with_factory(move |_, _, _sessions, _llama| {
        Ok(Arc::clone(&fixture) as Arc<dyn EmbeddingModel>)
    });
    let lease = acquire_fixture(&manager, "first");
    let inputs = [vec![Content::Text("fixture".into())]];
    let mut embedding = Box::pin(lease.embed(&inputs, EmbeddingOptions::default(), None));
    tokio::select! {
        biased;
        _ = &mut embedding => panic!("embedding is gated"),
        () = std::future::ready(()) => {},
    }
    let pressure = (
        acquire_fixture(&manager, "second"),
        acquire_fixture(&manager, "third"),
    );
    assert_eq!(manager.snapshot().active_embeddings, 1);
    drop(embedding);
    assert_eq!(manager.snapshot().active_embeddings, 0);
    reap_at(&manager, Instant::now() + Duration::from_secs(3600));
    assert_eq!(manager.snapshot().cached_runtimes, 3);
    drop(lease);
    assert_eq!(manager.snapshot().cached_runtimes, 2);
    drop(pressure);
    manager.close();
}

#[test]
fn concurrency_policy_prefers_user_and_preserves_catalog_backend_defaults() {
    let manager = ModelRuntimeManager::new();
    for (reference, initial, maximum) in [
        ("local/potion-code-16m-v2", 2, 2),
        ("local/embeddinggemma-300m", 1, 1),
        ("qwen/text-embedding-v4", 8, 12),
        ("qwen/qwen3-vl-embedding", 4, 8),
    ] {
        let config = ModelConfig {
            api_key: Some("fixture".into()),
            ..ModelConfig::default()
        };
        let lease = manager
            .acquire(ModelRuntimeRequest::new(reference, config.clone(), None))
            .expect("catalog model should be created without loading resources");
        assert_eq!(lease.inner.operation.limit, initial, "{reference}");
        assert_eq!(lease.concurrency_defaults().maximum, maximum, "{reference}");
        let explicit = manager
            .acquire(ModelRuntimeRequest::new(reference, config, Some(24)))
            .expect("explicit concurrency");
        assert_eq!(explicit.inner.operation.limit, 24, "{reference}");
        assert_eq!(
            Arc::ptr_eq(&lease.inner.entry, &explicit.inner.entry),
            reference != "local/embeddinggemma-300m"
        );
    }
}

#[test]
fn transformer_direct_pool_size_follows_requested_concurrency() {
    let manager = ModelRuntimeManager::new();
    for requested in [1, 2, 4, 8] {
        let lease = manager
            .acquire(ModelRuntimeRequest::new(
                "local/all-minilm-l6-v2",
                ModelConfig {
                    device: Some(Device::Cpu),
                    ..Default::default()
                },
                Some(requested),
            ))
            .expect("model does not load assets");
        assert_eq!(
            lease.execution_concurrency(),
            super::super::ort_config::session_count(requested)
        );
        assert_eq!(
            lease.concurrency_defaults().maximum,
            super::super::ort_config::session_count(requested)
        );
    }
}

#[test]
fn llama_direct_context_capacity_follows_c_with_one_batch_on_every_device() {
    let manager = ModelRuntimeManager::new();
    for device in [Device::Cpu, Device::Metal, Device::Cuda] {
        for requested in [1, 2, 4, 8, 24] {
            let lease = manager
                .acquire(ModelRuntimeRequest::new(
                    "local/embeddinggemma-300m",
                    ModelConfig {
                        device: Some(device),
                        ..Default::default()
                    },
                    Some(requested),
                ))
                .expect("metadata only");
            assert_eq!(lease.execution_concurrency(), requested);
            assert_eq!(lease.concurrency_defaults().maximum, requested);
            assert_eq!(lease.admission_concurrency(), 1);
            assert_eq!(lease.index_batch_concurrency(Some(requested)), Some(1));
        }
    }
}

#[test]
fn llama_server_caps_requests_reuses_runtimes_and_shares_capacity_across_models() {
    let recorded = Arc::new(StdMutex::new(Vec::new()));
    let mut manager = ModelRuntimeManager::with_factory({
        let recorded = Arc::clone(&recorded);
        move |request, compute, sessions, llama| {
            let resources = Arc::clone(llama.as_ref().expect("llama resource configuration"));
            recorded.lock().expect("recorded resources").push(resources);
            create_embedding_model(
                &request.reference,
                Some(request.options),
                request.cache_dir,
                compute,
                sessions,
                llama,
            )
        }
    });
    Arc::get_mut(&mut manager.inner)
        .expect("unshared manager")
        .llama_settings = LlamaSettings {
        server_contexts: 4,
        threads: None,
        hardware_threads: 16,
    };
    manager.enable_server_mode().expect("server startup");
    let mut retained = Vec::new();
    for device in [Device::Cpu, Device::Metal, Device::Cuda] {
        for reference in ["local/embeddinggemma-300m", "local/qwen3-embedding-0.6b"] {
            let request = |c| {
                ModelRuntimeRequest::new(
                    reference,
                    ModelConfig {
                        device: Some(device),
                        ..Default::default()
                    },
                    c,
                )
            };
            let first = manager.acquire(request(None)).expect("default request");
            for requested in [1, 2, 4, 8, usize::MAX] {
                let next = manager.acquire(request(Some(requested))).expect("request");
                assert!(Arc::ptr_eq(&first.inner.entry, &next.inner.entry));
                assert_eq!(next.execution_concurrency(), requested.min(4));
                assert_eq!(next.admission_concurrency(), 1);
                assert_eq!(next.index_batch_concurrency(Some(requested)), Some(1));
                assert_eq!(next.concurrency_defaults().maximum, 4);
            }
            retained.push(first);
        }
    }
    let resources = recorded.lock().expect("recorded resources");
    assert_eq!(resources.len(), 6);
    for other in resources.iter() {
        assert!(Arc::ptr_eq(&resources[0], other));
        assert_eq!(other.contexts, 4);
        assert_eq!(other.cpu_threads, 2);
    }
}

#[tokio::test]
async fn llama_single_batch_admission_is_per_operation_and_recovers_after_cancellation() {
    for server in [false, true] {
        let mut manager = ModelRuntimeManager::new();
        if server {
            Arc::get_mut(&mut manager.inner)
                .expect("unshared manager")
                .llama_settings
                .server_contexts = 4;
            manager.enable_server_mode().expect("server startup");
        }
        let request = || {
            ModelRuntimeRequest::new(
                "local/embeddinggemma-300m",
                ModelConfig {
                    device: Some(Device::Cpu),
                    ..Default::default()
                },
                Some(8),
            )
        };
        let first = manager.acquire(request()).expect("first operation");
        let second = manager.acquire(request()).expect("second operation");
        assert!(Arc::ptr_eq(&first.inner.entry, &second.inner.entry));
        assert!(!Arc::ptr_eq(
            &first.inner.operation.permits,
            &second.inner.operation.permits
        ));
        assert_eq!(first.execution_concurrency(), if server { 4 } else { 8 });
        assert_eq!(first.admission_concurrency(), 1);
        let first_batch = first
            .inner
            .acquire_operation_permit(None)
            .await
            .expect("first batch");
        let signal = CancellationToken::new();
        let mut queued = Box::pin(first.inner.acquire_operation_permit(Some(&signal)));
        assert!(futures_util::poll!(&mut queued).is_pending());

        let mut independent = Box::pin(second.inner.acquire_operation_permit(None));
        let std::task::Poll::Ready(Ok(second_batch)) = futures_util::poll!(&mut independent) else {
            panic!("another operation must not wait for the first operation's batch");
        };
        assert_eq!(first.inner.operation.permits.available_permits(), 0);
        assert_eq!(second.inner.operation.permits.available_permits(), 0);
        signal.cancel();
        assert_eq!(
            queued.await.expect_err("cancel queued batch").code(),
            crate::EngineError::CANCELLED
        );
        assert_eq!(first.inner.operation.permits.available_permits(), 0);
        drop(first_batch);
        let recovered = first
            .inner
            .acquire_operation_permit(None)
            .await
            .expect("admission recovers after cancellation");
        assert_eq!(first.inner.operation.permits.available_permits(), 0);
        drop(recovered);
        drop(second_batch);
        assert_eq!(first.inner.operation.permits.available_permits(), 1);
        assert_eq!(second.inner.operation.permits.available_permits(), 1);
    }
}

#[test]
fn transformer_server_pool_caps_requests_and_is_reused_without_loading_assets() {
    let manager = ModelRuntimeManager::new();
    manager
        .set_server_pool_capacity(4)
        .expect("server capacity");
    let config = ModelConfig {
        device: Some(Device::Cpu),
        ..Default::default()
    };
    let first = manager
        .acquire(ModelRuntimeRequest::new(
            "local/all-minilm-l6-v2",
            config.clone(),
            None,
        ))
        .expect("acquire configured pool");
    let capacity = super::super::ort_config::session_count(4);
    assert_eq!(first.execution_concurrency(), capacity);
    for (requested, expected) in [(1, 1), (2, 2), (8, 4), (usize::MAX, 4)] {
        let lease = manager
            .acquire(ModelRuntimeRequest::new(
                "local/all-minilm-l6-v2",
                config.clone(),
                Some(requested),
            ))
            .expect("acquire configured pool");
        assert!(Arc::ptr_eq(&first.inner.entry, &lease.inner.entry));
        assert_eq!(lease.execution_concurrency(), expected.min(capacity));
        assert_eq!(lease.concurrency_defaults().maximum, capacity);
    }
    manager.set_server_pool_capacity(4).expect("idempotent");
    if capacity > 1 {
        assert!(manager.set_server_pool_capacity(1).is_err());
    }
    assert_eq!(manager.snapshot().cached_runtimes, 1);
}

#[test]
fn rejects_zero_user_concurrency_before_constructing_a_runtime() {
    let creations = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&creations);
    let manager =
        ModelRuntimeManager::with_factory(move |_request, _compute, _sessions, _llama| {
            captured.fetch_add(1, Ordering::AcqRel);
            Ok(Arc::new(ProgressFixtureModel::new()) as Arc<dyn EmbeddingModel>)
        });

    for reference in ["local/fixture", "local/all-minilm-l6-v2"] {
        let error = manager
            .acquire(ModelRuntimeRequest::new(
                reference,
                ModelConfig::default(),
                Some(0),
            ))
            .err()
            .expect("zero concurrency should be rejected");
        assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
        assert_eq!(creations.load(Ordering::Acquire), 0);
    }
}

#[tokio::test]
async fn large_remote_overrides_do_not_overflow_runtime_admission() {
    let manager = ModelRuntimeManager::with_factory(|_request, _compute, _sessions, _llama| {
        Ok(Arc::new(ProgressFixtureModel::new()) as Arc<dyn EmbeddingModel>)
    });
    let lease = manager
        .acquire(ModelRuntimeRequest::new(
            "qwen/text-embedding-v4",
            ModelConfig::default(),
            Some(usize::MAX),
        ))
        .expect("positive remote limit");
    lease
        .embed(
            &[vec![Content::Text("fixture".into())]],
            EmbeddingOptions::default(),
            None,
        )
        .await
        .expect("admitted request");
    assert_eq!(lease.inner.operation.limit, usize::MAX);
    assert_eq!(lease.admission_concurrency(), Semaphore::MAX_PERMITS);
    assert_eq!(manager.snapshot().active_embeddings, 0);
    drop(lease);
    manager.close();
}

#[test]
fn runtime_key_separates_resource_affecting_options_without_storing_api_keys() {
    let key = |secret: &str| {
        let config = ModelConfig {
            api_key: Some(secret.to_owned()),
            endpoint: Some("https://example.test/a".to_owned()),
            http: None,
            device: Some(Device::Cpu),
            headers: crate::domain::model::HttpHeaders::default(),
        };
        ModelRuntimeKey::for_embedding(&ModelRuntimeRequest::new("local/fixture", config, None))
    };
    let base = key("secret-a");
    let same = key("secret-a");
    let different = key("secret-b");

    assert!(base == same);
    assert!(base != different);
    assert_eq!(base.api_key_fingerprint, same.api_key_fingerprint);
    assert_ne!(base.api_key_fingerprint, different.api_key_fingerprint);
}

#[test]
fn runtime_key_separates_http_headers() {
    let key = |headers: &[(&str, &str)]| {
        let mut config = ModelConfig::default();
        for (name, value) in headers {
            assert!(config.headers.insert(name, value));
        }
        ModelRuntimeKey::for_embedding(&ModelRuntimeRequest::new("http/fixture", config, None))
    };
    let base = key(&[("X-Route", "route-a"), ("X-Tenant", "team-a")]);

    assert!(base == key(&[("X-Tenant", "team-a"), ("X-Route", "route-a")]));
    assert!(base != key(&[("X-Route", "route-b"), ("X-Tenant", "team-a")]));
}

#[test]
fn local_embedding_runtimes_are_shared_only_for_the_same_cache_dir() {
    let (manager, creations) = fixture_cache(CachePolicy::default());
    let request = |cache_dir: &str| {
        ModelRuntimeRequest::new("local/fixture", ModelConfig::default(), None)
            .with_cache_dir(Some(PathBuf::from(cache_dir)))
    };
    let first = manager.acquire(request("cache-a")).expect("first runtime");
    let same = manager.acquire(request("cache-a")).expect("same cache");
    let different = manager
        .acquire(request("cache-b"))
        .expect("different cache");

    assert!(first.matches_query_request(&request("cache-a")));
    assert!(!first.matches_query_request(&request("cache-b")));
    assert!(Arc::ptr_eq(&first.inner.entry, &same.inner.entry));
    assert!(!Arc::ptr_eq(&first.inner.entry, &different.inner.entry));
    assert_eq!(creations.load(Ordering::Acquire), 2);
}

#[test]
fn remote_client_reuse_ignores_local_artifact_paths_but_respects_credentials_and_endpoints() {
    let (manager, creations) = fixture_cache(CachePolicy::default());
    let acquire = |cache_dir: &str, endpoint: &str, key: &str| {
        let config = ModelConfig {
            endpoint: Some(endpoint.into()),
            api_key: Some(key.into()),
            ..Default::default()
        };
        manager
            .acquire(
                ModelRuntimeRequest::new("qwen/text-embedding-v4", config, None)
                    .with_cache_dir(Some(cache_dir.into())),
            )
            .expect("remote client")
    };
    let endpoint = "https://example.test/v1/embeddings";
    let first = acquire("cache-a", endpoint, "key-a");
    let same = acquire("cache-b", endpoint, "key-a");
    assert!(Arc::ptr_eq(&first.inner.entry, &same.inner.entry));
    let changed_key = acquire("cache-b", endpoint, "key-b");
    let changed_url = acquire("cache-a", "https://other.test/v1/embeddings", "key-a");
    assert!(!Arc::ptr_eq(&first.inner.entry, &changed_key.inner.entry));
    assert!(!Arc::ptr_eq(&first.inner.entry, &changed_url.inner.entry));
    assert_eq!(creations.load(Ordering::Acquire), 3);
}

#[test]
fn http_runtime_cache_tracks_the_entire_descriptor() {
    let manager = ModelRuntimeManager::new();
    let original: ModelConfig = serde_json::from_value(serde_json::json!({
        "endpoint": "https://example.test/v1/embeddings",
        "http": {"model": "served-model", "dimension": 3, "maxInputTokens": 128, "auth": "none"}
    }))
    .expect("valid test fixture");
    let acquire = |options: ModelConfig| {
        manager
            .acquire(ModelRuntimeRequest::new("http/cache", options, None))
            .expect("valid test fixture")
    };
    let first = acquire(original.clone());
    let same = acquire(original.clone());
    assert!(Arc::ptr_eq(&first.inner.entry, &same.inner.entry));
    for (field, value) in [
        ("model", serde_json::json!("different-model")),
        ("dimension", serde_json::json!(4)),
        ("metric", serde_json::json!("dot_product")),
        ("maxInputTokens", serde_json::json!(256)),
        ("maxBatchSize", serde_json::json!(2)),
        ("timeoutMs", serde_json::json!(1000)),
        ("queryPrefix", serde_json::json!("query: ")),
        ("documentPrefix", serde_json::json!("document: ")),
        ("sendDimensions", serde_json::json!(true)),
        ("sendEncodingFormat", serde_json::json!(true)),
        ("singleInput", serde_json::json!(true)),
    ] {
        let mut changed = serde_json::to_value(&original).expect("valid test fixture");
        changed["http"][field] = value;
        let changed = acquire(serde_json::from_value(changed).expect("valid test fixture"));
        assert!(
            !Arc::ptr_eq(&first.inner.entry, &changed.inner.entry),
            "{field}"
        );
    }
    let mut bearer: ModelConfig = serde_json::from_value(serde_json::json!({
        "endpoint": "https://example.test/v1/embeddings",
        "apiKey": "secret-a",
        "http": {"model": "served-model", "dimension": 3, "maxInputTokens": 128, "auth": "bearer"}
    }))
    .expect("valid test fixture");
    let bearer_a = acquire(bearer.clone());
    let bearer_a_reused = acquire(bearer.clone());
    assert!(Arc::ptr_eq(
        &bearer_a.inner.entry,
        &bearer_a_reused.inner.entry
    ));
    bearer.api_key = Some("secret-b".to_owned());
    let bearer_b = acquire(bearer);
    assert!(!Arc::ptr_eq(&bearer_a.inner.entry, &bearer_b.inner.entry));
    manager.close();
}
