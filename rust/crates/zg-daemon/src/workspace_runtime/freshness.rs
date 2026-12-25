//! Reconciliation proofs belong to the revision and recovery epoch a job observed.

use std::{collections::HashMap, path::Path, sync::Arc, sync::atomic::Ordering};

use futures::FutureExt;
use uuid::Uuid;
use zg_engine::api::context::result::ContextWorkspaceIndex;

use super::{
    ContextResult, IndexOptions, RuntimeActivity, ScanRules, WatcherHandle, WorkspaceRuntime,
    WorkspaceWatch, lock,
};
use crate::job_scheduler::{
    IndexJobCompletion, IndexJobScheduler, JobReason, JobState, SchedulerError,
    SubmitIndexJobResult, has_selection_update,
};

/// The native watcher filters paths using both scan rules and image coverage.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct WatchSelection {
    pub(super) scan: Arc<ScanRules>,
    pub(super) images_enabled: bool,
}

impl WatchSelection {
    pub(super) fn from_read(index: &ContextWorkspaceIndex) -> Option<Self> {
        Some(Self {
            scan: index.scan.clone()?,
            images_enabled: index.images_enabled,
        })
    }

    fn matches(&self, watch: &WorkspaceWatch) -> bool {
        self.images_enabled == watch.images_enabled && *self.scan == watch.scan
    }
}

pub(super) struct Freshness {
    pub(super) watch: Option<WorkspaceWatch>,
    // Registration consumes earlier observations and checks new ones at installation.
    pub(super) pending_scan: Option<WatchSelection>,
    pub(super) background_scan_repair: bool,
    required_epoch: u64,
    reconciled_epoch: u64,
    jobs: HashMap<Uuid, Proof>,
    // Recovery epochs request checks; only observed file changes belong in this evidence.
    change_version: u64,
    unsubmitted_change: Option<u64>,
    unreconciled_change: Option<u64>,
}

struct Proof {
    revision: u64,
    status_epoch: u64,
    full_epoch: Option<u64>,
    full: bool,
    has_changes: bool,
}

/// A read remembers evidence even if an update finishes before the response is formatted.
#[derive(Clone, Copy, Default)]
pub(super) struct SearchFreshness<'a> {
    change_version: u64,
    pending_changes: bool,
    reconciliation: Option<(&'a WorkspaceRuntime, u64)>,
}

impl<'a> SearchFreshness<'a> {
    pub(super) fn after_read(activity: Option<&'a RuntimeActivity>, reply: &ContextResult) -> Self {
        let Some(runtime) = activity else {
            return Self::default();
        };
        let state = lock(&runtime.freshness);
        let mut after = runtime.search_freshness_snapshot(&state);
        if !reply
            .workspace_index
            .as_ref()
            .and_then(WatchSelection::from_read)
            .zip(state.watch.as_ref())
            .is_some_and(|(selection, watch)| {
                watch.session.registration_intact() && selection.matches(watch)
            })
        {
            after.reconciliation = None;
        }
        after
    }

    pub(super) fn capture(activity: Option<&'a RuntimeActivity>) -> Self {
        activity
            .map(|runtime| runtime.search_freshness())
            .unwrap_or_default()
    }

    pub(super) fn watcher_reconciled_since(self, before: Self, root: &Path) -> bool {
        match (before.reconciliation, self.reconciliation) {
            (Some((previous, start_epoch)), Some((current, end_epoch))) => {
                std::ptr::eq(previous, current)
                    && current.canonical_root == root
                    && start_epoch == end_epoch
            }
            _ => false,
        }
    }

    pub(super) fn changed_since(self, before: Self) -> bool {
        before.pending_changes
            || self.pending_changes
            || self.change_version != before.change_version
    }
}

impl Freshness {
    fn observe_change(&mut self, revision: u64) {
        self.change_version += 1;
        self.unsubmitted_change = self.unsubmitted_change.max(Some(revision));
    }

    fn lose_proof(&mut self, proof: &Proof) {
        self.required_epoch += 1;
        if proof.has_changes {
            // Retain one bounded watermark for failed or lost change batches.
            self.unreconciled_change = self.unreconciled_change.max(Some(proof.revision));
        }
    }
}

impl Default for Freshness {
    fn default() -> Self {
        Self {
            watch: None,
            pending_scan: None,
            background_scan_repair: false,
            required_epoch: 1,
            reconciled_epoch: 0,
            jobs: HashMap::new(),
            change_version: 0,
            unsubmitted_change: None,
            unreconciled_change: None,
        }
    }
}

