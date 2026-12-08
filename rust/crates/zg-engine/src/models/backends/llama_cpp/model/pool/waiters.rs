//! Reserve capacity for selected waiters before waking them. A newly arriving
//! request cannot steal that reservation, even if its task is polled first.
use std::sync::atomic::AtomicBool;

use tokio::sync::Notify;

use super::{
    Arc, CancellationToken, EmbeddingPurpose, LlamaContextPoolState, LlamaContextWorker,
    LlamaOperationLease, LlamaWorkerLease, ModelError, Ordering, lock_llama_mutex,
};

#[derive(Default)]
struct Readiness {
    granted: AtomicBool,
    changed: Notify,
}

pub(super) struct WaitingOperation {
    operation: usize,
    readiness: Arc<Readiness>,
    signal: Option<CancellationToken>,
}

pub(super) struct PendingWorker {
    operation: Arc<LlamaOperationLease>,
    readiness: Arc<Readiness>,
    transferred: bool,
}

impl PendingWorker {
    pub(super) fn new(
        operation: Arc<LlamaOperationLease>,
        purpose: EmbeddingPurpose,
        signal: Option<&CancellationToken>,
    ) -> Self {
        let readiness = Arc::new(Readiness::default());
        {
            let mut state = lock_llama_mutex(&operation.state);
            state.pending.push(
                purpose,
                WaitingOperation {
                    operation: operation.id,
                    readiness: Arc::clone(&readiness),
                    signal: signal.cloned(),
                },
            );
            dispatch_waiters(&mut state);
        }
        Self {
            operation,
            readiness,
            transferred: false,
        }
    }

    pub(super) async fn wait(&self) {
        while !self.readiness.granted.load(Ordering::Acquire) {
            self.readiness.changed.notified().await;
        }
    }

    pub(super) fn try_lease(
        &mut self,
        create_worker: impl FnOnce() -> Result<Arc<LlamaContextWorker>, ModelError>,
    ) -> Result<Option<LlamaWorkerLease>, ModelError> {
        if !self.readiness.granted.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut state = lock_llama_mutex(&self.operation.state);
        let worker = state
            .workers
            .iter()
            .find(|worker| {
                !worker.busy.load(Ordering::Acquire) && !worker.failed.load(Ordering::Acquire)
            })
            .cloned();
        let worker = if let Some(worker) = worker {
            worker
        } else {
            let worker = create_worker()?;
            state.workers.push(Arc::clone(&worker));
            worker
        };
        worker.busy.store(true, Ordering::Release);
        self.transferred = true;
        tracing::debug!(
            pooled_workers = state.workers.len(),
            active_context_jobs = state.admission.in_flight,
            shared_context_limit = state.admission.limit(),
            "llama.cpp context acquired"
        );
        Ok(Some(LlamaWorkerLease {
            operation: Arc::clone(&self.operation),
            worker,
        }))
    }
}

impl Drop for PendingWorker {
    fn drop(&mut self) {
        if self.transferred {
            return;
        }
        let mut state = lock_llama_mutex(&self.operation.state);
        if self.readiness.granted.load(Ordering::Acquire) {
            state.admission.release(self.operation.id);
        } else {
            state
                .pending
                .remove_if(|pending| Arc::ptr_eq(&pending.readiness, &self.readiness));
        }
        dispatch_waiters(&mut state);
    }
}

pub(super) fn dispatch_waiters(state: &mut LlamaContextPoolState) {
    if state.admission.in_flight >= state.admission.limit() {
        return;
    }
    state.pending.remove_if(|pending| {
        pending
            .signal
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    });
    let LlamaContextPoolState {
        admission, pending, ..
    } = state;
    while admission.in_flight < admission.limit()
        && let Some(waiter) = pending.pop_eligible(|waiter| admission.try_acquire(waiter.operation))
    {
        waiter.readiness.granted.store(true, Ordering::Release);
        waiter.readiness.changed.notify_one();
    }
}
