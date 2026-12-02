//! Resident read handles, leased per query and retired before workspace writes.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::{
    EngineError, EngineResult,
    domain::{IndexDescriptor, Workspace, WorkspaceLayout},
    workspace::lock::{LockGuard, LockMode, can_retain_read_cache, try_acquire_file_lock},
};

use super::{IndexStore, types::WorkspaceIndexStorageOptions};

const REAP_INTERVAL: Duration = Duration::from_millis(250);
// Eight lab readers added 280 FDs and 466 MiB RSS; four fits the usual four-workspace load.
const MAX_IDLE_SESSIONS: usize = 4;
static CACHES: OnceLock<Mutex<Vec<Weak<CacheInner>>>> = OnceLock::new();

#[derive(Clone)]
pub(crate) struct ReadSessionCache {
    owner: Arc<CacheOwner>,
}

// The worker and registry only reference CacheInner, never CacheOwner. The last
// cache handle can therefore stop and join maintenance without self-joining.
struct CacheOwner {
    inner: Arc<CacheInner>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

struct CacheInner {
    state: Mutex<CacheState>,
    idle_timeout: Duration,
    closed: AtomicBool,
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<PathBuf, Arc<SessionSlot>>,
}

#[derive(Default)]
struct SessionSlot {
    entry: Mutex<Option<CachedSession>>,
}

struct CachedSession {
    layout: WorkspaceLayout,
    session: Arc<ReadSession>,
    last_used: Instant,
}

struct ReadSession {
    // Native handles must close before releasing the residency lock.
    storage: IndexStore,
    storage_home: PathBuf,
    generation: String,
    _residency: Option<LockGuard>,
}

pub(crate) struct ReadSessionLease {
    session: Arc<ReadSession>,
    cache: Weak<SessionSlot>,
    cached: bool,
}

impl ReadSessionCache {
    pub(crate) fn new(idle_timeout: Duration) -> std::io::Result<Self> {
        Self::spawn(idle_timeout, maintain)
    }

    fn spawn(
        idle_timeout: Duration,
        maintenance: impl FnOnce(&Weak<CacheInner>) + Send + 'static,
    ) -> std::io::Result<Self> {
        let inner = Arc::new(CacheInner {
            state: Mutex::new(CacheState::default()),
            idle_timeout,
            closed: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&inner);
        // A native thread can release idle handles even when a synchronous writer
        // is waiting for another process's cache on a single-threaded executor.
        let worker = std::thread::Builder::new()
            .name("index-read-cache".into())
            .spawn(move || maintenance(&weak))?;
        let mut caches = lock(CACHES.get_or_init(Mutex::default));
        caches.retain(|cache| cache.strong_count() > 0);
        caches.push(Arc::downgrade(&inner));
        Ok(Self {
            owner: Arc::new(CacheOwner {
                inner,
                worker: Mutex::new(Some(worker)),
            }),
        })
    }

    /// The caller holds the workspace read lock throughout the lease.
    /// `graph_enabled` comes from the published descriptor; changing it requires
    /// a rebuild, so the generation also identifies the graph configuration.
    pub(crate) fn acquire(
        &self,
        layout: &WorkspaceLayout,
        storage_home: &Path,
        generation: &str,
        graph_enabled: bool,
    ) -> EngineResult<ReadSessionLease> {
        self.acquire_with(layout, storage_home, generation, || {
            IndexStore::open(WorkspaceIndexStorageOptions::ReadOnly {
                graph_enabled,
                storage_path: storage_home.to_path_buf(),
            })
        })
    }

    fn acquire_with(
        &self,
        layout: &WorkspaceLayout,
        storage_home: &Path,
        generation: &str,
        open: impl FnOnce() -> EngineResult<IndexStore>,
    ) -> EngineResult<ReadSessionLease> {
        let slot = {
            let mut state = lock(&self.owner.inner.state);
            if self.owner.inner.closed.load(Ordering::Acquire) {
                return Err(EngineError::resource_closed(
                    "index read cache has been closed",
                ));
            }
            Arc::clone(
                state
                    .entries
                    .entry(layout.storage_dir().to_path_buf())
                    .or_default(),
            )
        };
        // Only this workspace waits for native open/close; the map owns entries,
        // never native I/O. Concurrent misses for one workspace share this slot.
        let mut entry = lock(&slot.entry);
        if self.owner.inner.closed.load(Ordering::Acquire) {
            return Err(EngineError::resource_closed(
                "index read cache has been closed",
            ));
        }
        if entry.as_ref().is_some_and(|entry| {
            entry.session.storage_home != storage_home || entry.session.generation != generation
        }) {
            entry.take();
        }
        if entry.is_none() {
            let residency = try_acquire_file_lock(
                layout.read_cache_lock_path(),
                LockMode::Shared,
                "context.cache",
            )?;
            let storage = open()?;
            *entry = Some(CachedSession {
                layout: layout.clone(),
                session: Arc::new(ReadSession {
                    storage,
                    storage_home: storage_home.to_path_buf(),
                    generation: generation.to_owned(),
                    _residency: Some(residency),
                }),
                last_used: Instant::now(),
            });
        }
        let session = Arc::clone(&entry.as_ref().expect("initialized session").session);
        Ok(ReadSessionLease {
            session,
            cache: Arc::downgrade(&slot),
            cached: true,
        })
    }

    pub(crate) fn close(&self) {
        self.owner.close();
    }
}

impl CacheOwner {
    fn close(&self) {
        self.inner.closed.store(true, Ordering::Release);
        // Serialize the whole shutdown so every concurrent close waits for both
        // maintenance and native retirement. No cache or slot lock is held at join.
        let mut worker = lock(&self.worker);
        if let Some(worker) = worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
        let entries = std::mem::take(&mut lock(&self.inner.state).entries);
        // In-flight queries retain their own Arc until they finish. Native close
        // runs after releasing the map lock, under the workspace's own slot lock.
        for slot in entries.into_values() {
            lock(&slot.entry).take();
        }
    }
}

impl Drop for CacheOwner {
    fn drop(&mut self) {
        self.close();
    }
}

fn maintain(weak: &Weak<CacheInner>) {
    while let Some(inner) = weak.upgrade() {
        if !inner.reap(Instant::now()) {
            break;
        }
        drop(inner);
        std::thread::park_timeout(REAP_INTERVAL);
    }
}

impl std::fmt::Debug for ReadSessionCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReadSessionCache")
            .field("entries", &lock(&self.owner.inner.state).entries.len())
            .finish_non_exhaustive()
    }
}

