use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    future::Future,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::sync::{Notify, Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;
use zg_host_native::{
    DiscoveredFile, HostError, HostErrorSite, ReadBatchRequest, RootSpec, ScanRequest,
    SourceFile as HostSource, TaskControl, WorkspaceScannerPort,
};

#[cfg(test)]
use zg_host_native::ScanSnapshot;

use crate::{
    EngineError, ErrorSite,
    api::{
        index::{
            options::WorkspaceChange,
            progress::{
                DETAIL_FINALIZING_INDEX, DETAIL_INDEXING_COMPLETE, IndexEmbeddingProgress,
                IndexProgress, IndexProgressPhase, IndexProgressReporter,
            },
            result::{IndexResult, SkippedFile, SkippedFileReason, TimingEntry},
        },
        info::result::IndexStats,
    },
    domain::{
        Content, ContentKind, Entity, EntityFragment, EntityId, EntityMetadata, FileCategory,
        FileFormat, FileGraphResult, FileId, FileIndexStatus, FileRecord, FileSnapshot, FragmentId,
        IndexDescriptor, Range, SourcePath, Workspace, content_has_value,
        model::{EmbeddingModelInfo, EmbeddingPurpose, EmbeddingResult},
    },
    extraction::{
        ExtractedEntity, ExtractionError, ExtractionOperation, ExtractionPort, ExtractionRequest,
        SourceKind, source_kind, vector_content_for_fragment,
    },
    file_selection::ScanPolicy,
    models::{
        EmbeddingConcurrencyDefaults, EmbeddingOptions, EmbeddingPrepareOptions, ModelError,
        ModelRuntimeLease,
    },
    storage::types::IndexedFragment,
    utils::{DecodeFailure, collapse_whitespace, decode_index_text, sha256_hex},
};

use super::{
    graph_assembly, input_budget::index_chunk_options, model_progress, storage::IndexStorage,
};

const MAX_SKIPPED_FILE_SAMPLES: usize = 20;
// All default file-size limits are at least this large.
const MIN_DEFAULT_FILE_SIZE_BYTES: u64 = 1024 * 1024;
const EMBEDDING_TRANSIENT_MAX_RETRIES: usize = 3;
const EMBEDDING_RATE_LIMIT_MAX_RETRIES: usize = 6;
const EMBEDDING_TRANSIENT_RETRY_BASE_DELAY: Duration = Duration::from_millis(500);
const EMBEDDING_RATE_LIMIT_RETRY_BASE_DELAY: Duration = Duration::from_secs(2);
const EMBEDDING_TRANSIENT_RETRY_MAX_DELAY: Duration = Duration::from_secs(8);
const EMBEDDING_RATE_LIMIT_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
const EMBEDDING_RETRY_JITTER_MILLIS: u64 = 500;
const EMBEDDING_SUCCESS_STREAK_MIN: usize = 4;

#[async_trait]
pub(crate) trait IndexEmbeddingRuntime: Send + Sync {
    fn info(&self) -> &EmbeddingModelInfo;

    fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults;

    fn batch_concurrency(&self, requested: Option<usize>) -> Option<usize> {
        crate::models::batch_concurrency(&self.info().model().reference(), requested)
    }

    /// Maximum number of contexts or sessions used within a single batch.
    /// Other backends consume one execution slot per request.
    fn native_batch_workers(&self) -> usize {
        1
    }

    async fn prepare(
        &self,
        options: EmbeddingPrepareOptions,
        progress: Option<IndexProgressReporter>,
    ) -> Result<(), ModelError>;

    async fn embed(
        &self,
        contents: &[Vec<Content>],
        options: EmbeddingOptions,
        progress: Option<IndexProgressReporter>,
    ) -> Result<EmbeddingResult, ModelError>;
}

#[async_trait]
impl IndexEmbeddingRuntime for ModelRuntimeLease {
    fn batch_concurrency(&self, requested: Option<usize>) -> Option<usize> {
        self.index_batch_concurrency(requested)
    }
    fn native_batch_workers(&self) -> usize {
        use crate::models::{EmbeddingCatalogEntry, get_embedding_model_catalog_entry};
        match get_embedding_model_catalog_entry(&self.info().model().reference()) {
            Some(EmbeddingCatalogEntry::LlamaCpp(_) | EmbeddingCatalogEntry::Transformers(_)) => {
                self.execution_concurrency()
            }
            _ => 1,
        }
    }
    fn info(&self) -> &EmbeddingModelInfo {
        self.info()
    }

    fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
        self.concurrency_defaults()
    }

    async fn prepare(
        &self,
        options: EmbeddingPrepareOptions,
        progress: Option<IndexProgressReporter>,
    ) -> Result<(), ModelError> {
        self.prepare(options, progress.map(model_progress::for_index))
            .await
    }

    async fn embed(
        &self,
        contents: &[Vec<Content>],
        options: EmbeddingOptions,
        progress: Option<IndexProgressReporter>,
    ) -> Result<EmbeddingResult, ModelError> {
        self.embed(contents, options, progress.map(model_progress::for_index))
            .await
    }
}

pub(super) trait IndexModelProvider: Sync {
    fn acquire(&self, reference: &str) -> Result<&dyn IndexEmbeddingRuntime, EngineError>;
}

#[derive(Clone)]
pub(crate) struct IndexingContext<'context> {
    pub workspace: &'context Workspace,
    pub storage: &'context dyn IndexStorage,
    pub scanner: &'context dyn WorkspaceScannerPort,
    pub extractor: &'context dyn ExtractionPort,
    pub(super) models: &'context dyn IndexModelProvider,
    pub embedding_concurrency: Option<usize>,
    pub on_progress: Option<IndexProgressReporter>,
    pub signal: Option<CancellationToken>,
    pub changes: &'context [WorkspaceChange],
}

pub(crate) async fn index_workspace(
    context: &IndexingContext<'_>,
) -> Result<IndexResult, EngineError> {
    validate_context(context)?;
    let extraction_operation = ExtractionOperation::new(context.extractor);
    let operation_context = IndexingContext {
        extractor: &extraction_operation,
        ..context.clone()
    };
    let context = &operation_context;
    let started = Instant::now();
    let mut timings = TimingCollector::default();
    let mut model_prepared = HashSet::new();

    let first = run_index_pass(context, &mut timings, None, &[], &mut model_prepared).await?;
    let mut passes = vec![first];
    if passes[0].stats.files_failed > 0 {
        let succeeded = passes[0].stats.files_indexed;
        let files_total = passes[0].diff.pending_count();
        report(
            context,
            IndexProgress {
                phase: IndexProgressPhase::Scanning,
                files_total: Some(files_total),
                files_indexed: Some(succeeded),
                files_failed: Some(passes[0].stats.files_failed),
                detail: Some(format!(
                    "retrying {} failed files",
                    passes[0].stats.files_failed
                )),
                embedding: None,
            },
        );
        passes.push(
            run_index_pass(
                context,
                &mut timings,
                Some(ProgressBase {
                    files_succeeded: succeeded,
                    files_total,
                }),
                &passes[0].stats.failed_files,
                &mut model_prepared,
            )
            .await?,
        );
    }

    throw_if_cancelled(context.signal.as_ref())?;
    let final_pass = passes.last().expect("an index pass is always present");
    report(
        context,
        IndexProgress {
            phase: IndexProgressPhase::Finalizing,
            files_total: Some(final_pass.diff.pending_count()),
            files_indexed: Some(final_pass.stats.files_indexed + final_pass.stats.files_failed),
            files_failed: Some(final_pass.stats.files_failed),
            detail: Some(DETAIL_FINALIZING_INDEX.to_owned()),
            embedding: None,
        },
    );
    let finalize_started = Instant::now();
    context.storage.finalize_writes().map_err(|error| {
        EngineError::storage_failure(format!("failed to finalize index storage: {error}"))
    })?;
    timings.record("index_optimize", finalize_started.elapsed(), 1);

    let mut result = build_index_result(&passes, started.elapsed(), timings);
    result.warnings = extraction_operation.warnings();
    if result.files_failed > 0 {
        report(
            context,
            IndexProgress {
                phase: IndexProgressPhase::Done,
                files_total: Some(final_pass.diff.pending_count()),
                files_indexed: Some(final_pass.stats.files_indexed),
                files_failed: Some(result.files_failed),
                detail: Some("indexing completed with failed files".to_owned()),
                embedding: None,
            },
        );
        return Ok(result);
    }

    report(
        context,
        IndexProgress {
            phase: IndexProgressPhase::Done,
            files_total: Some(final_pass.diff.pending_count()),
            files_indexed: Some(final_pass.stats.files_indexed),
            files_failed: Some(0),
            detail: Some(DETAIL_INDEXING_COMPLETE.to_owned()),
            embedding: None,
        },
    );
    Ok(result)
}

pub(crate) async fn get_workspace_index_status(
    workspace: &Workspace,
    storage: &dyn IndexStorage,
    scanner: &dyn WorkspaceScannerPort,
    signal: Option<CancellationToken>,
    detailed: bool,
) -> Result<IndexStats, EngineError> {
    let stored_files = storage.list_files()?;
    let control = task_control(signal);
    let snapshot = scanner
        .discover(
            &ScanRequest {
                roots: vec![host_root(workspace)?],
                scope_paths: Vec::new(),
            },
            &control,
        )
        .await
        .map_err(map_host_error)?;
    let (discovered_files, _) =
        classify_files(workspace, snapshot.files, &stored_files, &control).await?;
    let mut diff = compute_diff(discovered_files, &stored_files);
    if detailed {
        resolve_status_modifications(scanner, &control, &mut diff).await?;
    }

    // A skipped path owes nothing: it was read, holds no text, and only its
    // bytes changing brings it back.
    let pending_files = stored_files
        .iter()
        .filter(|file| file.index_status().needs_indexing())
        .collect::<Vec<_>>();
    let indexed_files = stored_files
        .iter()
        .filter(|file| file.index_status().is_indexed())
        .collect::<Vec<_>>();

    Ok(IndexStats {
        files_scanned: diff.files_scanned,
        files_stored: stored_files.len(),
        files_indexed: indexed_files.len(),
        entities_indexed: indexed_files
            .iter()
            .map(|file| file.index_status().entity_count())
            .sum(),
        fragments_indexed: None,
        indexed_size_bytes: indexed_files
            .iter()
            .map(|file| file.snapshot().size_bytes)
            .sum(),
        files_pending: pending_files.len(),
        failed_files: pending_files
            .iter()
            .filter_map(|file| {
                file.index_status()
                    .error()
                    .map(|reason| crate::api::info::result::FailedFile {
                        path: file.relative_path().to_path_buf(),
                        reason: reason.to_owned(),
                    })
            })
            .collect(),
        files_failed: pending_files
            .iter()
            .filter(|file| file.index_status().error().is_some())
            .count(),
        files_added: diff.added,
        files_modified: diff.modified,
        files_deleted: diff.deleted.len(),
        files_unchanged: diff.unchanged,
    })
}

#[derive(Clone, Copy)]
struct ProgressBase {
    files_succeeded: usize,
    files_total: usize,
}

struct IndexPassResult {
    files_scanned: usize,
    diff: DiffPlan,
    stats: IndexWriteStats,
    skipped: Vec<SkippedFile>,
    skipped_counts: std::collections::BTreeMap<String, usize>,
}

#[derive(Default)]
struct IndexWriteStats {
    files_indexed: usize,
    files_failed: usize,
    entities_created: usize,
    failed_files: Vec<PathBuf>,
    failed_reasons: Vec<String>,
    /// Paths whose bytes held no indexable text, with bounded samples.
    skipped: Vec<SkippedFile>,
    skipped_counts: std::collections::BTreeMap<String, usize>,
}

#[derive(Default)]
struct DiffPlan {
    files_scanned: usize,
    added: usize,
    modified: usize,
    pending: usize,
    unchanged: usize,
    deleted: Vec<FileRecord>,
    candidates: Vec<IndexCandidate>,
}

impl DiffPlan {
    const fn pending_count(&self) -> usize {
        self.added + self.modified + self.pending
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CandidateKind {
    Added,
    Modified,
    Pending,
}

struct IndexCandidate {
    kind: CandidateKind,
    scanned: ScannedFile,
    existing: Option<FileRecord>,
}

struct ScannedFile {
    id: Option<FileId>,
    relative_path: SourcePath,
    /// Runtime formats, absent when detection is skipped or fails.
    formats: Option<Vec<FileFormat>>,
    discovered: DiscoveredFile,
    detection_error: Option<EngineError>,
}

impl ScannedFile {
    fn to_record(&self) -> Result<FileRecord, EngineError> {
        FileRecord::new(
            self.id
                .ok_or_else(|| EngineError::internal("file must be registered before indexing"))?,
            self.relative_path.clone(),
            FileSnapshot {
                size_bytes: self.discovered.size_bytes,
                modified_epoch_ms: self.discovered.modified_epoch_ms,
                content_hash: None,
            },
            FileIndexStatus::NotIndexed,
        )
    }
}

async fn run_index_pass(
    context: &IndexingContext<'_>,
    timings: &mut TimingCollector,
    progress_base: Option<ProgressBase>,
    retry_paths: &[PathBuf],
    model_prepared: &mut HashSet<String>,
) -> Result<IndexPassResult, EngineError> {
    throw_if_cancelled(context.signal.as_ref())?;
    report(
        context,
        IndexProgress {
            phase: IndexProgressPhase::Scanning,
            files_total: progress_base.map(|base| base.files_total),
            files_indexed: progress_base.map(|base| base.files_succeeded),
            files_failed: None,
            detail: Some(if progress_base.is_some() {
                "scanning retry candidates".to_owned()
            } else if context.changes.is_empty() {
                "scanning files".to_owned()
            } else {
                "scanning changed paths".to_owned()
            }),
            embedding: None,
        },
    );

    let root = context.workspace.source_root();
    let mut scope = if progress_base.is_some() {
        ChangeScope::Paths(retry_paths.iter().map(|path| root.join(path)).collect())
    } else {
        ChangeScope::from_changes(root, context.changes)?
    };
    let all_stored = context.storage.list_files()?;
    scope.include_unfinished(root, &all_stored);
    let existing = scope.filter_stored(root, &all_stored);
    let scan_started = Instant::now();
    let control = task_control(context.signal.clone());
    let snapshot = context
        .scanner
        .discover(
            &ScanRequest {
                roots: vec![host_root(context.workspace)?],
                scope_paths: scope.scan_paths(),
            },
            &control,
        )
        .await
        .map_err(map_host_error)?;
    let (scanned, classification_skips) =
        classify_files(context.workspace, snapshot.files, &all_stored, &control).await?;
    let (mut skipped, mut skipped_counts) =
        collect_skips(&snapshot.diagnostics, classification_skips);
    let mut scanned = scope.filter_scanned(root, scanned);
    resolve_scanned_identities(context.storage, &mut scanned)?;
    timings.record("index_scan", scan_started.elapsed(), scanned.len());

    let diff_started = Instant::now();
    let mut diff = compute_diff(scanned, &existing);
    timings.record("index_diff", diff_started.elapsed(), diff.files_scanned);
    report(
        context,
        IndexProgress {
            phase: IndexProgressPhase::Scanning,
            files_total: Some(progress_base.map_or(diff.candidates.len(), |base| base.files_total)),
            files_indexed: Some(progress_base.map_or(0, |base| base.files_succeeded)),
            files_failed: None,
            detail: Some(format!(
                "{} candidates, {} deleted, {} unchanged",
                diff.candidates.len(),
                diff.deleted.len(),
                diff.unchanged
            )),
            embedding: None,
        },
    );

    let delete_started = Instant::now();
    delete_stale_files(context, &diff.deleted)?;
    timings.record(
        "index_delete_stale",
        delete_started.elapsed(),
        diff.deleted.len(),
    );

    let mut stats = index_candidates(
        context,
        &control,
        &mut diff,
        timings,
        progress_base,
        model_prepared,
    )
    .await?;
    // Preparation-time skips join the samples the scan already collected:
    // both describe paths that hold no indexable text.
    skipped.append(&mut stats.skipped);
    skipped.truncate(MAX_SKIPPED_FILE_SAMPLES);
    for (reason, count) in &stats.skipped_counts {
        *skipped_counts.entry(reason.clone()).or_default() += count;
    }
    Ok(IndexPassResult {
        files_scanned: diff.files_scanned,
        diff,
        stats,
        skipped,
        skipped_counts,
    })
}

fn delete_stale_files(
    context: &IndexingContext<'_>,
    deleted: &[FileRecord],
) -> Result<(), EngineError> {
    for file in deleted {
        throw_if_cancelled(context.signal.as_ref())?;
        context.storage.delete_file(file.id()).map_err(|error| {
            EngineError::storage_failure(format!(
                "delete stale file {}: {error}",
                file.relative_path().display()
            ))
        })?;
    }
    Ok(())
}

fn resolve_scanned_identities(
    storage: &dyn IndexStorage,
    scanned: &mut [ScannedFile],
) -> Result<(), EngineError> {
    let paths = scanned
        .iter()
        .filter(|scan| scan.id.is_none())
        .map(|scan| scan.relative_path.to_path_buf())
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return Ok(());
    }
    let ids = storage.resolve_file_ids(&paths)?;
    if ids.len() != paths.len() {
        return Err(EngineError::storage_failure(
            "storage returned an incorrect number of file IDs",
        ));
    }
    for (scan, id) in scanned.iter_mut().filter(|scan| scan.id.is_none()).zip(ids) {
        scan.id = Some(id);
    }
    Ok(())
}

fn compute_diff(scanned: Vec<ScannedFile>, existing_files: &[FileRecord]) -> DiffPlan {
    let mut existing_by_path = existing_files
        .iter()
        .cloned()
        .map(|file| (file.relative_path().clone(), file))
        .collect::<HashMap<_, _>>();
    let mut plan = DiffPlan {
        files_scanned: scanned.len(),
        ..DiffPlan::default()
    };

    for scanned in scanned {
        let existing = existing_by_path.remove(&scanned.relative_path);
        let kind = match &existing {
            Some(file) if matches!(file.index_status(), FileIndexStatus::Deleting) => {
                plan.deleted.push(file.clone());
                continue;
            }
            None => CandidateKind::Added,
            // A skipped file answers for the bytes it read, exactly like a
            // published one: identical bytes mean there is nothing to redo.
            Some(existing)
                if scanned.detection_error.is_none()
                    && file_is_unchanged(existing, &scanned.discovered) =>
            {
                plan.unchanged += 1;
                continue;
            }
            Some(existing) if existing.index_status().needs_indexing() => CandidateKind::Pending,
            Some(_) => CandidateKind::Modified,
        };
        plan.increment(kind);
        plan.candidates.push(IndexCandidate {
            kind,
            scanned,
            existing,
        });
    }
    plan.deleted.extend(existing_by_path.into_values());
    plan.deleted
        .sort_by(|left, right| left.relative_path().cmp(right.relative_path()));
    plan
}

fn file_is_unchanged(existing: &FileRecord, discovered: &DiscoveredFile) -> bool {
    let status = existing.index_status();
    (status.is_indexed() || status.is_skipped())
        && existing.snapshot().modified_epoch_ms.is_some()
        && existing.snapshot().size_bytes == discovered.size_bytes
        && existing.snapshot().modified_epoch_ms == discovered.modified_epoch_ms
        && existing.snapshot().content_hash.is_some()
}

impl DiffPlan {
    fn increment(&mut self, kind: CandidateKind) {
        match kind {
            CandidateKind::Added => self.added += 1,
            CandidateKind::Modified => self.modified += 1,
            CandidateKind::Pending => self.pending += 1,
        }
    }

    fn resolve_modified_as_unchanged(&mut self) {
        self.modified = self.modified.saturating_sub(1);
        self.unchanged += 1;
    }
}

async fn resolve_status_modifications(
    scanner: &dyn WorkspaceScannerPort,
    control: &TaskControl,
    diff: &mut DiffPlan,
) -> Result<(), EngineError> {
    let mut same_content = 0;
    for candidate in &diff.candidates {
        if candidate.kind != CandidateKind::Modified || candidate.scanned.detection_error.is_some()
        {
            continue;
        }
        let source = read_source(scanner, control, &candidate.scanned.discovered).await?;
        let hash = sha256_hex(&source.bytes);
        if candidate.existing.as_ref().is_some_and(|existing| {
            existing.snapshot().size_bytes == candidate.scanned.discovered.size_bytes
                && existing.snapshot().content_hash.as_deref() == Some(hash.as_str())
        }) {
            same_content += 1;
        }
    }
    diff.modified = diff.modified.saturating_sub(same_content);
    diff.unchanged += same_content;
    Ok(())
}

#[derive(Clone)]
struct PreparedFragment {
    kind: ContentKind,
    entity_id: EntityId,
    fragment_id: FragmentId,
    embedding_content: Vec<Content>,
    fts_text: String,
}

struct PreparedFile {
    file: FileRecord,
    entities: Vec<Entity>,
    fragments: Vec<PreparedFragment>,
    graph: FileGraphResult,
}

enum PreparedCandidate {
    File(Box<PreparedFile>),
    Unchanged(FileRecord),
    /// The bytes hold no indexable text. The file stays out of the index
    /// instead of failing it.
    Skipped {
        file: FileRecord,
        reason: SkippedFileReason,
    },
}

type EmbeddingFuture<'context> =
    Pin<Box<dyn Future<Output = Result<EmbeddingBatchOutcome, ModelError>> + Send + 'context>>;

async fn index_candidates(
    context: &IndexingContext<'_>,
    control: &TaskControl,
    diff: &mut DiffPlan,
    timings: &mut TimingCollector,
    progress_base: Option<ProgressBase>,
    model_prepared: &mut HashSet<String>,
) -> Result<IndexWriteStats, EngineError> {
    let mut running = FuturesUnordered::new();
    let result = index_candidates_inner(
        context,
        control,
        diff,
        timings,
        progress_base,
        model_prepared,
        &mut running,
    )
    .await;
    // Preparation and storage failures must also settle already-started native work
    // before the service releases model permits and the workspace writer.
    drain_embedding_futures(&mut running).await;
    result
}

async fn index_candidates_inner<'context>(
    context: &IndexingContext<'context>,
    control: &TaskControl,
    diff: &mut DiffPlan,
    timings: &mut TimingCollector,
    progress_base: Option<ProgressBase>,
    model_prepared: &mut HashSet<String>,
    running: &mut FuturesUnordered<EmbeddingFuture<'context>>,
) -> Result<IndexWriteStats, EngineError> {
    let mut batches = ModelBatches::new(context)?;
    let mut stats = IndexWriteStats::default();
    report_indexing(context, &stats, diff, progress_base, None, None);

    let candidates = std::mem::take(&mut diff.candidates);
    for mut candidate in candidates {
        throw_if_cancelled(context.signal.as_ref())?;
        report_indexing(
            context,
            &stats,
            diff,
            progress_base,
            Some(format!(
                "reading {}",
                candidate.scanned.relative_path.display()
            )),
            None,
        );
        let prepare_started = Instant::now();
        let prepared = if let Some(error) = candidate.scanned.detection_error.take() {
            Err(error)
        } else {
            prepare_candidate(context, control, &candidate).await
        };
        timings.record("index_prepare", prepare_started.elapsed(), 1);
        throw_if_cancelled(context.signal.as_ref())?;
        let prepared = match prepared {
            Ok(PreparedCandidate::Unchanged(file)) => {
                context.storage.update_file_snapshot(&file)?;
                diff.resolve_modified_as_unchanged();
                continue;
            }
            Ok(PreparedCandidate::File(prepared)) => *prepared,
            Ok(PreparedCandidate::Skipped { file, reason }) => {
                // The path keeps the snapshot its bytes produced but no
                // content: entities it published before leave with the write,
                // and status and diffs answer for it until its bytes change
                // instead of counting it as a new file on every run.
                record_file_skipped(context.storage, &file)?;
                note_skipped(&mut stats, context.workspace, &file, reason);
                report_indexing(
                    context,
                    &stats,
                    diff,
                    progress_base,
                    Some(format!("skipped {}", file.relative_path().display())),
                    None,
                );
                continue;
            }
            Err(error) if error.code() == EngineError::CANCELLED => {
                return Err(error);
            }
            Err(error) => {
                let file = candidate.scanned.to_record()?;
                let reason = mark_file_failed(context.storage, &file, "prepare", &error)?;
                record_file_failed(&mut stats, &file, &reason);
                report_indexing(
                    context,
                    &stats,
                    diff,
                    progress_base,
                    Some(format!(
                        "failed {}",
                        candidate.scanned.relative_path.display()
                    )),
                    None,
                );
                continue;
            }
        };

        if prepared.fragments.is_empty() {
            let commit_started = Instant::now();
            let detail = commit_file(context.storage, prepared, Vec::new(), &mut stats)?;
            timings.record("index_commit", commit_started.elapsed(), 1);
            report_indexing(context, &stats, diff, progress_base, Some(detail), None);
            continue;
        }

        schedule_file(prepared, &mut batches, context, model_prepared, running).await?;

        if running.len() >= batches.task_limit
            && let Some(outcome) = running.next().await
        {
            apply_embedding_outcome(context, diff, progress_base, timings, &mut stats, outcome)?;
        }
    }

    for batch in batches.active.values_mut() {
        batch.flush(context, model_prepared, running).await?;
    }
    while let Some(outcome) = running.next().await {
        apply_embedding_outcome(context, diff, progress_base, timings, &mut stats, outcome)?;
    }
    throw_if_cancelled(context.signal.as_ref())?;
    Ok(stats)
}

