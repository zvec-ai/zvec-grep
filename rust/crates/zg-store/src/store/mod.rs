//! Index lifecycle and operations that span multiple tables.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock, Weak},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use zg_code::{
    EngineError, EngineResult,
    domain::{
        Entity, EntityId, EntityMetadata, FileId, FileIndexStatus, FileRecord, IndexLayout,
        Language, Range,
    },
};

use crate::utils::{
    atomic_write as write_record, directory_exists, ensure_directory, file_exists, reject_symlink,
    sync_directory,
};

#[cfg(feature = "zvec")]
use super::{
    directories::Directories,
    entities::Entities,
    files::Files,
    fragments::Fragments,
    zvec::{WAL_RECOVERY_REQUIRED, initialize, recover_collection},
};
use super::{
    directories::DirectoriesTable,
    entities::EntitiesTable,
    files::FilesTable,
    fragments::{self, FragmentsTable},
    graph::{self, OpenMode, SqliteGraphStorage},
    sqlite,
    types::{
        IndexedFragment, StorageBackend, StorageSearchFilter, StorageSearchHit, StoredEntity,
        StoredFileAttributes, StoredSearchData, WorkspaceIndexStorageOptions,
    },
};
use crate::utils::corrupt;
use zg_code::domain::model::EmbeddingModelInfo;
use zg_code::domain::{CollectionKind, ContentIndex, FileGraphResult};

mod read_view;
mod resolver_access;
pub use read_view::ReadView;
pub use resolver_access::files_watermark_digest;

/// The four index tables opened by [`open_tables`], boxed behind their
/// backend-neutral interfaces so the store state can hold any implementation.
type OpenedTables = (
    Box<dyn FilesTable>,
    Box<dyn DirectoriesTable>,
    Box<dyn EntitiesTable>,
    Box<dyn FragmentsTable>,
);

type StoreRegistry = Mutex<HashMap<PathBuf, Weak<SharedStore>>>;
static STORES: OnceLock<StoreRegistry> = OnceLock::new();

pub struct SharedStore {
    state: Mutex<StoreState>,
    pub schema: Vec<ContentIndex>,
    read_only: bool,
    graph_enabled: OnceLock<bool>,
    // The native handles must close before the operating-system lock is released.
    _lock: File,
}

/// Mutable state shared by every collection under the store lock.
pub struct StoreState {
    pub files: Box<dyn FilesTable>,
    pub directories: Box<dyn DirectoriesTable>,
    pub entities: Box<dyn EntitiesTable>,
    pub fragments: Box<dyn FragmentsTable>,
    // A failed graph reader must not prevent canonical text/vector reads.
    pub graph: Result<SqliteGraphStorage, zg_code::ErrorReport>,
    pub optimize_marker: PathBuf,
    pub needs_optimize: bool,
    pub closed: bool,
}

pub struct IndexStore {
    shared: Mutex<Option<Arc<SharedStore>>>,
    read_only: bool,
}