impl WorkspaceRuntime {
    pub(super) fn begin_watch_registration(
        &self,
        current: Option<&WatcherHandle>,
        configured_job: Option<Uuid>,
    ) -> bool {
        let mut state = lock(&self.freshness);
        if let Some(handle) = current
            && !handle.task.is_finished()
            && state.watch.is_some()
            && state.pending_scan.is_none()
            && (configured_job.is_none() || handle.configured_job == configured_job)
        {
            return false;
        }
        // Registration rereads the manifest. Only observations from this point
        // forward can race that read, even when they repeat the same rules.
        state.pending_scan = None;
        // The old session still delivers events, but cannot prove freshness.
        state.watch = None;
        state.required_epoch += 1;
        self.invalidate_status();
        true
    }

    pub(super) fn install_watch(&self, watch: WorkspaceWatch, previous: Option<&WatcherHandle>) {
        let mut state = lock(&self.freshness);
        if let Some(previous) = previous {
            previous.cancellation.cancel();
        }
        // A later refresh can observe another direct write while registration is in flight.
        if state
            .pending_scan
            .as_ref()
            .is_some_and(|pending| pending.matches(&watch))
        {
            state.pending_scan = None;
        }
        state.watch = Some(watch);
        self.watcher_active.store(true, Ordering::Release);
    }

    pub(super) fn watcher_stopped(&self, state: &mut Freshness) {
        state.watch = None;
        self.watcher_active.store(false, Ordering::Release);
        state.required_epoch += 1;
        self.invalidate_status();
    }

    pub(super) fn observe_scan_for_refresh(&self, selection: WatchSelection) {
        let mut state = lock(&self.freshness);
        // Once a gap has been observed, even a switch back needs reconciliation.
        if state.pending_scan.is_some()
            || !state.watch.as_ref().is_some_and(|watch| {
                watch.session.registration_intact() && selection.matches(watch)
            })
        {
            state.pending_scan = Some(selection);
        }
    }

    pub(super) fn observe_file_changes(&self, revision: u64) {
        lock(&self.freshness).observe_change(revision);
    }