struct ModelBatches<'a> {
    active: BTreeMap<String, ModelBatch<'a>>,
    budget: Option<Arc<Semaphore>>,
    task_limit: usize,
}

impl<'a> ModelBatches<'a> {
    fn new(context: &IndexingContext<'_>) -> Result<Self, EngineError> {
        let limit = crate::models::resolve_index_concurrency(None, context.embedding_concurrency)
            .map_err(ModelError::into_engine_error)?;
        let mut references = context
            .workspace
            .index()
            .descriptor()
            .expect("enabled index")
            .content_indexes()
            .into_iter()
            .map(|index| index.embedding.model().reference());
        let shared = references
            .next()
            .is_some_and(|first| references.any(|other| other != first));
        Ok(Self {
            active: BTreeMap::new(),
            budget: limit
                .filter(|_| shared)
                .map(|limit| Arc::new(Semaphore::new(limit.min(Semaphore::MAX_PERMITS)))),
            task_limit: 1,
        })
    }

    fn for_model(
        &mut self,
        context: &IndexingContext<'a>,
        schema: &EmbeddingModelInfo,
    ) -> Result<&mut ModelBatch<'a>, EngineError> {
        let reference = schema.model().reference();
        match self.active.entry(reference) {
            std::collections::btree_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let model = context.models.acquire(entry.key())?;
                schema
                    .ensure_index_compatible(model.info())
                    .map_err(|error| {
                        error.with_help("Rebuild the index with `zg --index --rebuild`.")
                    })?;
                let policy = resolve_index_batch_policy(context.embedding_concurrency, model)?;
                let scheduler = EmbeddingScheduler::new(
                    policy,
                    self.budget.clone(),
                    model.native_batch_workers(),
                );
                self.task_limit = self.task_limit.max(scheduler.task_concurrency());
                Ok(entry.insert(ModelBatch {
                    model,
                    scheduler: Arc::new(scheduler),
                    files: Vec::new(),
                    fragments: 0,
                }))
            }
        }
    }
}

async fn schedule_file<'a>(
    file: PreparedFile,
    batches: &mut ModelBatches<'a>,
    context: &IndexingContext<'a>,
    prepared: &mut HashSet<String>,
    running: &mut FuturesUnordered<EmbeddingFuture<'a>>,
) -> Result<(), EngineError> {
    let first_kind = file.fragments[0].kind;
    let first = model_for_content(context, first_kind)?;
    if file
        .fragments
        .iter()
        .any(|fragment| fragment.kind != first_kind)
    {
        let mut by_kind = BTreeMap::<ContentKind, Vec<usize>>::new();
        for (ordinal, fragment) in file.fragments.iter().enumerate() {
            by_kind.entry(fragment.kind).or_default().push(ordinal);
        }
        let mut by_model = BTreeMap::new();
        for (kind, ordinals) in by_kind {
            let model = model_for_content(context, kind)?;
            by_model
                .entry(model.model().reference())
                .or_insert_with(|| (model, Vec::new()))
                .1
                .extend(ordinals);
        }
        if by_model.len() > 1 {
            let mut groups = Vec::new();
            for (model, ordinals) in by_model.into_values() {
                let batch = batches.for_model(context, model)?;
                batch.prepare(context, prepared).await?;
                groups.push((batch.model, Arc::clone(&batch.scheduler), ordinals));
            }
            running.push(Box::pin(embed_mixed_file(
                file,
                groups,
                context.signal.clone(),
                context.on_progress.clone(),
            )));
            return Ok(());
        }
    }
    let batch = batches.for_model(context, first)?;
    let maximum = batch.model.info().model().max_batch_size();
    if !batch.files.is_empty() && batch.fragments + file.fragments.len() > maximum {
        batch.flush(context, prepared, running).await?;
    }
    batch.fragments += file.fragments.len();
    batch.files.push(file);
    if batch.fragments >= maximum {
        batch.flush(context, prepared, running).await?;
    }
    Ok(())
}

struct ModelBatch<'a> {
    model: &'a dyn IndexEmbeddingRuntime,
    scheduler: Arc<EmbeddingScheduler>,
    files: Vec<PreparedFile>,
    fragments: usize,
}

impl<'a> ModelBatch<'a> {
    async fn prepare(
        &self,
        context: &IndexingContext<'_>,
        prepared: &mut HashSet<String>,
    ) -> Result<(), EngineError> {
        let reference = self.model.info().model().reference();
        if !prepared.contains(&reference) {
            throw_if_cancelled(context.signal.as_ref())?;
            self.model
                .prepare(
                    EmbeddingPrepareOptions {
                        signal: context.signal.clone(),
                        ..EmbeddingPrepareOptions::default()
                    },
                    context.on_progress.clone(),
                )
                .await
                .map_err(|error| {
                    error
                        .wrap(
                            "Unable to prepare embedding model",
                            Some(format!("model={reference}")),
                        )
                        .into_engine_error()
                })?;
            throw_if_cancelled(context.signal.as_ref())?;
            prepared.insert(reference);
        }
        Ok(())
    }

    async fn flush(
        &mut self,
        context: &IndexingContext<'_>,
        prepared: &mut HashSet<String>,
        running: &mut FuturesUnordered<EmbeddingFuture<'a>>,
    ) -> Result<(), EngineError> {
        if self.files.is_empty() {
            return Ok(());
        }
        self.prepare(context, prepared).await?;
        self.fragments = 0;
        running.push(Box::pin(embed_prepared_files(
            std::mem::take(&mut self.files),
            self.model,
            Arc::clone(&self.scheduler),
            context.signal.clone(),
            context.on_progress.clone(),
        )));
        Ok(())
    }
}

async fn drain_embedding_futures(running: &mut FuturesUnordered<EmbeddingFuture<'_>>) {
    while running.next().await.is_some() {}
}

fn apply_embedding_outcome(
    context: &IndexingContext<'_>,
    diff: &DiffPlan,
    progress_base: Option<ProgressBase>,
    timings: &mut TimingCollector,
    stats: &mut IndexWriteStats,
    outcome: Result<EmbeddingBatchOutcome, ModelError>,
) -> Result<(), EngineError> {
    let outcome = outcome.map_err(ModelError::into_engine_error)?;
    timings.record("index_embedding", outcome.duration, outcome.outcomes.len());
    apply_embedding_files(
        context,
        diff,
        progress_base,
        timings,
        stats,
        outcome.outcomes,
    )
}

fn apply_embedding_files(
    context: &IndexingContext<'_>,
    diff: &DiffPlan,
    progress_base: Option<ProgressBase>,
    timings: &mut TimingCollector,
    stats: &mut IndexWriteStats,
    outcomes: Vec<EmbeddedFileOutcome>,
) -> Result<(), EngineError> {
    for outcome in outcomes {
        throw_if_cancelled(context.signal.as_ref())?;
        match outcome {
            EmbeddedFileOutcome::Success { file, vectors } => {
                let commit_started = Instant::now();
                let detail = commit_file(context.storage, file, vectors, stats)?;
                timings.record("index_commit", commit_started.elapsed(), 1);
                report_indexing(context, stats, diff, progress_base, Some(detail), None);
            }
            EmbeddedFileOutcome::Failed { file, reason } => {
                let reason = mark_file_failed(
                    context.storage,
                    &file.file,
                    "embed",
                    &EngineError::internal(format!("embedding failed: {reason}")),
                )?;
                record_file_failed(stats, &file.file, &reason);
                report_indexing(
                    context,
                    stats,
                    diff,
                    progress_base,
                    Some(format!("failed {}", file.file.relative_path().display())),
                    None,
                );
            }
        }
    }
    Ok(())
}

fn commit_file(
    storage: &dyn IndexStorage,
    file: PreparedFile,
    vectors: Vec<Vec<f32>>,
    stats: &mut IndexWriteStats,
) -> Result<String, EngineError> {
    if file.fragments.len() != vectors.len() {
        return Err(EngineError::internal(format!(
            "entity/vector count mismatch: fragments={} vectors={}",
            file.fragments.len(),
            vectors.len()
        )));
    }
    let public_entities = file.entities.len();
    let entries = file
        .fragments
        .into_iter()
        .zip(vectors)
        .map(|(fragment, vector)| IndexedFragment {
            kind: fragment.kind,
            entity_id: fragment.entity_id,
            fragment_id: fragment.fragment_id,
            fts_text: fragment.fts_text,
            vector,
        })
        .collect::<Vec<_>>();
    if let Err(error) = storage.replace_file(&file.file, &file.entities, &entries, &file.graph) {
        // Invalid file content or graph data is local to this file. Native write
        // failures must still abort the pass, including failure to record Failed.
        if error.code() == EngineError::INVALID_ARGUMENT {
            let reason = mark_file_failed(storage, &file.file, "validate", &error)?;
            record_file_failed(stats, &file.file, &reason);
            return Ok(format!("failed {}", file.file.relative_path().display()));
        }
        return Err(EngineError::storage_failure(format!(
            "cannot store index data for {}: {error}",
            file.file.relative_path().display()
        )));
    }
    stats.files_indexed += 1;
    stats.entities_created += public_entities;
    Ok(format!("indexed {}", file.file.relative_path().display()))
}

/// What preparing one candidate produced: the extraction to store, or the
/// notice that its bytes are binary content, which no source index can carry.
enum CandidateExtraction {
    Extracted {
        extracted: crate::extraction::ExtractionOutput,
        chunk_options: crate::extraction::ChunkOptions,
    },
    Skipped,
}

async fn extract_candidate(
    context: &IndexingContext<'_>,
    control: &TaskControl,
    path: &SourcePath,
    formats: &[FileFormat],
    bytes: Vec<u8>,
    kind: ContentKind,
) -> Result<CandidateExtraction, EngineError> {
    let source = match context
        .extractor
        .prepare(ExtractionRequest {
            path,
            formats,
            bytes: bytes.into(),
            signal: control.cancellation.clone(),
            on_progress: context
                .on_progress
                .clone()
                .map(model_progress::for_extraction),
        })
        .await
    {
        Ok(source) => source,
        // Binary content is not something a source index can carry, so a path
        // holding only bytes is skipped instead of failing the workspace. A
        // BOM that does not decode is malformed text, which stays a failure.
        Err(ExtractionError::NoText {
            failure: DecodeFailure::Binary,
            ..
        }) => return Ok(CandidateExtraction::Skipped),
        Err(error) => return Err(error.into()),
    };
    // The model is read after preparation, so a path with no text leaves the
    // index even when no embedding model is ready yet.
    let model = model_for_content(context, kind)?;
    let options = index_chunk_options(model.max_input_tokens(), source.text());
    let graph = context
        .workspace
        .index()
        .descriptor()
        .is_some_and(IndexDescriptor::graph_indexing);
    Ok(CandidateExtraction::Extracted {
        extracted: source.extract(options, graph)?,
        chunk_options: options,
    })
}

async fn prepare_candidate(
    context: &IndexingContext<'_>,
    control: &TaskControl,
    candidate: &IndexCandidate,
) -> Result<PreparedCandidate, EngineError> {
    let source = read_source(context.scanner, control, &candidate.scanned.discovered).await?;

    let mut file = candidate.scanned.to_record()?;
    file.set_snapshot(FileSnapshot {
        size_bytes: u64::try_from(source.bytes.len())
            .map_err(|_| EngineError::invalid_argument("source byte length exceeds u64"))?,
        modified_epoch_ms: file.snapshot().modified_epoch_ms,
        content_hash: Some(sha256_hex(&source.bytes)),
    })?;
    if candidate.kind == CandidateKind::Modified
        && candidate.existing.as_ref().is_some_and(|existing| {
            existing.snapshot().size_bytes == file.snapshot().size_bytes
                && existing.snapshot().content_hash == file.snapshot().content_hash
        })
    {
        file.set_index_status(
            candidate
                .existing
                .as_ref()
                .expect("unchanged indexed file")
                .index_status()
                .clone(),
        )?;
        return Ok(PreparedCandidate::Unchanged(file));
    }

    let formats = candidate
        .scanned
        .formats
        .as_ref()
        .ok_or_else(|| EngineError::internal("index candidate must have a detected format"))?;
    let kind = primary_content_kind(formats);
    let (extracted, chunk_options) = match extract_candidate(
        context,
        control,
        file.relative_path(),
        formats,
        source.bytes,
        kind,
    )
    .await?
    {
        CandidateExtraction::Extracted {
            extracted,
            chunk_options,
        } => (extracted, chunk_options),
        CandidateExtraction::Skipped => return Ok(skipped_candidate(file)),
    };
    let (bound, fragments) =
        prepare_extracted_entities(context, &file, kind, chunk_options, extracted.fragments)?;
    // A store without graph storage rejects any non-empty graph write, so the
    // walk-time graph is only assembled when the store would accept it.
    let graph = if context.storage.graph_enabled() {
        extracted
            .graph
            .as_ref()
            .map(|graph| {
                graph_assembly::assemble_file_graph(
                    &file.id().get().to_string(),
                    graph_language(formats),
                    graph,
                    &bound,
                )
            })
            .unwrap_or_default()
    } else {
        FileGraphResult::default()
    };
    Ok(PreparedCandidate::File(Box::new(PreparedFile {
        file,
        entities: bound.entities,
        fragments,
        graph,
    })))
}

/// The source extractor uses its primary kind for initial chunking. Secondary
/// content retains its source ranges and receives its own model's input limit.
fn prepare_extracted_entities(
    context: &IndexingContext<'_>,
    file: &FileRecord,
    primary: ContentKind,
    options: crate::extraction::ChunkOptions,
    mut extracted: Vec<ExtractedEntity>,
) -> Result<(BoundEntities, Vec<PreparedFragment>), EngineError> {
    if extracted
        .iter()
        .all(|entity| entity.content.kind() == primary)
    {
        let bound = bind_indexed_entities(file, extracted)?;
        let fragments = prepare_fragments(&bound.entities, options.max_chunk_chars)?;
        return Ok((bound, fragments));
    }
    let mut limits = Vec::with_capacity(extracted.len());
    for entity in &mut extracted {
        let kind = entity.content.kind();
        if kind == primary || !is_indexable_entity(entity) {
            limits.push(options.max_chunk_chars);
        } else {
            let model = model_for_content(context, kind)?;
            let text = match &entity.content {
                Content::Text(text) | Content::Code(text) => Some(text.as_str()),
                Content::Image(_) => None,
            };
            let budget = index_chunk_options(model.max_input_tokens(), text);
            crate::extraction::limit_entity_fragments(entity, budget)?;
            limits.push(budget.max_chunk_chars);
        }
    }
    let bound = bind_indexed_entities(file, extracted)?;
    let mut fragments = Vec::new();
    for (ordinal, limit) in limits.into_iter().enumerate() {
        if let Some(entity) = bound.get(ordinal) {
            fragments.extend(prepare_fragments(std::slice::from_ref(entity), limit)?);
        }
    }
    Ok((bound, fragments))
}

/// Picks the language that owns walk-time graph collection for a source path.
fn graph_language(formats: &[FileFormat]) -> FileFormat {
    formats
        .iter()
        .copied()
        .find(|format| {
            matches!(
                format,
                FileFormat::Rust
                    | FileFormat::TypeScript
                    | FileFormat::JavaScript
                    | FileFormat::Python
                    | FileFormat::Go
                    | FileFormat::Java
                    | FileFormat::C
                    | FileFormat::Cpp
            )
        })
        .unwrap_or(FileFormat::Unknown)
}

fn model_for_content<'a>(
    context: &IndexingContext<'a>,
    kind: ContentKind,
) -> Result<&'a EmbeddingModelInfo, EngineError> {
    context
        .workspace
        .index()
        .descriptor()
        .expect("enabled index")
        .model_for(kind)
        .ok_or_else(|| {
            EngineError::unsupported(format!(
                "no embedding model configured for {} content",
                kind.as_str(),
            ))
        })
}

fn prepare_fragments(
    entities: &[Entity],
    max_chars: Option<usize>,
) -> Result<Vec<PreparedFragment>, EngineError> {
    entities
        .iter()
        .flat_map(|entity| {
            entity.fragments().iter().map(move |fragment| {
                let content = match (fragment.range.clone(), entity.content()) {
                    (Range::Full, content) => Cow::Borrowed(content),
                    (Range::Byte(range), Content::Text(text) | Content::Code(text)) => {
                        let start = usize::try_from(range.start_offset()).map_err(|_| {
                            EngineError::invalid_argument("fragment start offset exceeds platform limits")
                        })?;
                        let end = usize::try_from(range.end_offset()).map_err(|_| {
                            EngineError::invalid_argument("fragment end offset exceeds platform limits")
                        })?;
                        let selected = crate::utils::slice_text(text, start, end)?.to_owned();
                        Cow::Owned(match entity.content() {
                            Content::Code(_) => Content::Code(selected),
                            _ => Content::Text(selected),
                        })
                    }
                    _ => return Err(EngineError::invalid_argument(
                        "fragments use Full or entity-relative byte ranges for text and code; images require Full",
                    )),
                };
                Ok(PreparedFragment {
                    kind: content.kind(),
                    entity_id: entity.id().clone(),
                    fragment_id: fragment.id.clone(),
                    fts_text: lexical_text(&content, entity.metadata()),
                    embedding_content: vector_content_for_fragment(
                        &content,
                        entity.metadata(),
                        max_chars,
                    ),
                })
            })
        })
        .collect()
}

fn lexical_text(content: &Content, metadata: Option<&EntityMetadata>) -> String {
    let (Content::Text(text) | Content::Code(text)) = content else {
        return String::new();
    };
    let mut output = String::new();
    if let Some(metadata) = metadata {
        match metadata {
            EntityMetadata::Code(code) => {
                for value in [
                    &code.symbol_name,
                    &code.scope,
                    &code.signature,
                    &code.documentation,
                ]
                .into_iter()
                .flatten()
                {
                    output.push_str(value);
                    output.push('\n');
                }
            }
            EntityMetadata::Markdown(markdown) => {
                for value in [&markdown.heading, &markdown.scope].into_iter().flatten() {
                    output.push_str(value);
                    output.push('\n');
                }
            }
        }
    }
    output.push_str(text);
    output.push('\n');
    output
}

/// Entities bound for one file, kept in extraction-ordinal space.
///
/// `ordinals[ordinal]` names the bound entity an extraction record produced.
/// A record whose content names nothing indexable leaves `None` there, so the
/// walk-time graph, which addresses entities by ordinal, still reaches its
/// entity even after a neighbour left the file.
pub(super) struct BoundEntities {
    /// The entities the file carries, in extraction order minus empty records.
    pub(super) entities: Vec<Entity>,
    ordinals: Vec<Option<usize>>,
}

impl BoundEntities {
    /// The entity an extraction ordinal bound, if binding kept it.
    pub(super) fn get(&self, ordinal: usize) -> Option<&Entity> {
        self.ordinals
            .get(ordinal)?
            .and_then(|index| self.entities.get(index))
    }

    /// Extraction records the file does not carry because they were empty.
    fn dropped(&self) -> usize {
        self.ordinals.iter().filter(|slot| slot.is_none()).count()
    }

    #[cfg(test)]
    pub(super) fn for_tests(entities: Vec<Entity>) -> Self {
        let ordinals = (0..entities.len()).map(Some).collect();
        Self { entities, ordinals }
    }
}

fn bind_indexed_entities(
    file: &FileRecord,
    extracted: Vec<ExtractedEntity>,
) -> Result<BoundEntities, EngineError> {
    let bound = bind_entities(file.id(), extracted)?;
    if bound.dropped() > 0 {
        tracing::debug!(
            path = %file.relative_path().display(),
            dropped = bound.dropped(),
            "entities without indexable content left the file"
        );
    }
    Ok(bound)
}

fn is_indexable_entity(entity: &ExtractedEntity) -> bool {
    content_has_value(&entity.content) && !entity.fragments.is_empty()
}