pub struct IndexedSourceFile {
    pub id: FileId,
    pub path: PathBuf,
    pub entities: Vec<IndexedSourceEntity>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct IndexedSourceEntity {
    pub id: EntityId,
    pub range: Range,
    pub source_bytes: Option<(u64, u64)>,
    pub searchable: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaRecord {
    path_encoding: PathEncoding,
    /// The engine that persisted the four tables. Indexes written before this
    /// field existed are zvec.
    #[serde(default)]
    backend: StorageBackend,
    pub indexes: Vec<ContentIndex>,
    fts: zg_code::domain::FtsConfig,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PathEncoding {
    Components,
}

impl SchemaRecord {
    #[must_use]
    pub fn new(
        backend: StorageBackend,
        indexes: &[ContentIndex],
        fts: zg_code::domain::FtsConfig,
    ) -> Self {
        Self {
            path_encoding: PathEncoding::Components,
            backend,
            indexes: indexes.to_vec(),
            fts,
        }
    }

    ///
    /// # Errors
    pub fn validate(self) -> EngineResult<Self> {
        validate_indexes(&self.indexes).map_err(|error| {
            EngineError::storage_failure(format!(
                "invalid stored embedding model information: {error}"
            ))
        })?;
        self.fts.validate().map_err(|error| {
            EngineError::storage_failure(format!("invalid stored FTS configuration: {error}"))
        })?;
        Ok(self)
    }
}

fn validate_indexes(indexes: &[ContentIndex]) -> EngineResult<()> {
    if !indexes
        .iter()
        .any(|index| index.kind == CollectionKind::Text)
    {
        return Err(EngineError::invalid_argument(
            "the text collection is required",
        ));
    }
    let mut collections = HashSet::new();
    for index in indexes {
        let embedding = &index.embedding;
        if !(1..=20_000).contains(&embedding.dimension()) {
            return Err(EngineError::invalid_argument(
                "embedding dimension must be in 1..=20,000",
            ));
        }
        if !collections.insert(index.kind) {
            return Err(EngineError::invalid_argument(format!(
                "duplicate {} collection",
                index.kind.as_str()
            )));
        }
    }
    Ok(())
}

fn validate_write_options(options: &WorkspaceIndexStorageOptions) -> EngineResult<()> {
    if let WorkspaceIndexStorageOptions::ReadWrite { indexes, fts, .. } = options {
        validate_indexes(indexes)?;
        fts.validate()?;
    }
    Ok(())
}

impl IndexStore {
    /// Whether indexing can persist extracted graphs in this store.
    pub fn graph_enabled(&self) -> bool {
        self.read(|state| Ok(state.graph.is_ok())).unwrap_or(false)
    }

    ///
    /// # Errors
    pub fn open(options: WorkspaceIndexStorageOptions) -> EngineResult<Self> {
        Self::open_with(options, false)
    }

    fn reuse_reader(
        shared: Arc<SharedStore>,
        layout: IndexLayout<'_>,
        options: &WorkspaceIndexStorageOptions,
        inspect_only: bool,
    ) -> EngineResult<Self> {
        let busy = || EngineError::resource_busy("workspace storage is already open");
        if !options.is_read_only() || !shared.read_only {
            return Err(busy());
        }
        if !inspect_only {
            // Preflight only needs zvec. The first regular reader chooses the published
            // graph mode so inspection neither creates SQLite sidecars nor blocks graph reads.
            let enabled = options.graph_enabled();
            if shared.graph_enabled.get().is_none() {
                let mut state = lock_state(&shared)?;
                shared.graph_enabled.get_or_init(|| {
                    if enabled {
                        state.graph = open_graph(&layout.graph_db_path(), OpenMode::ReadOnly)
                            .map_err(EngineError::into_report);
                    }
                    enabled
                });
            }
            if shared.graph_enabled.get() != Some(&enabled) {
                return Err(busy());
            }
        }
        Ok(Self {
            shared: Mutex::new(Some(shared)),
            read_only: true,
        })
    }

    ///
    /// # Errors
    pub fn open_with(
        options: WorkspaceIndexStorageOptions,
        inspect_only: bool,
    ) -> EngineResult<Self> {
        let graph_enabled = options.graph_enabled();
        validate_write_options(&options)?;
        let home = options.storage_path();
        if !home.is_absolute() {
            return Err(EngineError::invalid_argument(
                "storage path must be absolute",
            ));
        }
        let read_only = options.is_read_only();
        let outer = home
            .file_name()
            .and_then(|_| home.parent())
            .map(Path::to_path_buf);
        if read_only {
            directory_exists(home)?;
        } else {
            ensure_directory(home)?;
        }
        let path = fs::canonicalize(home)
            .map_err(|error| io_error("locate index directory", home, &error))?;
        let layout = IndexLayout::new(&path);
        let mut registry = registry()?;
        if let Some(shared) = registry.get(&path).and_then(Weak::upgrade) {
            drop(registry);
            return Self::reuse_reader(shared, layout, &options, inspect_only);
        }
        // The `mut` bindings are only reassigned by zvec WAL recovery.
        #[cfg_attr(not(feature = "zvec"), expect(unused_mut))]
        let (mut lock, mut schema, new_storage) = prepare_storage(layout, options.clone())?;
        prepare_native_runtime(&schema)?;
        let optimize_marker = layout.optimize_marker_path();
        let needs_optimize = file_exists(&optimize_marker)?;
        let graph_path = layout.graph_db_path();
        let graph = if graph_enabled {
            let mode = if read_only {
                OpenMode::ReadOnly
            } else if new_storage {
                OpenMode::Create
            } else {
                OpenMode::ReadWrite
            };
            let graph = open_graph(&graph_path, mode);
            if read_only {
                // Graph failures do not prevent canonical text/vector reads.
                graph
            } else {
                // Existing files will skip extraction when unchanged, so an empty
                // replacement graph cannot restore their missing relationships.
                let graph = graph?;
                if new_storage {
                    sync_directory(&layout.graph_dir())?;
                }
                Ok(graph)
            }
        } else {
            Err(graph_disabled())
        }
        .map_err(EngineError::into_report);
        let tables = open_tables(layout, &schema, read_only);
        let (files, directories, entities, fragments) = match tables {
            // Native collections may need WAL replay before a read-only open.
            #[cfg(feature = "zvec")]
            Err(error) if !inspect_only && read_only && error.code() == WAL_RECOVERY_REQUIRED => {
                // open_tables has dropped every partial native reader.
                (lock, schema) = recover_wal(layout, options, lock)?;
                open_tables(layout, &schema, true)?
            }
            result => result?,
        };
        if !read_only {
            directories.load()?;
            // Repeat the same range after failures that leave directories in place.
            sync_directory(&path)?;
            if let Some(outer) = outer {
                sync_directory(&outer)?;
            }
        }
        // WAL recovery is the only owner-moving consumer of the options; a
        // SQLite-only build has none, so release them explicitly here.
        #[cfg(not(feature = "zvec"))]
        drop(options);
        let shared = Arc::new(SharedStore {
            state: Mutex::new(StoreState {
                files,
                directories,
                entities,
                fragments,
                graph,
                optimize_marker,
                needs_optimize,
                closed: false,
            }),
            schema: schema.indexes,
            read_only,
            graph_enabled: if inspect_only {
                OnceLock::new()
            } else {
                OnceLock::from(graph_enabled)
            },
            _lock: lock,
        });
        registry.insert(path, Arc::downgrade(&shared));
        tracing::debug!(read_only, "opened index storage");
        Ok(Self {
            shared: Mutex::new(Some(shared)),
            read_only,
        })
    }

    ///
    /// # Errors
    pub fn delete(storage_path: &Path) -> EngineResult<()> {
        if !directory_exists(storage_path)? {
            return Ok(());
        }
        let home = fs::canonicalize(storage_path)
            .map_err(|error| io_error("locate storage", storage_path, &error))?;
        let path = home.clone();
        let mut registry = registry()?;
        if registry.get(&path).and_then(Weak::upgrade).is_some() {
            return Err(EngineError::resource_busy(
                "cannot delete open workspace storage",
            ));
        }
        // The caller's workspace write lock prevents new opens while this inner lock is closed.
        drop(acquire_storage_lock(IndexLayout::new(&home), false)?);
        fs::remove_dir_all(&path)
            .map_err(|error| io_error("delete workspace storage", &path, &error))?;
        if let Some(parent) = home.parent() {
            sync_directory(parent)?;
        }
        registry.remove(&path);
        Ok(())
    }

    ///
    /// # Errors
    pub fn shared(&self) -> EngineResult<Arc<SharedStore>> {
        self.shared
            .lock()
            .map_err(|_| EngineError::internal("storage lease lock was poisoned"))?
            .as_ref()
            .cloned()
            .ok_or_else(|| EngineError::resource_closed("workspace storage is closed"))
    }

    ///
    /// # Errors
    pub fn read<T>(
        &self,
        operation: impl FnOnce(&StoreState) -> EngineResult<T>,
    ) -> EngineResult<T> {
        let shared = self.shared()?;
        let state = lock_state(&shared)?;
        assert_usable(&state)?;
        operation(&state)
    }

    ///
    /// # Errors
    pub fn write<T>(
        &self,
        operation: impl FnOnce(&mut StoreState) -> EngineResult<T>,
    ) -> EngineResult<T> {
        if self.read_only {
            return Err(EngineError::permission_denied(
                "cannot write read-only workspace storage",
            ));
        }
        let shared = self.shared()?;
        let mut state = lock_state(&shared)?;
        assert_usable(&state)?;
        operation(&mut state)
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    ///
    /// # Errors
    pub fn list_files(&self) -> EngineResult<Vec<FileRecord>> {
        self.read(|state| state.files.list())
    }

    ///
    /// # Errors
    pub fn count_fragments(&self) -> EngineResult<u64> {
        self.read(|state| state.fragments.count())
    }

    ///
    /// # Errors
    pub fn list_file_paths(&self) -> EngineResult<Vec<(FileId, PathBuf)>> {
        self.read(|state| state.files.list_paths())
    }

    ///
    /// # Errors
    pub fn indexed_sources(
        &self,
        paths: &HashSet<PathBuf>,
    ) -> EngineResult<Vec<IndexedSourceFile>> {
        self.read(|state| {
            let mut watched = Vec::new();
            for (id, path) in state.files.lookup_paths(paths)? {
                let ids = state.entities.list_ids_for_file(id)?;
                let ids = ids
                    .into_iter()
                    .map(EntityId::from_string)
                    .collect::<Vec<_>>();
                let entities = state.entities.fetch(&ids)?;
                if entities.len() != ids.len() {
                    return Err(corrupt("diagnostic entity lookup was incomplete"));
                }
                let keys = entities
                    .values()
                    .flat_map(Entity::fragments)
                    .map(|fragment| fragment.id.as_str())
                    .collect::<Vec<_>>();
                let projected = state.fragments.projected_fragments(&keys)?;
                let entities = entities
                    .into_values()
                    .map(|entity| {
                        let searchable = entity
                            .fragments()
                            .iter()
                            .any(|fragment| projected.contains(fragment.id.as_str()));
                        IndexedSourceEntity {
                            id: entity.id().clone(),
                            range: entity.source_range(),
                            source_bytes: entity.source_byte_offsets(),
                            searchable,
                        }
                    })
                    .collect();
                watched.push(IndexedSourceFile { id, path, entities });
            }
            Ok(watched)
        })
    }

    ///
    /// # Errors
    pub fn list_file_attributes(&self) -> EngineResult<Vec<StoredFileAttributes>> {
        self.read(|state| state.files.list_attributes())
    }

    ///
    /// # Errors
    pub fn resolve_file_ids(&self, paths: &[PathBuf]) -> EngineResult<Vec<FileId>> {
        self.write(|state| state.files.resolve_ids(paths))
    }

    ///
    /// # Errors
    pub fn has_non_unicode_file_names(&self) -> EngineResult<bool> {
        self.read(|state| state.files.has_non_unicode_file_names())
    }

    ///
    /// # Errors
    pub fn load_search_hits(&self, hits: &[StorageSearchHit]) -> EngineResult<StoredSearchData> {
        self.read(|state| load_search_hits(state, hits))
    }

    ///
    /// # Errors
    pub fn search_fts(
        &self,
        query: &str,
        limit: usize,
        filter: Option<&StorageSearchFilter>,
    ) -> EngineResult<Vec<StorageSearchHit>> {
        self.read_snapshot(|view| view.search_fts(query, limit, filter))
    }

    ///
    /// # Errors
    pub fn filtered_kinds(
        &self,
        kinds: &[CollectionKind],
        filter: Option<&StorageSearchFilter>,
    ) -> EngineResult<BTreeSet<CollectionKind>> {
        if fragments::empty_filter(filter) {
            return Ok(BTreeSet::new());
        }
        self.read(|state| {
            state
                .fragments
                .filtered_kinds(kinds, filter, &|path| state.directories.get(path))
        })
    }

    ///
    /// # Errors
    pub fn search_vector(
        &self,
        kind: CollectionKind,
        vector: &[f32],
        limit: usize,
        filter: Option<&StorageSearchFilter>,
    ) -> EngineResult<Vec<StorageSearchHit>> {
        let shared = self.shared()?;
        validate_vector(vector, model_schema(&shared.schema, kind)?)?;
        self.read(|state| {
            if limit == 0 || fragments::empty_filter(filter) {
                return Ok(Vec::new());
            }
            state
                .fragments
                .search_vector(kind, vector, limit, filter, &|path| {
                    state.directories.get(path)
                })
        })
    }

    /// Test convenience: replace content without graph evidence.
    ///
    /// # Errors
    pub fn replace_file(
        &self,
        file: &FileRecord,
        entities: &[Entity],
        entries: &[IndexedFragment],
    ) -> EngineResult<()> {
        self.replace_file_with_graph(file, entities, entries, &FileGraphResult::default())
    }

    /// Replace canonical content and relationships under the same store lock.
    ///
    /// # Errors
    pub fn replace_file_with_graph(
        &self,
        file: &FileRecord,
        entities: &[Entity],
        entries: &[IndexedFragment],
        graph: &FileGraphResult,
    ) -> EngineResult<()> {
        let shared = self.shared()?;
        validate_batch(file, entities, entries, &shared.schema)?;
        SqliteGraphStorage::validate_snapshot(file.id().get(), graph).map_err(graph_error)?;
        let ids: HashSet<_> = entities.iter().map(|entity| entity.id().as_str()).collect();
        if graph
            .nodes
            .iter()
            .any(|node| !ids.contains(node.id.as_str()))
        {
            return Err(EngineError::invalid_argument(
                "graph entity is absent from canonical file entities",
            ));
        }
        let mut file = file.clone();
        file.set_index_status(FileIndexStatus::Indexed {
            indexed_epoch_ms: now_epoch_ms()?,
            entity_count: u64::try_from(entities.len())
                .map_err(|_| EngineError::invalid_argument("entity count exceeds u64"))?,
        })?;
        self.write(|state| replace_file(state, &file, entities, entries, graph))
    }

    ///
    /// # Errors
    pub fn mark_file_failed(&self, file: &FileRecord, error: &str) -> EngineResult<()> {
        let mut file = file.clone();
        file.set_index_status(FileIndexStatus::Failed {
            error: error.to_owned(),
        })?;
        self.write(|state| replace_file(state, &file, &[], &[], &FileGraphResult::default()))
    }

    /// Records that a path carries no indexable text, keeping the snapshot the
    /// bytes produced so status and diffs stop counting it as new. Content the
    /// path published before leaves with it.
    ///
    /// # Errors
    pub fn mark_file_skipped(&self, file: &FileRecord) -> EngineResult<()> {
        let mut file = file.clone();
        file.set_index_status(FileIndexStatus::Skipped)?;
        self.write(|state| replace_file(state, &file, &[], &[], &FileGraphResult::default()))
    }

    ///
    /// # Errors
    pub fn update_file_snapshot(&self, file: &FileRecord) -> EngineResult<()> {
        self.write(|state| {
            let existing = state.files.fetch(&[file.id()])?.remove(&file.id());
            let valid = existing.as_ref().is_some_and(|existing| {
                let status = existing.index_status();
                (status.is_indexed() || status.is_skipped())
                    && status == file.index_status()
                    && existing.relative_path() == file.relative_path()
                    && existing.snapshot().size_bytes == file.snapshot().size_bytes
                    && existing.snapshot().content_hash == file.snapshot().content_hash
            });
            if !valid {
                return Err(EngineError::invalid_argument(
                    "snapshot refresh requires the same file in the same state, content hash and size",
                ));
            }
            let directories = state.directories.ensure(file.relative_path())?;
            state.files.put(file, &directories)
        })
    }

    ///
    /// # Errors
    pub fn delete_file(&self, file_id: FileId) -> EngineResult<()> {
        self.write(|state| {
            state.needs_optimize = true;
            let old_ids = invalidation_entity_ids(state, file_id)?;
            state.files.mark_deleting(file_id)?;
            if let Ok(graph) = state.graph.as_mut() {
                graph
                    .delete_file_graph(file_id.get(), &old_ids)
                    .map_err(graph_error)?;
            }
            state.fragments.delete_file(file_id)?;
            state.entities.delete_file(file_id)?;
            state.files.delete(file_id)
        })
    }

    /// Requeues references whose evidence changed during this pass.
    ///
    /// The resolution sweep only reads `pending` rows, so a resolved reference
    /// never sees a changed candidate set or module path again unless a pass
    /// explicitly requeues it. Endpoint invalidation covers references that
    /// pointed at a replaced file; this covers the workspace-wide sets that
    /// endpoint identity cannot express. The evidence lives in the graph
    /// database, recorded with the file writes that produced it, so a pass that
    /// fails or is cancelled before this call requeues on the next one. A pass
    /// without graph storage has nothing to requeue.
    ///
    /// # Errors
    /// Rejects SQLite failures. The caller degrades like a failed sweep: the
    /// canonical index stays published, the stale resolutions survive, and the
    /// evidence stays recorded.
    pub fn requeue_stale_resolutions(&self) -> EngineResult<usize> {
        self.write(|state| {
            let Ok(graph) = state.graph.as_mut() else {
                return Ok(0);
            };
            graph.requeue_stale_resolutions().map_err(graph_error)
        })
    }

    /// Clears recorded stale-resolution evidence without requeuing edges.
    ///
    /// Used after a full build or rebuild where every graph edge is already
    /// freshly queued as `pending`.
    ///
    /// # Errors
    pub fn clear_stale_resolutions(&self) -> EngineResult<()> {
        self.write(|state| {
            let Ok(graph) = state.graph.as_mut() else {
                return Ok(());
            };
            graph.clear_stale_resolutions().map_err(graph_error)
        })
    }

    /// Build indexes and compact accepted writes when needed.
    ///
    /// # Errors
    pub fn finalize_writes(&self) -> EngineResult<()> {
        self.finalize_writes_with(|state| {
            optimize_collections([
                &|| state.directories.optimize(),
                &|| state.entities.optimize(),
                &|| state.files.optimize(),
                &|| state.fragments.optimize(),
            ])
        })
    }

    ///
    /// # Errors
    pub fn finalize_writes_with(
        &self,
        optimize: impl FnOnce(&mut StoreState) -> EngineResult<()>,
    ) -> EngineResult<()> {
        if self.read_only {
            return Ok(());
        }
        self.write(|state| {
            // Also finish indexes created by versions that only flushed writes.
            if state.needs_optimize || state.fragments.needs_optimize()? {
                state.needs_optimize = true;
                // Fragments can finish before another collection fails. Persist retry
                // intent before starting any worker so reopening retains that work.
                write_record(&state.optimize_marker, b"")?;
                optimize(state)?;
                fs::remove_file(&state.optimize_marker).map_err(|error| {
                    io_error("clear pending optimization", &state.optimize_marker, &error)
                })?;
                // A crash before this removal persists can only cause a safe extra retry.
                state.needs_optimize = false;
            }
            Ok(())
        })
    }

    ///
    /// # Errors
    pub fn close(&self) -> EngineResult<()> {
        // Serialize concurrent closes through the final flush as well as
        // taking the lease, so none can return while its writes are persisting.
        let mut lease = self
            .shared
            .lock()
            .map_err(|_| EngineError::internal("storage lease lock was poisoned"))?;
        let Some(shared) = lease.take() else {
            return Ok(());
        };
        if self.read_only {
            return Ok(());
        }
        let mut state = lock_state(&shared)?;
        // Reject a write that acquired its Arc before close but is still waiting
        // for this lock. A successful close commits every accepted write.
        state.closed = true;
        let flush_result = flush(&state);
        let graph_close = std::mem::replace(
            &mut state.graph,
            Err(EngineError::resource_closed("workspace graph is closed").into_report()),
        )
        .map_or(Ok(()), |graph| graph.close().map_err(graph_error));
        flush_result.and(graph_close)
    }
}

/// The native runtime serves only the zvec collections; SQLite tables open
/// without it. A build without the zvec feature cannot open a native-backed
/// workspace at all.
fn prepare_native_runtime(schema: &SchemaRecord) -> EngineResult<()> {
    if schema.backend == StorageBackend::Zvec {
        #[cfg(feature = "zvec")]
        return initialize();
        #[cfg(not(feature = "zvec"))]
        return Err(EngineError::unsupported(
            "this build cannot open native zvec collections; rebuild the index with SQLite",
        ));
    }
    Ok(())
}

fn open_tables(
    layout: IndexLayout<'_>,
    schema: &SchemaRecord,
    read_only: bool,
) -> EngineResult<OpenedTables> {
    match schema.backend {
        StorageBackend::Sqlite => {
            let (files, directories, entities, fragments) = sqlite::open_tables(layout, read_only)?;
            Ok((
                Box::new(files),
                Box::new(directories),
                Box::new(entities),
                Box::new(fragments),
            ))
        }
        #[cfg(feature = "zvec")]
        StorageBackend::Zvec => Ok((
            Box::new(Files::open(layout, read_only)?),
            Box::new(Directories::open(layout, read_only)?),
            Box::new(Entities::open(layout, read_only)?),
            Box::new(Fragments::open(
                layout,
                &schema.indexes,
                &schema.fts,
                read_only,
            )?),
        )),
        #[cfg(not(feature = "zvec"))]
        StorageBackend::Zvec => Err(EngineError::unsupported(
            "this build cannot open native zvec collections; rebuild the index with SQLite",
        )),
    }
}

/// Confirms every native collection directory exists before opening them.
/// # Errors
/// Returns a storage failure naming the first missing collection.
#[cfg(feature = "zvec")]
fn validate_native_collections(
    layout: IndexLayout<'_>,
    indexes: &[ContentIndex],
) -> EngineResult<()> {
    for collection_path in layout.collection_dirs(indexes) {
        if !directory_exists(&collection_path)? {
            let collection = collection_path
                .strip_prefix(layout.root())
                .unwrap_or(&collection_path)
                .display();
            return Err(EngineError::storage_failure(format!(
                "index collection {collection} is missing; rebuild the index"
            )));
        }
    }
    Ok(())
}

/// Replays native collection write-ahead logs so a read-only open succeeds.
/// Only builds with the zvec feature can hold zvec-backed workspaces.
#[cfg(feature = "zvec")]
fn recover_wal(
    layout: IndexLayout<'_>,
    options: WorkspaceIndexStorageOptions,
    shared_lock: File,
) -> EngineResult<(File, SchemaRecord)> {
    // Keep the caller's workspace read lock to prevent publication, but release
    // shared storage access before taking the exclusive recovery lock.
    drop(shared_lock);
    let recovery_lock = acquire_storage_lock(layout, false)?;
    let (schema, _) = load_schema(layout, options.clone())?;
    for collection in layout.collection_dirs(&schema.indexes) {
        recover_collection(&collection)?;
    }
    drop(recovery_lock);
    // Do not retain an exclusive lock in a long-lived cached read session.
    let (lock, schema, _) = prepare_storage(layout, options)?;
    Ok((lock, schema))
}

/// Compacts all four collections in parallel batches.
///
/// # Errors
pub fn optimize_collections(
    operations: [&(dyn Fn() -> EngineResult<()> + Sync); 4],
) -> EngineResult<()> {
    std::thread::scope(|scope| {
        let workers = operations.map(|optimize| scope.spawn(optimize));
        let mut result = Ok(());
        // Keep the store locked until every collection settles, even after an error.
        for worker in workers {
            let next = worker.join().unwrap_or_else(|_| {
                Err(EngineError::internal("collection optimize worker panicked"))
            });
            result = result.and(next);
        }
        result
    })
}

// Cross-table writes stay under the store's single writer lock.
/// Replaces canonical content and graph evidence in one write transaction.
///
/// # Errors
pub fn replace_file(
    state: &mut StoreState,
    file: &FileRecord,
    entities: &[Entity],
    entries: &[IndexedFragment],
    graph: &FileGraphResult,
) -> EngineResult<()> {
    if state.graph.is_err()
        && (!graph.nodes.is_empty() || !graph.edges.is_empty() || !graph.pending_refs.is_empty())
    {
        return Err(graph_disabled());
    }
    state.files.validate(file)?;
    state.entities.validate_ownership(entities, file.id())?;
    state.fragments.validate_ownership(entries, file.id())?;
    // Endpoint invalidation below only revisits references that pointed at this
    // file's old entities. A file that enters or leaves the indexed set, or one
    // that introduces a name another entity already uses, changes the
    // workspace-wide sets resolution reads without touching those endpoints, so
    // the graph records that evidence with the rows it can stale and the pass
    // requeues them once before its sweep.
    //
    // Membership is what an import specifier reads, not record existence: the
    // snapshot's path lookup skips `Failed` and `NotIndexed` records, so a path
    // that failed one pass and succeeded the next enters the set while its
    // record already exists — and one that breaks leaves it the same way.
    let previous_indexed = state
        .files
        .fetch(&[file.id()])?
        .remove(&file.id())
        .is_some_and(|previous| previous.index_status().is_indexed());
    let paths_changed = previous_indexed != file.index_status().is_indexed();
    state.needs_optimize = true;
    let directories = state.directories.ensure(file.relative_path())?;
    let old_ids = invalidation_entity_ids(state, file.id())?;
    let mut unfinished = file.clone();
    unfinished.set_index_status(FileIndexStatus::NotIndexed)?;
    state.files.put(&unfinished, &directories)?;
    // The language labels this file's pending references for the resolver's
    // language gate; the path itself stays canonical in zvec.
    let relative_path = file
        .relative_path()
        .as_path()
        .to_string_lossy()
        .replace('\\', "/");
    let formats = zg_code::domain::formats_for_path(std::path::Path::new(&relative_path));
    // Shared extensions such as .h must use the grammar that produced the
    // entities, rather than the first extension candidate (which can be C).
    let language = entities
        .iter()
        .find_map(|entity| match entity.metadata() {
            Some(EntityMetadata::Code(metadata)) => metadata.language.map(Language::as_str),
            _ => None,
        })
        .or_else(|| formats.first().map(|format| format.as_str()))
        .unwrap_or("unknown");
    // zvec writes are durable on success: record retry intent before advancing SQLite.
    if let Ok(storage) = state.graph.as_mut() {
        storage
            .write_file_graph(
                file.id().get(),
                Some(language),
                graph,
                &old_ids,
                paths_changed,
            )
            .map_err(graph_error)?;
    }
    state.entities.replace_file_rows(file.id(), entities)?;
    state
        .fragments
        .replace_file_rows(file, entities, entries, &directories)?;
    // Indexed is the publication marker: all content must already be durable.
    state.files.put(file, &directories)
}

///
/// # Errors
pub fn invalidation_entity_ids(state: &StoreState, file_id: FileId) -> EngineResult<Vec<String>> {
    let Ok(graph) = state.graph.as_ref() else {
        return Ok(Vec::new());
    };
    // An empty graph has no incoming relationships to invalidate. Avoid a
    // canonical entity scan on every file when the graph is empty or absent.
    if graph.is_empty().map_err(graph_error)? {
        return Ok(Vec::new());
    }
    state.entities.list_ids_for_file(file_id)
}

fn graph_disabled() -> EngineError {
    EngineError::unsupported("graph support is disabled")
        .with_help("Rebuild the index with `zg --index --rebuild --graph`.")
}

fn graph_missing() -> EngineError {
    EngineError::not_found(
        "workspace graph is missing; this index has no persisted relationship data",
    )
}

fn open_graph(path: &Path, mode: OpenMode) -> EngineResult<SqliteGraphStorage> {
    let graph = if mode == OpenMode::Create {
        SqliteGraphStorage::open(path, mode).map_err(graph_error)
    } else {
        match fs::metadata(path) {
            Ok(_) => SqliteGraphStorage::open(path, mode).map_err(graph_error),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(graph_missing()),
            Err(error) => Err(io_error("inspect workspace graph", path, &error)),
        }
    };
    graph.map_err(|error| error.with_help("Rebuild the index with `zg --index --rebuild --graph`."))
}

/// Maps a graph storage error onto an engine error.
#[must_use]
pub fn graph_error(error: graph::Error) -> EngineError {
    match error {
        graph::Error::InvalidInput(message) => EngineError::invalid_argument(message),
        error => EngineError::storage_failure(format!("workspace graph operation failed: {error}")),
    }
}

fn load_search_hits(
    state: &StoreState,
    hits: &[StorageSearchHit],
) -> EngineResult<StoredSearchData> {
    let entity_ids = hits
        .iter()
        .map(|hit| hit.entity_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let file_ids = hits
        .iter()
        .map(|hit| hit.file_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let stored_entities = state.entities.fetch(&entity_ids)?;
    let files = state.files.fetch(&file_ids)?;
    let mut entities = HashMap::new();
    let mut fragments = HashMap::new();
    for entity in stored_entities.into_values() {
        // A replacement or deletion can stop between collection writes.
        let Some(file) = files.get(&entity.file_id()) else {
            continue;
        };
        for fragment in entity.fragments() {
            if fragments
                .insert(fragment.id.as_str().to_owned(), fragment.clone())
                .is_some()
            {
                return Err(corrupt("duplicate canonical fragment identity"));
            }
        }
        entities.insert(
            entity.id().clone(),
            StoredEntity {
                entity,
                file: file.clone(),
            },
        );
    }
    for hit in hits {
        if let Some(owner) = entities.get(&hit.entity_id)
            && owner.file.id() != hit.file_id
        {
            return Err(corrupt("search identities differ from their stored entity"));
        }
    }
    Ok(StoredSearchData {
        entities,
        fragments,
    })
}

/// Persists every in-memory collection buffer to disk.
///
/// # Errors
pub fn flush(state: &StoreState) -> EngineResult<()> {
    state.directories.flush()?;
    state.entities.flush()?;
    state.fragments.flush()?;
    state.files.flush()
}

fn assert_usable(state: &StoreState) -> EngineResult<()> {
    if state.closed {
        return Err(EngineError::resource_closed("workspace storage is closed"));
    }
    Ok(())
}

/// Checks batch inputs before they mutate collections.
///
/// # Errors
pub fn validate_batch(
    file: &FileRecord,
    entities: &[Entity],
    entries: &[IndexedFragment],
    schema: &[ContentIndex],
) -> EngineResult<()> {
    let mut kinds = HashMap::with_capacity(entities.len());
    let mut fragment_ids = HashSet::new();
    for entity in entities {
        if entity.file_id() != file.id() {
            return Err(EngineError::invalid_argument(
                "entity belongs to a different file",
            ));
        }
        if kinds
            .insert(entity.id(), CollectionKind::from(entity.content().kind()))
            .is_some()
        {
            return Err(EngineError::invalid_argument("duplicate entity id"));
        }
        for fragment in entity.fragments() {
            if !fragment_ids.insert(&fragment.id) {
                return Err(EngineError::invalid_argument("duplicate fragment id"));
            }
        }
    }
    fragments::validate_projections(entities, entries)?;
    for entry in entries {
        let model = model_schema(schema, kinds[&entry.entity_id])?;
        if entry.model.split_once('/') != Some((model.model().provider(), model.model().name())) {
            return Err(EngineError::invalid_argument(
                "projection model does not match its collection",
            ));
        }
        validate_vector(&entry.vector, model)?;
    }
    Ok(())
}

fn model_schema(
    schemas: &[ContentIndex],
    kind: CollectionKind,
) -> EngineResult<&EmbeddingModelInfo> {
    schemas
        .iter()
        .find(|index| index.kind == kind)
        .map(|index| &index.embedding)
        .ok_or_else(|| {
            EngineError::invalid_argument(format!("missing {} collection", kind.as_str()))
        })
}

fn validate_vector(vector: &[f32], schema: &EmbeddingModelInfo) -> EngineResult<()> {
    if vector.len() != schema.dimension() || vector.iter().any(|value| !value.is_finite()) {
        return Err(EngineError::invalid_argument(format!(
            "expected a finite {}-dimensional vector, got {} values",
            schema.dimension(),
            vector.len()
        )));
    }
    Ok(())
}

/// Returns the model and analysis schema and whether this call initialized an empty store.
fn load_schema(
    layout: IndexLayout<'_>,
    options: WorkspaceIndexStorageOptions,
) -> EngineResult<(SchemaRecord, bool)> {
    let descriptor = layout.schema_path();
    if file_exists(&descriptor)? {
        let schema = read_json::<SchemaRecord>(&descriptor)
            .map_err(|error| {
                EngineError::storage_failure(format!(
                    "unsupported or invalid storage schema: {error}; rebuild the index"
                ))
            })?
            .validate()?;
        if let WorkspaceIndexStorageOptions::ReadWrite { backend, .. } = &options
            && schema.backend != *backend
        {
            return Err(EngineError::invalid_argument(
                "storage backend changed; rebuild the index",
            )
            .with_help("Rebuild the index with `zg --index --rebuild`."));
        }
        if let WorkspaceIndexStorageOptions::ReadWrite { indexes, fts, .. } = &options {
            schema.fts.ensure_index_compatible(fts).map_err(|error| {
                error.with_help("Rebuild the index with `zg --index --rebuild`.")
            })?;
            if schema.indexes.len() != indexes.len() {
                return Err(EngineError::invalid_argument(
                    "embedding model set changed; rebuild the index",
                ));
            }
            for stored in &schema.indexes {
                let current = model_schema(indexes, stored.kind).map_err(|_| {
                    EngineError::invalid_argument("embedding model set changed; rebuild the index")
                })?;
                stored
                    .embedding
                    .ensure_index_compatible(current)
                    .map_err(|error| {
                        error.with_help("Rebuild the index with `zg --index --rebuild`.")
                    })?;
            }
        }
        match schema.backend {
            #[cfg(feature = "zvec")]
            StorageBackend::Zvec => validate_native_collections(layout, &schema.indexes)?,
            // Without the zvec feature the open path already rejects native
            // workspaces before this consistency check runs.
            #[cfg(not(feature = "zvec"))]
            StorageBackend::Zvec => {}
            StorageBackend::Sqlite => {
                let database = layout.tables_db_path();
                if !file_exists(&database)? {
                    return Err(EngineError::storage_failure(format!(
                        "index tables database {} is missing; rebuild the index",
                        database.display()
                    )));
                }
            }
        }
        return Ok((schema, false));
    }
    let path = layout.root();
    let lock_path = layout.lock_path();
    if fs::read_dir(path)
        .map_err(|error| io_error("inspect storage directory", path, &error))?
        .find(|entry| {
            entry
                .as_ref()
                .map_or(true, |entry| entry.path() != lock_path)
        })
        .transpose()
        .map_err(|error| io_error("inspect storage entry", path, &error))?
        .is_some()
    {
        return Err(EngineError::storage_failure(
            "existing workspace storage is missing its schema; rebuild the index",
        ));
    }
    let WorkspaceIndexStorageOptions::ReadWrite {
        backend,
        indexes,
        fts,
        ..
    } = options
    else {
        return Err(EngineError::not_found(
            "workspace storage schema does not exist",
        ));
    };
    let schema = SchemaRecord::new(backend, &indexes, fts);
    write_record(
        &descriptor,
        &serde_json::to_vec(&schema).map_err(|error| json_error(&error))?,
    )?;
    Ok((schema, true))
}

fn registry() -> EngineResult<MutexGuard<'static, HashMap<PathBuf, Weak<SharedStore>>>> {
    let mut stores = STORES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_| EngineError::internal("storage registry lock was poisoned"))?;
    stores.retain(|_, store| store.strong_count() != 0);
    Ok(stores)
}

fn lock_state(shared: &SharedStore) -> EngineResult<MutexGuard<'_, StoreState>> {
    shared
        .state
        .lock()
        .map_err(|_| EngineError::internal("workspace storage lock was poisoned"))
}

fn prepare_storage(
    layout: IndexLayout<'_>,
    options: WorkspaceIndexStorageOptions,
) -> EngineResult<(File, SchemaRecord, bool)> {
    let lock = acquire_storage_lock(layout, options.is_read_only())?;
    let (schema, new_storage) = load_schema(layout, options)?;
    Ok((lock, schema, new_storage))
}

///
/// # Errors
pub fn acquire_storage_lock(layout: IndexLayout<'_>, shared: bool) -> EngineResult<File> {
    let path = layout.lock_path();
    reject_symlink(&path)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|error| io_error("open storage lock", &path, &error))?;
    let result = if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    };
    result.map_err(|error| storage_lock_error(layout.root(), error))?;
    Ok(file)
}

fn storage_lock_error(home: &Path, error: std::fs::TryLockError) -> EngineError {
    match error {
        std::fs::TryLockError::WouldBlock => EngineError::resource_busy(format!(
            "workspace storage is locked by another reader or writer: {}",
            home.display()
        )),
        std::fs::TryLockError::Error(error) => io_error("lock workspace storage", home, &error),
    }
}

/// Reads a JSON record file, mapping IO errors onto engine errors.
///
/// # Errors
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> EngineResult<T> {
    let bytes = fs::read(path).map_err(|error| io_error("read storage record", path, &error))?;
    serde_json::from_slice(&bytes).map_err(|error| {
        EngineError::storage_failure(format!(
            "invalid storage record {}: {error}",
            path.display()
        ))
    })
}

#[must_use]
pub fn io_error(action: &str, path: &Path, error: &std::io::Error) -> EngineError {
    EngineError::from_io(
        format!("cannot {action} {}: {error}", path.display()),
        error,
    )
}

fn json_error(error: &serde_json::Error) -> EngineError {
    EngineError::storage_failure(format!("cannot encode storage record: {error}"))
}

fn now_epoch_ms() -> EngineResult<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|value| u64::try_from(value.as_millis()).ok())
        .ok_or_else(|| EngineError::internal("system clock cannot represent the index timestamp"))
}

impl IndexStore {
    /// Test hook: force a file's index status without going through indexing.
    ///
    /// # Errors
    /// # Panics
    pub fn set_test_file_status(&self, id: FileId, status: FileIndexStatus) -> EngineResult<()> {
        self.write(|state| {
            let mut file = state.files.fetch(&[id])?.remove(&id).expect("fixture file");
            file.set_index_status(status)?;
            let directories = state.directories.ensure(file.relative_path())?;
            state.files.put(&file, &directories)
        })
    }
}
