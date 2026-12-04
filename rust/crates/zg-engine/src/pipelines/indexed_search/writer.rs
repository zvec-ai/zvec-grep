//! Queries may lease an active incremental writer until it retires for publication.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::sync::Notify;

use crate::{
    EngineResult,
    domain::Workspace,
    models::ModelRuntimeLease,
    storage::IndexStore,
    workspace::lock::{LockGuard, can_retain_writer},
};

mod cache;
type Entries = Arc<Mutex<HashMap<PathBuf, Weak<WriterSession>>>>;

#[derive(Clone, Default)]
pub(crate) struct WriterContexts {
    entries: Entries,
    cache: Arc<Mutex<Option<cache::WriterCache>>>,
}

pub(crate) struct WriterSession {
    // Borrowers retain all resources, including the home lock, if indexing is aborted.
    pub(crate) storage: Arc<IndexStore>,
    pub(crate) models: Vec<ModelRuntimeLease>,
    pub(crate) workspace: Arc<Workspace>,
    active: AtomicUsize,
    drained: Notify,
    idle: AtomicBool,
    pub(crate) home_lock: Arc<LockGuard>,
}

pub(crate) struct WriterRegistration {
    contexts: WriterContexts,
    pub(crate) session: Arc<WriterSession>,
}

pub(crate) struct WriterLease {
    pub(crate) session: Arc<WriterSession>,
}

impl WriterSession {
    #[cfg(test)]
    pub(crate) fn new(
        storage: IndexStore,
        models: Vec<ModelRuntimeLease>,
        workspace: Workspace,
        home_lock: Arc<LockGuard>,
    ) -> Self {
        Self::with_storage(Arc::new(storage), models, workspace, home_lock)
    }

    pub(crate) fn with_storage(
        storage: Arc<IndexStore>,
        models: Vec<ModelRuntimeLease>,
        workspace: Workspace,
        home_lock: Arc<LockGuard>,
    ) -> Self {
        Self {
            storage,
            models,
            workspace: Arc::new(workspace),
            active: AtomicUsize::new(0),
            drained: Notify::new(),
            idle: AtomicBool::new(false),
            home_lock,
        }
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.idle.load(Ordering::Acquire)
    }

    async fn drain(&self) {
        while self.active.load(Ordering::Acquire) != 0 {
            self.drained.notified().await;
        }
    }
}

impl WriterContexts {
    pub(crate) fn enable_cache(&self) -> EngineResult<()> {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.is_none() {
            *cache = Some(
                cache::WriterCache::new(Arc::clone(&self.entries)).map_err(|error| {
                    crate::EngineError::from_io("start index writer cache maintenance", &error)
                })?,
            );
        }
        Ok(())
    }

    pub(crate) fn cache_enabled(&self) -> bool {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    pub(crate) async fn take_idle(
        &self,
        layout: &crate::domain::WorkspaceLayout,
        wait: &crate::workspace::lock::LockWait<'_>,
    ) -> EngineResult<Option<Arc<WriterSession>>> {
        let cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(session) = cache.and_then(|cache| cache.take(layout.storage_dir())) else {
            return Ok(None);
        };
        unpublish(&self.entries, &session);
        while session.active.load(Ordering::Acquire) != 0 {
            wait.wait_for_retry(layout.storage_dir(), "index.cache")
                .await?;
        }
        wait.check_cancelled()?;
        if !session.home_lock.resume_writer(layout)? {
            session.storage.close()?;
            return Ok(None);
        }
        Ok(Some(session))
    }

    pub(crate) fn retain(&self, session: Arc<WriterSession>) {
        if let Some(cache) = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            cache.retain(session);
        }
    }

    pub(crate) fn close(&self) {
        if let Some(cache) = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            cache.close();
        }
    }

    #[cfg(test)]
    pub(crate) fn expire_idle(&self) {
        if let Some(cache) = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            cache.expire_idle();
        }
    }
    pub(crate) fn register(&self, session: WriterSession, borrowable: bool) -> WriterRegistration {
        let session = Arc::new(session);
        if borrowable {
            self.entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    session.workspace.layout().storage_dir().to_path_buf(),
                    Arc::downgrade(&session),
                );
        }
        WriterRegistration {
            contexts: self.clone(),
            session,
        }
    }

    pub(crate) fn borrow(&self, home: &Path) -> Option<WriterLease> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let session = entries.get(home)?.upgrade()?;
        if session.is_idle() && !can_retain_writer(session.workspace.layout()) {
            return None;
        }
        session.active.fetch_add(1, Ordering::AcqRel);
        Some(WriterLease { session })
    }
}

impl WriterRegistration {
    fn unpublish(&self) {
        unpublish(&self.contexts.entries, &self.session);
    }

    pub(crate) async fn retire(&self) {
        self.unpublish();
        self.session.drain().await;
    }
}

fn unpublish(entries: &Entries, session: &Arc<WriterSession>) {
    let mut entries = entries
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = session.workspace.layout().storage_dir();
    if entries
        .get(home)
        .is_some_and(|entry| Weak::ptr_eq(entry, &Arc::downgrade(session)))
    {
        entries.remove(home);
    }
}

impl Drop for WriterRegistration {
    fn drop(&mut self) {
        self.unpublish();
    }
}

impl Drop for WriterLease {
    fn drop(&mut self) {
        if self.session.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.session.drained.notify_one();
        }
    }
}