pub(super) fn bind_entities(
    file_id: FileId,
    extracted: Vec<ExtractedEntity>,
) -> Result<BoundEntities, EngineError> {
    let mut entities = Vec::with_capacity(extracted.len());
    let mut ordinals = Vec::with_capacity(extracted.len());
    for entity in extracted {
        // Content with nothing to index cannot be an entity, and failing the
        // whole file for it would hide every other entity. The hole keeps the
        // ordinal of everything after it intact.
        if !is_indexable_entity(&entity) {
            ordinals.push(None);
            continue;
        }
        let id = EntityId::new_with_source_map(
            file_id,
            &entity.content,
            &entity.source_range,
            entity.source_map.as_deref(),
        )?;
        let fragments = entity
            .fragments
            .into_iter()
            .enumerate()
            .map(|(ordinal, fragment)| {
                let ordinal = u32::try_from(ordinal).map_err(|_| {
                    EngineError::invalid_argument("fragment ordinal exceeds u32 limits")
                })?;
                Ok(EntityFragment {
                    id: FragmentId::new(&id, ordinal),
                    range: fragment.range,
                })
            })
            .collect::<Result<Vec<_>, EngineError>>()?;
        entities.push(
            Entity::new(
                id,
                file_id,
                entity.source_range,
                entity.content,
                entity.metadata,
                fragments,
            )?
            .with_source_map(entity.source_map)?,
        );
        ordinals.push(Some(entities.len() - 1));
    }
    Ok(BoundEntities { entities, ordinals })
}

fn mark_file_failed(
    storage: &dyn IndexStorage,
    file: &FileRecord,
    stage: &str,
    error: &EngineError,
) -> Result<String, EngineError> {
    let reason = collapse_whitespace(&format!("{stage}: {error}"));
    storage
        .mark_file_failed(file, &reason)
        .map_err(|mark_error| {
            EngineError::storage_failure(format!(
                "record failure for {}: {mark_error}; original={reason}",
                file.relative_path().display()
            ))
        })?;
    Ok(reason)
}

fn record_file_failed(stats: &mut IndexWriteStats, file: &FileRecord, reason: &str) {
    stats.files_failed += 1;
    stats.failed_files.push(file.relative_path().to_path_buf());
    stats.failed_reasons.push(reason.to_owned());
}

/// A path whose bytes are binary content leaves the index instead of failing
/// the workspace. Malformed text stays a failure, so it reaches `record_file_failed`.
fn skipped_candidate(file: FileRecord) -> PreparedCandidate {
    PreparedCandidate::Skipped {
        file,
        reason: SkippedFileReason::Binary,
    }
}

/// Keeps a skipped path in the index as a record with no content, so the next
/// status scan and diff see a file they already decided about.
fn record_file_skipped(storage: &dyn IndexStorage, file: &FileRecord) -> Result<(), EngineError> {
    storage.mark_file_skipped(file).map_err(|error| {
        EngineError::storage_failure(format!(
            "record skip for {}: {error}",
            file.relative_path().display()
        ))
    })
}

/// Counts a path whose bytes carry no indexable text. Skipped paths never
/// count as failures, so they leave the workspace ready.
fn note_skipped(
    stats: &mut IndexWriteStats,
    workspace: &Workspace,
    file: &FileRecord,
    reason: SkippedFileReason,
) {
    *stats
        .skipped_counts
        .entry(skip_reason_key(reason).to_owned())
        .or_default() += 1;
    if stats.skipped.len() < MAX_SKIPPED_FILE_SAMPLES {
        stats.skipped.push(SkippedFile {
            path: workspace.source_root().join(file.relative_path().as_path()),
            reason,
            size_bytes: Some(file.snapshot().size_bytes),
            limit_bytes: None,
        });
    }
}

struct EmbeddingBatchOutcome {
    outcomes: Vec<EmbeddedFileOutcome>,
    duration: Duration,
}

enum EmbeddedFileOutcome {
    Success {
        file: PreparedFile,
        vectors: Vec<Vec<f32>>,
    },
    Failed {
        file: PreparedFile,
        reason: String,
    },
}

type FragmentGroup<'a> = (
    &'a dyn IndexEmbeddingRuntime,
    Arc<EmbeddingScheduler>,
    Vec<usize>,
);

/// Store a mixed file only once every model has returned the vectors at its
/// assigned fragment ordinals. A content failure discards the entire file.
async fn embed_mixed_file(
    file: PreparedFile,
    groups: Vec<FragmentGroup<'_>>,
    signal: Option<CancellationToken>,
    progress: Option<IndexProgressReporter>,
) -> Result<EmbeddingBatchOutcome, ModelError> {
    let started = Instant::now();
    let mut vectors = vec![Vec::new(); file.fragments.len()];
    let mut failure = None;
    for (model, scheduler, ordinals) in groups {
        let fragments = ordinals.iter().map(|&i| &file.fragments[i]);
        match embed_file(
            fragments,
            model,
            &scheduler,
            signal.as_ref(),
            progress.clone(),
        )
        .await
        {
            Ok(embedding) if embedding.vectors.len() == ordinals.len() => {
                for (index, vector) in ordinals.into_iter().zip(embedding.vectors) {
                    vectors[index] = vector;
                }
            }
            Ok(_) => {
                return Err(ModelError::internal(
                    "model returned a different number of vectors than fragments",
                )
                .shared());
            }
            Err(error) if error.should_fail_fast() => return Err(error),
            Err(error) => {
                failure = Some(model_error_text(&error));
                break;
            }
        }
    }
    let outcome = match failure {
        Some(reason) => EmbeddedFileOutcome::Failed { file, reason },
        None => EmbeddedFileOutcome::Success { file, vectors },
    };
    Ok(EmbeddingBatchOutcome {
        outcomes: vec![outcome],
        duration: started.elapsed(),
    })
}

async fn embed_prepared_files(
    files: Vec<PreparedFile>,
    model: &dyn IndexEmbeddingRuntime,
    scheduler: Arc<EmbeddingScheduler>,
    signal: Option<CancellationToken>,
    progress: Option<IndexProgressReporter>,
) -> Result<EmbeddingBatchOutcome, ModelError> {
    let started = Instant::now();
    if files.len() == 1 && files[0].fragments.len() > model.info().model().max_batch_size() {
        let file = files.into_iter().next().expect("one prepared file");
        let outcome = match embed_file(
            &file.fragments,
            model,
            &scheduler,
            signal.as_ref(),
            progress,
        )
        .await
        {
            Ok(embedding) => EmbeddedFileOutcome::Success {
                file,
                vectors: embedding.vectors,
            },
            Err(error) if error.should_fail_fast() => return Err(error),
            Err(error) => EmbeddedFileOutcome::Failed {
                file,
                reason: model_error_text(&error),
            },
        };
        return Ok(EmbeddingBatchOutcome {
            outcomes: vec![outcome],
            duration: started.elapsed(),
        });
    }
    let contents = files
        .iter()
        .flat_map(|file| {
            file.fragments
                .iter()
                .map(|fragment| fragment.embedding_content.clone())
        })
        .collect::<Vec<_>>();
    report_embedding_progress(progress.as_ref(), &scheduler, describe_files(&files));
    let result = embed_with_retry(
        model,
        &contents,
        &scheduler,
        signal.as_ref(),
        progress.clone(),
    )
    .await;
    let outcomes = match result {
        Ok(embedding) => split_embedding(files, embedding),
        Err(error) if error.should_fail_fast() => return Err(error),
        Err(_) => {
            let mut outcomes = Vec::with_capacity(files.len());
            for file in files {
                match embed_file(
                    &file.fragments,
                    model,
                    &scheduler,
                    signal.as_ref(),
                    progress.clone(),
                )
                .await
                {
                    Ok(embedding) => outcomes.push(EmbeddedFileOutcome::Success {
                        file,
                        vectors: embedding.vectors,
                    }),
                    Err(error) if error.should_fail_fast() => return Err(error),
                    Err(error) => outcomes.push(EmbeddedFileOutcome::Failed {
                        file,
                        reason: model_error_text(&error),
                    }),
                }
            }
            outcomes
        }
    };
    Ok(EmbeddingBatchOutcome {
        outcomes,
        duration: started.elapsed(),
    })
}

fn split_embedding(
    files: Vec<PreparedFile>,
    embedding: EmbeddingResult,
) -> Vec<EmbeddedFileOutcome> {
    if embedding.vectors.len() != files.iter().map(|file| file.fragments.len()).sum::<usize>() {
        let reason = format!(
            "embedding returned {} vectors for {} fragments",
            embedding.vectors.len(),
            files.iter().map(|file| file.fragments.len()).sum::<usize>()
        );
        return files
            .into_iter()
            .map(|file| EmbeddedFileOutcome::Failed {
                file,
                reason: reason.clone(),
            })
            .collect();
    }

    let mut vectors = embedding.vectors.into_iter();
    files
        .into_iter()
        .map(|file| {
            let count = file.fragments.len();
            let file_vectors = vectors.by_ref().take(count).collect::<Vec<_>>();
            EmbeddedFileOutcome::Success {
                file,
                vectors: file_vectors,
            }
        })
        .collect()
}

async fn embed_file<'a>(
    fragments: impl IntoIterator<Item = &'a PreparedFragment>,
    model: &dyn IndexEmbeddingRuntime,
    scheduler: &EmbeddingScheduler,
    signal: Option<&CancellationToken>,
    progress: Option<IndexProgressReporter>,
) -> Result<EmbeddingResult, ModelError> {
    let fragments = fragments.into_iter().collect::<Vec<_>>();
    let maximum = model.info().model().max_batch_size();
    let batch_signal = signal.map_or_else(CancellationToken::new, CancellationToken::child_token);
    let mut running = FuturesUnordered::new();
    for (batch_index, fragments) in fragments.chunks(maximum).enumerate() {
        running.push(embed_fragment_batch(
            batch_index * maximum,
            fragments,
            model,
            scheduler,
            Some(&batch_signal),
            progress.clone(),
        ));
    }

    let mut batches = Vec::new();
    let mut first_error = None;
    while let Some(result) = running.next().await {
        match result {
            Ok(batch) => batches.push(batch),
            Err(error) => {
                if error.should_fail_fast() {
                    batch_signal.cancel();
                }
                if first_error.as_ref().is_none_or(|first: &ModelError| {
                    !first.should_fail_fast() && error.should_fail_fast()
                }) {
                    first_error = Some(error);
                }
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    batches.sort_by_key(|batch| batch.start);
    let mut vectors = Vec::with_capacity(fragments.len());
    let mut truncated = Vec::new();
    for batch in batches {
        vectors.extend(batch.embedding.vectors);
        truncated.extend(
            batch
                .embedding
                .truncated
                .into_iter()
                .map(|index| batch.start + index),
        );
    }
    Ok(EmbeddingResult { vectors, truncated })
}

struct FragmentBatchResult {
    start: usize,
    embedding: EmbeddingResult,
}

async fn embed_fragment_batch(
    start: usize,
    fragments: &[&PreparedFragment],
    model: &dyn IndexEmbeddingRuntime,
    scheduler: &EmbeddingScheduler,
    signal: Option<&CancellationToken>,
    progress: Option<IndexProgressReporter>,
) -> Result<FragmentBatchResult, ModelError> {
    let contents = fragments
        .iter()
        .map(|fragment| fragment.embedding_content.clone())
        .collect::<Vec<_>>();
    match embed_with_retry(model, &contents, scheduler, signal, progress.clone()).await {
        Ok(embedding) => Ok(FragmentBatchResult { start, embedding }),
        Err(error) if fragments.len() == 1 || error.should_fail_fast() => Err(error),
        Err(_) => {
            let mut vectors = Vec::with_capacity(fragments.len());
            let mut truncated = Vec::new();
            for (index, fragment) in fragments.iter().enumerate() {
                let embedding = embed_with_retry(
                    model,
                    std::slice::from_ref(&fragment.embedding_content),
                    scheduler,
                    signal,
                    progress.clone(),
                )
                .await
                .map_err(|error| {
                    error.wrap(
                        "Embedding fragment failed after one-by-one fallback",
                        Some(format!("fragmentId={}", fragment.fragment_id.as_str())),
                    )
                })?;
                let Some(vector) = embedding.vectors.into_iter().next() else {
                    return Err(ModelError::internal(
                        "embedding returned no vector for a fragment",
                    )
                    .shared());
                };
                vectors.push(vector);
                if !embedding.truncated.is_empty() {
                    truncated.push(index);
                }
            }
            Ok(FragmentBatchResult {
                start,
                embedding: EmbeddingResult { vectors, truncated },
            })
        }
    }
}

async fn embed_with_retry(
    model: &dyn IndexEmbeddingRuntime,
    contents: &[Vec<Content>],
    scheduler: &EmbeddingScheduler,
    signal: Option<&CancellationToken>,
    progress: Option<IndexProgressReporter>,
) -> Result<EmbeddingResult, ModelError> {
    let mut attempt = 0;
    loop {
        if signal.is_some_and(CancellationToken::is_cancelled) {
            return Err(ModelError::cancelled("embedding was cancelled"));
        }
        let permit = scheduler.acquire(contents.len(), signal).await?;
        let result = model
            .embed(
                contents,
                EmbeddingOptions {
                    purpose: EmbeddingPurpose::Document,
                    signal: signal.cloned(),
                    ..EmbeddingOptions::default()
                },
                progress.clone(),
            )
            .await;
        drop(permit);
        match result {
            Ok(result) => {
                scheduler.record_success();
                return Ok(result);
            }
            Err(error) => {
                let retry = classify_embedding_retry(&error);
                if !retry.retryable || attempt >= maximum_retry_attempts(retry) {
                    return Err(error);
                }
                let delay = retry_delay(attempt, retry);
                scheduler.record_retryable_failure(retry.rate_limited, delay);
                abortable_delay(delay, signal).await?;
                attempt += 1;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct RetryClassification {
    retryable: bool,
    rate_limited: bool,
    retry_after: Option<Duration>,
}

fn classify_embedding_retry(error: &ModelError) -> RetryClassification {
    RetryClassification {
        retryable: error.is_retryable(),
        rate_limited: error.is_rate_limited(),
        retry_after: error.retry_after(),
    }
}

fn maximum_retry_attempts(retry: RetryClassification) -> usize {
    if retry.rate_limited {
        EMBEDDING_RATE_LIMIT_MAX_RETRIES
    } else {
        EMBEDDING_TRANSIENT_MAX_RETRIES
    }
}

fn retry_delay(attempt: usize, retry: RetryClassification) -> Duration {
    if let Some(retry_after) = retry.retry_after {
        return retry_after;
    }
    let (base, maximum) = if retry.rate_limited {
        (
            EMBEDDING_RATE_LIMIT_RETRY_BASE_DELAY,
            EMBEDDING_RATE_LIMIT_RETRY_MAX_DELAY,
        )
    } else {
        (
            EMBEDDING_TRANSIENT_RETRY_BASE_DELAY,
            EMBEDDING_TRANSIENT_RETRY_MAX_DELAY,
        )
    };
    let multiplier = 1_u32
        .checked_shl(attempt.try_into().unwrap_or(u32::MAX))
        .unwrap_or(u32::MAX);
    let exponential = base.saturating_mul(multiplier);
    exponential
        .saturating_add(Duration::from_millis(pseudo_jitter()))
        .min(maximum)
}

async fn abortable_delay(
    duration: Duration,
    signal: Option<&CancellationToken>,
) -> Result<(), ModelError> {
    if duration.is_zero() {
        return Ok(());
    }
    if let Some(signal) = signal {
        tokio::select! {
            () = tokio::time::sleep(duration) => Ok(()),
            () = signal.cancelled() => Err(ModelError::cancelled("embedding was cancelled")),
        }
    } else {
        tokio::time::sleep(duration).await;
        Ok(())
    }
}

fn model_error_text(error: &ModelError) -> String {
    let mut parts = vec![error.code().to_owned()];
    parts.push(error.to_string());
    if let Some(context) = error.context() {
        parts.push(context.to_owned());
    }
    if let Some(cause) = error.cause() {
        parts.push(cause.to_owned());
    }
    parts.join(": ")
}

fn pseudo_jitter() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::from(duration.subsec_nanos()) % EMBEDDING_RETRY_JITTER_MILLIS
        })
}

#[derive(Clone, Copy)]
struct EmbeddingConcurrencyPolicy {
    initial: usize,
    minimum: usize,
    maximum: usize,
    adaptive: bool,
}

fn resolve_index_batch_policy(
    requested: Option<usize>,
    model: &dyn IndexEmbeddingRuntime,
) -> Result<EmbeddingConcurrencyPolicy, EngineError> {
    if requested == Some(0) {
        return resolve_embedding_policy(requested, model.concurrency_defaults());
    }
    let requested = crate::models::resolve_index_concurrency(
        Some(&model.info().model().reference()),
        requested,
    )
    .map_err(ModelError::into_engine_error)?;
    resolve_embedding_policy(
        model.batch_concurrency(requested),
        model.concurrency_defaults(),
    )
}

fn resolve_embedding_policy(
    requested: Option<usize>,
    defaults: EmbeddingConcurrencyDefaults,
) -> Result<EmbeddingConcurrencyPolicy, EngineError> {
    if requested == Some(0) {
        return Err(EngineError::invalid_argument(
            "embedding_concurrency must be greater than zero",
        ));
    }
    if let Some(requested) = requested {
        return Ok(EmbeddingConcurrencyPolicy {
            initial: requested,
            minimum: 1,
            maximum: requested,
            adaptive: requested > 1,
        });
    }

    let initial = defaults.initial.max(1);
    let maximum = defaults.maximum.max(initial);
    Ok(EmbeddingConcurrencyPolicy {
        initial,
        minimum: initial.min(4),
        maximum,
        adaptive: maximum > 1,
    })
}

struct EmbeddingScheduler {
    policy: EmbeddingConcurrencyPolicy,
    operation_budget: Option<Arc<Semaphore>>,
    batch_workers: usize,
    state: Mutex<SchedulerState>,
    notify: Notify,
}

struct SchedulerState {
    active: usize,
    current: usize,
    cooldown_until: Option<Instant>,
    retryable_failures: usize,
    success_streak: usize,
}

impl EmbeddingScheduler {
    fn new(
        policy: EmbeddingConcurrencyPolicy,
        operation_budget: Option<Arc<Semaphore>>,
        batch_workers: usize,
    ) -> Self {
        Self {
            policy,
            operation_budget,
            batch_workers,
            state: Mutex::new(SchedulerState {
                active: 0,
                current: policy.initial,
                cooldown_until: None,
                retryable_failures: 0,
                success_streak: 0,
            }),
            notify: Notify::new(),
        }
    }

    const fn task_concurrency(&self) -> usize {
        self.policy.maximum
    }

    async fn acquire(
        &self,
        input_count: usize,
        signal: Option<&CancellationToken>,
    ) -> Result<(SchedulerPermit<'_>, Option<SemaphorePermit<'_>>), ModelError> {
        let model_permit = self.acquire_model(signal).await?;
        let Some(budget) = &self.operation_budget else {
            return Ok((model_permit, None));
        };
        let workers = self
            .batch_workers
            .min(input_count)
            .clamp(1, Semaphore::MAX_PERMITS);
        let acquire = budget.acquire_many(u32::try_from(workers).unwrap_or(u32::MAX));
        let permit = match signal {
            Some(signal) => signal.run_until_cancelled(acquire).await.ok_or_else(|| {
                ModelError::cancelled("embedding was cancelled while waiting for capacity")
            })?,
            None => acquire.await,
        }
        .expect("index operation semaphore is never closed");
        Ok((model_permit, Some(permit)))
    }

    async fn acquire_model(
        &self,
        signal: Option<&CancellationToken>,
    ) -> Result<SchedulerPermit<'_>, ModelError> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if signal.is_some_and(CancellationToken::is_cancelled) {
                return Err(ModelError::cancelled(
                    "embedding was cancelled while waiting for capacity",
                ));
            }
            let cooldown = {
                let state = self.lock_state();
                state
                    .cooldown_until
                    .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
            };
            if let Some(duration) = cooldown {
                abortable_delay(duration, signal).await?;
                continue;
            }

            {
                let mut state = self.lock_state();
                if state.active < state.current {
                    state.active += 1;
                    return Ok(SchedulerPermit { scheduler: self });
                }
            }
            if let Some(signal) = signal {
                tokio::select! {
                    () = notified.as_mut() => {}
                    () = signal.cancelled() => {
                        return Err(ModelError::cancelled(
                            "embedding was cancelled while waiting for capacity",
                        ));
                    }
                }
            } else {
                notified.await;
            }
        }
    }

    fn release(&self) {
        let mut state = self.lock_state();
        state.active = state.active.saturating_sub(1);
        drop(state);
        self.notify.notify_waiters();
    }

    fn record_success(&self) {
        let mut state = self.lock_state();
        if !self.policy.adaptive || state.current >= self.policy.maximum {
            return;
        }
        state.success_streak += 1;
        if state.success_streak < EMBEDDING_SUCCESS_STREAK_MIN.max(state.current * 2) {
            return;
        }
        state.current += 1;
        state.success_streak = 0;
        drop(state);
        self.notify.notify_waiters();
    }

    fn record_retryable_failure(&self, rate_limited: bool, delay: Duration) {
        let mut state = self.lock_state();
        state.retryable_failures += 1;
        if rate_limited && !delay.is_zero() {
            let deadline = Instant::now() + delay;
            state.cooldown_until = Some(
                state
                    .cooldown_until
                    .map_or(deadline, |current| current.max(deadline)),
            );
        }
        if self.policy.adaptive {
            state.current = (state.current / 2).max(self.policy.minimum);
            state.success_streak = 0;
        }
    }

    fn snapshot(&self) -> IndexEmbeddingProgress {
        let state = self.lock_state();
        IndexEmbeddingProgress {
            concurrency: Some(state.current),
            max_concurrency: Some(self.policy.maximum),
            retryable_failures: Some(state.retryable_failures),
            ..IndexEmbeddingProgress::default()
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, SchedulerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct SchedulerPermit<'scheduler> {
    scheduler: &'scheduler EmbeddingScheduler,
}

impl Drop for SchedulerPermit<'_> {
    fn drop(&mut self) {
        self.scheduler.release();
    }
}

fn report_embedding_progress(
    reporter: Option<&IndexProgressReporter>,
    scheduler: &EmbeddingScheduler,
    detail: String,
) {
    if let Some(reporter) = reporter {
        reporter.report(IndexProgress {
            phase: IndexProgressPhase::Indexing,
            files_total: None,
            files_indexed: None,
            files_failed: None,
            detail: Some(detail),
            embedding: Some(scheduler.snapshot()),
        });
    }
}

fn report_indexing(
    context: &IndexingContext<'_>,
    stats: &IndexWriteStats,
    diff: &DiffPlan,
    progress_base: Option<ProgressBase>,
    detail: Option<String>,
    embedding: Option<IndexEmbeddingProgress>,
) {
    report(
        context,
        IndexProgress {
            phase: IndexProgressPhase::Indexing,
            files_total: Some(progress_base.map_or(diff.pending_count(), |base| base.files_total)),
            files_indexed: Some(
                progress_base.map_or(0, |base| base.files_succeeded)
                    + stats.files_indexed
                    + stats.files_failed,
            ),
            files_failed: Some(stats.files_failed),
            detail,
            embedding,
        },
    );
}

fn report(context: &IndexingContext<'_>, progress: IndexProgress) {
    if let Some(reporter) = &context.on_progress {
        reporter.report(progress);
    }
}

fn describe_files(files: &[PreparedFile]) -> String {
    match files {
        [] => "embedding 0 files".to_owned(),
        [file] => format!("embedding {}", file.file.relative_path().display()),
        [first, ..] => format!(
            "embedding {} files, starting with {}",
            files.len(),
            first.file.relative_path().display()
        ),
    }
}

fn validate_context(context: &IndexingContext<'_>) -> Result<(), EngineError> {
    if context.storage.is_read_only() {
        return Err(EngineError::invalid_argument(
            "indexing requires writable workspace storage",
        ));
    }
    if !context.workspace.index_enabled() {
        return Err(EngineError::invalid_argument(
            "indexing requires an enabled workspace",
        ));
    }
    crate::models::resolve_index_concurrency(None, context.embedding_concurrency)
        .map_err(ModelError::into_engine_error)?;
    Ok(())
}

fn host_root(workspace: &Workspace) -> Result<RootSpec, EngineError> {
    ScanPolicy::root_spec(
        workspace.source_root(),
        workspace.scan(),
        workspace
            .index()
            .descriptor()
            .and_then(image_byte_limit)
            .is_some(),
    )
}

async fn classify_files(
    workspace: &Workspace,
    files: Vec<DiscoveredFile>,
    stored: &[FileRecord],
    control: &TaskControl,
) -> Result<(Vec<ScannedFile>, Vec<SkippedFile>), EngineError> {
    let workspace = workspace.clone();
    let stored = stored.to_vec();
    let signal = control.cancellation.clone();
    tokio::task::spawn_blocking(move || {
        let mut skipped = Vec::new();
        let files = scanned_files(
            workspace.source_root(),
            workspace.scan().max_file_size_bytes(),
            workspace.index().descriptor().and_then(image_byte_limit),
            files,
            &stored,
            &mut skipped,
            &signal,
        )?;
        Ok((files, skipped))
    })
    .await
    .map_err(|error| EngineError::internal(format!("file classification worker failed: {error}")))?
}

fn image_byte_limit(index: &IndexDescriptor) -> Option<u64> {
    index.model_for(ContentKind::Image).map(|model| {
        model
            .max_image_bytes()
            .map_or(crate::extraction::MAX_IMAGE_BYTES, |size| {
                (size as u64).min(crate::extraction::MAX_IMAGE_BYTES)
            })
    })
}

fn primary_content_kind(formats: &[FileFormat]) -> ContentKind {
    if matches!(source_kind(formats), Some(SourceKind::Image(_))) {
        ContentKind::Image
    } else if crate::extraction::is_code_source(formats) {
        ContentKind::Code
    } else {
        ContentKind::Text
    }
}

#[derive(Default)]
pub(crate) struct PendingEmbeddings {
    pub(crate) kinds: BTreeSet<ContentKind>,
    pub(crate) replaced_files: Vec<FileId>,
}

/// Discover which outstanding files would actually produce fragments for an unapproved
/// destination. Execution checks consent again before acquiring the model.
#[allow(
    clippy::too_many_arguments,
    reason = "the preview uses the same scan rules and model limits as the index pass"
)]
pub(crate) fn pending_embeddings(
    root: &Path,
    scan: &crate::domain::ScanRules,
    index: &IndexDescriptor,
    changes: &[WorkspaceChange],
    stored: &[FileRecord],
    wanted: &BTreeSet<ContentKind>,
    track_replacements: bool,
    signal: Option<CancellationToken>,
) -> Result<PendingEmbeddings, EngineError> {
    let control = task_control(signal);
    let mut scope = ChangeScope::from_changes(root, changes)?;
    scope.include_unfinished(root, stored);
    let snapshot = zg_host_native::discover_sync(
        &ScanRequest {
            roots: vec![ScanPolicy::root_spec(
                root,
                scan,
                image_byte_limit(index).is_some(),
            )?],
            scope_paths: scope.scan_paths(),
        },
        &control,
    )
    .map_err(map_host_error)?;
    let files = scanned_files(
        root,
        scan.max_file_size_bytes(),
        image_byte_limit(index),
        snapshot.files,
        stored,
        &mut Vec::new(),
        &control.cancellation,
    )?;
    let pending = compute_diff(
        scope.filter_scanned(root, files),
        &scope.filter_stored(root, stored),
    );
    let mut kinds = BTreeSet::new();
    let mut replaced_files: Vec<_> = pending.deleted.iter().map(FileRecord::id).collect();
    for candidate in pending.candidates {
        throw_if_cancelled(Some(&control.cancellation))?;
        let previous = candidate.existing.as_ref().map(FileRecord::id);
        let Some(formats) = candidate.scanned.formats else {
            replaced_files.extend(previous);
            continue;
        };
        let kind = primary_content_kind(&formats);
        let needs_fragments = wanted.contains(&kind) && !kinds.contains(&kind);
        // A script can become plain text at the same path. A waiting query must
        // account for the old fragments even when the new kind is already approved.
        if !(needs_fragments || track_replacements && previous.is_some()) {
            continue;
        }
        let Some(source) = preview_source(&candidate.scanned.discovered, &control)? else {
            replaced_files.extend(previous);
            continue;
        };
        if candidate.kind == CandidateKind::Modified
            && candidate
                .existing
                .as_ref()
                .and_then(|record| record.snapshot().content_hash.as_deref())
                == Some(&sha256_hex(&source.bytes))
        {
            continue;
        }
        replaced_files.extend(previous);
        if !needs_fragments {
            continue;
        }
        preview_fragment_kinds(
            &mut kinds,
            wanted,
            candidate.scanned.relative_path,
            formats,
            source.bytes,
            &control.cancellation,
        )?;
        if &kinds == wanted {
            break;
        }
    }
    Ok(PendingEmbeddings {
        kinds,
        replaced_files,
    })
}