impl CacheInner {
    fn reap(&self, now: Instant) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let entries = lock(&self.state)
            .entries
            .iter()
            .map(|(home, slot)| (home.clone(), Arc::clone(slot)))
            .collect::<Vec<_>>();
        let mut idle = Vec::new();
        for (home, slot) in entries {
            // A cold open or another retirement must not stall maintenance of
            // other workspaces. It will be considered on the next pass.
            let Ok(mut entry) = slot.entry.try_lock() else {
                continue;
            };
            if let Some(cached) = entry.as_ref() {
                if Arc::strong_count(&cached.session) > 1 {
                    continue;
                }
                // A writer first owns the workspace lock, then waits for residency locks.
                // Releasing on any probe failure is conservative and never serves old data.
                if now.saturating_duration_since(cached.last_used) < self.idle_timeout
                    && can_retain_read_cache(&cached.layout)
                {
                    idle.push((cached.last_used, home, Arc::clone(&slot)));
                    continue;
                }
                entry.take();
            }
            drop(entry);
            let mut state = lock(&self.state);
            if Arc::strong_count(&slot) == 2
                && state
                    .entries
                    .get(&home)
                    .is_some_and(|current| Arc::ptr_eq(current, &slot))
            {
                state.entries.remove(&home);
            }
        }
        let excess = idle.len().saturating_sub(MAX_IDLE_SESSIONS);
        idle.sort_unstable_by_key(|(last_used, _, _)| *last_used);
        for (last_used, home, slot) in idle.into_iter().take(excess) {
            let Ok(mut entry) = slot.entry.try_lock() else {
                continue;
            };
            if !entry.as_ref().is_some_and(|cached| {
                Arc::strong_count(&cached.session) == 1 && cached.last_used == last_used
            }) {
                continue;
            }
            entry.take();
            drop(entry);
            let mut state = lock(&self.state);
            if Arc::strong_count(&slot) == 2
                && state
                    .entries
                    .get(&home)
                    .is_some_and(|current| Arc::ptr_eq(current, &slot))
            {
                state.entries.remove(&home);
            }
        }
        true
    }
}

impl ReadSessionLease {
    pub(crate) fn for_workspace(
        workspace: &Workspace,
        cache: Option<&ReadSessionCache>,
    ) -> EngineResult<Self> {
        let layout = workspace.layout();
        let graph_enabled = workspace
            .index()
            .descriptor()
            .is_some_and(IndexDescriptor::graph_indexing);
        match cache {
            Some(cache) => cache.acquire(
                layout,
                layout.index_dir(),
                workspace
                    .storage_generation()
                    .expect("published index generation"),
                graph_enabled,
            ),
            None => Self::open(layout.index_dir(), graph_enabled),
        }
    }

    fn open(storage_home: &Path, graph_enabled: bool) -> EngineResult<Self> {
        Ok(Self {
            session: Arc::new(ReadSession {
                storage: IndexStore::open(WorkspaceIndexStorageOptions::ReadOnly {
                    graph_enabled,
                    storage_path: storage_home.to_path_buf(),
                })?,
                storage_home: storage_home.to_path_buf(),
                generation: String::new(),
                _residency: None,
            }),
            cache: Weak::new(),
            cached: false,
        })
    }

    pub(crate) fn storage(&self) -> &IndexStore {
        &self.session.storage
    }

    pub(crate) fn close(self) -> EngineResult<()> {
        if !self.cached {
            self.session.storage.close()?;
        }
        Ok(())
    }
}

impl Drop for ReadSessionLease {
    fn drop(&mut self) {
        let Some(cache) = self.cache.upgrade() else {
            return;
        };
        let mut entry = lock(&cache.entry);
        if let Some(entry) = entry.as_mut()
            && Arc::ptr_eq(&entry.session, &self.session)
        {
            entry.last_used = Instant::now();
        }
    }
}

/// Called after acquiring the exclusive workspace lock, before waiting for remote caches.
pub(crate) fn release_for_write(home: &Path) {
    let Some(caches) = CACHES.get() else {
        return;
    };
    let caches = lock(caches)
        .iter()
        .filter_map(Weak::upgrade)
        .collect::<Vec<_>>();
    for cache in caches {
        let slot = lock(&cache.state).entries.remove(home);
        if let Some(slot) = slot {
            lock(&slot.entry).take();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