    pub(super) fn search_freshness(&self) -> SearchFreshness<'_> {
        self.search_freshness_snapshot(&lock(&self.freshness))
    }

    fn search_freshness_snapshot(&self, state: &Freshness) -> SearchFreshness<'_> {
        SearchFreshness {
            change_version: state.change_version,
            pending_changes: state.unsubmitted_change.is_some()
                || state.unreconciled_change.is_some()
                || state.jobs.values().any(|proof| proof.has_changes),
            reconciliation: self.reconciled_epoch(state).map(|epoch| (self, epoch)),
        }
    }

    pub(super) fn record_status(
        &self,
        epoch: u64,
        info: &super::InfoResult,
        job: Option<(Uuid, JobState)>,
    ) -> bool {
        let mut state = lock(&self.freshness);
        if !lock(&self.index_status).record(epoch, info, job) {
            return false;
        }
        if info.status.as_ref().is_some_and(|stats| {
            stats.files_added > 0 || stats.files_modified > 0 || stats.files_deleted > 0
        }) {
            // A disk inspection can discover changes that the watcher missed.
            let revision = self.dirty_revision.fetch_add(1, Ordering::AcqRel) + 1;
            state.change_version += 1;
            state.unreconciled_change = state.unreconciled_change.max(Some(revision));
        }
        if matches!(
            info.index_status(),
            zg_engine::api::info::result::IndexStatus::Stale
                | zg_engine::api::info::result::IndexStatus::Failed
        ) {
            // Unfinished files still need repair even without evidence that their source changed.
            state.required_epoch += 1;
        }
        true
    }

    pub(super) fn require_reconciliation(&self) {
        lock(&self.freshness).required_epoch += 1;
        self.invalidate_status();
    }

    pub(super) fn is_reconciled(&self) -> bool {
        self.reconciled_epoch(&lock(&self.freshness)).is_some()
    }

    fn reconciled_epoch(&self, state: &Freshness) -> Option<u64> {
        (state.watch.is_some()
            && state.pending_scan.is_none()
            && state.jobs.is_empty()
            && state.reconciled_epoch == state.required_epoch
            && self.indexed_revision.load(Ordering::Acquire)
                == self.dirty_revision.load(Ordering::Acquire))
        .then_some(state.reconciled_epoch)
    }

    #[cfg(test)]
    pub(super) fn pending_proofs(&self) -> usize {
        lock(&self.freshness).jobs.len()
    }

    #[cfg(test)]
    pub(super) fn required_epoch(&self) -> u64 {
        lock(&self.freshness).required_epoch
    }

    pub(super) fn submit_tracked(
        &self,
        scheduler: &IndexJobScheduler,
        options: IndexOptions,
        reason: JobReason,
    ) -> Result<SubmitIndexJobResult, SchedulerError> {
        let mut state = lock(&self.freshness);
        let full = options.changes.is_empty()
            || options.changes.contains(&super::IndexChange::Rescan)
            || has_selection_update(&options);
        let revision = self.dirty_revision.load(Ordering::Acquire);
        let full_epoch = (reason == JobReason::Watch && full).then_some(state.required_epoch);
        let submitted = match scheduler.submit(self.canonical_root.clone(), options, reason) {
            Ok(submitted) => submitted,
            Err(SchedulerError::Cancelled) => return Err(SchedulerError::Cancelled),
            Err(error) => {
                // A later narrow batch cannot repair changes rejected by the queue.
                state.required_epoch += 1;
                if state.unsubmitted_change == Some(revision) {
                    state.unsubmitted_change = None;
                    state.unreconciled_change = state.unreconciled_change.max(Some(revision));
                }
                return Err(error);
            }
        };
        if reason == JobReason::Manual {
            state.required_epoch += 1;
            self.invalidate_status();
        }
        if !submitted.reused || submitted.job.state == JobState::Queued {
            let status_epoch = {
                let mut cache = lock(&self.index_status);
                let epoch = cache.invalidate();
                if reason == JobReason::Manual {
                    cache.last_manual_job = Some(submitted.job.id);
                }
                if reason == JobReason::Manual || !full {
                    // These jobs did not inspect the current workspace for a completion baseline.
                    cache.completion_baseline = None;
                }
                epoch
            };
            let known_change =
                reason == JobReason::Watch && state.unsubmitted_change == Some(revision);
            if known_change {
                state.unsubmitted_change = None;
            }
            let proof = state.jobs.entry(submitted.job.id).or_insert(Proof {
                revision,
                status_epoch,
                full_epoch,
                full,
                has_changes: known_change,
            });
            proof.revision = proof.revision.max(revision);
            proof.status_epoch = proof.status_epoch.max(status_epoch);
            proof.full_epoch = proof.full_epoch.max(full_epoch);
            proof.full |= full;
            proof.has_changes |= known_change;
        }
        Ok(submitted)
    }

    pub(super) fn complete_job(&self, completed: &IndexJobCompletion) {
        let job = &completed.job;
        let mut state = lock(&self.freshness);
        let Some(mut proof) = state.jobs.remove(&job.id) else {
            return;
        };
        if completed.result.as_ref().is_some_and(|result| {
            result.files_added > 0 || result.files_modified > 0 || result.files_deleted > 0
        }) {
            // Indexing may find drift without any exact watcher notification.
            state.change_version += 1;
            proof.has_changes = true;
        }
        let succeeded = job.state == JobState::Succeeded
            && completed
                .result
                .as_ref()
                .is_some_and(|result| result.files_failed == 0);
        if succeeded {
            if proof.full {
                state.unreconciled_change = state
                    .unreconciled_change
                    .filter(|revision| *revision > proof.revision);
                state.unsubmitted_change = state
                    .unsubmitted_change
                    .filter(|revision| *revision > proof.revision);
            }
            self.indexed_revision
                .fetch_max(proof.revision, Ordering::AcqRel);
            if let Some(epoch) = proof.full_epoch {
                state.reconciled_epoch = state.reconciled_epoch.max(epoch);
            }
        } else {
            state.lose_proof(&proof);
        }
        let mut cache = lock(&self.index_status);
        if completed
            .result
            .as_ref()
            .is_some_and(|result| result.files_failed > 0)
        {
            cache.needs_repair = true;
        } else if succeeded && proof.full && cache.epoch == proof.status_epoch {
            // A later inspection or mutation must not be cleared by an older job.
            cache.needs_repair = false;
        }
        cache.invalidate();
        cache.completion_baseline = None;
    }

    pub(super) fn forget_job_proof(&self, id: Uuid) {
        let mut state = lock(&self.freshness);
        if let Some(proof) = state.jobs.remove(&id) {
            state.lose_proof(&proof);
        }
    }

    pub(super) fn settle_completed_jobs(&self, scheduler: &IndexJobScheduler) -> bool {
        let jobs = lock(&self.freshness)
            .jobs
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for id in jobs {
            if let Some(result) = scheduler.wait(id).now_or_never() {
                match result {
                    Ok(completed) => self.complete_job(&completed),
                    Err(_) => {
                        self.forget_job_proof(id);
                    }
                }
            }
        }
        lock(&self.freshness).jobs.is_empty()
    }

    pub(super) async fn settle_jobs(
        &self,
        scheduler: &IndexJobScheduler,
        reporter: Option<zg_engine::api::index::progress::IndexProgressReporter>,
    ) {
        loop {
            let jobs = lock(&self.freshness)
                .jobs
                .keys()
                .copied()
                .collect::<Vec<_>>();
            if jobs.is_empty() {
                return;
            }
            for id in jobs {
                match scheduler.wait_with_progress(id, reporter.clone()).await {
                    Ok(completed) => self.complete_job(&completed),
                    Err(_) => {
                        self.forget_job_proof(id);
                    }
                }
            }
        }
    }
}