/// Preview the same content that extraction can turn into an embedding.
fn preview_fragment_kinds(
    kinds: &mut BTreeSet<ContentKind>,
    wanted: &BTreeSet<ContentKind>,
    path: SourcePath,
    formats: Vec<FileFormat>,
    bytes: Vec<u8>,
    signal: &CancellationToken,
) -> Result<(), EngineError> {
    match source_kind(&formats) {
        Some(SourceKind::Pdf) => {
            match crate::extraction::pdf::has_native_fragments(&bytes, path, signal) {
                Ok(true) => {
                    kinds.insert(ContentKind::Text);
                }
                Err(error) if error.code() == EngineError::CANCELLED => return Err(error),
                // Unreadable documents are reported by the indexing pass.
                Ok(false) | Err(_) => {}
            }
        }
        Some(SourceKind::Image(format)) => {
            if crate::extraction::prepare_image(bytes, format).is_ok() {
                kinds.insert(ContentKind::Image);
            }
        }
        Some(SourceKind::Text) => {
            if let Ok(text) = decode_index_text(&formats, &bytes) {
                let source = crate::extraction::TextSource {
                    relative_path: path,
                    text: text.into_owned(),
                    formats,
                };
                if let Ok(entities) =
                    crate::extraction::extract(&source, crate::extraction::ChunkOptions::default())
                {
                    kinds.extend(
                        entities
                            .iter()
                            .filter(|entity| is_indexable_entity(entity))
                            .map(|entity| entity.content.kind())
                            .filter(|kind| wanted.contains(kind)),
                    );
                }
            }
        }
        None => {}
    }
    Ok(())
}

fn preview_source(
    file: &DiscoveredFile,
    control: &TaskControl,
) -> Result<Option<HostSource>, EngineError> {
    match zg_host_native::read_batch_sync(
        &ReadBatchRequest {
            files: vec![file.clone()],
        },
        control,
    )
    .map_err(map_host_error)
    .and_then(|batch| checked_source(batch, file))
    {
        Ok(source) => Ok(Some(source)),
        Err(error) if [EngineError::CANCELLED, EngineError::INTERNAL].contains(&error.code()) => {
            Err(error)
        }
        Err(_) => Ok(None), // Indexing records a failed file and removes its old fragments.
    }
}

fn scanned_files(
    root: &Path,
    max_file_size: Option<u64>,
    image_limit: Option<u64>,
    files: Vec<DiscoveredFile>,
    stored: &[FileRecord],
    skipped: &mut Vec<SkippedFile>,
    signal: &CancellationToken,
) -> Result<Vec<ScannedFile>, EngineError> {
    let existing = stored
        .iter()
        .map(|file| (file.relative_path(), file))
        .collect::<HashMap<_, _>>();
    let mut scanned = Vec::with_capacity(files.len());
    throw_if_cancelled(Some(signal))?;
    for discovered in files {
        throw_if_cancelled(Some(signal))?;
        if discovered.root.as_path() != root {
            return Err(EngineError::invalid_argument(
                "discovered file must belong to the workspace root",
            ));
        }
        let relative_path = SourcePath::new(discovered.relative_path.clone())?;
        let id = existing.get(&relative_path).map(|file| file.id());
        let absolute_path = root.join(&relative_path);
        // A saved successful index proves support, but larger files still need
        // classification when their limit depends on the format. This also
        // handles returning from an explicit size limit to the default limits.
        let known_limit = max_file_size
            .unwrap_or(MIN_DEFAULT_FILE_SIZE_BYTES)
            .min(image_limit.unwrap_or(u64::MAX));
        if discovered.size_bytes <= known_limit
            && existing
                .get(&relative_path)
                .is_some_and(|file| file_is_unchanged(file, &discovered))
        {
            scanned.push(ScannedFile {
                id,
                relative_path,
                formats: None,
                discovered,
                detection_error: None,
            });
            continue;
        }
        let formats = match FileFormat::from_path(&absolute_path) {
            Ok(formats) => formats,
            Err(error) => {
                scanned.push(ScannedFile {
                    id,
                    relative_path,
                    formats: None,
                    discovered,
                    detection_error: Some(error),
                });
                continue;
            }
        };
        let kind = source_kind(&formats);
        let mut maximum = max_file_size.unwrap_or_else(|| default_file_size_limit(&formats));
        if matches!(kind, Some(SourceKind::Image(_)))
            && let Some(limit) = image_limit
        {
            maximum = maximum.min(limit);
        }
        let reason = match kind {
            Some(SourceKind::Image(format))
                if image_limit.is_none()
                    || !matches!(
                        format,
                        FileFormat::Png | FileFormat::Jpeg | FileFormat::Webp
                    ) =>
            {
                Some(SkippedFileReason::Unsupported)
            }
            None => Some(
                if formats
                    .iter()
                    .any(|format| format.categories().contains(&FileCategory::Binary))
                {
                    SkippedFileReason::Binary
                } else {
                    SkippedFileReason::Unsupported
                },
            ),
            Some(_) if discovered.size_bytes > maximum => Some(SkippedFileReason::TooLarge),
            Some(_) => None,
        };
        if let Some(reason) = reason {
            if skipped.len() < MAX_SKIPPED_FILE_SAMPLES {
                skipped.push(SkippedFile {
                    path: absolute_path,
                    reason,
                    size_bytes: Some(discovered.size_bytes),
                    limit_bytes: (reason == SkippedFileReason::TooLarge).then_some(maximum),
                });
            }
            continue;
        }
        scanned.push(ScannedFile {
            id,
            relative_path,
            formats: Some(formats),
            discovered,
            detection_error: None,
        });
    }
    Ok(scanned)
}

pub(super) fn default_file_size_limit(formats: &[FileFormat]) -> u64 {
    let has_category = |category| {
        formats
            .iter()
            .any(|format| format.categories().contains(&category))
    };
    if has_category(FileCategory::Image) {
        crate::extraction::MAX_IMAGE_BYTES
    } else if has_category(FileCategory::Data) {
        16 * 1024 * 1024
    } else if has_category(FileCategory::Code) {
        MIN_DEFAULT_FILE_SIZE_BYTES
    } else {
        256 * 1024 * 1024
    }
}

async fn read_source(
    scanner: &dyn WorkspaceScannerPort,
    control: &TaskControl,
    file: &DiscoveredFile,
) -> Result<HostSource, EngineError> {
    let sources = scanner
        .read_batch(
            &ReadBatchRequest {
                files: vec![file.clone()],
            },
            control,
        )
        .await
        .map_err(map_host_error)?;
    checked_source(sources, file)
}

fn checked_source(
    mut sources: Vec<HostSource>,
    file: &DiscoveredFile,
) -> Result<HostSource, EngineError> {
    if sources.len() != 1 {
        return Err(EngineError::internal(format!(
            "native scanner returned {} sources for one requested file",
            sources.len()
        )));
    }
    let source = sources.remove(0);
    if source.root != file.root || source.relative_path != file.relative_path {
        return Err(EngineError::internal(
            "native scanner returned bytes for a different source file",
        ));
    }
    if source.source_fingerprint != file.source_fingerprint
        || u64::try_from(source.bytes.len()).ok() != Some(file.size_bytes)
    {
        return Err(EngineError::resource_busy(format!(
            "source changed while being read: {}",
            file.relative_path.display()
        )));
    }
    Ok(source)
}

fn count_skips(
    native: &zg_host_native::SkippedByReason,
    classified: &[SkippedFile],
) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::from([
        ("empty".to_owned(), native.empty),
        ("too_large".to_owned(), native.too_large),
        ("unsupported".to_owned(), native.unsupported),
        ("binary".to_owned(), native.binary),
    ]);
    for file in classified {
        *counts
            .entry(skip_reason_key(file.reason).to_owned())
            .or_default() += 1;
    }
    counts
}

const fn skip_reason_key(reason: SkippedFileReason) -> &'static str {
    match reason {
        SkippedFileReason::Empty => "empty",
        SkippedFileReason::TooLarge => "too_large",
        SkippedFileReason::Unsupported => "unsupported",
        SkippedFileReason::Binary => "binary",
    }
}

fn collect_skips(
    diagnostics: &zg_host_native::ScanDiagnostics,
    classified: Vec<SkippedFile>,
) -> (Vec<SkippedFile>, std::collections::BTreeMap<String, usize>) {
    let counts = count_skips(&diagnostics.skipped_by_reason, &classified);
    let mut skipped = skipped_files(diagnostics);
    skipped.extend(classified);
    skipped.truncate(MAX_SKIPPED_FILE_SAMPLES);
    (skipped, counts)
}

fn skipped_files(diagnostics: &zg_host_native::ScanDiagnostics) -> Vec<SkippedFile> {
    diagnostics
        .skipped_samples
        .iter()
        .map(|skipped| SkippedFile {
            path: skipped.path.clone(),
            reason: match skipped.reason {
                zg_host_native::SkippedFileReason::Empty => SkippedFileReason::Empty,
                zg_host_native::SkippedFileReason::TooLarge => SkippedFileReason::TooLarge,
                zg_host_native::SkippedFileReason::Unsupported => SkippedFileReason::Unsupported,
                zg_host_native::SkippedFileReason::Binary => SkippedFileReason::Binary,
            },
            size_bytes: skipped.size_bytes,
            limit_bytes: skipped.limit_bytes,
        })
        .collect()
}

#[derive(Debug)]
enum ChangeScope {
    All,
    Paths(Vec<PathBuf>),
}

impl ChangeScope {
    fn from_changes(
        workspace_root: &Path,
        changes: &[WorkspaceChange],
    ) -> Result<Self, EngineError> {
        if changes.is_empty()
            || changes
                .iter()
                .any(|change| matches!(change, WorkspaceChange::Rescan))
        {
            return Ok(Self::All);
        }
        let mut paths = Vec::new();
        for change in changes {
            let path = match change {
                WorkspaceChange::Upsert(path)
                | WorkspaceChange::Delete(path)
                | WorkspaceChange::RescanDirectory(path)
                | WorkspaceChange::DeletePrefix(path) => path,
                WorkspaceChange::Rescan => continue,
            };
            let relative = if path.is_absolute() {
                path.strip_prefix(workspace_root).map_err(|_| {
                    EngineError::invalid_argument(
                        "changed path must stay within the workspace root",
                    )
                })?
            } else {
                path.as_path()
            };
            if relative
                .components()
                .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
            {
                return Err(EngineError::invalid_argument(
                    "changed path must stay within the workspace root",
                ));
            }
            paths.push(workspace_root.join(relative));
        }
        paths.sort();
        paths.dedup();
        Ok(Self::Paths(paths))
    }

    /// A scoped update also repairs interrupted writes from previous runs.
    fn include_unfinished(&mut self, root: &Path, files: &[FileRecord]) {
        if let Self::Paths(paths) = self {
            paths.extend(
                files
                    .iter()
                    .filter(|file| {
                        matches!(
                            file.index_status(),
                            FileIndexStatus::NotIndexed | FileIndexStatus::Deleting
                        )
                    })
                    .map(|file| root.join(file.relative_path())),
            );
            paths.sort();
            paths.dedup();
        }
    }

    fn contains(&self, path: &Path) -> bool {
        match self {
            Self::All => true,
            Self::Paths(paths) => paths
                .iter()
                .any(|scope| path == scope || path.starts_with(scope)),
        }
    }

    fn scan_paths(&self) -> Vec<PathBuf> {
        match self {
            Self::All => Vec::new(),
            Self::Paths(paths) => paths.clone(),
        }
    }

    fn filter_stored(&self, workspace_root: &Path, files: &[FileRecord]) -> Vec<FileRecord> {
        files
            .iter()
            .filter(|file| self.contains(&workspace_root.join(file.relative_path())))
            .cloned()
            .collect()
    }

    fn filter_scanned(&self, workspace_root: &Path, files: Vec<ScannedFile>) -> Vec<ScannedFile> {
        files
            .into_iter()
            .filter(|file| self.contains(&workspace_root.join(&file.relative_path)))
            .collect()
    }
}

fn task_control(signal: Option<CancellationToken>) -> TaskControl {
    TaskControl::new(signal.unwrap_or_default())
}

/// Reports the pass's cancellation as the engine's cancellation error. Every
/// phase that can run for a while — extraction batches, embedding queues, and
/// the cross-file resolution sweep — calls this at its own boundaries.
pub(crate) fn throw_if_cancelled(signal: Option<&CancellationToken>) -> Result<(), EngineError> {
    if signal.is_some_and(CancellationToken::is_cancelled) {
        Err(EngineError::cancelled("indexing was cancelled"))
    } else {
        Ok(())
    }
}

pub(crate) fn map_host_error(error: HostError) -> EngineError {
    match error {
        HostError::InvalidArgument { message, origin } => {
            host_engine_error(EngineError::INVALID_ARGUMENT, message, origin)
        }
        HostError::StorageFailure {
            component,
            message,
            origin,
        } => host_engine_error(
            EngineError::STORAGE_FAILURE,
            format!("{component} failed: {message}"),
            origin,
        ),
        HostError::Cancelled { message, origin } => {
            host_engine_error(EngineError::CANCELLED, message, origin)
        }
        HostError::DeadlineExceeded { message, origin } => {
            host_engine_error(EngineError::DEADLINE_EXCEEDED, message, origin)
        }
        HostError::ResourceClosed { message, origin } => {
            host_engine_error(EngineError::RESOURCE_CLOSED, message, origin)
        }
        HostError::Internal { message, origin } => {
            host_engine_error(EngineError::INTERNAL, message, origin)
        }
    }
}

fn host_engine_error(code: &'static str, message: String, origin: HostErrorSite) -> EngineError {
    EngineError::new_at(
        code,
        message,
        ErrorSite::new(origin.file(), origin.line(), origin.column()),
    )
}

fn build_index_result(
    passes: &[IndexPassResult],
    duration: Duration,
    timings: TimingCollector,
) -> IndexResult {
    let first = &passes[0];
    let final_pass = passes.last().expect("an index pass is always present");
    let (skipped, skipped_counts) = merge_skip_diagnostics(passes);
    IndexResult {
        files_scanned: first.files_scanned,
        files_added: passes.iter().map(|pass| pass.diff.added).sum(),
        files_modified: passes.iter().map(|pass| pass.diff.modified).sum(),
        files_pending: passes.iter().map(|pass| pass.diff.pending).sum(),
        files_deleted: passes.iter().map(|pass| pass.diff.deleted.len()).sum(),
        files_unchanged: first.diff.unchanged,
        files_failed: final_pass.stats.files_failed,
        warnings: Vec::new(),
        failed_files: final_pass
            .stats
            .failed_files
            .iter()
            .zip(&final_pass.stats.failed_reasons)
            .map(|(path, reason)| crate::api::info::result::FailedFile {
                path: path.clone(),
                reason: reason.clone(),
            })
            .collect(),
        entities_created: passes.iter().map(|pass| pass.stats.entities_created).sum(),
        duration_micros: duration.as_micros().try_into().unwrap_or(u64::MAX),
        timings: timings.entries,
        skipped,
        skipped_counts,
    }
}

/// Folds the skip diagnostics of every pass into the final result. A retry
/// pass reads the bytes a failed path holds *now*, so a file that turned
/// binary after the first read is only reported there; dropping its pass would
/// clear the failure without naming the skip. Each pass reports paths the other
/// cannot: a skipped path keeps no stored record, so it is never retried.
fn merge_skip_diagnostics(
    passes: &[IndexPassResult],
) -> (Vec<SkippedFile>, std::collections::BTreeMap<String, usize>) {
    let mut skipped = Vec::new();
    let mut skipped_counts = std::collections::BTreeMap::new();
    for pass in passes {
        skipped.extend(pass.skipped.iter().cloned());
        for (reason, count) in &pass.skipped_counts {
            *skipped_counts.entry(reason.clone()).or_default() += count;
        }
    }
    skipped.truncate(MAX_SKIPPED_FILE_SAMPLES);
    (skipped, skipped_counts)
}

#[derive(Default)]
struct TimingCollector {
    entries: Vec<TimingEntry>,
}

