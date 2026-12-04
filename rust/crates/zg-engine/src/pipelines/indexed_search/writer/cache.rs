//! Bounded ownership of durable, published writers between daemon jobs.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use super::{Entries, WriterSession, unpublish};
use crate::workspace::lock::can_retain_writer;

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const REAP_INTERVAL: Duration = Duration::from_millis(100);
const MAX_IDLE_WRITERS: usize = 4;

#[derive(Clone)]
pub(super) struct WriterCache {
    owner: Arc<Owner>,
}

struct Owner {
    inner: Arc<Inner>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

struct Inner {
    cached: Mutex<HashMap<PathBuf, Cached>>,
    entries: Entries,
    closed: AtomicBool,
}

struct Cached {
    session: Arc<WriterSession>,
    since: Instant,
}

impl WriterCache {
    pub(super) fn new(entries: Entries) -> std::io::Result<Self> {
        let inner = Arc::new(Inner {
            cached: Mutex::default(),
            entries,
            closed: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&inner);
        let worker = std::thread::Builder::new()
            .name("index-writer-cache".into())
            .spawn(move || maintain(&weak))?;
        Ok(Self {
            owner: Arc::new(Owner {
                inner,
                worker: Mutex::new(Some(worker)),
            }),
        })
    }

    pub(super) fn take(&self, home: &Path) -> Option<Arc<WriterSession>> {
        self.owner
            .inner
            .cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(home)
            .map(|cached| cached.session)
    }

    pub(super) fn retain(&self, session: Arc<WriterSession>) {
        let mut cached = self
            .owner
            .inner
            .cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.owner.inner.closed.load(Ordering::Acquire) {
            return;
        }
        let home = session.workspace.layout().storage_dir().to_path_buf();
        session.idle.store(true, Ordering::Release);
        session.home_lock.park_writer();
        self.owner
            .inner
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(home.clone(), Arc::downgrade(&session));
        let mut retired = cached
            .insert(
                home,
                Cached {
                    session,
                    since: Instant::now(),
                },
            )
            .into_iter()
            .collect::<Vec<_>>();
        if cached.len() > MAX_IDLE_WRITERS {
            let oldest = cached
                .iter()
                .min_by_key(|(_, entry)| entry.since)
                .map(|(home, _)| home.clone())
                .expect("nonempty cache");
            retired.extend(cached.remove(&oldest));
        }
        drop(cached);
        for entry in retired {
            self.owner.inner.retire(entry);
        }
    }

    pub(super) fn close(&self) {
        self.owner.close();
    }

    #[cfg(test)]
    pub(super) fn expire_idle(&self) {
        self.owner.inner.reap(Instant::now() + IDLE_TIMEOUT);
    }
}

impl Inner {
    fn retire(&self, cached: Cached) {
        unpublish(&self.entries, &cached.session);
        // Existing leases keep both storage and its home lock alive until they finish.
        if cached.session.active.load(Ordering::Acquire) == 0
            && let Err(error) = cached.session.storage.close()
        {
            tracing::warn!(%error, "could not retire cached writer");
        }
        drop(cached);
    }

    fn reap(&self, now: Instant) {
        let mut cached = self
            .cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expired = cached
            .iter()
            .filter(|(_, entry)| {
                now.saturating_duration_since(entry.since) >= IDLE_TIMEOUT
                    || !can_retain_writer(entry.session.workspace.layout())
            })
            .map(|(home, _)| home.clone())
            .collect::<Vec<_>>();
        let retired = expired
            .into_iter()
            .filter_map(|home| cached.remove(&home))
            .collect::<Vec<_>>();
        drop(cached);
        for entry in retired {
            self.retire(entry);
        }
    }
}

fn maintain(weak: &Weak<Inner>) {
    while let Some(inner) = weak.upgrade() {
        if inner.closed.load(Ordering::Acquire) {
            break;
        }
        inner.reap(Instant::now());
        drop(inner);
        std::thread::park_timeout(REAP_INTERVAL);
    }
}

impl Owner {
    fn close(&self) {
        self.inner.closed.store(true, Ordering::Release);
        let mut worker = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(worker) = worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
        let cached = std::mem::take(
            &mut *self
                .inner
                .cached
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for entry in cached.into_values() {
            self.inner.retire(entry);
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.close();
    }
}