impl TimingCollector {
    fn record(&mut self, name: &str, duration: Duration, count: usize) {
        let duration_micros = duration.as_micros().try_into().unwrap_or(u64::MAX);
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.name == name) {
            entry.duration_micros = entry.duration_micros.saturating_add(duration_micros);
            entry.count = Some(entry.count.unwrap_or(0).saturating_add(count as u64));
        } else {
            self.entries.push(TimingEntry {
                name: name.to_owned(),
                duration_micros,
                count: Some(count.try_into().unwrap_or(u64::MAX)),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::extraction::{TextSource, extract_for_indexing, extract_without_graph};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use futures_util::FutureExt;
    use tempfile::tempdir;
    use tokio::time::sleep;
    use zg_host_native::NativeScanner;

    use crate::{
        EngineResult,
        api::index::progress::IndexProgressPhase,
        domain::{
            Content, IndexDescriptor,
            model::{EmbeddingMetric, EmbeddingModelInfo},
        },
    };

    use super::*;

    #[test]
    fn declaration_documentation_reaches_lexical_and_embedding_inputs() {
        let fixtures = [
            (
                FileFormat::Rust,
                "docs.rs",
                "#[doc = \"recallneedle\"]\n#[diagnostic::on_unimplemented(note = \"diagnostic_only\")]\npub trait Documented {}",
            ),
            (
                FileFormat::JavaScript,
                "docs.js",
                "/** recallneedle */\nexport const read = () => {};",
            ),
            (
                FileFormat::TypeScript,
                "docs.ts",
                "/** recallneedle */\nexport declare function read(): void;",
            ),
            (
                FileFormat::Go,
                "docs.go",
                "package demo\n// recallneedle\ntype Service struct {}",
            ),
        ];
        for (format, path, text) in fixtures {
            let source = TextSource {
                relative_path: SourcePath::new(path).expect("source path"),
                formats: vec![format],
                text: text.to_owned(),
            };
            let options = crate::extraction::ChunkOptions::default();
            let extracted = extract_for_indexing(&source, options).expect("extract code");
            let bound = bind_entities(FileId::new(42), extracted.fragments).expect("bind entities");
            assert_eq!(bound.entities.len(), 1, "{format:?}");
            let entity = &bound.entities[0];
            let Some(EntityMetadata::Code(metadata)) = entity.metadata() else {
                panic!("code metadata expected");
            };
            assert!(
                !metadata
                    .signature
                    .as_deref()
                    .expect("signature")
                    .contains("recallneedle")
            );
            let Content::Code(content) = entity.content() else {
                panic!("code content expected");
            };
            assert!(!content.contains("recallneedle"));
            let prepared =
                prepare_fragments(&bound.entities, options.max_chunk_chars).expect("index inputs");
            assert!(!prepared.is_empty());
            for item in prepared {
                assert!(item.fts_text.contains("recallneedle"), "{format:?}");
                let [Content::Code(embedding_text)] = item.embedding_content.as_slice() else {
                    panic!("code embedding expected");
                };
                assert!(embedding_text.contains("recallneedle"), "{format:?}");
                assert!(!item.fts_text.contains("diagnostic_only"));
                assert!(!embedding_text.contains("diagnostic_only"));
            }
        }
    }

    #[test]
    fn binding_preserves_complete_entities_and_independent_fragment_ids() {
        let source = TextSource {
            relative_path: SourcePath::new("README.md").expect("source path"),
            formats: vec![FileFormat::Markdown],
            text: format!("preamble\n\n# Heading\n\n{}", "source contents ".repeat(80)),
        };
        let options = crate::extraction::ChunkOptions {
            max_chunk_chars: Some(64),
            chunk_overlap_chars: Some(0),
        };
        let extracted = extract_for_indexing(&source, options).expect("extract markdown");
        let file_id = FileId::new(42);
        let bound = bind_entities(file_id, extracted.fragments.clone()).expect("bind entities");
        let mut reordered = extracted.fragments;
        reordered.reverse();
        for (index, entity) in reordered.iter_mut().enumerate() {
            entity.index = index + 100;
        }
        let mut rebound = bind_entities(file_id, reordered).expect("bind reordered entities");
        rebound.entities.reverse();
        assert_eq!(bound.entities, rebound.entities);
        let mut ids = HashSet::new();
        for entity in &bound.entities {
            assert!(ids.insert(entity.id().as_str()));
            for (ordinal, fragment) in entity.fragments().iter().enumerate() {
                assert!(ids.insert(fragment.id.as_str()));
                assert_eq!(
                    fragment.id.as_str(),
                    format!("{}{:08x}", entity.id().as_str(), ordinal)
                );
            }
            if let crate::domain::Range::Text(range) = entity.source_range() {
                assert_eq!(
                    entity.content(),
                    &Content::Text(
                        crate::utils::slice_text(
                            &source.text,
                            range.start_byte_offset(),
                            range.end_byte_offset()
                        )
                        .expect("source range")
                        .into()
                    )
                );
            }
        }
        let prepared =
            prepare_fragments(&bound.entities, options.max_chunk_chars).expect("embedding inputs");
        assert_eq!(
            prepared.len(),
            bound
                .entities
                .iter()
                .map(|entity| entity.fragments().len())
                .sum::<usize>()
        );
        let section = bound
            .entities
            .iter()
            .find(|entity| entity.fragments().len() > 1)
            .expect("long section");
        for item in prepared
            .iter()
            .filter(|item| &item.entity_id == section.id())
        {
            let [Content::Text(text)] = item.embedding_content.as_slice() else {
                panic!("text embedding")
            };
            assert!(text.starts_with("heading: "));
            assert!(crate::utils::utf16_len(text) <= 64);
        }
    }

    #[test]
    fn entities_without_indexable_content_leave_their_ordinal_behind() {
        let file_id = FileId::new(42);
        let fragment = || vec![crate::extraction::ExtractedEntityFragment { range: Range::Full }];
        let blank = ExtractedEntity {
            index: 0,
            source_range: Range::Full,
            content: Content::Code("  \n".into()),
            metadata: None,
            fragments: fragment(),
            source_map: None,
        };
        let kept = ExtractedEntity {
            index: 1,
            source_range: Range::Full,
            content: Content::Code("fn kept() {}".into()),
            metadata: None,
            fragments: fragment(),
            source_map: None,
        };
        let bound = bind_entities(file_id, vec![blank, kept]).expect("blank entity is not fatal");
        assert_eq!(bound.entities.len(), 1);
        assert!(bound.get(0).is_none());
        let kept_id = bound.get(1).expect("kept entity").id().as_str().to_owned();
        // The graph addresses entities by extraction ordinal, so the surviving
        // entity must still answer for ordinal 1 after ordinal 0 left.
        let graph = crate::extraction::PartitionedGraph {
            head_fragment_indices: vec![0, 1],
            ..crate::extraction::PartitionedGraph::default()
        };
        let assembled = graph_assembly::assemble_file_graph(
            &file_id.get().to_string(),
            FileFormat::Rust,
            &graph,
            &bound,
        );
        assert_eq!(assembled.nodes.len(), 1);
        assert_eq!(assembled.nodes[0].id, kept_id);
    }

    fn skipped_sample(path: &str, reason: SkippedFileReason) -> SkippedFile {
        SkippedFile {
            path: PathBuf::from(path),
            reason,
            size_bytes: Some(16),
            limit_bytes: None,
        }
    }

    #[test]
    fn a_retry_pass_contributes_the_skips_it_discovers() {
        // The path failed the first read, so the first pass named it as a
        // failure and nothing else; by the retry its bytes hold binary content.
        let first = IndexPassResult {
            files_scanned: 2,
            diff: DiffPlan::default(),
            stats: IndexWriteStats {
                files_failed: 1,
                failed_files: vec![PathBuf::from("late.js")],
                failed_reasons: vec!["read failed".to_owned()],
                ..IndexWriteStats::default()
            },
            skipped: Vec::new(),
            skipped_counts: std::collections::BTreeMap::default(),
        };
        let retry = IndexPassResult {
            files_scanned: 1,
            diff: DiffPlan::default(),
            stats: IndexWriteStats::default(),
            skipped: vec![skipped_sample(
                "/workspace/late.js",
                SkippedFileReason::Binary,
            )],
            skipped_counts: [("binary".to_owned(), 1)].into_iter().collect(),
        };

        let result =
            build_index_result(&[first, retry], Duration::ZERO, TimingCollector::default());

        assert_eq!(result.files_failed, 0, "the retry cleared the failure");
        assert_eq!(result.skipped_counts.get("binary"), Some(&1), "{result:?}");
        let samples = result
            .skipped
            .iter()
            .map(|file| (file.path.clone(), file.reason))
            .collect::<Vec<_>>();
        assert_eq!(
            samples,
            vec![(
                PathBuf::from("/workspace/late.js"),
                SkippedFileReason::Binary
            )],
            "{result:?}"
        );
    }

    #[test]
    fn skip_diagnostics_accumulate_across_passes_within_the_sample_bound() {
        let pass =
            |reason: SkippedFileReason, count: usize, samples: Vec<SkippedFile>| IndexPassResult {
                files_scanned: 0,
                diff: DiffPlan::default(),
                stats: IndexWriteStats::default(),
                skipped: samples,
                skipped_counts: [(skip_reason_key(reason).to_owned(), count)]
                    .into_iter()
                    .collect(),
            };
        let passes = vec![
            pass(
                SkippedFileReason::Binary,
                3,
                (0..MAX_SKIPPED_FILE_SAMPLES)
                    .map(|index| {
                        skipped_sample(
                            &format!("/workspace/bin{index}.png"),
                            SkippedFileReason::Binary,
                        )
                    })
                    .collect(),
            ),
            pass(
                SkippedFileReason::Empty,
                1,
                vec![skipped_sample(
                    "/workspace/blank.rs",
                    SkippedFileReason::Empty,
                )],
            ),
        ];

        let (skipped, counts) = merge_skip_diagnostics(&passes);

        assert_eq!(counts.get("binary"), Some(&3));
        assert_eq!(counts.get("empty"), Some(&1));
        assert_eq!(skipped.len(), MAX_SKIPPED_FILE_SAMPLES);
    }

    fn scanned_bytes(path: &str, size_bytes: u64) -> ScannedFile {
        ScannedFile {
            id: Some(FileId::new(7)),
            relative_path: SourcePath::new(path).expect("source path"),
            formats: Some(vec![FileFormat::JavaScript]),
            discovered: DiscoveredFile {
                root: PathBuf::from("/workspace"),
                relative_path: PathBuf::from(path),
                size_bytes,
                modified_epoch_ms: Some(1_000),
                source_fingerprint: "fingerprint".to_owned(),
            },
            detection_error: None,
        }
    }

    fn skipped_record(path: &str, size_bytes: u64) -> FileRecord {
        FileRecord::new(
            FileId::new(7),
            SourcePath::new(path).expect("source path"),
            FileSnapshot {
                size_bytes,
                modified_epoch_ms: Some(1_000),
                content_hash: Some("content-hash".to_owned()),
            },
            FileIndexStatus::Skipped,
        )
        .expect("skipped record")
    }

    #[test]
    fn a_skipped_record_answers_for_the_bytes_it_read() {
        let stored = [skipped_record("binary.js", 16)];

        let plan = compute_diff(vec![scanned_bytes("binary.js", 16)], &stored);
        assert_eq!(plan.unchanged, 1);
        assert_eq!(plan.added, 0);
        assert!(plan.candidates.is_empty());

        // New bytes mean the skip no longer describes the file, so the path
        // comes back as work for the next pass.
        let plan = compute_diff(vec![scanned_bytes("binary.js", 17)], &stored);
        assert_eq!(plan.modified, 1);
        assert_eq!(plan.unchanged, 0);
        assert_eq!(plan.candidates.len(), 1);
        assert_eq!(plan.candidates[0].kind, CandidateKind::Modified);
    }

    #[derive(Default)]
    struct MemoryStorage {
        files: Mutex<Vec<FileRecord>>,
        graphs: Mutex<HashMap<FileId, FileGraphResult>>,
        entries: Mutex<HashMap<FileId, Vec<IndexedFragment>>>,
        identities: Mutex<HashMap<PathBuf, FileId>>,
        resolved_paths: Mutex<Vec<Vec<PathBuf>>>,
        finalized: AtomicUsize,
        failed_markers: AtomicUsize,
        fail_replacements_once: Mutex<HashSet<FileId>>,
        fail_snapshot_updates: AtomicBool,
        snapshot_update_failed: Notify,
        graph_enabled: bool,
    }

    impl MemoryStorage {
        /// A store that accepts walk-time graphs, mirroring a production store
        /// opened with graph storage enabled.
        fn with_graph() -> Self {
            Self {
                graph_enabled: true,
                ..Self::default()
            }
        }
    }

    #[tokio::test]
    async fn graph_assembly_follows_the_workspace_graph_setting() {
        let directory = tempdir().expect("workspace");
        std::fs::write(
            directory.path().join("lib.rs"),
            "fn caller() { callee(); }\nfn callee() {}\n",
        )
        .expect("source");
        let plain_workspace = workspace(directory.path());
        assert!(
            !plain_workspace
                .index()
                .descriptor()
                .is_some_and(IndexDescriptor::graph_indexing),
            "graph indexing stays off until a workspace opts in"
        );
        let model = ConcurrentModel::new();

        // A store without graph storage accepts the file and records nothing.
        let disabled = MemoryStorage::default();
        index_once(&plain_workspace, &disabled, &model).await;
        assert_empty_graph(&disabled, "a store without graph storage");

        // The workspace setting, not the store's capability, decides: a
        // graph-capable store still receives nothing while the switch is off.
        let capable_but_off = MemoryStorage::with_graph();
        index_once(&plain_workspace, &capable_but_off, &model).await;
        assert_empty_graph(
            &capable_but_off,
            "a graph-capable store while the setting is off",
        );

        // Only an opted-in workspace walks for a graph and stores it.
        let enabled = MemoryStorage::with_graph();
        let graph_workspace = with_graph_indexing(&workspace(directory.path()), true);
        index_once(&graph_workspace, &enabled, &model).await;
        let stored = enabled.graphs.lock().expect("stored graphs");
        let graph = stored.values().next().expect("committed file graph");
        assert_ne!(
            graph,
            &FileGraphResult::default(),
            "walk-time graph must reach a store that accepts graphs"
        );
        assert!(
            graph
                .nodes
                .iter()
                .any(|node| node.name.as_deref() == Some("callee")),
            "the walk must report the called symbol as a node: {graph:?}"
        );
        assert!(
            graph
                .edges
                .iter()
                .any(|edge| edge.kind == crate::domain::GraphEdgeKind::Calls)
                || graph
                    .pending_refs
                    .iter()
                    .any(|reference| reference.ref_name == "callee"),
            "the walk must report the call to callee as an edge or a pending ref: {graph:?}"
        );
    }

    struct TestModels<'a>(&'a [&'a dyn IndexEmbeddingRuntime]);

    impl IndexModelProvider for TestModels<'_> {
        fn acquire(&self, reference: &str) -> Result<&dyn IndexEmbeddingRuntime, EngineError> {
            self.0
                .iter()
                .copied()
                .find(|model| model.info().model().reference() == reference)
                .ok_or_else(|| EngineError::invalid_argument("missing test model"))
        }
    }

    async fn index_once(
        workspace: &Workspace,
        storage: &MemoryStorage,
        model: &dyn IndexEmbeddingRuntime,
    ) {
        index_workspace(&IndexingContext {
            workspace,
            storage,
            scanner: &RecordingScanner::new(),
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        })
        .await
        .expect("index workspace");
    }

    #[derive(Clone)]
    struct FixturePdf {
        calls: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
    }

    #[async_trait]
    impl crate::extraction::pdf::PdfExtractionPort for FixturePdf {
        async fn convert(
            &self,
            path: SourcePath,
            bytes: Arc<[u8]>,
            _signal: CancellationToken,
            _progress: Option<Arc<dyn Fn(crate::domain::model::ModelProgress) + Send + Sync>>,
        ) -> Result<
            crate::extraction::pdf::PdfMarkdownSource,
            crate::extraction::pdf::PdfExtractionError,
        > {
            self.calls.fetch_add(1, Ordering::AcqRel);
            if self.fail.load(Ordering::Acquire) {
                return Err(crate::extraction::pdf::PdfExtractionError::Runtime(
                    EngineError::internal("PDFium runtime unavailable"),
                ));
            }
            if bytes.ends_with(b"document-failure") {
                return Err(EngineError::invalid_argument("page 2 could not be parsed").into());
            }
            let text = if bytes.ends_with(b"no-native-text") {
                String::new()
            } else {
                "# Recovery\n\nWait five minutes before retrying.".to_owned()
            };
            let source_map = crate::domain::PdfSourceMap {
                markdown_start: 0,
                text_len: text.len(),
                parts: vec![crate::domain::PdfSourcePart {
                    range: 0..text.len(),
                    block: crate::domain::PdfBlock {
                        page: 3,
                        id: 2,
                        page_width: 612.0,
                        page_height: 792.0,
                        bbox: None,
                    },
                }],
            };
            let source_map = if text.is_empty() {
                crate::domain::PdfSourceMap {
                    parts: Vec::new(),
                    ..source_map
                }
            } else {
                source_map
            };
            Ok(crate::extraction::pdf::PdfMarkdownSource {
                warnings: if bytes.ends_with(b"native-fallback") {
                    vec![format!(
                        "{}: page 3: using native PDF text without layout filtering",
                        path.display()
                    )]
                } else {
                    Vec::new()
                },
                text: TextSource {
                    relative_path: path,
                    formats: vec![FileFormat::Pdf],
                    text,
                },
                source_map,
            })
        }
    }

    #[tokio::test]
    async fn pdf_indexing_reuses_unchanged_binary_and_refreshes_modified_content() {
        let directory = tempdir().expect("valid test fixture");
        let path = directory.path().join("manual.pdf");
        std::fs::write(&path, b"%PDF-1.7\nfixture").expect("valid test fixture");
        let (workspace, text, code) = routed_workspace(directory.path());
        let storage = MemoryStorage::default();
        let scanner = RecordingScanner::new();
        let pdf = FixturePdf {
            calls: Arc::new(AtomicUsize::new(0)),
            fail: Arc::new(AtomicBool::new(false)),
        };
        let extractor = crate::extraction::ExtractionService::with_pdf(pdf.clone());
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &extractor,
            models: &TestModels(&[&text, &code]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        let first = index_workspace(&context).await.expect("valid test fixture");
        assert_eq!(first.entities_created, 1);
        assert_eq!(first.files_failed, 0);
        assert!(
            storage
                .entries
                .lock()
                .expect("valid test fixture")
                .values()
                .flatten()
                .any(|entry| entry.kind == ContentKind::Text
                    && entry.fts_text.contains("Wait five minutes"))
        );
        assert_eq!(text.prepare_calls.load(Ordering::Acquire), 1);
        assert_eq!(code.prepare_calls.load(Ordering::Acquire), 0);
        let again = index_workspace(&context).await.expect("valid test fixture");
        assert_eq!(again.entities_created, 0);
        assert_eq!(pdf.calls.load(Ordering::Acquire), 1);
        std::fs::write(&path, b"%PDF-1.7\nmodified fixture with different size")
            .expect("valid test fixture");
        index_workspace(&context).await.expect("valid test fixture");
        assert_eq!(pdf.calls.load(Ordering::Acquire), 2);
        let stored = storage.list_files().expect("valid test fixture");
        assert_eq!(
            stored[0].snapshot().content_hash.as_deref(),
            Some(sha256_hex(&std::fs::read(&path).expect("valid test fixture")).as_str())
        );

        std::fs::write(path, b"%PDF-1.7\nno-native-text").expect("scan-only PDF");
        let empty = index_workspace(&IndexingContext {
            models: &TestModels(&[]),
            ..context
        })
        .await
        .expect("empty PDFs require no embedding model");
        assert_eq!((empty.entities_created, empty.files_failed), (0, 0));
        assert!(
            empty
                .warnings
                .iter()
                .any(|w| w.contains("no searchable native text"))
        );
        assert!(
            storage
                .entries
                .lock()
                .expect("stored fragments")
                .values()
                .all(Vec::is_empty)
        );
    }

    #[tokio::test]
    async fn pdf_shared_runtime_failure_is_isolated_and_recovers_on_next_operation() {
        let directory = tempdir().expect("valid test fixture");
        for name in ["one.pdf", "two.pdf"] {
            std::fs::write(directory.path().join(name), b"%PDF-1.7\nfixture")
                .expect("valid test fixture");
        }
        let workspace = workspace(directory.path());
        let storage = MemoryStorage::default();
        let scanner = RecordingScanner::new();
        let model = ConcurrentModel::new();
        let pdf = FixturePdf {
            calls: Arc::new(AtomicUsize::new(0)),
            fail: Arc::new(AtomicBool::new(true)),
        };
        let extractor = crate::extraction::ExtractionService::with_pdf(pdf.clone());
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &extractor,
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        std::fs::write(
            directory.path().join("healthy.md"),
            "# Healthy\n\nSearchable text",
        )
        .expect("fixture");
        let failed = index_workspace(&context)
            .await
            .expect("other files continue");
        assert_eq!(failed.files_failed, 2);
        assert_eq!(failed.entities_created, 1);
        assert_eq!(pdf.calls.load(Ordering::Acquire), 1);
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 1);
        pdf.fail.store(false, Ordering::Release);
        let result = index_workspace(&context).await.expect("valid test fixture");
        assert_eq!(result.files_failed, 0);
        assert_eq!(result.entities_created, 2);
    }

    #[tokio::test]
    async fn pdf_document_failure_and_empty_text_do_not_block_other_files() {
        let directory = tempdir().expect("fixture");
        for (name, bytes) in [
            ("broken.pdf", b"%PDF-1.7\ndocument-failure".as_slice()),
            ("empty.pdf", b"%PDF-1.7\nno-native-text"),
            ("healthy.pdf", b"%PDF-1.7\nnative-fallback"),
        ] {
            std::fs::write(directory.path().join(name), bytes).expect("fixture");
        }
        std::fs::write(
            directory.path().join("healthy.md"),
            "# Healthy\n\nIndependent markdown.",
        )
        .expect("fixture");
        let workspace = workspace(directory.path());
        let storage = MemoryStorage::default();
        let scanner = RecordingScanner::new();
        let model = ConcurrentModel::new();
        let pdf = FixturePdf {
            calls: Arc::new(AtomicUsize::new(0)),
            fail: Arc::new(AtomicBool::new(false)),
        };
        let extractor = crate::extraction::ExtractionService::with_pdf(pdf.clone());
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &extractor,
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        let result = index_workspace(&context).await.expect("isolated failure");
        assert_eq!(result.files_failed, 1);
        assert_eq!(result.entities_created, 2);
        assert_eq!(result.failed_files[0].path, Path::new("broken.pdf"));
        assert!(result.failed_files[0].reason.contains("page 2"));
        assert_eq!(result.warnings.len(), 2);
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("empty.pdf")
                    && warning.contains("no searchable native text"))
        );
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("healthy.pdf")
                    && warning.contains("without layout filtering"))
        );
        let files = storage.list_files().expect("files");
        assert_eq!(
            files
                .iter()
                .filter(|file| file.index_status().is_indexed())
                .count(),
            3
        );
        let empty = files
            .iter()
            .find(|file| file.relative_path().as_ref() == Path::new("empty.pdf"))
            .expect("empty file");
        assert_eq!(empty.index_status().entity_count(), 0);
    }

    /// Asserts the file was indexed but no graph reached the store.
    fn assert_empty_graph(storage: &MemoryStorage, store: &str) {
        assert_eq!(
            storage.files.lock().expect("stored files").len(),
            1,
            "{store}: a graph-free workspace still indexes every file"
        );
        assert!(
            !storage
                .entries
                .lock()
                .expect("stored entries")
                .values()
                .all(Vec::is_empty),
            "{store}: graph-free indexing must still store code fragments"
        );
        assert_eq!(
            storage
                .graphs
                .lock()
                .expect("stored graphs")
                .values()
                .next()
                .expect("committed file graph"),
            &FileGraphResult::default(),
            "{store}: no graph may be stored"
        );
    }

    #[test]
    fn prepared_content_and_fts_stay_with_their_fragment_vectors_at_commit() {
        use crate::domain::{ByteRange, MarkdownMetadata};

        let bodies = [" 中😀\0\r\n", "尾巴\n"];
        let file_id = FileId::new(42);
        let content = Content::Text(bodies.concat());
        let entity_id = EntityId::new(file_id, &content, &Range::Full).expect("entity id");
        let entity = Entity::new(
            entity_id.clone(),
            file_id,
            Range::Full,
            content,
            Some(EntityMetadata::Markdown(MarkdownMetadata {
                heading: Some("Heading".into()),
                scope: Some("Parent".into()),
                level: Some(2),
            })),
            vec![
                EntityFragment {
                    id: FragmentId::new(&entity_id, 0),
                    range: Range::Byte(ByteRange::new(0, 11).expect("first range")),
                },
                EntityFragment {
                    id: FragmentId::new(&entity_id, 1),
                    range: Range::Byte(ByteRange::new(11, 18).expect("second range")),
                },
            ],
        )
        .expect("entity");
        let entities = vec![entity];
        let fragments = prepare_fragments(&entities, None).expect("prepare both projections");
        for (fragment, body) in fragments.iter().zip(bodies) {
            assert_eq!(fragment.fts_text, format!("Heading\nParent\n{body}\n"));
            let [Content::Text(embedding)] = fragment.embedding_content.as_slice() else {
                panic!("text embedding");
            };
            assert!(embedding.starts_with("heading: Heading\n"));
            assert!(embedding.ends_with(body));
            assert_eq!(fragment.kind, ContentKind::Text);
        }
        let storage = MemoryStorage::default();
        let graph = FileGraphResult {
            pending_refs: vec![crate::domain::PendingRef {
                owner_id: format!("f{}", file_id.get()),
                ref_name: "target".into(),
                receiver_name: None,
                ref_kind: crate::domain::GraphEdgeKind::Calls,
                arity: None,
                line: 1,
                column: 0,
                status: crate::domain::PendingRefStatus::Pending,
                metadata: std::collections::BTreeMap::new(),
            }],
            ..FileGraphResult::default()
        };
        let prepared = PreparedFile {
            file: FileRecord::new(
                file_id,
                SourcePath::new("file.md").expect("path"),
                FileSnapshot {
                    size_bytes: 18,
                    modified_epoch_ms: None,
                    content_hash: Some(sha256_hex(bodies.concat().as_bytes())),
                },
                FileIndexStatus::NotIndexed,
            )
            .expect("file record"),
            entities,
            fragments,
            graph: graph.clone(),
        };
        let vectors = vec![vec![1.0, 0.0], vec![0.0, 1.0]];
        commit_file(
            &storage,
            prepared,
            vectors.clone(),
            &mut IndexWriteStats::default(),
        )
        .expect("commit prepared fragments");
        assert_eq!(
            storage.graphs.lock().expect("stored graph")[&file_id],
            graph
        );
        let entries = storage.entries.lock().expect("stored entries");
        for (((entry, body), vector), ordinal) in entries[&file_id]
            .iter()
            .zip(bodies)
            .zip(vectors)
            .zip(0_u32..)
        {
            assert_eq!(entry.entity_id, entity_id);
            assert_eq!(entry.fragment_id, FragmentId::new(&entity_id, ordinal));
            assert_eq!(entry.kind, ContentKind::Text);
            assert_eq!(entry.vector, vector);
            assert_eq!(entry.fts_text, format!("Heading\nParent\n{body}\n"));
        }
    }

    impl IndexStorage for MemoryStorage {
        fn graph_enabled(&self) -> bool {
            self.graph_enabled
        }

        fn is_read_only(&self) -> bool {
            false
        }

        fn resolve_file_ids(&self, paths: &[PathBuf]) -> EngineResult<Vec<FileId>> {
            self.resolved_paths
                .lock()
                .expect("record allocation")
                .push(paths.to_vec());
            let mut identities = self
                .identities
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            paths
                .iter()
                .map(|path| {
                    if let Some(id) = identities.get(path) {
                        return Ok(*id);
                    }
                    let id = FileId::new(u32::try_from(identities.len()).expect("fixture ID"));
                    identities.insert(path.clone(), id);
                    Ok(id)
                })
                .collect()
        }

        fn list_files(&self) -> EngineResult<Vec<FileRecord>> {
            Ok(self
                .files
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone())
        }

        fn replace_file(
            &self,
            file: &FileRecord,
            entities: &[Entity],
            entries: &[IndexedFragment],
            graph: &FileGraphResult,
        ) -> EngineResult<()> {
            if self
                .fail_replacements_once
                .lock()
                .expect("failure injection")
                .remove(&file.id())
            {
                return Err(EngineError::storage_failure("injected replacement failure"));
            }
            self.graphs
                .lock()
                .expect("stored graphs")
                .insert(file.id(), graph.clone());
            let mut stored = file.clone();
            stored.set_index_status(FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: entities.len() as u64,
            })?;
            self.entries
                .lock()
                .expect("stored entries")
                .insert(file.id(), entries.to_vec());
            let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = files
                .iter_mut()
                .find(|existing| existing.id() == stored.id())
            {
                *existing = stored;
            } else {
                files.push(stored);
            }
            Ok(())
        }

        fn update_file_snapshot(&self, file: &FileRecord) -> EngineResult<()> {
            if self.fail_snapshot_updates.load(Ordering::Acquire) {
                self.snapshot_update_failed.notify_one();
                return Err(EngineError::storage_failure(
                    "injected snapshot update failure",
                ));
            }
            let mut files = self.files.lock().expect("files");
            let stored = files
                .iter_mut()
                .find(|stored| stored.id() == file.id())
                .expect("existing file");
            stored.set_snapshot(file.snapshot().clone())
        }

        fn mark_file_failed(&self, file: &FileRecord, error: &str) -> EngineResult<()> {
            self.failed_markers.fetch_add(1, Ordering::AcqRel);
            self.graphs
                .lock()
                .expect("stored graphs")
                .remove(&file.id());
            self.entries
                .lock()
                .expect("stored entries")
                .remove(&file.id());
            let mut stored = file.clone();
            stored.set_index_status(FileIndexStatus::Failed {
                error: error.to_owned(),
            })?;
            let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = files
                .iter_mut()
                .find(|existing| existing.id() == stored.id())
            {
                *existing = stored;
            } else {
                files.push(stored);
            }
            Ok(())
        }

        fn mark_file_skipped(&self, file: &FileRecord) -> EngineResult<()> {
            self.graphs
                .lock()
                .expect("stored graphs")
                .remove(&file.id());
            self.entries
                .lock()
                .expect("stored entries")
                .remove(&file.id());
            let mut stored = file.clone();
            stored.set_index_status(FileIndexStatus::Skipped)?;
            let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = files
                .iter_mut()
                .find(|existing| existing.id() == stored.id())
            {
                *existing = stored;
            } else {
                files.push(stored);
            }
            Ok(())
        }

        fn delete_file(&self, file_id: FileId) -> EngineResult<()> {
            self.graphs.lock().expect("stored graphs").remove(&file_id);
            self.entries
                .lock()
                .expect("stored entries")
                .remove(&file_id);
            self.files
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|file| file.id() != file_id);
            Ok(())
        }

        fn finalize_writes(&self) -> EngineResult<()> {
            self.finalized.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
    }

    struct RecordingScanner {
        inner: NativeScanner,
        requests: Mutex<Vec<ScanRequest>>,
        reads: AtomicUsize,
        cancel_reads: AtomicBool,
    }

    impl RecordingScanner {
        fn new() -> Self {
            Self {
                inner: NativeScanner::default(),
                requests: Mutex::new(Vec::new()),
                reads: AtomicUsize::new(0),
                cancel_reads: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl WorkspaceScannerPort for RecordingScanner {
        async fn discover(
            &self,
            request: &ScanRequest,
            control: &TaskControl,
        ) -> Result<ScanSnapshot, HostError> {
            self.requests
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(request.clone());
            self.inner.discover(request, control).await
        }

        async fn read_batch(
            &self,
            request: &ReadBatchRequest,
            control: &TaskControl,
        ) -> Result<Vec<HostSource>, HostError> {
            self.reads.fetch_add(1, Ordering::AcqRel);
            if self.cancel_reads.load(Ordering::Acquire) {
                return Err(HostError::cancelled("cancelled while reading source"));
            }
            self.inner.read_batch(request, control).await
        }
    }

    struct ConcurrentModel {
        info: EmbeddingModelInfo,
        batch_limit: Option<usize>,
        prepare_calls: AtomicUsize,
        prepare_failures: AtomicUsize,
        calls: AtomicUsize,
        active: AtomicUsize,
        maximum_active: AtomicUsize,
        fail_embeddings: bool,
        fail_shared: bool,
        transient_failures: AtomicUsize,
        rejected_text: Option<&'static str>,
    }

    struct DrainingFailureModel {
        info: EmbeddingModelInfo,
        fail_first: bool,
        calls: AtomicUsize,
        active: AtomicUsize,
        calls_changed: Notify,
        failure_emitted: AtomicBool,
        failure_changed: Notify,
        released: AtomicBool,
        release_changed: Notify,
    }

    struct UnknownModifiedScanner(NativeScanner);

    #[async_trait]
    impl WorkspaceScannerPort for UnknownModifiedScanner {
        async fn discover(
            &self,
            request: &ScanRequest,
            control: &TaskControl,
        ) -> Result<ScanSnapshot, HostError> {
            let mut snapshot = self.0.discover(request, control).await?;
            for file in &mut snapshot.files {
                file.modified_epoch_ms = None;
                file.source_fingerprint = format!("unknown-mtime:{}", file.size_bytes);
            }
            Ok(snapshot)
        }

        async fn read_batch(
            &self,
            request: &ReadBatchRequest,
            control: &TaskControl,
        ) -> Result<Vec<HostSource>, HostError> {
            let mut sources = self.0.read_batch(request, control).await?;
            for file in &mut sources {
                file.source_fingerprint = format!("unknown-mtime:{}", file.bytes.len());
            }
            Ok(sources)
        }
    }

    impl ConcurrentModel {
        fn new() -> Self {
            Self {
                info: EmbeddingModelInfo::new(
                    crate::domain::model::ModelInfo::new(
                        "local".to_owned(),
                        "test".to_owned(),
                        [
                            crate::domain::ContentKind::Text,
                            crate::domain::ContentKind::Code,
                            crate::domain::ContentKind::Image,
                        ],
                        1,
                    )
                    .expect("valid model metadata"),
                    2,
                    EmbeddingMetric::Cosine,
                    Some(64),
                    None,
                )
                .expect("valid embedding metadata"),
                batch_limit: None,
                prepare_calls: AtomicUsize::new(0),
                prepare_failures: AtomicUsize::new(0),
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                maximum_active: AtomicUsize::new(0),
                fail_embeddings: false,
                fail_shared: false,
                transient_failures: AtomicUsize::new(0),
                rejected_text: None,
            }
        }
    }

    #[test]
    fn index_batch_policy_uses_backend_admission() {
        let mut model = ConcurrentModel::new();
        model.batch_limit = Some(2);
        for requested in [None, Some(1), Some(8), Some(16)] {
            let policy = resolve_index_batch_policy(requested, &model).expect("batch policy");
            assert_eq!(policy.initial, 2);
            assert_eq!(policy.maximum, 2);
        }
        assert!(resolve_index_batch_policy(Some(0), &model).is_err());

        model.batch_limit = None;
        let explicit = resolve_index_batch_policy(Some(8), &model).expect("explicit admission");
        assert_eq!(explicit.initial, 8);
        assert_eq!(explicit.maximum, 8);
        let automatic = resolve_index_batch_policy(None, &model).expect("default admission");
        assert_eq!(automatic.initial, 2);
        assert_eq!(automatic.maximum, 2);
    }

    #[test]
    fn llama_index_batch_policy_keeps_one_batch_with_multiple_contexts() {
        let manager = crate::models::ModelRuntimeManager::new();
        let lease = manager
            .acquire(crate::models::ModelRuntimeRequest::new(
                "local/embeddinggemma-300m",
                crate::domain::model::ModelConfig::default(),
                Some(8),
            ))
            .expect("metadata only");
        let policy = resolve_index_batch_policy(Some(8), &lease).expect("batch policy");
        assert_eq!(policy.initial, 1);
        assert_eq!(policy.maximum, 1);
        assert_eq!(lease.execution_concurrency(), 8);
    }

    impl DrainingFailureModel {
        fn new() -> Self {
            Self {
                fail_first: true,
                info: EmbeddingModelInfo::new(
                    crate::domain::model::ModelInfo::new(
                        "local".to_owned(),
                        "test".to_owned(),
                        [
                            crate::domain::ContentKind::Text,
                            crate::domain::ContentKind::Code,
                            crate::domain::ContentKind::Image,
                        ],
                        1,
                    )
                    .expect("valid model metadata"),
                    2,
                    EmbeddingMetric::Cosine,
                    Some(64),
                    None,
                )
                .expect("valid embedding metadata"),
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                calls_changed: Notify::new(),
                failure_emitted: AtomicBool::new(false),
                failure_changed: Notify::new(),
                released: AtomicBool::new(false),
                release_changed: Notify::new(),
            }
        }

        async fn wait_for_both_calls(&self) {
            loop {
                let notified = self.calls_changed.notified();
                if self.calls.load(Ordering::Acquire) >= 2 {
                    return;
                }
                notified.await;
            }
        }

        async fn wait_for_release(&self) {
            loop {
                let notified = self.release_changed.notified();
                if self.released.load(Ordering::Acquire) {
                    return;
                }
                notified.await;
            }
        }

        fn release(&self) {
            self.released.store(true, Ordering::Release);
            self.release_changed.notify_waiters();
        }
    }

    #[async_trait]
    impl IndexEmbeddingRuntime for ConcurrentModel {
        fn info(&self) -> &EmbeddingModelInfo {
            &self.info
        }

        fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
            EmbeddingConcurrencyDefaults {
                initial: 2,
                maximum: 2,
            }
        }

        fn batch_concurrency(&self, requested: Option<usize>) -> Option<usize> {
            self.batch_limit.or(requested)
        }

        async fn prepare(
            &self,
            options: EmbeddingPrepareOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<(), ModelError> {
            self.prepare_calls.fetch_add(1, Ordering::AcqRel);
            if options
                .signal
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(ModelError::cancelled("fixture preparation was cancelled"));
            }
            if self
                .prepare_failures
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(ModelError::storage_failure(
                    "injected model preparation failure",
                ));
            }
            Ok(())
        }

        async fn embed(
            &self,
            contents: &[Vec<Content>],
            _options: EmbeddingOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<EmbeddingResult, ModelError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            if self
                .transient_failures
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(ModelError::internal("injected transient embedding failure")
                    .transient(Some(Duration::ZERO)));
            }
            if self.fail_shared {
                return Err(ModelError::storage_failure(
                    "injected shared embedding failure",
                ));
            }
            if self.fail_embeddings {
                return Err(ModelError::internal("injected embedding failure"));
            }
            if self.rejected_text.is_some_and(|rejected| {
                contents.iter().flatten().any(
                    |content| matches!(content, Content::Text(text) if text.contains(rejected)),
                )
            }) {
                return Err(ModelError::invalid_argument(
                    "injected request-specific embedding failure",
                ));
            }
            let active = self.active.fetch_add(1, Ordering::AcqRel) + 1;
            self.maximum_active.fetch_max(active, Ordering::AcqRel);
            sleep(Duration::from_millis(10)).await;
            self.active.fetch_sub(1, Ordering::AcqRel);
            let mut vector = vec![0.0; self.info.dimension()];
            vector[0] = 1.0;
            Ok(EmbeddingResult {
                vectors: vec![vector; contents.len()],
                truncated: Vec::new(),
            })
        }
    }

    #[async_trait]
    impl IndexEmbeddingRuntime for DrainingFailureModel {
        fn info(&self) -> &EmbeddingModelInfo {
            &self.info
        }

        fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
            EmbeddingConcurrencyDefaults {
                initial: 2,
                maximum: 2,
            }
        }

        async fn prepare(
            &self,
            _options: EmbeddingPrepareOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<(), ModelError> {
            Ok(())
        }

        async fn embed(
            &self,
            contents: &[Vec<Content>],
            _options: EmbeddingOptions,
            _progress: Option<IndexProgressReporter>,
        ) -> Result<EmbeddingResult, ModelError> {
            let call = self.calls.fetch_add(1, Ordering::AcqRel);
            self.active.fetch_add(1, Ordering::AcqRel);
            self.calls_changed.notify_waiters();
            self.wait_for_both_calls().await;

            if call == 0 {
                self.active.fetch_sub(1, Ordering::AcqRel);
                if !self.fail_first {
                    return Ok(EmbeddingResult {
                        vectors: contents.iter().map(|_| vec![1.0, 0.0]).collect(),
                        truncated: Vec::new(),
                    });
                }
                self.failure_emitted.store(true, Ordering::Release);
                self.failure_changed.notify_waiters();
                return Err(ModelError::storage_failure(
                    "injected terminal embedding failure",
                ));
            }

            // Intentionally ignore cancellation to model native work that has already
            // entered a blocking inference runtime and must be drained by its caller.
            self.wait_for_release().await;
            self.active.fetch_sub(1, Ordering::AcqRel);
            Ok(EmbeddingResult {
                vectors: contents.iter().map(|_| vec![1.0, 0.0]).collect(),
                truncated: Vec::new(),
            })
        }
    }

    fn prepared_fragment(text: &str, ordinal: u32) -> PreparedFragment {
        let content = Content::Text(text.to_owned());
        let entity_id =
            EntityId::new(FileId::new(91), &content, &Range::Full).expect("fixture entity ID");
        PreparedFragment {
            kind: ContentKind::Text,
            fragment_id: FragmentId::new(&entity_id, ordinal),
            entity_id,
            embedding_content: vec![content],
            fts_text: text.to_owned(),
        }
    }

    fn workspace(root: &Path) -> Workspace {
        Workspace::new(
            root,
            crate::domain::WorkspaceLayout::new(root.join(".zvec-grep")).expect("layout"),
            crate::domain::ScanRules::default(),
            crate::workspace::CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            crate::domain::IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    EmbeddingModelInfo::new(
                        crate::domain::model::ModelInfo::new(
                            "local".to_owned(),
                            "test".to_owned(),
                            [
                                crate::domain::ContentKind::Text,
                                crate::domain::ContentKind::Code,
                                crate::domain::ContentKind::Image,
                            ],
                            32,
                        )
                        .expect("valid model metadata"),
                        2,
                        EmbeddingMetric::Cosine,
                        Some(64),
                        None,
                    )
                    .expect("valid embedding metadata"),
                    std::collections::BTreeMap::new(),
                    std::collections::BTreeMap::new(),
                    false,
                    crate::domain::FTS_CONFIG,
                )
                .expect("index descriptor"),
            )),
        )
        .expect("workspace")
    }

    /// Rebuilds a workspace whose published descriptor records the graph switch.
    fn with_graph_indexing(workspace: &Workspace, enabled: bool) -> Workspace {
        let mut descriptor = workspace
            .index()
            .descriptor()
            .expect("workspace index descriptor")
            .clone();
        descriptor.set_graph_indexing(enabled);
        Workspace::new(
            workspace.source_root(),
            workspace.layout().clone(),
            workspace.scan().clone(),
            workspace.index_version(),
            workspace.storage_generation().map(str::to_owned),
            workspace.created_epoch_ms(),
            workspace.updated_epoch_ms(),
            crate::domain::IndexState::Enabled(Box::new(descriptor)),
        )
        .expect("workspace")
    }

    fn with_scan_rules(
        workspace: &Workspace,
        update: &crate::api::index::options::ScanRulesUpdate,
    ) -> Workspace {
        Workspace::new(
            workspace.source_root(),
            workspace.layout().clone(),
            update.apply(workspace.scan()).expect("scan rules"),
            workspace.index_version(),
            workspace.storage_generation().map(str::to_owned),
            workspace.created_epoch_ms(),
            workspace.updated_epoch_ms(),
            workspace.index().clone(),
        )
        .expect("workspace")
    }

    #[tokio::test]
    async fn replacement_errors_abort_without_file_retry_or_finalization() {
        // Zero-byte files are skipped by scanning; whitespace reaches the no-fragment commit.
        for (source, embedding_calls) in [("indexable text", 1), (" \n", 0)] {
            let directory = tempdir().expect("workspace");
            std::fs::write(directory.path().join("file.txt"), source).expect("source");
            let workspace = workspace(directory.path());
            let scanner = RecordingScanner::new();
            let storage = MemoryStorage::default();
            let file_id = storage
                .resolve_file_ids(&[PathBuf::from("file.txt")])
                .expect("file identity")[0];
            storage
                .fail_replacements_once
                .lock()
                .expect("failure injection")
                .insert(file_id);
            let model = ConcurrentModel::new();

            let error = index_workspace(&IndexingContext {
                workspace: &workspace,
                storage: &storage,
                scanner: &scanner,
                extractor: &crate::extraction::ExtractionService::default(),
                models: &TestModels(&[&model]),
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            })
            .await
            .expect_err("a storage failure must abort indexing");

            assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
            assert!(error.to_string().contains("injected replacement failure"));
            assert_eq!(scanner.requests.lock().expect("scan requests").len(), 1);
            assert_eq!(
                model.prepare_calls.load(Ordering::Acquire),
                embedding_calls,
                "only a real embedding batch prepares the model"
            );
            assert_eq!(model.calls.load(Ordering::Acquire), embedding_calls);
            // These storage operations remain usable after the replacement fails,
            // so neither failed-file recovery nor finalization may hide the error.
            assert_eq!(storage.failed_markers.load(Ordering::Acquire), 0);
            assert_eq!(storage.finalized.load(Ordering::Acquire), 0);
            assert!(storage.list_files().expect("stored files").is_empty());
        }
    }

    #[tokio::test]
    async fn embedding_errors_remain_file_failures_after_retry() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("file.txt"), "indexable text").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let mut model = ConcurrentModel::new();
        model.fail_embeddings = true;

        let result = index_workspace(&IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        })
        .await
        .expect("embedding errors allow the index to finish");

        assert_eq!(result.files_failed, 1);
        assert_eq!(storage.failed_markers.load(Ordering::Acquire), 2);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 1);
        let requests = scanner.requests.lock().expect("scan requests");
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].scope_paths,
            vec![workspace.source_root().join("file.txt")]
        );
        let files = storage.list_files().expect("stored files");
        let FileIndexStatus::Failed { error } = files[0].index_status() else {
            panic!("embedding failure must remain attached to the file");
        };
        assert!(error.contains("injected embedding failure"));
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 1);
        assert_eq!(model.calls.load(Ordering::Acquire), 4);
    }

    #[tokio::test]
    async fn preparation_failure_aborts_once_and_a_later_operation_can_retry() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("file.txt"), "indexable text").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        model.prepare_failures.store(1, Ordering::Release);
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };

        let error = index_workspace(&context)
            .await
            .expect_err("shared preparation failure must abort indexing");
        assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
        assert!(
            error
                .to_string()
                .contains("injected model preparation failure")
        );
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 1);
        assert_eq!(model.calls.load(Ordering::Acquire), 0);
        assert_eq!(scanner.requests.lock().expect("scan requests").len(), 1);
        assert_eq!(storage.failed_markers.load(Ordering::Acquire), 0);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 0);

        let result = index_workspace(&context)
            .await
            .expect("a later indexing operation retries preparation");
        assert_eq!(result.files_failed, 0);
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 2);
        assert_eq!(model.calls.load(Ordering::Acquire), 1);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn shared_embedding_failure_aborts_without_file_or_pass_fallback() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("file.txt"), "indexable text").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let mut model = ConcurrentModel::new();
        model.fail_shared = true;

        let error = index_workspace(&IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        })
        .await
        .expect_err("shared embedding failure must abort indexing");

        assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
        assert!(
            error
                .to_string()
                .contains("injected shared embedding failure")
        );
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 1);
        assert_eq!(model.calls.load(Ordering::Acquire), 1);
        assert_eq!(scanner.requests.lock().expect("scan requests").len(), 1);
        assert_eq!(storage.failed_markers.load(Ordering::Acquire), 0);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn fail_fast_drains_other_index_batches_before_returning() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("first.txt"), "first text").expect("first source");
        std::fs::write(directory.path().join("second.txt"), "second text").expect("second source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = DrainingFailureModel::new();
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: Some(2),
            on_progress: None,
            signal: None,
            changes: &[],
        };
        let operation = index_workspace(&context);
        tokio::pin!(operation);

        loop {
            let failure = model.failure_changed.notified();
            if model.failure_emitted.load(Ordering::Acquire) {
                break;
            }
            tokio::select! {
                result = operation.as_mut() => {
                    panic!(
                        "indexing returned before the other embedding batch settled: result={result:?}, active={}",
                        model.active.load(Ordering::Acquire)
                    );
                }
                () = failure => {}
            }
        }

        assert_eq!(model.calls.load(Ordering::Acquire), 2);
        assert_eq!(model.active.load(Ordering::Acquire), 1);
        assert!(operation.as_mut().now_or_never().is_none());

        model.release();
        let error = operation
            .await
            .expect_err("the original terminal failure must be returned");
        assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
        assert_eq!(model.active.load(Ordering::Acquire), 0);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn snapshot_failure_drains_other_index_batches_before_returning() {
        let directory = tempdir().expect("workspace");
        for (name, text) in [
            ("first.txt", "first text"),
            ("second.txt", "second text"),
            ("third.txt", "unchanged text"),
        ] {
            std::fs::write(directory.path().join(name), text).expect("source");
        }
        let workspace = workspace(directory.path());
        let scanner = NativeScanner::default();
        let storage = MemoryStorage::default();
        let id = storage
            .resolve_file_ids(&[PathBuf::from("third.txt")])
            .expect("existing file ID")[0];
        storage.files.lock().expect("files").push(
            FileRecord::new(
                id,
                SourcePath::new("third.txt").expect("path"),
                FileSnapshot {
                    size_bytes: 14,
                    modified_epoch_ms: Some(1),
                    content_hash: Some(sha256_hex(b"unchanged text")),
                },
                FileIndexStatus::Indexed {
                    indexed_epoch_ms: 1,
                    entity_count: 0,
                },
            )
            .expect("existing file"),
        );
        storage.fail_snapshot_updates.store(true, Ordering::Release);
        let mut model = DrainingFailureModel::new();
        model.fail_first = false;
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: Some(2),
            on_progress: None,
            signal: None,
            changes: &[],
        };
        let operation = index_workspace(&context);
        tokio::pin!(operation);
        tokio::select! {
            result = operation.as_mut() => {
                panic!("indexing returned before the other embedding batch settled: {result:?}");
            }
            () = storage.snapshot_update_failed.notified() => {}
        }
        assert_eq!(model.calls.load(Ordering::Acquire), 2);
        assert_eq!(model.active.load(Ordering::Acquire), 1);
        assert!(operation.as_mut().now_or_never().is_none());

        model.release();
        let error = operation.await.expect_err("snapshot update failure");
        assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
        assert!(error.message().contains("injected snapshot update failure"));
        assert_eq!(model.active.load(Ordering::Acquire), 0);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn fail_fast_drains_other_fragment_batches_before_returning() {
        let model = DrainingFailureModel::new();
        let scheduler = EmbeddingScheduler::new(
            resolve_embedding_policy(Some(2), model.concurrency_defaults())
                .expect("concurrency policy"),
            None,
            1,
        );
        let fragments = vec![
            prepared_fragment("first fragment", 0),
            prepared_fragment("second fragment", 1),
        ];
        let operation = embed_file(&fragments, &model, &scheduler, None, None);
        tokio::pin!(operation);

        loop {
            let failure = model.failure_changed.notified();
            if model.failure_emitted.load(Ordering::Acquire) {
                break;
            }
            tokio::select! {
                result = operation.as_mut() => {
                    let _ = result;
                    panic!("file embedding returned before the other fragment batch settled");
                }
                () = failure => {}
            }
        }

        assert_eq!(model.calls.load(Ordering::Acquire), 2);
        assert_eq!(model.active.load(Ordering::Acquire), 1);
        assert!(operation.as_mut().now_or_never().is_none());

        model.release();
        let error = operation
            .await
            .expect_err("the original terminal failure must be returned");
        assert_eq!(error.code(), EngineError::STORAGE_FAILURE);
        assert_eq!(model.active.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn exhausted_transient_failure_aborts_after_one_bounded_retry_budget() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("file.txt"), "indexable text").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        model
            .transient_failures
            .store(EMBEDDING_TRANSIENT_MAX_RETRIES + 1, Ordering::Release);

        index_workspace(&IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        })
        .await
        .expect_err("exhausted transient failures must abort indexing");

        assert_eq!(
            model.calls.load(Ordering::Acquire),
            EMBEDDING_TRANSIENT_MAX_RETRIES + 1
        );
        assert_eq!(scanner.requests.lock().expect("scan requests").len(), 1);
        assert_eq!(storage.failed_markers.load(Ordering::Acquire), 0);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn request_specific_failure_keeps_targeted_file_fallback() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("good.txt"), "good content").expect("good source");
        std::fs::write(directory.path().join("bad.txt"), "bad content").expect("bad source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let mut model = ConcurrentModel::new();
        {
            let mut metadata = serde_json::to_value(&model.info).expect("model metadata");
            metadata["model"]["maxBatchSize"] = serde_json::json!(32);
            model.info = serde_json::from_value(metadata).expect("valid model metadata");
        }
        model.rejected_text = Some("bad");

        let result = index_workspace(&IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        })
        .await
        .expect("request-specific failures remain file failures");

        assert_eq!(result.files_failed, 1);
        assert_eq!(result.entities_created, 1);
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 1);
        assert_eq!(model.calls.load(Ordering::Acquire), 5);
        let files = storage.list_files().expect("stored files");
        assert_eq!(files.len(), 2);
        assert_eq!(
            files
                .iter()
                .filter(|file| file.index_status().is_indexed())
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn pre_cancelled_index_does_not_prepare_the_model() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("file.txt"), "indexable text").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let signal = CancellationToken::new();
        signal.cancel();

        let error = index_workspace(&IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: Some(signal),
            changes: &[],
        })
        .await
        .expect_err("pre-cancelled indexing must stop before preparation");

        assert_eq!(error.code(), EngineError::CANCELLED);
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 0);
        assert_eq!(model.calls.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn cancelled_source_preparation_preserves_previously_indexed_content() {
        let directory = tempdir().expect("workspace");
        let path = directory.path().join("file.txt");
        std::fs::write(&path, "original source").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        index_workspace(&context).await.expect("initial index");
        let files = storage.list_files().expect("files");
        let entries = storage.entries.lock().expect("entries").clone();
        let model_calls = model.calls.load(Ordering::Acquire);
        std::fs::write(&path, "changed source with different size").expect("update");
        scanner.cancel_reads.store(true, Ordering::Release);

        let error = index_workspace(&context)
            .await
            .expect_err("read cancellation must stop indexing");

        assert_eq!(error.code(), EngineError::CANCELLED);
        assert_eq!(storage.list_files().expect("files"), files);
        assert_eq!(*storage.entries.lock().expect("entries"), entries);
        assert_eq!(storage.failed_markers.load(Ordering::Acquire), 0);
        assert_eq!(model.calls.load(Ordering::Acquire), model_calls);
    }

    #[tokio::test]
    async fn ordinary_status_does_not_count_stored_fragments() {
        let directory = tempdir().expect("workspace");
        let workspace = workspace(directory.path());
        let scanner = NativeScanner::default();
        let storage = MemoryStorage::default();
        let empty = get_workspace_index_status(&workspace, &storage, &scanner, None, true)
            .await
            .expect("empty status");
        assert_eq!(empty.files_scanned, 0);
        assert_eq!(empty.entities_indexed, 0);
        assert_eq!(empty.fragments_indexed, None);

        std::fs::write(
            directory.path().join("harvest.rs"),
            format!("fn harvest() {{\n{}}}\n", "    let value = 1;\n".repeat(40)),
        )
        .expect("source");
        let model = ConcurrentModel::new();
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        index_workspace(&context).await.expect("index source");
        let stored = storage
            .entries
            .lock()
            .expect("stored entries")
            .values()
            .map(Vec::len)
            .sum::<usize>();
        assert!(stored > 1, "one code entity must have multiple fragments");
        let status = get_workspace_index_status(&workspace, &storage, &scanner, None, true)
            .await
            .expect("indexed status");
        assert_eq!(status.files_unchanged, 1);
        assert_eq!(status.entities_indexed, 1);
        assert_eq!(status.fragments_indexed, None);
    }

    #[tokio::test]
    async fn unchanged_content_updates_snapshot_and_lightweight_status_skips_reads() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("file.txt"), "unchanged source").expect("source");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        index_workspace(&context).await.expect("initial index");
        let original = storage.list_files().expect("files")[0].clone();
        let mut outdated = original.clone();
        outdated
            .set_snapshot(FileSnapshot {
                modified_epoch_ms: Some(1),
                ..original.snapshot().clone()
            })
            .expect("old snapshot");
        storage.update_file_snapshot(&outdated).expect("old mtime");
        let reads = scanner.reads.load(Ordering::Acquire);
        let model_calls = model.calls.load(Ordering::Acquire);

        let light = get_workspace_index_status(&workspace, &storage, &scanner, None, false)
            .await
            .expect("lightweight status");
        assert_eq!(light.files_modified, 1);
        assert_eq!(light.fragments_indexed, None);
        assert_eq!(scanner.reads.load(Ordering::Acquire), reads);
        let detailed = get_workspace_index_status(&workspace, &storage, &scanner, None, true)
            .await
            .expect("detailed status");
        assert_eq!(detailed.files_modified, 0);
        assert_eq!(detailed.fragments_indexed, None);
        assert_eq!(scanner.reads.load(Ordering::Acquire), reads + 1);

        let result = index_workspace(&context).await.expect("refresh snapshot");
        assert_eq!(result.files_unchanged, 1);
        assert_eq!(storage.list_files().expect("files"), [original]);
        assert_eq!(model.calls.load(Ordering::Acquire), model_calls);
        let reads = scanner.reads.load(Ordering::Acquire);
        index_workspace(&context).await.expect("unchanged index");
        assert_eq!(scanner.reads.load(Ordering::Acquire), reads);
    }

    fn routed_workspace(root: &Path) -> (Workspace, ConcurrentModel, ConcurrentModel) {
        let text = ConcurrentModel::new();
        let mut code = ConcurrentModel::new();
        code.info = EmbeddingModelInfo::new(
            crate::domain::model::ModelInfo::new("local", "test-code", [ContentKind::Code], 2)
                .expect("code model"),
            3,
            EmbeddingMetric::Cosine,
            Some(16),
            None,
        )
        .expect("code schema");
        let base = workspace(root);
        let descriptor = IndexDescriptor::new(
            text.info.clone(),
            BTreeMap::from([(ContentKind::Code, code.info.clone())]),
            BTreeMap::new(),
            false,
            crate::domain::FTS_CONFIG,
        )
        .expect("routed descriptor");
        let workspace = Workspace::new(
            base.source_root(),
            base.layout().clone(),
            base.scan().clone(),
            base.index_version(),
            base.storage_generation().map(str::to_owned),
            1,
            1,
            crate::domain::IndexState::Enabled(Box::new(descriptor)),
        )
        .expect("routed workspace");
        (workspace, text, code)
    }

    fn mixed_fixture(context: &IndexingContext<'_>, id: FileId) -> PreparedFile {
        use crate::extraction::ExtractedEntityFragment;
        let contents = [
            Content::Text("opening paragraph".into()),
            Content::Text(String::new()),
            Content::Code("🧡0123456789abcdefghij".repeat(4)),
            Content::Text("closing paragraph".into()),
        ];
        let extracted = contents
            .into_iter()
            .enumerate()
            .map(|(index, content)| ExtractedEntity {
                index,
                source_range: Range::Full,
                source_map: None,
                metadata: matches!(&content, Content::Code(_)).then(|| {
                    EntityMetadata::Code(crate::domain::CodeMetadata {
                        symbol_name: Some("a_symbol_with_more_than_sixteen_chars".into()),
                        ..Default::default()
                    })
                }),
                content,
                fragments: vec![ExtractedEntityFragment { range: Range::Full }],
            })
            .collect();
        let file = FileRecord::new(
            id,
            SourcePath::new("mixed.md").expect("source path"),
            FileSnapshot {
                size_bytes: 256,
                modified_epoch_ms: None,
                content_hash: Some(sha256_hex(b"mixed fixture")),
            },
            FileIndexStatus::NotIndexed,
        )
        .expect("file metadata");
        let (bound, fragments) = prepare_extracted_entities(
            context,
            &file,
            ContentKind::Text,
            index_chunk_options(Some(64), None),
            extracted,
        )
        .expect("prepare mixed entities");
        assert!(bound.get(1).is_none());
        assert_eq!(
            bound.get(2).map(|entity| entity.content().kind()),
            Some(ContentKind::Code)
        );
        assert!(fragments.len() > 3);
        assert!(fragments.iter().filter(|f| f.kind == ContentKind::Code).all(|f| matches!(&f.embedding_content[..], [Content::Code(body)] if crate::utils::utf16_len(body) <= 16)));
        PreparedFile {
            file,
            entities: bound.entities,
            fragments,
            graph: FileGraphResult::default(),
        }
    }

    #[tokio::test]
    async fn routed_model_batches_share_the_index_operation_budget() {
        use crate::{
            domain::model::ModelConfig,
            models::{ModelRuntimeManager, ModelRuntimeRequest},
        };

        let dir = tempdir().expect("workspace");
        let (workspace, _, _) = routed_workspace(dir.path());
        let storage = MemoryStorage::default();
        let scanner = RecordingScanner::new();
        let models = ModelRuntimeManager::new();
        for limit in [1, 2] {
            let llama = models
                .acquire(ModelRuntimeRequest::new(
                    "local/qwen3-embedding-0.6b",
                    ModelConfig::default(),
                    Some(limit),
                ))
                .expect("llama runtime metadata");
            let remote = models
                .acquire(ModelRuntimeRequest::new(
                    "qwen/text-embedding-v4",
                    ModelConfig {
                        api_key: Some("test-key".into()),
                        ..Default::default()
                    },
                    Some(limit),
                ))
                .expect("remote runtime metadata");
            let context = IndexingContext {
                workspace: &workspace,
                storage: &storage,
                scanner: &scanner,
                extractor: &crate::extraction::ExtractionService::default(),
                models: &TestModels(&[&llama, &remote]),
                embedding_concurrency: Some(limit),
                on_progress: None,
                signal: None,
                changes: &[],
            };
            let mut batches = ModelBatches::new(&context).expect("shared operation budget");
            let native = Arc::clone(
                &batches
                    .for_model(&context, llama.info())
                    .expect("llama batch")
                    .scheduler,
            );
            let http = Arc::clone(
                &batches
                    .for_model(&context, remote.info())
                    .expect("remote batch")
                    .scheduler,
            );
            let native_permit = native.acquire(2, None).await.expect("native batch");
            let signal = CancellationToken::new();
            let waiting = http.acquire(1, Some(&signal));
            tokio::pin!(waiting);
            assert!(waiting.as_mut().now_or_never().is_none());
            signal.cancel();
            assert!(waiting.await.is_err());
            drop(native_permit);
            let _permit = http.acquire(8, None).await.expect("one HTTP request");
            if limit == 2 {
                assert!(
                    native
                        .acquire(1, None)
                        .now_or_never()
                        .expect("one context remains")
                        .is_ok()
                );
            }
        }
        models.close();
    }

    #[tokio::test]
    async fn mixed_file_commits_only_after_all_routed_fragments_succeed() {
        for fails in [false, true] {
            let dir = tempdir().expect("temporary workspace");
            let (workspace, text, mut code) = routed_workspace(dir.path());
            code.fail_embeddings = fails;
            let models: [&dyn IndexEmbeddingRuntime; 2] = [&text, &code];
            let storage = MemoryStorage::default();
            let scanner = RecordingScanner::new();
            let context = IndexingContext {
                workspace: &workspace,
                storage: &storage,
                scanner: &scanner,
                extractor: &crate::extraction::ExtractionService::default(),
                models: &TestModels(&models),
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            };
            let id = FileId::new(42);
            let file = mixed_fixture(&context, id);
            let expected = file
                .fragments
                .iter()
                .map(|f| (f.fragment_id.clone(), f.kind))
                .collect::<Vec<_>>();
            let mut batches = ModelBatches::new(&context).expect("model batches");
            let mut running = FuturesUnordered::new();
            schedule_file(
                file,
                &mut batches,
                &context,
                &mut HashSet::new(),
                &mut running,
            )
            .await
            .expect("schedule mixed file");
            let mut stats = IndexWriteStats::default();
            apply_embedding_outcome(
                &context,
                &DiffPlan::default(),
                None,
                &mut TimingCollector::default(),
                &mut stats,
                running.next().await.expect("mixed embedding result"),
            )
            .expect("apply file outcome");
            assert!(running.is_empty());
            assert!(
                text.calls.load(Ordering::Acquire) > 0 && code.calls.load(Ordering::Acquire) > 0
            );
            let entries = storage.entries.lock().expect("stored fragments");
            if fails {
                assert_eq!((stats.files_indexed, stats.files_failed), (0, 1));
                assert!(!entries.contains_key(&id));
            } else {
                assert_eq!((stats.files_indexed, stats.files_failed), (1, 0));
                assert_eq!(entries[&id].len(), expected.len());
                for (entry, (expected_id, kind)) in entries[&id].iter().zip(expected) {
                    assert_eq!((&entry.fragment_id, entry.kind), (&expected_id, kind));
                    assert_eq!(
                        entry.vector.len(),
                        if kind == ContentKind::Text { 2 } else { 3 }
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn emitted_kinds_use_their_own_chunk_budgets_and_runtimes() {
        let dir = tempdir().expect("workspace");
        std::fs::write(dir.path().join("readme.txt"), "ordinary prose").expect("write text");
        std::fs::write(dir.path().join("config.json"), r#"{"value": 13}"#).expect("write JSON");
        let source = TextSource {
            relative_path: SourcePath::new("lib.rs").expect("code path"),
            formats: vec![FileFormat::Rust],
            text: format!(
                "fn example() {{\n{}\n}}",
                "    let number = 12345;\n".repeat(30)
            ),
        };
        std::fs::write(dir.path().join("lib.rs"), &source.text).expect("write code");
        let expected_fragments = |max_tokens| {
            let chunks = index_chunk_options(Some(max_tokens), Some(&source.text));
            extract_without_graph(&source, chunks)
                .expect("extract code fragments")
                .fragments
                .iter()
                .map(|e| e.fragments.len())
                .sum::<usize>()
        };
        let code_fragments = expected_fragments(16);
        assert!(code_fragments > expected_fragments(64));
        let (workspace, text, code) = routed_workspace(dir.path());
        let storage = MemoryStorage::default();
        let scanner = RecordingScanner::new();
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&code, &text]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        let result = index_workspace(&context).await.expect("routed indexing");
        assert_eq!((result.files_added, result.files_failed), (3, 0));
        assert_eq!(text.prepare_calls.load(Ordering::Acquire), 1);
        assert_eq!(code.prepare_calls.load(Ordering::Acquire), 1);
        let files = storage.list_files().expect("indexed files");
        {
            let entries = storage.entries.lock().expect("stored fragments");
            for file in &files {
                let fragments = &entries[&file.id()];
                assert!(!fragments.is_empty());
                let (kind, dimension) = if file.relative_path().as_path() == Path::new("lib.rs") {
                    assert_eq!(fragments.len(), code_fragments);
                    (ContentKind::Code, 3)
                } else {
                    (ContentKind::Text, 2)
                };
                assert!(
                    fragments
                        .iter()
                        .all(|f| f.kind == kind && f.vector.len() == dimension)
                );
            }
        }
        index_workspace(&context).await.expect("unchanged refresh");
        assert_eq!(text.prepare_calls.load(Ordering::Acquire), 1);
        assert_eq!(code.prepare_calls.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn an_unused_code_route_never_requests_its_runtime() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("note.txt"), "text").expect("source");
        let (workspace, text, _code) = routed_workspace(directory.path());
        let storage = MemoryStorage::default();
        let scanner = NativeScanner::default();
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&text]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        index_workspace(&context).await.expect("unused code route");
        assert!(text.calls.load(Ordering::Acquire) > 0);
        std::fs::write(directory.path().join("lib.rs"), "pub fn north() {}").expect("source");
        let error = index_workspace(&context)
            .await
            .expect_err("first code needs its model");
        assert_eq!(error.message(), "missing test model");
    }

    #[tokio::test]
    async fn unchanged_files_skip_allocation_and_updates_reuse_record_ids() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("file.txt");
        std::fs::write(&path, "alpha").expect("source");
        let workspace = workspace(directory.path());
        let scanner = UnknownModifiedScanner(NativeScanner::default());
        let storage = MemoryStorage::default();
        let status = get_workspace_index_status(&workspace, &storage, &scanner, None, true)
            .await
            .expect("status");
        assert_eq!(status.files_added, 1);
        assert_eq!(status.fragments_indexed, None);
        assert!(storage.identities.lock().expect("catalog").is_empty());
        let model = ConcurrentModel::new();
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        index_workspace(&context).await.expect("initial index");
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), 1);
        let id = storage.list_files().expect("files")[0].id();
        assert_eq!(storage.resolved_paths.lock().expect("calls").len(), 1);
        index_workspace(&context).await.expect("unchanged index");
        assert_eq!(
            model.prepare_calls.load(Ordering::Acquire),
            1,
            "an unchanged operation must not prepare the model"
        );
        assert_eq!(storage.resolved_paths.lock().expect("calls").len(), 1);

        assert_eq!(
            storage
                .identities
                .lock()
                .expect("catalog")
                .get(Path::new("file.txt")),
            Some(&id)
        );
        std::fs::write(&path, "changed content").expect("update");
        std::fs::write(directory.path().join("new.txt"), "new source").expect("new source");
        let status = get_workspace_index_status(&workspace, &storage, &scanner, None, true)
            .await
            .expect("updated status");
        assert_eq!(status.files_added, 1);
        assert_eq!(status.files_modified, 1);
        assert_eq!(status.files_deleted, 0);
        assert_eq!(storage.identities.lock().expect("catalog").len(), 1);
        let result = index_workspace(&context).await.expect("incremental index");
        assert_eq!(result.files_added, 1);
        assert_eq!(result.files_modified, 1);
        let files = storage.list_files().expect("files");
        assert_eq!(
            files
                .iter()
                .find(|file| file.relative_path().as_path() == Path::new("file.txt"))
                .expect("original file")
                .id(),
            id
        );
        assert_ne!(files[0].id(), files[1].id());
        assert_eq!(
            *storage.resolved_paths.lock().expect("calls"),
            [
                vec![PathBuf::from("file.txt")],
                vec![PathBuf::from("new.txt")],
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn classification_keeps_distinct_non_unicode_paths_and_existing_ids() {
        use std::os::unix::ffi::OsStrExt;
        let directory = tempdir().expect("temporary directory");
        let paths = [b"source-\xff.txt".as_slice(), b"source-\xfe.txt".as_slice()]
            .map(|bytes| PathBuf::from(std::ffi::OsStr::from_bytes(bytes)));
        assert_eq!(paths[0].to_string_lossy(), paths[1].to_string_lossy());
        let workspace = workspace(directory.path());
        let discovered = paths
            .iter()
            .map(|path| DiscoveredFile {
                root: workspace.source_root().to_path_buf(),
                relative_path: path.clone(),
                size_bytes: 4,
                modified_epoch_ms: None,
                source_fingerprint: String::new(),
            })
            .collect::<Vec<_>>();
        let control = TaskControl::default();
        let (first, _) = classify_files(&workspace, discovered.clone(), &[], &control)
            .await
            .expect("classify");
        assert!(first.iter().all(|scan| scan.id.is_none()));
        assert_ne!(first[0].relative_path, first[1].relative_path);
        assert!(first[0].to_record().is_err());
        let initial = compute_diff(first, &[]);
        assert_eq!(initial.added, 2);
        assert!(initial.deleted.is_empty());
        let stored = initial
            .candidates
            .into_iter()
            .enumerate()
            .map(|(index, candidate)| {
                let mut scan = candidate.scanned;
                scan.id = Some(FileId::new(u32::try_from(index + 1).expect("fixture ID")));
                scan.to_record().expect("registered source")
            })
            .collect::<Vec<_>>();
        let (second, _) = classify_files(&workspace, discovered, &stored, &control)
            .await
            .expect("reclassify");
        for (scan, stored) in second.iter().zip(&stored) {
            assert_eq!(scan.id, Some(stored.id()));
            assert_eq!(&scan.relative_path, stored.relative_path());
        }
        let diff = compute_diff(second, &stored);
        assert_eq!(diff.pending, 2);
        assert_eq!(diff.added, 0);
        assert!(diff.deleted.is_empty());
    }

    #[tokio::test]
    async fn unknown_mtime_uses_content_hash_and_reports_indexed_snapshot_bytes() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("file.txt");
        std::fs::write(&path, "alpha").expect("source");
        let workspace = workspace(directory.path());
        let scanner = UnknownModifiedScanner(NativeScanner::default());
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        index_workspace(&context).await.expect("initial index");
        let calls = model.calls.load(Ordering::Acquire);
        let unchanged = index_workspace(&context).await.expect("same bytes");
        assert_eq!(unchanged.files_unchanged, 1);
        assert_eq!(model.calls.load(Ordering::Acquire), calls);

        std::fs::write(&path, "bravo").expect("same size, different bytes");
        let status = get_workspace_index_status(&workspace, &storage, &scanner, None, true)
            .await
            .expect("status");
        assert_eq!(status.files_modified, 1);
        assert_eq!(status.indexed_size_bytes, 5);
        let changed = index_workspace(&context).await.expect("changed bytes");
        assert_eq!(changed.files_modified, 1);
        assert!(model.calls.load(Ordering::Acquire) > calls);
        let files = storage.list_files().expect("stored files");
        assert_eq!(files[0].snapshot().modified_epoch_ms, None);
        assert_eq!(files[0].snapshot().size_bytes, 5);
        assert_eq!(files[0].snapshot().content_hash, Some(sha256_hex(b"bravo")));
        assert!(files[0].index_status().is_indexed());

        storage
            .mark_file_failed(&files[0], "test failure")
            .expect("failed state");
        let status = get_workspace_index_status(&workspace, &storage, &scanner, None, true)
            .await
            .expect("failed status");
        assert_eq!(status.files_failed, 1);
        assert_eq!(status.indexed_size_bytes, 0);
        assert_eq!(status.entities_indexed, 0);
        assert_eq!(status.fragments_indexed, None);
    }

    #[tokio::test]
    async fn indexes_incrementally_reuses_unchanged_files_and_honors_concurrency() {
        let directory = tempdir().expect("temporary directory");
        for index in 0..4 {
            std::fs::write(
                directory.path().join(format!("file-{index}.txt")),
                format!("content {index}"),
            )
            .expect("fixture file");
        }
        let workspace = workspace(directory.path());
        let scanner = NativeScanner::default();
        let storage = Arc::new(MemoryStorage::default());
        let model = ConcurrentModel::new();
        let progress = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&progress);
        let captured_storage = Arc::clone(&storage);
        let reporter = IndexProgressReporter::new(move |value| {
            captured
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((value, captured_storage.finalized.load(Ordering::Acquire)));
        });
        let context = IndexingContext {
            workspace: &workspace,
            storage: storage.as_ref(),
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: Some(2),
            on_progress: Some(reporter),
            signal: None,
            changes: &[],
        };

        let first = index_workspace(&context).await.expect("initial index");
        assert_eq!(first.files_added, 4);
        assert_eq!(first.entities_created, 4);
        assert_eq!(storage.list_files().expect("stored files").len(), 4);
        assert_eq!(model.maximum_active.load(Ordering::Acquire), 2);
        assert_eq!(
            progress
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .filter(|(item, _)| matches!(
                    item.phase,
                    IndexProgressPhase::Finalizing | IndexProgressPhase::Done
                ))
                .map(|(item, finalized)| (item.phase, *finalized))
                .collect::<Vec<_>>(),
            [
                (IndexProgressPhase::Finalizing, 0),
                (IndexProgressPhase::Done, 1)
            ]
        );

        let calls = model.calls.load(Ordering::Acquire);
        let prepare_calls = model.prepare_calls.load(Ordering::Acquire);
        let second = index_workspace(&context).await.expect("unchanged index");
        assert_eq!(second.files_unchanged, 4);
        assert_eq!(second.entities_created, 0);
        assert_eq!(model.calls.load(Ordering::Acquire), calls);
        assert_eq!(model.prepare_calls.load(Ordering::Acquire), prepare_calls);

        std::fs::write(directory.path().join("file-0.txt"), "changed and longer")
            .expect("modified file");
        let third = index_workspace(&context).await.expect("modified index");
        assert_eq!(third.files_modified, 1);
        assert_eq!(third.files_unchanged, 3);

        std::fs::remove_file(directory.path().join("file-3.txt")).expect("deleted file");
        let fourth = index_workspace(&context).await.expect("deleted index");
        assert_eq!(fourth.files_deleted, 1);
        assert_eq!(storage.list_files().expect("stored files").len(), 3);
        assert_eq!(storage.finalized.load(Ordering::Acquire), 4);
    }

    #[tokio::test]
    async fn changed_paths_limit_diff_and_storage_mutation_scope() {
        let directory = tempdir().expect("temporary directory");
        let root = directory.path().canonicalize().expect("source root");
        let first_path = root.join("first.txt");
        let second_path = root.join("second.txt");
        std::fs::write(&first_path, "first").expect("first fixture");
        std::fs::write(&second_path, "second").expect("second fixture");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        index_workspace(&IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: Some(2),
            on_progress: None,
            signal: None,
            changes: &[],
        })
        .await
        .expect("initial index");

        std::fs::write(&first_path, "first changed").expect("first modified");
        std::fs::write(&second_path, "second changed").expect("second modified");
        let changes = [WorkspaceChange::Upsert(first_path.clone())];
        let result = index_workspace(&IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: Some(2),
            on_progress: None,
            signal: None,
            changes: &changes,
        })
        .await
        .expect("narrow index");

        let requests = scanner
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(requests[0].scope_paths.is_empty());
        assert_eq!(
            requests[1].scope_paths.as_slice(),
            std::slice::from_ref(&first_path)
        );
        assert_eq!(result.files_scanned, 1);
        assert_eq!(result.files_modified, 1);
        let stored = storage.list_files().expect("stored files");
        let untouched = stored
            .iter()
            .find(|file| file.relative_path().as_path() == Path::new("second.txt"))
            .expect("second stored file");
        let changed_hash = sha256_hex(b"second changed");
        assert_ne!(
            untouched.snapshot().content_hash.as_deref(),
            Some(changed_hash.as_str())
        );
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "One operation verifies repair and deletion consistency together"
    )]
    async fn scoped_index_repairs_unfinished_files_and_completes_deletions() {
        let directory = tempdir().expect("temporary directory");
        let root = directory.path().canonicalize().expect("source root");
        for name in [
            "requested",
            "repair",
            "missing",
            "excluded",
            "deleting",
            "failed",
        ] {
            std::fs::write(root.join(format!("{name}.txt")), name).expect("fixture file");
        }
        let mut workspace = workspace(&root);
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        index_workspace(&IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        })
        .await
        .expect("initial index");

        let repair_id = {
            let mut files = storage.files.lock().expect("stored files");
            for file in files.iter_mut() {
                let status = match file
                    .relative_path()
                    .file_stem()
                    .and_then(|name| name.to_str())
                {
                    Some("repair" | "missing" | "excluded") => FileIndexStatus::NotIndexed,
                    Some("deleting") => FileIndexStatus::Deleting,
                    Some("failed") => FileIndexStatus::Failed {
                        error: "previous failure".to_owned(),
                    },
                    _ => file.index_status().clone(),
                };
                file.set_index_status(status).expect("file status");
            }
            files
                .iter()
                .find(|file| file.relative_path().as_path() == Path::new("repair.txt"))
                .expect("repair file")
                .id()
        };
        std::fs::remove_file(root.join("missing.txt")).expect("remove source");
        std::fs::write(root.join("requested.txt"), "requested changed").expect("change source");
        let mut globs = workspace.scan().globs().to_vec();
        globs.push("!excluded.txt".into());
        workspace = with_scan_rules(
            &workspace,
            &crate::api::index::options::ScanRulesUpdate {
                globs: Some(globs),
                ..Default::default()
            },
        );
        let changes = [WorkspaceChange::Upsert(PathBuf::from("requested.txt"))];
        let result = index_workspace(&IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &changes,
        })
        .await
        .expect("repair during scoped update");
        assert_eq!(result.files_deleted, 3);
        assert_eq!(result.files_pending, 1);
        assert_eq!(result.files_failed, 0);
        assert_eq!(result.files_modified, 1);
        let files = storage.list_files().expect("stored files");
        assert_eq!(files.len(), 3);
        let repaired = files
            .iter()
            .find(|file| file.id() == repair_id)
            .expect("identity retained");
        assert!(repaired.index_status().is_indexed());
        assert!(
            files
                .iter()
                .any(|file| matches!(file.index_status(), FileIndexStatus::Failed { .. }))
        );
        assert!(
            root.join("deleting.txt").exists(),
            "delete intent must win over source existence"
        );
        let requests = scanner.requests.lock().expect("scan requests");
        assert_eq!(requests.len(), 2);
        let scope = &requests[1].scope_paths;
        assert!(scope.contains(&root.join("repair.txt")));
        assert!(!scope.contains(&root.join("failed.txt")));
    }

    #[test]
    fn changed_paths_share_the_workspace_base_and_reject_outside_paths() {
        let directory = tempdir().expect("temporary directory");
        let root = directory.path().join("workspace");
        let absolute = root.join("nested/source.rs");
        let scope = ChangeScope::from_changes(
            &root,
            &[
                WorkspaceChange::Upsert(PathBuf::from("nested/source.rs")),
                WorkspaceChange::Upsert(absolute.clone()),
            ],
        )
        .expect("workspace-relative change scope");
        assert_eq!(scope.scan_paths(), std::slice::from_ref(&absolute));
        assert!(scope.contains(&absolute));
        assert!(!scope.contains(&root.join("source.rs")));

        for path in [
            PathBuf::from("../outside.rs"),
            directory.path().join("outside.rs"),
            root.join("../outside.rs"),
        ] {
            assert!(ChangeScope::from_changes(&root, &[WorkspaceChange::Upsert(path)]).is_err());
        }
    }

    #[tokio::test]
    async fn indexes_catalog_sources_readable_text_and_shebang_scripts() {
        let directory = tempdir().expect("temporary directory");
        std::fs::write(directory.path().join("readable"), "ordinary text 中文 😀").expect("text");
        std::fs::write(directory.path().join("known.txt"), "ordinary text 中文 😀")
            .expect("catalog text");
        std::fs::write(directory.path().join("script"), "#!/bin/sh\necho hello\n")
            .expect("shebang script");
        let mut utf16 = vec![0xff, 0xfe];
        utf16.extend("UTF-16 文本 😀".encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(directory.path().join("encoded"), utf16).expect("UTF-16");
        std::fs::write(
            directory.path().join("database"),
            b"SQLite format 3\0payload",
        )
        .expect("database");
        std::fs::write(directory.path().join("unrecognized"), [0, 1, 2, 3]).expect("binary");
        std::fs::write(
            directory.path().join("document.docx"),
            b"unsupported document fixture",
        )
        .expect("unsupported document");
        let workspace = workspace(directory.path());
        let scanner = NativeScanner::default();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let result = index_workspace(&IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            models: &TestModels(&[&model]),
            embedding_concurrency: Some(1),
            on_progress: None,
            signal: None,
            changes: &[],
        })
        .await
        .expect("index supported sources");
        assert_eq!(result.files_added, 4);
        let files = storage.list_files().expect("files");
        assert_eq!(files.len(), 4);
        assert!(files.iter().all(|file| file.index_status().is_indexed()));
        assert_eq!(
            files
                .iter()
                .map(|file| file.relative_path().to_path_buf())
                .collect::<HashSet<_>>(),
            ["readable", "known.txt", "script", "encoded"]
                .into_iter()
                .map(PathBuf::from)
                .collect()
        );
        assert_eq!(storage.identities.lock().expect("catalog").len(), 4);
        assert_eq!(result.skipped.len(), 3);
        assert_eq!(
            result
                .skipped
                .iter()
                .map(|file| file.path.clone())
                .collect::<HashSet<_>>(),
            ["database", "unrecognized", "document.docx"]
                .into_iter()
                .map(|name| workspace.source_root().join(name))
                .collect()
        );
    }

    #[tokio::test]
    async fn classification_errors_stay_with_files_and_missing_timestamps_are_not_cached() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("fixture");
        std::fs::write(&path, "#!/bin/sh\necho hello\n").expect("fixture");
        let workspace = workspace(directory.path());
        let discovered = DiscoveredFile {
            root: workspace.source_root().to_path_buf(),
            relative_path: PathBuf::from("fixture"),
            size_bytes: 21,
            modified_epoch_ms: None,
            source_fingerprint: "metadata-v1:21:unknown".to_owned(),
        };
        let control = TaskControl::default();
        let (first, _) = classify_files(&workspace, vec![discovered.clone()], &[], &control)
            .await
            .expect("classify");
        let mut scan = first.into_iter().next().expect("scanned file");
        scan.id = Some(FileId::new(1));
        let mut stored = scan.to_record().expect("registered source");
        stored
            .set_snapshot(FileSnapshot {
                content_hash: Some("previous hash".to_owned()),
                ..stored.snapshot().clone()
            })
            .expect("file snapshot");
        stored
            .set_index_status(FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 1,
            })
            .expect("file status");
        let (second, _) = classify_files(
            &workspace,
            vec![discovered.clone()],
            &[stored.clone()],
            &control,
        )
        .await
        .expect("reclassify");
        assert_eq!(
            second[0].formats.as_deref(),
            Some([FileFormat::Shell].as_slice())
        );
        assert_eq!(compute_diff(second, &[stored]).modified, 1);
        std::fs::remove_file(path).expect("remove source during scan");
        let (missing, _) = classify_files(&workspace, vec![discovered], &[], &control)
            .await
            .expect("per-file failure");
        assert_eq!(missing.len(), 1);
        assert_eq!(
            missing[0].detection_error.as_ref().expect("error").code(),
            EngineError::NOT_FOUND
        );
        control.cancellation.cancel();
        assert!(
            classify_files(&workspace, Vec::new(), &[], &control)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn unchanged_files_skip_detection_but_pending_files_are_reclassified() {
        let directory = tempdir().expect("temporary directory");
        let workspace = workspace(directory.path());
        let discovered = DiscoveredFile {
            root: workspace.source_root().to_path_buf(),
            relative_path: PathBuf::from("no-extension"),
            size_bytes: 4,
            modified_epoch_ms: Some(1),
            source_fingerprint: String::new(),
        };
        let mut stored = FileRecord::new(
            FileId::new(1),
            SourcePath::new("no-extension").expect("path"),
            FileSnapshot {
                size_bytes: 4,
                modified_epoch_ms: Some(1),
                content_hash: Some("existing hash".to_owned()),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 1,
            },
        )
        .expect("file record");
        let control = TaskControl::default();
        // No source exists: a format probe would fail. Discovery and the saved
        // snapshot are sufficient to retain a successful unchanged index.
        let (scanned, skipped) = classify_files(
            &workspace,
            vec![discovered.clone()],
            std::slice::from_ref(&stored),
            &control,
        )
        .await
        .expect("unchanged classification");
        assert!(skipped.is_empty());
        assert!(scanned[0].detection_error.is_none());
        assert_eq!(
            compute_diff(scanned, std::slice::from_ref(&stored)).unchanged,
            1
        );

        for status in [
            FileIndexStatus::NotIndexed,
            FileIndexStatus::Failed {
                error: "previous failure".to_owned(),
            },
        ] {
            stored.set_index_status(status).expect("file status");
            let (pending, _) = classify_files(
                &workspace,
                vec![discovered.clone()],
                std::slice::from_ref(&stored),
                &control,
            )
            .await
            .expect("pending classification");
            assert_eq!(
                pending[0]
                    .detection_error
                    .as_ref()
                    .expect("source must be read")
                    .code(),
                EngineError::NOT_FOUND
            );
            assert_eq!(
                compute_diff(pending, std::slice::from_ref(&stored)).pending,
                1
            );
        }
    }

    #[tokio::test]
    async fn tighter_size_limits_recheck_unchanged_files() {
        let directory = tempdir().expect("temporary directory");
        std::fs::write(directory.path().join("large.rs"), "fn main() {}\n")
            .expect("source for format validation");
        let mut workspace = workspace(directory.path());
        workspace = with_scan_rules(
            &workspace,
            &crate::api::index::options::ScanRulesUpdate {
                max_file_size_bytes: Some(Some(3 * MIN_DEFAULT_FILE_SIZE_BYTES)),
                ..Default::default()
            },
        );
        let discovered = DiscoveredFile {
            root: workspace.source_root().to_path_buf(),
            relative_path: PathBuf::from("large.rs"),
            size_bytes: 2 * MIN_DEFAULT_FILE_SIZE_BYTES,
            modified_epoch_ms: Some(1),
            source_fingerprint: String::new(),
        };
        let stored = FileRecord::new(
            FileId::new(1),
            SourcePath::new("large.rs").expect("path"),
            FileSnapshot {
                size_bytes: discovered.size_bytes,
                modified_epoch_ms: discovered.modified_epoch_ms,
                content_hash: Some("existing hash".to_owned()),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 1,
            },
        )
        .expect("file record");
        let control = TaskControl::default();
        let (scanned, _) = classify_files(
            &workspace,
            vec![discovered.clone()],
            std::slice::from_ref(&stored),
            &control,
        )
        .await
        .expect("explicit limit");
        assert_eq!(
            compute_diff(scanned, std::slice::from_ref(&stored)).unchanged,
            1
        );

        for maximum in [None, Some(0)] {
            workspace = with_scan_rules(
                &workspace,
                &crate::api::index::options::ScanRulesUpdate {
                    max_file_size_bytes: Some(maximum),
                    ..Default::default()
                },
            );
            let (scanned, skipped) = classify_files(
                &workspace,
                vec![discovered.clone()],
                std::slice::from_ref(&stored),
                &control,
            )
            .await
            .expect("tighter size limit");
            assert!(scanned.is_empty());
            assert_eq!(skipped[0].reason, SkippedFileReason::TooLarge);
            assert_eq!(
                skipped[0].limit_bytes,
                Some(maximum.unwrap_or(MIN_DEFAULT_FILE_SIZE_BYTES))
            );
            assert_eq!(
                compute_diff(scanned, std::slice::from_ref(&stored)).deleted,
                std::slice::from_ref(&stored)
            );
        }
    }

    #[tokio::test]
    async fn large_unchanged_extensionless_text_is_retained_after_classification() {
        let directory = tempdir().expect("temporary directory");
        let workspace = workspace(directory.path());
        let size = MIN_DEFAULT_FILE_SIZE_BYTES + 1;
        std::fs::write(
            directory.path().join("notes"),
            vec![b'x'; usize::try_from(size).expect("test size")],
        )
        .expect("extensionless text");
        let discovered = DiscoveredFile {
            root: workspace.source_root().to_path_buf(),
            relative_path: PathBuf::from("notes"),
            size_bytes: size,
            modified_epoch_ms: Some(1),
            source_fingerprint: String::new(),
        };
        let stored = FileRecord::new(
            FileId::new(1),
            SourcePath::new("notes").expect("path"),
            FileSnapshot {
                size_bytes: size,
                modified_epoch_ms: Some(1),
                content_hash: Some("existing hash".to_owned()),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 1,
            },
        )
        .expect("file record");
        let (scanned, skipped) = classify_files(
            &workspace,
            vec![discovered],
            std::slice::from_ref(&stored),
            &TaskControl::default(),
        )
        .await
        .expect("text classification");
        assert_eq!(scanned.len(), 1);
        assert!(skipped.is_empty());
        assert_eq!(
            scanned[0].formats.as_deref(),
            Some([FileFormat::Text].as_slice())
        );
        let diff = compute_diff(scanned, &[stored]);
        assert_eq!(diff.unchanged, 1);
        assert!(diff.deleted.is_empty());
    }

    #[test]
    fn keeps_host_errors_outside_the_engine_api_boundary() {
        let origin_line = line!() + 1;
        let error = map_host_error(HostError::cancelled("native host operation was cancelled"));
        assert_eq!(error.code(), EngineError::CANCELLED);
        assert!(
            error
                .origin()
                .file
                .ends_with("src/pipelines/indexing/pipeline.rs")
        );
        assert_eq!(error.origin().line, origin_line);
        let invalid = map_host_error(HostError::invalid_argument("bad root"));
        assert_eq!(invalid.code(), EngineError::INVALID_ARGUMENT);
    }
}
