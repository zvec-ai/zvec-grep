use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use zg_host_native::{
    DiscoveredFile, HostError, HostErrorSite, ReadBatchRequest, RootSpec, ScanRequest,
    ScanSnapshot, SourceFile as HostSource, TaskControl, WorkspaceScannerPort,
};

use crate::{
    EngineError, ErrorSite,
    api::{
        context::ContextOptions,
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
        CollectionKind, Content, ContentKind, DEFAULT_WORD_MAX_FILE_SIZE_BYTES, Entity,
        EntityFragment, EntityId, EntityMetadata, FileCategory, FileDerivedStatus, FileFormat,
        FileGraphResult, FileId, FileIndexStatus, FileRecord, FileSnapshot, FragmentId,
        ImageContent, IndexDescriptor, Range, SourcePath, Workspace, content_has_value,
        is_phase1_supported_docx_path,
        model::{EmbeddingModelInfo, EmbeddingPurpose, EmbeddingResult},
    },
    extraction::{
        ExtractedBlob, ExtractedEntity, ExtractionOperation, ExtractionRequest, ExtractionService,
        Preparation, bind_occurrence_section_ids, normalized_code_path,
        vector_content_for_fragment_with_prefix,
    },
    file_selection::ScanPolicy,
    models::{
        EmbeddingConcurrencyDefaults, EmbeddingOptions, EmbeddingPrepareOptions, ModelError,
        ModelRuntimeLease,
    },
    storage::types::IndexedFragment,
    utils::{collapse_whitespace, sha256_hex},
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

#[derive(Clone)]
pub(crate) struct IndexingContext<'context> {
    pub workspace: &'context Workspace,
    pub storage: &'context dyn IndexStorage,
    pub scanner: &'context dyn WorkspaceScannerPort,
    pub extractor: &'context ExtractionService,
    pub embedding_models: &'context [&'context dyn IndexEmbeddingRuntime],
    pub embedding_concurrency: Option<usize>,
    pub on_progress: Option<IndexProgressReporter>,
    pub signal: Option<CancellationToken>,
    pub changes: &'context [WorkspaceChange],
}

struct IndexOperationState<'a> {
    extraction: ExtractionOperation<'a>,
    timings: TimingCollector,
    prepared_models: std::collections::HashSet<String>,
    deferred: BTreeMap<CollectionKind, EngineError>,
    remote_media_auth: Option<&'a crate::authorization::RemoteMediaAuthGate>,
}

#[cfg(test)]
pub(in crate::pipelines) async fn index_workspace(
    context: &IndexingContext<'_>,
) -> Result<IndexResult, EngineError> {
    index_workspace_with_snapshot(context, None, BTreeMap::new()).await
}

#[cfg(test)]
pub(super) async fn index_workspace_with_snapshot(
    context: &IndexingContext<'_>,
    snapshot: Option<TimedScan>,
    deferred: BTreeMap<CollectionKind, EngineError>,
) -> Result<IndexResult, EngineError> {
    index_workspace_with_snapshot_and_files_digest(context, snapshot, None, deferred)
        .await
        .map(|(result, _)| result)
}

/// Discovery reused from workspace analysis still belongs to the first scan.
pub(super) struct TimedScan {
    pub snapshot: ScanSnapshot,
    pub elapsed: Duration,
}

#[cfg(test)]
pub(super) async fn index_workspace_with_snapshot_and_auth(
    context: &IndexingContext<'_>,
    snapshot: Option<TimedScan>,
    remote_media_auth: Option<&crate::authorization::RemoteMediaAuthGate>,
) -> Result<IndexResult, EngineError> {
    index_workspace_with_snapshot_and_files_digest(
        context,
        snapshot,
        remote_media_auth,
        BTreeMap::new(),
    )
    .await
    .map(|(result, _)| result)
}

#[allow(clippy::too_many_lines)]
pub(super) async fn index_workspace_with_snapshot_and_files_digest(
    context: &IndexingContext<'_>,
    snapshot: Option<TimedScan>,
    remote_media_auth: Option<&crate::authorization::RemoteMediaAuthGate>,
    deferred: BTreeMap<CollectionKind, EngineError>,
) -> Result<(IndexResult, Option<String>), EngineError> {
    validate_context(context, &deferred)?;
    let mut operation = IndexOperationState {
        extraction: context.extractor.start_operation(),
        timings: TimingCollector::default(),
        prepared_models: std::collections::HashSet::new(),
        deferred,
        remote_media_auth,
    };
    let started = Instant::now();
    let (snapshot, discovery_time) = match snapshot {
        Some(scan) => {
            // Classification below records the file count for each pass.
            operation.timings.record("index_scan", scan.elapsed, 0);
            (Some(scan.snapshot), scan.elapsed)
        }
        None => (None, Duration::ZERO),
    };

    let first = run_index_pass(context, &mut operation, snapshot, None, &[]).await?;
    let mut passes = vec![first];
    if passes[0].stats.files_failed > 0 {
        let succeeded = passes[0].stats.files_indexed;
        let files_total = passes[0].diff.pending_count();
        report(
            context,
            IndexProgress {
                files_total: Some(files_total),
                files_indexed: Some(succeeded),
                files_failed: Some(passes[0].stats.files_failed),
                detail: Some(format!(
                    "retrying {} failed files",
                    passes[0].stats.files_failed
                )),
                ..IndexProgress::scanning()
            },
        );
        passes.push(
            run_index_pass(
                context,
                &mut operation,
                None,
                Some(ProgressBase {
                    files_succeeded: succeeded,
                    files_total,
                }),
                &passes[0].stats.failed_files,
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
            setup_warning: None,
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
    operation
        .timings
        .record("index_optimize", finalize_started.elapsed(), 1);

    let mut result = build_index_result(
        &passes,
        started.elapsed() + discovery_time,
        operation.timings,
    );
    let mut warnings = operation.extraction.into_warnings();
    for pass in &passes {
        for warning in &pass.stats.warnings {
            if !warnings.contains(warning) {
                warnings.push(warning.clone());
            }
        }
    }
    result.warnings = warnings;
    let detail = if result.files_failed > 0 {
        "indexing completed with failed files"
    } else {
        DETAIL_INDEXING_COMPLETE
    };
    report(
        context,
        IndexProgress {
            phase: IndexProgressPhase::Done,
            setup_warning: None,
            files_total: Some(final_pass.diff.pending_count()),
            files_indexed: Some(final_pass.stats.files_indexed),
            files_failed: Some(result.files_failed),
            detail: Some(detail.to_owned()),
            embedding: None,
        },
    );
    let unchanged_files_digest = (passes.len() == 1)
        .then(|| passes[0].unchanged_files_digest.clone())
        .flatten();
    Ok((result, unchanged_files_digest))
}

pub(crate) async fn get_workspace_index_status(
    workspace: &Workspace,
    storage: &dyn IndexStorage,
    scanner: &dyn WorkspaceScannerPort,
    signal: Option<CancellationToken>,
    detailed: bool,
) -> Result<IndexStats, EngineError> {
    let stored_files = storage.list_files()?;
    workspace_index_status_from_files(
        workspace,
        async { Ok(stored_files) },
        scanner,
        signal,
        detailed,
    )
    .await
}

pub(super) async fn workspace_index_status_from_files(
    workspace: &Workspace,
    stored_files: impl Future<Output = Result<Vec<FileRecord>, EngineError>>,
    scanner: &dyn WorkspaceScannerPort,
    signal: Option<CancellationToken>,
    detailed: bool,
) -> Result<IndexStats, EngineError> {
    // D20 / v2.2 §6.2: Status inspection compares per-file derivation fingerprints strictly
    // against the workspace's PUBLISHED expected derivation configuration rather than probing
    // the local query machine's runtime capabilities (avoiding false drift on machines without
    // LibreOffice or with different installed fonts).
    let expected_word_fp = workspace
        .index()
        .descriptor()
        .and_then(IndexDescriptor::word_derivation_fingerprint);
    workspace_index_status_from_files_with_policy(
        workspace,
        stored_files,
        scanner,
        signal,
        detailed,
        DerivationCheckPolicy {
            expected_word_fingerprint: expected_word_fp,
            // D20: Status inspection detects derivation capability drift WITHOUT conflating
            // retryable `TransientDegraded` extraction health with a modified source file!
            retry_transient_degraded: false,
        },
    )
    .await
}

async fn workspace_index_status_from_files_with_policy(
    workspace: &Workspace,
    stored_files: impl Future<Output = Result<Vec<FileRecord>, EngineError>>,
    scanner: &dyn WorkspaceScannerPort,
    signal: Option<CancellationToken>,
    detailed: bool,
    derivation_policy: DerivationCheckPolicy<'_>,
) -> Result<IndexStats, EngineError> {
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
    let stored_files = stored_files.await?;
    let (discovered_files, _) = classify_files_with_policy(
        workspace,
        snapshot.files,
        &stored_files,
        derivation_policy,
        &control,
    )
    .await?;
    let mut diff = compute_diff_with_policy(discovered_files, &stored_files, derivation_policy);
    if detailed {
        resolve_status_modifications(scanner, &control, derivation_policy, &mut diff).await?;
    }

    // A skipped file needs no further work until its contents change.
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
    unchanged_files_digest: Option<String>,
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
    /// Per-file/per-occurrence non-fatal warnings emitted during embedding isolation (D18).
    warnings: Vec<String>,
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

#[allow(clippy::too_many_lines)]
async fn run_index_pass(
    context: &IndexingContext<'_>,
    operation: &mut IndexOperationState<'_>,
    snapshot: Option<ScanSnapshot>,
    progress_base: Option<ProgressBase>,
    retry_paths: &[PathBuf],
) -> Result<IndexPassResult, EngineError> {
    throw_if_cancelled(context.signal.as_ref())?;
    report(
        context,
        IndexProgress {
            files_total: progress_base.map(|base| base.files_total),
            files_indexed: progress_base.map(|base| base.files_succeeded),
            detail: Some(if progress_base.is_some() {
                "scanning retry candidates".to_owned()
            } else if context.changes.is_empty() {
                "scanning files".to_owned()
            } else {
                "scanning changed paths".to_owned()
            }),
            ..IndexProgress::scanning()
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
    let snapshot = match snapshot {
        Some(snapshot) => snapshot,
        None => context
            .scanner
            .discover(
                &ScanRequest {
                    roots: vec![host_root(context.workspace)?],
                    scope_paths: scope.scan_paths(),
                },
                &control,
            )
            .await
            .map_err(map_host_error)?,
    };
    let multimodal_enabled = workspace_supports_image_embedding(context);
    let max_image_bytes = workspace_max_image_bytes(context);
    if let Some(published_fp) = context
        .workspace
        .index()
        .descriptor()
        .and_then(IndexDescriptor::word_derivation_fingerprint)
    {
        operation.extraction.seed_word_capability_fingerprint(
            multimodal_enabled,
            max_image_bytes,
            published_fp.to_owned(),
        );
    }
    let expected_word_fp = operation
        .extraction
        .word_capability_fingerprint(multimodal_enabled, max_image_bytes);
    let index_policy = DerivationCheckPolicy {
        expected_word_fingerprint: Some(expected_word_fp.as_str()),
        retry_transient_degraded: true,
    };
    let (scanned, classification_skips) = classify_files_with_policy(
        context.workspace,
        snapshot.files,
        &all_stored,
        index_policy,
        &control,
    )
    .await?;
    let (mut skipped, mut skipped_counts) =
        collect_skips(&snapshot.diagnostics, classification_skips);
    let mut scanned = scope.filter_scanned(root, scanned);
    resolve_scanned_identities(context.storage, &mut scanned)?;
    operation
        .timings
        .record("index_scan", scan_started.elapsed(), scanned.len());

    let diff_started = Instant::now();
    let mut diff = compute_diff_with_policy(scanned, &existing, index_policy);
    operation
        .timings
        .record("index_diff", diff_started.elapsed(), diff.files_scanned);
    report(
        context,
        IndexProgress {
            files_total: Some(progress_base.map_or(diff.candidates.len(), |base| base.files_total)),
            files_indexed: Some(progress_base.map_or(0, |base| base.files_succeeded)),
            detail: Some(format!(
                "{} candidates, {} deleted, {} unchanged",
                diff.candidates.len(),
                diff.deleted.len(),
                diff.unchanged
            )),
            ..IndexProgress::scanning()
        },
    );

    // Keep files excluded by new scan rules if indexing aborts for lack of consent.
    let mut stats =
        index_candidates(context, operation, &control, &mut diff, progress_base).await?;
    let delete_started = Instant::now();
    delete_stale_files(context, &diff.deleted)?;
    operation.timings.record(
        "index_delete_stale",
        delete_started.elapsed(),
        diff.deleted.len(),
    );

    let unchanged_files_digest = unchanged_files_watermark(context, &diff, &all_stored)?;

    // Preparation-time skips join the samples the scan already collected.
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
        unchanged_files_digest,
    })
}

/// Computes the canonical file-store watermark only when graph resolution is
/// enabled and no content or deletion mutations remain (mtime-only snapshot
/// refreshes preserve id, path, status, entity count, and content hash).
fn unchanged_files_watermark(
    context: &IndexingContext<'_>,
    diff: &DiffPlan,
    all_stored: &[FileRecord],
) -> Result<Option<String>, EngineError> {
    if context.storage.graph_enabled() && diff.pending_count() == 0 && diff.deleted.is_empty() {
        Ok(Some(crate::storage::files_watermark_digest(
            all_stored,
            context.signal.as_ref(),
        )?))
    } else {
        Ok(None)
    }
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

/// Policy governing how derivation fingerprints and retryable extraction health
/// participate in file-unchanged short-circuits (D20 / T14 / T30).
#[derive(Clone, Copy, Debug, Default)]
struct DerivationCheckPolicy<'a> {
    expected_word_fingerprint: Option<&'a str>,
    /// True during explicit indexing (retries `TransientDegraded` files);
    /// false during status inspection (avoids misreporting extraction health as source file changes).
    retry_transient_degraded: bool,
}

#[cfg(test)]
fn compute_diff(scanned: Vec<ScannedFile>, existing_files: &[FileRecord]) -> DiffPlan {
    compute_diff_with_policy(scanned, existing_files, DerivationCheckPolicy::default())
}

fn compute_diff_with_policy(
    scanned: Vec<ScannedFile>,
    existing_files: &[FileRecord],
    policy: DerivationCheckPolicy<'_>,
) -> DiffPlan {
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
            // published one: identical bytes and current derivation mean nothing to redo.
            Some(existing)
                if scanned.detection_error.is_none()
                    && file_is_unchanged(existing, &scanned.discovered, policy) =>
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

fn file_derivation_is_current(existing: &FileRecord, policy: DerivationCheckPolicy<'_>) -> bool {
    if policy.retry_transient_degraded
        && existing.derived_status() == Some(FileDerivedStatus::TransientDegraded)
    {
        return false;
    }
    if is_phase1_supported_docx_path(existing.relative_path().as_path())
        && let Some(expected) = policy.expected_word_fingerprint
    {
        return existing.derivation_fingerprint() == Some(expected);
    }
    true
}

fn file_is_unchanged(
    existing: &FileRecord,
    discovered: &DiscoveredFile,
    policy: DerivationCheckPolicy<'_>,
) -> bool {
    let status = existing.index_status();
    (status.is_indexed() || status.is_skipped())
        && existing.snapshot().modified_epoch_ms.is_some()
        && existing.snapshot().size_bytes == discovered.size_bytes
        && existing.snapshot().modified_epoch_ms == discovered.modified_epoch_ms
        && existing.snapshot().content_hash.is_some()
        && file_derivation_is_current(existing, policy)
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
    policy: DerivationCheckPolicy<'_>,
    diff: &mut DiffPlan,
) -> Result<(), EngineError> {
    let mut same_content = 0;
    for candidate in &diff.candidates {
        if candidate.kind != CandidateKind::Modified || candidate.scanned.detection_error.is_some()
        {
            continue;
        }
        let source = match read_source(scanner, control, &candidate.scanned.discovered).await {
            Ok(source) => source,
            // The diff already counts this file as modified. A racing save cannot prove it unchanged.
            Err(error) if error.code() == EngineError::RESOURCE_BUSY => {
                throw_if_cancelled(Some(&control.cancellation))?;
                continue;
            }
            Err(error) => return Err(error),
        };
        let hash = sha256_hex(&source.bytes);
        if candidate.existing.as_ref().is_some_and(|existing| {
            existing.snapshot().size_bytes == candidate.scanned.discovered.size_bytes
                && existing.snapshot().content_hash.as_deref() == Some(hash.as_str())
                && file_derivation_is_current(existing, policy)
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
    model: String,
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
    #[allow(dead_code)]
    media_blobs: Vec<ExtractedBlob>,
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
    operation: &mut IndexOperationState<'_>,
    control: &TaskControl,
    diff: &mut DiffPlan,
    progress_base: Option<ProgressBase>,
) -> Result<IndexWriteStats, EngineError> {
    let mut running = FuturesUnordered::new();
    let result = index_candidates_inner(
        context,
        operation,
        control,
        diff,
        progress_base,
        &mut running,
    )
    .await;
    // Preparation and storage failures must also settle already-started native work
    // before the service releases model permits and the workspace writer.
    drain_embedding_futures(&mut running).await;
    result
}

#[expect(
    clippy::too_many_lines,
    reason = "the bounded prepare/schedule/drain loop is clearest as one linear orchestration"
)]
async fn index_candidates_inner<'context>(
    context: &'context IndexingContext<'context>,
    operation: &mut IndexOperationState<'_>,
    control: &TaskControl,
    diff: &mut DiffPlan,
    progress_base: Option<ProgressBase>,
    running: &mut FuturesUnordered<EmbeddingFuture<'context>>,
) -> Result<IndexWriteStats, EngineError> {
    let mut batches = std::collections::BTreeMap::new();
    let mut task_limit = 1;
    for &model in context.embedding_models {
        let policy = resolve_index_batch_policy(context.embedding_concurrency, model)?;
        let scheduler = Arc::new(EmbeddingScheduler::new(policy));
        task_limit = task_limit.max(scheduler.task_concurrency());
        batches.insert(
            model.info().model().reference(),
            ModelBatch {
                model,
                scheduler,
                files: Vec::new(),
                fragments: 0,
                image_bytes: 0,
            },
        );
    }
    let mut stats = IndexWriteStats::default();
    report_indexing(
        context,
        &stats,
        diff,
        progress_base,
        None,
        batches
            .values()
            .next()
            .map(|batch| batch.scheduler.snapshot()),
    );

    let expected_word_fp = operation.extraction.word_capability_fingerprint(
        workspace_supports_image_embedding(context),
        workspace_max_image_bytes(context),
    );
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
            prepare_candidate(
                context,
                &mut operation.extraction,
                control,
                &candidate,
                expected_word_fp.as_str(),
            )
            .await
        };
        operation
            .timings
            .record("index_prepare", prepare_started.elapsed(), 1);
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
            let detail = commit_file(
                Some(context.workspace.layout()),
                context.storage,
                prepared,
                Vec::new(),
                &[],
                &mut stats,
            )?;
            operation
                .timings
                .record("index_commit", commit_started.elapsed(), 1);
            report_indexing(context, &stats, diff, progress_base, Some(detail), None);
            continue;
        }

        if let Some(gate) = operation.remote_media_auth
            && prepared
                .entities
                .iter()
                .any(|entity| matches!(entity.content(), Content::MediaRef(_)))
        {
            gate.require_document_media()?;
        }

        // A standalone image is one complete entity. All textual fragments,
        // including code, share the workspace's default runtime.
        let reference = &prepared.fragments[0].model;
        if prepared
            .fragments
            .iter()
            .any(|fragment| &fragment.model != reference)
        {
            return Err(EngineError::internal(
                "a source spans multiple embedding models",
            ));
        }
        // The scan is only a preview. Check the actual content before adding
        // it to a batch, even when both collections share the same runtime.
        let mut image_bytes = 0;
        for entity in &prepared.entities {
            if matches!(entity.content(), Content::MediaRef(_)) {
                continue;
            }
            let kind = entity.content().collection();
            if let Some(error) = operation.deferred.remove(&kind) {
                return Err(error);
            }
            if let Content::Image(image) = entity.content() {
                image_bytes += image.data().len() as u64;
            }
        }
        let batch = batches
            .get_mut(reference)
            .ok_or_else(|| EngineError::internal("no embedding runtime for prepared file"))?;
        let maximum = batch.model.info().model().max_batch_size();
        if batch.fragments + prepared.fragments.len() > maximum
            || batch.image_bytes + image_bytes > crate::extraction::image::MAX_IMAGE_BYTES
        {
            batch
                .flush(context, &mut operation.prepared_models, running)
                .await?;
        }
        batch.fragments += prepared.fragments.len();
        batch.image_bytes += image_bytes;
        batch.files.push(prepared);
        if batch.fragments >= maximum {
            batch
                .flush(context, &mut operation.prepared_models, running)
                .await?;
        }

        while running.len() >= task_limit
            && let Some(outcome) = running.next().await
        {
            apply_embedding_outcome(
                context,
                diff,
                progress_base,
                &mut operation.timings,
                &mut stats,
                outcome,
            )?;
        }
    }

    for batch in batches.values_mut() {
        batch
            .flush(context, &mut operation.prepared_models, running)
            .await?;
        if running.len() >= task_limit
            && let Some(outcome) = running.next().await
        {
            apply_embedding_outcome(
                context,
                diff,
                progress_base,
                &mut operation.timings,
                &mut stats,
                outcome,
            )?;
        }
    }
    while let Some(outcome) = running.next().await {
        apply_embedding_outcome(
            context,
            diff,
            progress_base,
            &mut operation.timings,
            &mut stats,
            outcome,
        )?;
    }
    throw_if_cancelled(context.signal.as_ref())?;
    // Deferred blob GC: preserve every blob referenced by published files, active read-session
    // pins (`active_pinned_hashes`), and pending staged/backup generations (S04 / T15 / T27).
    if let Some(storage_dir) = context.storage.storage_dir()
        && let Ok(published) = context.storage.list_files()
    {
        let _ = crate::storage::blobs::run_workspace_blob_gc(
            context.workspace.layout(),
            storage_dir,
            &published,
        );
    }
    Ok(stats)
}

struct ModelBatch<'a> {
    model: &'a dyn IndexEmbeddingRuntime,
    scheduler: Arc<EmbeddingScheduler>,
    files: Vec<PreparedFile>,
    fragments: usize,
    image_bytes: u64,
}

impl<'a> ModelBatch<'a> {
    async fn flush(
        &mut self,
        context: &IndexingContext<'_>,
        prepared: &mut std::collections::HashSet<String>,
        running: &mut FuturesUnordered<EmbeddingFuture<'a>>,
    ) -> Result<(), EngineError> {
        if self.files.is_empty() {
            return Ok(());
        }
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
        self.fragments = 0;
        self.image_bytes = 0;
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
            EmbeddedFileOutcome::Success {
                file,
                vectors,
                truncated,
                warnings,
            } => {
                stats.warnings.extend(warnings);
                let commit_started = Instant::now();
                let detail = commit_file(
                    Some(context.workspace.layout()),
                    context.storage,
                    file,
                    vectors,
                    &truncated,
                    stats,
                )?;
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
    workspace_layout: Option<&crate::domain::WorkspaceLayout>,
    storage: &dyn IndexStorage,
    mut file: PreparedFile,
    vectors: Vec<Vec<f32>>,
    truncated: &[usize],
    stats: &mut IndexWriteStats,
) -> Result<String, EngineError> {
    if file.fragments.len() != vectors.len() {
        return Err(EngineError::internal(format!(
            "entity/vector count mismatch: fragments={} vectors={}",
            file.fragments.len(),
            vectors.len()
        )));
    }
    // Persist model input truncation evidence onto owning EntityFragments (v2.2 §6.1).
    if !truncated.is_empty() {
        let truncated_ids: std::collections::HashSet<&str> = truncated
            .iter()
            .filter_map(|&idx| file.fragments.get(idx))
            .map(|f| f.fragment_id.as_str())
            .collect();
        for entity in &mut file.entities {
            if entity
                .fragments()
                .iter()
                .any(|f| truncated_ids.contains(f.id.as_str()))
            {
                let mut updated = entity.fragments().to_vec();
                for frag in &mut updated {
                    if truncated_ids.contains(frag.id.as_str()) {
                        frag.embedding_truncated = true;
                    }
                }
                entity.set_fragments(updated)?;
            }
        }
    }
    // Write-Before-Publish: atomically write content-addressed blobs and exclusively initialize
    // the workspace media signing key ONLY when media exist (S05 / T27).
    if !file.media_blobs.is_empty()
        && let Some(storage_dir) = storage.storage_dir()
    {
        let blob_store = crate::storage::blobs::BlobStore::new(storage_dir);
        blob_store.write_blobs(
            file.media_blobs
                .iter()
                .map(|blob| (blob.sha256.as_str(), blob.bytes.as_slice())),
        )?;
    }
    if (!file.media_blobs.is_empty() || !file.file.media_occurrences().is_empty())
        && let Some(layout) = workspace_layout
    {
        crate::storage::media_handle::load_or_create_media_key(layout)?;
    }
    let public_entities = file.entities.len();
    let entries = file
        .fragments
        .into_iter()
        .zip(vectors)
        .map(|(fragment, vector)| IndexedFragment {
            model: fragment.model,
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

/// Preparation can detect unsupported content that file discovery cannot.
enum CandidateExtraction {
    Extracted {
        extracted: Box<crate::extraction::ExtractionOutput>,
        chunk_options: crate::extraction::ChunkOptions,
    },
    Skipped(SkippedFileReason),
}

fn workspace_supports_image_embedding(context: &IndexingContext<'_>) -> bool {
    context
        .workspace
        .index()
        .descriptor()
        .and_then(|descriptor| descriptor.word_image_model())
        .is_some()
}

fn workspace_max_image_bytes(context: &IndexingContext<'_>) -> Option<usize> {
    context
        .workspace
        .index()
        .descriptor()
        .and_then(IndexDescriptor::word_image_model)
        .and_then(EmbeddingModelInfo::max_image_bytes)
}

async fn extract_candidate(
    context: &IndexingContext<'_>,
    extraction: &mut ExtractionOperation<'_>,
    control: &TaskControl,
    path: &SourcePath,
    formats: &[FileFormat],
    bytes: Vec<u8>,
) -> Result<CandidateExtraction, EngineError> {
    let multimodal_enabled = workspace_supports_image_embedding(context);
    let image = FileCategory::Image.matches_any(formats);
    let source = match extraction
        .prepare(ExtractionRequest {
            path,
            formats,
            bytes,
            multimodal_enabled,
            max_raw_file_bytes: context.workspace.scan().max_file_size_bytes(),
            max_media_bytes: workspace_max_image_bytes(context),
            signal: control.cancellation.clone(),
            on_progress: context
                .on_progress
                .clone()
                .map(model_progress::for_extraction),
        })
        .await?
    {
        Preparation::Ready(source) => source,
        Preparation::Skipped(reason) => return Ok(CandidateExtraction::Skipped(reason)),
    };
    // The model is read after preparation, so a path with no text leaves the
    // index even when no embedding model is ready yet.
    let kind = if image {
        ContentKind::Image
    } else {
        ContentKind::Text
    };
    let model = model_for_content(context, kind)?;
    let options = index_chunk_options(model.max_input_tokens(), source.text());
    let graph = context
        .workspace
        .index()
        .descriptor()
        .is_some_and(IndexDescriptor::graph);
    Ok(CandidateExtraction::Extracted {
        extracted: Box::new(source.extract(path, formats, options, graph, multimodal_enabled)?),
        chunk_options: options,
    })
}

#[allow(clippy::too_many_lines)]
async fn prepare_candidate(
    context: &IndexingContext<'_>,
    extraction: &mut ExtractionOperation<'_>,
    control: &TaskControl,
    candidate: &IndexCandidate,
    expected_word_fp: &str,
) -> Result<PreparedCandidate, EngineError> {
    let source = read_source(context.scanner, control, &candidate.scanned.discovered).await?;

    let mut file = candidate.scanned.to_record()?;
    file.set_snapshot(FileSnapshot {
        size_bytes: u64::try_from(source.bytes.len())
            .map_err(|_| EngineError::invalid_argument("source byte length exceeds u64"))?,
        modified_epoch_ms: file.snapshot().modified_epoch_ms,
        content_hash: Some(sha256_hex(&source.bytes)),
    })?;
    let index_policy = DerivationCheckPolicy {
        expected_word_fingerprint: Some(expected_word_fp),
        retry_transient_degraded: true,
    };
    if candidate.kind == CandidateKind::Modified
        && candidate.existing.as_ref().is_some_and(|existing| {
            existing.snapshot().size_bytes == file.snapshot().size_bytes
                && existing.snapshot().content_hash == file.snapshot().content_hash
                && file_derivation_is_current(existing, index_policy)
        })
    {
        let prev = candidate.existing.as_ref().expect("unchanged indexed file");
        file.set_index_status(prev.index_status().clone())?;
        file.set_derivation_fingerprint(prev.derivation_fingerprint().map(str::to_owned));
        file.set_derived_status(prev.derived_status());
        file.set_media_occurrences(prev.media_occurrences().to_vec());
        return Ok(PreparedCandidate::Unchanged(file));
    }

    let formats = candidate
        .scanned
        .formats
        .as_ref()
        .ok_or_else(|| EngineError::internal("index candidate must have a detected format"))?;
    let (mut extracted, chunk_options) = match extract_candidate(
        context,
        extraction,
        control,
        file.relative_path(),
        formats,
        source.bytes,
    )
    .await?
    {
        CandidateExtraction::Extracted {
            extracted,
            chunk_options,
        } => (*extracted, chunk_options),
        CandidateExtraction::Skipped(reason) => {
            // D21: Persist the effective derivation fingerprint on deterministically skipped
            // `.docx` files (e.g. encrypted/legacy/unsupported containers) so subsequent runs
            // with unchanged bytes do NOT re-enter extraction!
            if is_phase1_supported_docx_path(file.relative_path().as_path()) {
                file.set_derivation_fingerprint(Some(expected_word_fp.to_owned()));
                file.set_derived_status(Some(FileDerivedStatus::Complete));
            }
            return Ok(skipped_candidate(file, reason));
        }
    };
    let bound = bind_indexed_entities(&file, extracted.fragments)?;
    bind_occurrence_section_ids(&bound.entities, &mut extracted.media_occurrences);
    file.set_derivation_fingerprint(extracted.derivation_fingerprint);
    file.set_derived_status(extracted.derived_status);
    file.set_media_occurrences(extracted.media_occurrences);

    let owners = bound
        .entities
        .iter()
        .map(|entity| {
            Ok((
                entity.id().clone(),
                model_for_content(context, entity.content().kind())?
                    .model()
                    .reference(),
            ))
        })
        .collect::<Result<HashMap<_, _>, EngineError>>()?;
    let mut fragments = prepare_fragments(
        &bound.entities,
        file.relative_path().as_path(),
        chunk_options.max_chunk_chars,
        context
            .workspace
            .index()
            .descriptor()
            .expect("enabled workspace")
            .fts_tokenizer(),
    )?;
    for fragment in &mut fragments {
        fragment.model = owners[&fragment.entity_id].clone();
    }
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
        media_blobs: extracted.media_blobs,
    })))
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
                    | FileFormat::Kotlin
                    | FileFormat::C
                    | FileFormat::Cpp
            )
        })
        .unwrap_or(FileFormat::Unknown)
}

fn model_for_content<'a>(
    context: &'a IndexingContext<'_>,
    kind: ContentKind,
) -> Result<&'a EmbeddingModelInfo, EngineError> {
    context
        .workspace
        .index()
        .descriptor()
        .and_then(|index| index.embedding_model_for(kind))
        .ok_or_else(|| {
            EngineError::unsupported(format!(
                "no embedding model configured for {} content",
                kind.as_str(),
            ))
        })
}

fn prepare_fragments(
    entities: &[Entity],
    relative_path: &Path,
    max_chars: Option<usize>,
    tokenizer: &str,
) -> Result<Vec<PreparedFragment>, EngineError> {
    let aligned = crate::pipelines::fts::aligned_bodies(entities, tokenizer)?;
    entities
        .iter()
        .flat_map(|entity| {
            let aligned = &aligned;
            let code_path = (entity.content().kind() == ContentKind::Code).then_some(relative_path);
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
                    model: String::new(),
                    entity_id: entity.id().clone(),
                    fragment_id: fragment.id.clone(),
                    fts_text: lexical_text_with_path(
                        aligned.get(&fragment.id).map_or(&*content, |body| &body.content),
                        entity.metadata(),
                        code_path,
                    ),
                    embedding_content: vector_content_for_fragment_with_prefix(
                        &content,
                        entity.metadata(),
                        code_path,
                        fragment.vector_prefix.as_deref(),
                        max_chars,
                    ),
                })
            })
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn lexical_text(content: &Content, metadata: Option<&EntityMetadata>) -> String {
    lexical_text_with_path(content, metadata, None)
}

fn lexical_text_with_path(
    content: &Content,
    metadata: Option<&EntityMetadata>,
    code_path: Option<&Path>,
) -> String {
    let (Content::Text(text) | Content::Code(text)) = content else {
        return match content {
            Content::MediaRef(media) => media.proxy_text.clone().unwrap_or_default(),
            _ => String::new(),
        };
    };
    let mut output = String::new();
    if let Some(normalized) = code_path.and_then(normalized_code_path) {
        output.push_str(&normalized);
        output.push('\n');
    }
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
            EntityMetadata::Word(word) => {
                for value in [&word.heading, &word.scope].into_iter().flatten() {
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
        let id = EntityId::new_with_entity_source_map(
            file_id,
            &entity.content,
            &entity.source_range,
            entity.source_map.as_ref(),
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
                    field_origin: fragment.field_origin,
                    vector_prefix: fragment.vector_prefix,
                    embedding_truncated: false,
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

/// A path whose bytes are binary, empty, encrypted, or unsupported leaves the index instead of
/// failing the workspace. Malformed text stays a failure, so it reaches `record_file_failed`.
fn skipped_candidate(file: FileRecord, reason: SkippedFileReason) -> PreparedCandidate {
    PreparedCandidate::Skipped { file, reason }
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

/// Skipped paths never count as failures, so they leave the workspace ready.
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
        truncated: Vec<usize>,
        warnings: Vec<String>,
    },
    Failed {
        file: PreparedFile,
        reason: String,
    },
}

fn mime_to_image_format(mime: &str) -> FileFormat {
    match mime.to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => FileFormat::Jpeg,
        "image/webp" => FileFormat::Webp,
        _ => FileFormat::Png,
    }
}

/// Layer 4 (v2.2 §5.1): transiently materialize `Content::MediaRef` into `Content::Image`
/// from in-memory `media_blobs` ONLY for the duration of an embedding batch call.
fn materialize_content_list(
    raw: &[Content],
    blob_map: &HashMap<&str, &[u8]>,
) -> Result<Vec<Content>, ModelError> {
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        match item {
            Content::MediaRef(media_ref) => {
                let bytes = blob_map
                    .get(media_ref.blob_sha256.as_str())
                    .ok_or_else(|| {
                        ModelError::new(
                            EngineError::NOT_FOUND,
                            format!(
                                "media blob {} missing during runtime embedding materialization",
                                media_ref.blob_sha256
                            ),
                            None,
                        )
                    })?;
                let img = ImageContent::new(bytes.to_vec(), mime_to_image_format(&media_ref.mime))
                    .map_err(|err| {
                        ModelError::new(
                            EngineError::INVALID_ARGUMENT,
                            format!(
                                "invalid image bytes for media blob {}: {err}",
                                media_ref.blob_sha256
                            ),
                            None,
                        )
                    })?;
                out.push(Content::Image(img));
            }
            other => out.push(other.clone()),
        }
    }
    Ok(out)
}

fn build_blob_map(files: &[PreparedFile]) -> HashMap<&str, &[u8]> {
    let mut map = HashMap::new();
    for file in files {
        for blob in &file.media_blobs {
            map.insert(blob.sha256.as_str(), blob.bytes.as_slice());
        }
    }
    map
}

#[cfg(test)]
mod materialization_tracker {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Default)]
    pub(super) struct TrackerState {
        live_bytes: AtomicUsize,
        peak_bytes: AtomicUsize,
    }

    tokio::task_local! {
        static TASK_TRACKER: Arc<TrackerState>;
    }

    pub(super) struct LiveBytesGuard {
        state: Option<Arc<TrackerState>>,
        bytes: usize,
    }

    impl Drop for LiveBytesGuard {
        fn drop(&mut self) {
            if let Some(ref state) = self.state {
                state.live_bytes.fetch_sub(self.bytes, Ordering::SeqCst);
            }
        }
    }

    pub(super) async fn scope<F, Fut, T>(f: F) -> (T, usize)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let state = Arc::new(TrackerState::default());
        let out = TASK_TRACKER.scope(Arc::clone(&state), f()).await;
        (out, state.peak_bytes.load(Ordering::SeqCst))
    }

    pub(super) fn track(contents: &[Vec<crate::domain::Content>]) -> LiveBytesGuard {
        let Ok(state) = TASK_TRACKER.try_with(Arc::clone) else {
            return LiveBytesGuard {
                state: None,
                bytes: 0,
            };
        };
        let bytes: usize = contents
            .iter()
            .flat_map(|list| list.iter())
            .filter_map(|c| match c {
                crate::domain::Content::Image(img) => Some(img.data().len()),
                _ => None,
            })
            .sum();
        let current = state.live_bytes.fetch_add(bytes, Ordering::SeqCst) + bytes;
        let mut prev = state.peak_bytes.load(Ordering::SeqCst);
        while current > prev {
            match state.peak_bytes.compare_exchange_weak(
                prev,
                current,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
        LiveBytesGuard {
            state: Some(state),
            bytes,
        }
    }
}

/// D18: Identify any entity representing a media/formula projection (visual `Content::MediaRef`,
/// `WordUnitKind::Media | Formula | MediaProxy`, or `retrieval_only` text proxy) so content-level
/// embedding failures isolate cleanly without failing core document prose.
fn entity_is_media_projection(entity: &Entity) -> bool {
    matches!(entity.content(), Content::MediaRef(_))
        || matches!(
            entity.metadata(),
            Some(crate::domain::EntityMetadata::Word(w))
                if w.retrieval_only
                    || matches!(
                        w.unit_kind,
                        crate::domain::WordUnitKind::Media
                            | crate::domain::WordUnitKind::Formula
                            | crate::domain::WordUnitKind::MediaProxy
                    )
        )
}

fn file_has_isolatable_media_projections(file: &PreparedFile) -> bool {
    file.entities.iter().any(entity_is_media_projection)
        || file.fragments.iter().any(|frag| {
            frag.embedding_content
                .iter()
                .any(|c| matches!(c, Content::MediaRef(_)))
        })
}

/// Rewrite a visual `Content::MediaRef` entity to a persisted degraded text-proxy entity
/// when visual embedding fails and same-model `proxy_text` fallback succeeds (D18).
fn degrade_entity_to_text_proxy(entity: &Entity, proxy_text: &str) -> Result<Entity, EngineError> {
    let Content::MediaRef(media_ref) = entity.content() else {
        return Ok(entity.clone());
    };
    let origin = match media_ref.kind {
        crate::domain::MediaKind::Formula => crate::domain::WordFieldOrigin::FormulaLinear,
        crate::domain::MediaKind::Image => crate::domain::WordFieldOrigin::AltText,
    };
    let mut word_meta = match entity.metadata() {
        Some(crate::domain::EntityMetadata::Word(w)) => w.clone(),
        _ => crate::domain::WordMetadata::default(),
    };
    let pagination_status = word_meta.pagination_status.clone().unwrap_or(
        crate::domain::WordDocumentPaginationStatus::Unavailable {
            reason: crate::domain::WordPageUnavailableReason::LayoutEngineUnavailable,
            detail: None,
        },
    );
    let location = word_meta.attached_media.first().map_or_else(
        || crate::domain::LocalPageLocation::Unavailable {
            reason: crate::domain::WordPageUnavailableReason::LocalAlignmentFailed,
        },
        |m| m.location.clone(),
    );
    let part = crate::domain::WordSourcePart {
        range: 0..proxy_text.len(),
        block_id: 1,
        origin,
        location: location.clone(),
    };
    let source_map = crate::domain::WordSourceMap {
        document_start: 0,
        text_len: proxy_text.len(),
        document_pagination: pagination_status,
        parts: vec![part],
    };
    let pages = source_map.locate(0..proxy_text.len())?.into_aggregate();
    let unit_ordinal = match entity.source_range() {
        Range::Word(wr) => wr.unit_ordinal,
        _ => 0,
    };
    let range = Range::Word(Arc::new(crate::domain::WordRange {
        unit_ordinal,
        pages,
    }));
    word_meta.unit_kind = crate::domain::WordUnitKind::MediaProxy;
    word_meta.retrieval_only = true;
    let frags: Vec<EntityFragment> = entity
        .fragments()
        .iter()
        .map(|f| EntityFragment {
            id: f.id.clone(),
            range: Range::Full,
            field_origin: Some(origin),
            vector_prefix: None,
            embedding_truncated: f.embedding_truncated,
        })
        .collect();
    Entity::new(
        entity.id().clone(),
        entity.file_id(),
        range,
        Content::Text(proxy_text.to_owned()),
        Some(crate::domain::EntityMetadata::Word(word_meta)),
        frags,
    )?
    .with_source_map(Some(crate::domain::EntitySourceMap::Word(Arc::new(
        source_map,
    ))))
}

fn record_permanent_partial(file: &mut FileRecord) {
    let next = file
        .derived_status()
        .map_or(FileDerivedStatus::PermanentPartial, |existing| {
            existing.merge(FileDerivedStatus::PermanentPartial)
        });
    file.set_derived_status(Some(next));
}

fn entity_media_occurrence_id(entity: &Entity) -> Option<String> {
    if let Content::MediaRef(m) = entity.content() {
        return Some(m.occurrence_id.clone());
    }
    if let Some(crate::domain::EntityMetadata::Word(w)) = entity.metadata()
        && let Some(first) = w.attached_media.first()
    {
        return Some(first.occurrence_id.clone());
    }
    None
}

/// Record a same-revision per-occurrence embedding projection status on BOTH
/// [`FileRecord::media_occurrences`] and every surviving entity's [`WordAttachedMedia`] WITHOUT
/// corrupting [`MediaRenderStatus`] (a valid persisted blob stays `render_status: Ready` and
/// remains readable on demand via CLI/MCP — D18).
fn record_occurrence_projection_status(
    file: &mut FileRecord,
    entities: &mut [Entity],
    occ_id: Option<&str>,
    status: &crate::domain::MediaProjectionStatus,
    detail: &str,
    warnings: &mut Vec<String>,
) {
    let path_display = file.relative_path().display().to_string();
    if let Some(occ_id) = occ_id {
        let mut updated = file.media_occurrences().to_vec();
        for occ in &mut updated {
            if occ.occurrence_id == occ_id {
                occ.projection_status = Some(status.clone());
            }
        }
        file.set_media_occurrences(updated);
        for entity in entities.iter_mut() {
            let needs_sync = matches!(
                entity.metadata(),
                Some(crate::domain::EntityMetadata::Word(w))
                    if w.attached_media.iter().any(|m| m.occurrence_id == occ_id)
            );
            if needs_sync
                && let Some(crate::domain::EntityMetadata::Word(mut word)) =
                    entity.metadata().cloned()
            {
                for attached in &mut word.attached_media {
                    if attached.occurrence_id == occ_id {
                        attached.projection_status = Some(status.clone());
                    }
                }
                if let Ok(rebuilt) = Entity::new(
                    entity.id().clone(),
                    entity.file_id(),
                    entity.source_range().clone(),
                    entity.content().clone(),
                    Some(crate::domain::EntityMetadata::Word(word)),
                    entity.fragments().to_vec(),
                ) && let Ok(rebuilt) =
                    rebuilt.with_source_map(entity.entity_source_map().cloned())
                {
                    *entity = rebuilt;
                }
            }
        }
        warnings.push(format!(
            "{path_display}: media occurrence '{occ_id}' {detail}"
        ));
    } else {
        warnings.push(format!("{path_display}: media projection {detail}"));
    }
}

/// Validate final `(entities, fragments, vectors)` structural invariants before atomic commit (D18).
fn validate_rebuilt_projection_invariants(
    entities: &[Entity],
    fragments: &[PreparedFragment],
    vectors: &[Vec<f32>],
) -> Result<(), String> {
    if fragments.len() != vectors.len() {
        return Err(format!(
            "fragment/vector count mismatch after isolation: fragments={} vectors={}",
            fragments.len(),
            vectors.len()
        ));
    }
    let entity_map: HashMap<&EntityId, &Entity> = entities.iter().map(|e| (e.id(), e)).collect();
    let mut frag_counts: HashMap<&EntityId, usize> = HashMap::new();
    for frag in fragments {
        let Some(owner) = entity_map.get(&frag.entity_id) else {
            return Err(format!(
                "orphan fragment '{}' references missing entity '{}'",
                frag.fragment_id.as_str(),
                frag.entity_id.as_str()
            ));
        };
        if !owner.fragments().iter().any(|ef| ef.id == frag.fragment_id) {
            return Err(format!(
                "fragment '{}' missing from owning entity '{}'",
                frag.fragment_id.as_str(),
                frag.entity_id.as_str()
            ));
        }
        let has_media_ref = frag
            .embedding_content
            .iter()
            .any(|c| matches!(c, Content::MediaRef(_)));
        let owner_is_media_ref = matches!(owner.content(), Content::MediaRef(_));
        if has_media_ref != owner_is_media_ref {
            return Err(format!(
                "projection content mismatch on entity '{}': owner_media_ref={owner_is_media_ref} frag_media_ref={has_media_ref}",
                frag.entity_id.as_str()
            ));
        }
        *frag_counts.entry(&frag.entity_id).or_default() += 1;
    }
    for entity in entities {
        if frag_counts.get(&entity.id()).copied().unwrap_or(0) == 0 {
            return Err(format!(
                "entity '{}' retained with zero fragments after isolation",
                entity.id().as_str()
            ));
        }
    }
    Ok(())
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
        let outcome =
            embed_single_file_with_isolation(file, model, &scheduler, signal.as_ref(), progress)
                .await?;
        return Ok(EmbeddingBatchOutcome {
            outcomes: vec![outcome],
            duration: started.elapsed(),
        });
    }
    report_embedding_progress(progress.as_ref(), &scheduler, describe_files(&files));
    // D17: Defer `Content::MediaRef` materialization until INSIDE `embed_with_retry_lazy`
    // AFTER acquiring the scheduler concurrency permit!
    let result = {
        let blob_map = build_blob_map(&files);
        let raw_contents: Vec<&[Content]> = files
            .iter()
            .flat_map(|file| file.fragments.iter())
            .map(|fragment| fragment.embedding_content.as_slice())
            .collect();
        embed_with_retry_lazy(
            model,
            &raw_contents,
            &blob_map,
            &scheduler,
            signal.as_ref(),
            progress.clone(),
        )
        .await
    };
    let outcomes = match result {
        Ok(embedding) => split_embedding(files, embedding),
        Err(error) if error.should_fail_fast() => return Err(error),
        Err(_) => {
            let mut outcomes = Vec::with_capacity(files.len());
            for file in files {
                let outcome = embed_single_file_with_isolation(
                    file,
                    model,
                    &scheduler,
                    signal.as_ref(),
                    progress.clone(),
                )
                .await?;
                outcomes.push(outcome);
            }
            outcomes
        }
    };
    Ok(EmbeddingBatchOutcome {
        outcomes,
        duration: started.elapsed(),
    })
}

/// Embed one file with per-fragment content-level isolation & rebuild for Word media (v2.2 §5.4 / D18 / T11).
#[allow(clippy::too_many_lines)]
async fn embed_single_file_with_isolation(
    mut file: PreparedFile,
    model: &dyn IndexEmbeddingRuntime,
    scheduler: &EmbeddingScheduler,
    signal: Option<&CancellationToken>,
    progress: Option<IndexProgressReporter>,
) -> Result<EmbeddedFileOutcome, ModelError> {
    match embed_file(
        &file.fragments,
        &file.media_blobs,
        model,
        scheduler,
        signal,
        progress.clone(),
    )
    .await
    {
        Ok(embedding) => {
            if let Err(invariant_err) = validate_rebuilt_projection_invariants(
                &file.entities,
                &file.fragments,
                &embedding.vectors,
            ) {
                return Ok(EmbeddedFileOutcome::Failed {
                    reason: invariant_err,
                    file,
                });
            }
            Ok(EmbeddedFileOutcome::Success {
                file,
                vectors: embedding.vectors,
                truncated: embedding.truncated,
                warnings: Vec::new(),
            })
        }
        Err(error) if error.should_fail_fast() => Err(error),
        Err(error) if !file_has_isolatable_media_projections(&file) => {
            Ok(EmbeddedFileOutcome::Failed {
                file,
                reason: model_error_text(&error),
            })
        }
        Err(_) => {
            // D18: Content-level failure on a document with media/formula/proxy projections:
            // isolate per fragment using projection identity (covers BOTH visual `MediaRef`
            // AND already-degraded text `MediaProxy` entities!) and rebuild aligned
            // `(entities, fragments, vectors, truncated)` by `FragmentId` (T11)!
            let media_entity_ids: std::collections::HashSet<EntityId> = file
                .entities
                .iter()
                .filter(|e| entity_is_media_projection(e))
                .map(|e| e.id().clone())
                .collect();
            let entity_occ_ids: HashMap<EntityId, String> = file
                .entities
                .iter()
                .filter_map(|e| entity_media_occurrence_id(e).map(|occ| (e.id().clone(), occ)))
                .collect();
            let blob_refs: HashMap<&str, &[u8]> = file
                .media_blobs
                .iter()
                .map(|b| (b.sha256.as_str(), b.bytes.as_slice()))
                .collect();

            let mut kept_fragments = Vec::with_capacity(file.fragments.len());
            let mut kept_vectors = Vec::with_capacity(file.fragments.len());
            let mut kept_truncated = Vec::new();
            let mut dropped_entity_reasons: HashMap<EntityId, String> = HashMap::new();
            let mut degraded_to_proxy: HashMap<EntityId, (String, String)> = HashMap::new();
            let mut isolation_warnings: Vec<String> = Vec::new();

            let raw_fragments = std::mem::take(&mut file.fragments);
            for mut frag in raw_fragments {
                let is_media_proj = media_entity_ids.contains(&frag.entity_id)
                    || frag
                        .embedding_content
                        .iter()
                        .any(|c| matches!(c, Content::MediaRef(_)));
                let media_ref = frag.embedding_content.iter().find_map(|c| {
                    if let Content::MediaRef(m) = c {
                        Some(m.clone())
                    } else {
                        None
                    }
                });
                let single_raw = [frag.embedding_content.as_slice()];
                let embed_res = embed_with_retry_lazy(
                    model,
                    &single_raw,
                    &blob_refs,
                    scheduler,
                    signal,
                    progress.clone(),
                )
                .await;
                // Strict single-vector integrity check (also enforced inside `embed_with_retry_lazy`
                // as a fail-fast shared protocol error so broken model responses never degrade as bad media — D18).
                let checked_embed = match embed_res {
                    Ok(emb) if emb.vectors.len() == 1 => Ok(emb),
                    Ok(emb) => Err(ModelError::internal(format!(
                        "embedding model protocol error: returned {} vectors for 1 fragment",
                        emb.vectors.len()
                    ))
                    .shared()),
                    Err(err) => Err(err),
                };
                match checked_embed {
                    Ok(mut emb) => {
                        let vec = emb.vectors.remove(0);
                        let new_idx = kept_fragments.len();
                        if !emb.truncated.is_empty() {
                            kept_truncated.push(new_idx);
                        }
                        kept_fragments.push(frag);
                        kept_vectors.push(vec);
                    }
                    Err(err) if err.should_fail_fast() => return Err(err),
                    Err(err) if is_media_proj => {
                        let primary_reason = model_error_text(&err);
                        if let Some(mref) = media_ref {
                            // Step 1: Try same-model text proxy fallback if native proxy text exists.
                            let fallback = if let Some(proxy) = mref
                                .proxy_text
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                let text_input = [Content::Text(proxy.to_owned())];
                                let raw_fb = [text_input.as_slice()];
                                match embed_with_retry_lazy(
                                    model,
                                    &raw_fb,
                                    &blob_refs,
                                    scheduler,
                                    signal,
                                    progress.clone(),
                                )
                                .await
                                {
                                    Ok(emb) if emb.vectors.len() == 1 => {
                                        Ok((emb, proxy.to_owned()))
                                    }
                                    Ok(emb) => Err(ModelError::internal(format!(
                                        "embedding model protocol error: text proxy fallback returned {} vectors for 1 fragment",
                                        emb.vectors.len()
                                    ))
                                    .shared()),
                                    Err(fb_err) => Err(fb_err),
                                }
                            } else {
                                Err(err)
                            };
                            match fallback {
                                Ok((mut emb, proxy_owned)) => {
                                    let vec = emb.vectors.remove(0);
                                    let new_idx = kept_fragments.len();
                                    if !emb.truncated.is_empty() {
                                        kept_truncated.push(new_idx);
                                    }
                                    degraded_to_proxy.insert(
                                        frag.entity_id.clone(),
                                        (proxy_owned.clone(), primary_reason),
                                    );
                                    frag.fts_text.clone_from(&proxy_owned);
                                    frag.embedding_content = vec![Content::Text(proxy_owned)];
                                    kept_fragments.push(frag);
                                    kept_vectors.push(vec);
                                }
                                Err(fb_err) if fb_err.should_fail_fast() => return Err(fb_err),
                                Err(fb_err) => {
                                    // Step 2: Drop this media entity/fragment; keep file-level MediaOccurrence!
                                    dropped_entity_reasons.insert(
                                        frag.entity_id,
                                        format!(
                                            "embedding failed ({primary_reason}); fallback failed ({})",
                                            model_error_text(&fb_err)
                                        ),
                                    );
                                }
                            }
                        } else {
                            // Already-degraded text `MediaProxy` failed embedding -> isolate & drop it
                            // without failing the owning document's core prose (D18)!
                            dropped_entity_reasons.insert(
                                frag.entity_id,
                                format!("text proxy embedding failed ({primary_reason})"),
                            );
                        }
                    }
                    Err(err) => {
                        // Core prose/table fragment failed even in isolation -> fail the file cleanly.
                        file.fragments = kept_fragments;
                        return Ok(EmbeddedFileOutcome::Failed {
                            file,
                            reason: model_error_text(&err),
                        });
                    }
                }
            }

            // Persist actual degraded projection identity (`MediaProxy` + `retrieval_only: true`)
            // for any visual `MediaRef` that fell back to text proxy. If entity rebuild fails,
            // atomically drop the entity + fragment instead of leaving mismatched state (D18).
            if !degraded_to_proxy.is_empty() {
                let mut degraded_diagnostics: Vec<(Option<String>, String)> = Vec::new();
                for entity in &mut file.entities {
                    if let Some((proxy_text, primary_reason)) = degraded_to_proxy.get(entity.id()) {
                        let occ_id = entity_occ_ids.get(entity.id()).cloned();
                        match degrade_entity_to_text_proxy(entity, proxy_text) {
                            Ok(rebuilt) => {
                                *entity = rebuilt;
                                degraded_diagnostics.push((
                                    occ_id,
                                    format!(
                                        "visual embedding degraded to text proxy: {primary_reason}"
                                    ),
                                ));
                            }
                            Err(rebuild_err) => {
                                dropped_entity_reasons.insert(
                                    entity.id().clone(),
                                    format!(
                                        "text proxy rebuild failed ({rebuild_err}) after visual embedding failure ({primary_reason})"
                                    ),
                                );
                            }
                        }
                    }
                }
                for (occ_id, detail) in degraded_diagnostics {
                    let status = crate::domain::MediaProjectionStatus::DegradedToTextProxy {
                        reason: detail.clone(),
                    };
                    record_occurrence_projection_status(
                        &mut file.file,
                        &mut file.entities,
                        occ_id.as_deref(),
                        &status,
                        &detail,
                        &mut isolation_warnings,
                    );
                }
                record_permanent_partial(&mut file.file);
            }

            if dropped_entity_reasons.is_empty() {
                file.fragments = kept_fragments;
            } else {
                let mut drop_entries: Vec<(EntityId, String)> = dropped_entity_reasons
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                drop_entries.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
                file.entities
                    .retain(|e| !dropped_entity_reasons.contains_key(e.id()));
                for (ent_id, reason) in &drop_entries {
                    let occ_id = entity_occ_ids.get(ent_id).map(String::as_str);
                    let status = crate::domain::MediaProjectionStatus::Omitted {
                        reason: reason.clone(),
                    };
                    record_occurrence_projection_status(
                        &mut file.file,
                        &mut file.entities,
                        occ_id,
                        &status,
                        reason,
                        &mut isolation_warnings,
                    );
                }
                let kept_ids: std::collections::HashSet<&EntityId> =
                    file.entities.iter().map(Entity::id).collect();
                let mut rebuilt_frags = Vec::with_capacity(kept_fragments.len());
                let mut rebuilt_vecs = Vec::with_capacity(kept_vectors.len());
                let mut rebuilt_trunc = Vec::new();
                let trunc_set: std::collections::HashSet<usize> =
                    kept_truncated.into_iter().collect();
                for (old_idx, (frag, vec)) in
                    kept_fragments.into_iter().zip(kept_vectors).enumerate()
                {
                    if kept_ids.contains(&frag.entity_id) {
                        let new_idx = rebuilt_frags.len();
                        if trunc_set.contains(&old_idx) {
                            rebuilt_trunc.push(new_idx);
                        }
                        rebuilt_frags.push(frag);
                        rebuilt_vecs.push(vec);
                    }
                }
                file.fragments = rebuilt_frags;
                kept_vectors = rebuilt_vecs;
                kept_truncated = rebuilt_trunc;
                record_permanent_partial(&mut file.file);
            }

            // Final invariant gate: guarantee every retained fragment matches its owning entity,
            // projection content kind, and vector slot before committing (D18).
            if let Err(invariant_err) = validate_rebuilt_projection_invariants(
                &file.entities,
                &file.fragments,
                &kept_vectors,
            ) {
                return Ok(EmbeddedFileOutcome::Failed {
                    file,
                    reason: invariant_err,
                });
            }

            Ok(EmbeddedFileOutcome::Success {
                file,
                vectors: kept_vectors,
                truncated: kept_truncated,
                warnings: isolation_warnings,
            })
        }
    }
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
    let trunc_set: std::collections::HashSet<usize> = embedding.truncated.into_iter().collect();
    let mut offset = 0usize;
    files
        .into_iter()
        .map(|file| {
            let count = file.fragments.len();
            let file_vectors = vectors.by_ref().take(count).collect::<Vec<_>>();
            let file_truncated = (0..count)
                .filter(|local_idx| trunc_set.contains(&(offset + local_idx)))
                .collect::<Vec<_>>();
            offset += count;
            if let Err(invariant_err) = validate_rebuilt_projection_invariants(
                &file.entities,
                &file.fragments,
                &file_vectors,
            ) {
                return EmbeddedFileOutcome::Failed {
                    file,
                    reason: invariant_err,
                };
            }
            EmbeddedFileOutcome::Success {
                file,
                vectors: file_vectors,
                truncated: file_truncated,
                warnings: Vec::new(),
            }
        })
        .collect()
}

async fn embed_file(
    fragments: &[PreparedFragment],
    media_blobs: &[ExtractedBlob],
    model: &dyn IndexEmbeddingRuntime,
    scheduler: &EmbeddingScheduler,
    signal: Option<&CancellationToken>,
    progress: Option<IndexProgressReporter>,
) -> Result<EmbeddingResult, ModelError> {
    let blob_map: HashMap<&str, &[u8]> = media_blobs
        .iter()
        .map(|b| (b.sha256.as_str(), b.bytes.as_slice()))
        .collect();
    let maximum = model.info().model().max_batch_size();
    let batch_signal = signal.map_or_else(CancellationToken::new, CancellationToken::child_token);
    let mut running = FuturesUnordered::new();
    for (batch_index, chunk) in fragments.chunks(maximum).enumerate() {
        // D17: Do NOT materialize `Content::MediaRef` here before acquiring scheduler permits!
        // `embed_fragment_batch` passes unmaterialized slices down to `embed_with_retry_lazy`,
        // which materializes ONLY the active batch AFTER acquiring a permit and drops immediately!
        running.push(embed_fragment_batch(
            batch_index * maximum,
            chunk,
            &blob_map,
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
    fragments: &[PreparedFragment],
    blob_map: &HashMap<&str, &[u8]>,
    model: &dyn IndexEmbeddingRuntime,
    scheduler: &EmbeddingScheduler,
    signal: Option<&CancellationToken>,
    progress: Option<IndexProgressReporter>,
) -> Result<FragmentBatchResult, ModelError> {
    let raw_contents: Vec<&[Content]> = fragments
        .iter()
        .map(|frag| frag.embedding_content.as_slice())
        .collect();
    match embed_with_retry_lazy(
        model,
        &raw_contents,
        blob_map,
        scheduler,
        signal,
        progress.clone(),
    )
    .await
    {
        Ok(embedding) => Ok(FragmentBatchResult { start, embedding }),
        Err(error) if fragments.len() == 1 || error.should_fail_fast() => Err(error),
        Err(_) => {
            let mut vectors = Vec::with_capacity(fragments.len());
            let mut truncated = Vec::new();
            for (index, fragment) in fragments.iter().enumerate() {
                let single = [fragment.embedding_content.as_slice()];
                let embedding = embed_with_retry_lazy(
                    model,
                    &single,
                    blob_map,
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
                if embedding.vectors.len() != 1 {
                    return Err(ModelError::internal(format!(
                        "embedding model protocol error: returned {} vectors for 1 fragment",
                        embedding.vectors.len()
                    ))
                    .shared());
                }
                let vector = embedding
                    .vectors
                    .into_iter()
                    .next()
                    .expect("checked single vector");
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

/// D17: Acquire concurrency permit FIRST, then materialize ONLY this batch's `Content::MediaRef`
/// inputs into transient `Content::Image` payloads and drop them BEFORE releasing the permit.
async fn embed_with_retry_lazy(
    model: &dyn IndexEmbeddingRuntime,
    raw_contents: &[&[Content]],
    blob_map: &HashMap<&str, &[u8]>,
    scheduler: &EmbeddingScheduler,
    signal: Option<&CancellationToken>,
    progress: Option<IndexProgressReporter>,
) -> Result<EmbeddingResult, ModelError> {
    let mut attempt = 0;
    loop {
        if signal.is_some_and(CancellationToken::is_cancelled) {
            return Err(ModelError::cancelled("embedding was cancelled"));
        }
        let permit = scheduler.acquire(signal).await?;
        let materialized = raw_contents
            .iter()
            .map(|list| materialize_content_list(list, blob_map))
            .collect::<Result<Vec<_>, _>>()?;
        #[cfg(test)]
        let live_guard = materialization_tracker::track(&materialized);
        let result = model
            .embed(
                &materialized,
                EmbeddingOptions {
                    purpose: EmbeddingPurpose::Document,
                    signal: signal.cloned(),
                    ..EmbeddingOptions::default()
                },
                progress.clone(),
            )
            .await;
        #[cfg(test)]
        drop(live_guard);
        drop(materialized);
        drop(permit);
        match result {
            Ok(result) => {
                // D18: Validate per-batch cardinality, truncated index bounds, and vector
                // dimensions BEFORE returning `Ok`! Any mismatch fails fast as a shared model
                // protocol error so abnormal counts (0 vectors, 2 vectors for 1 input, or
                // imbalanced sub-batches [1, 3] for [2, 2]) can NEVER shift vector alignment or
                // trigger bogus per-media text-proxy degradation.
                if result.vectors.len() != raw_contents.len() {
                    return Err(ModelError::internal(format!(
                        "embedding model protocol error: returned {} vectors for {} inputs",
                        result.vectors.len(),
                        raw_contents.len()
                    ))
                    .shared());
                }
                if let Some(&bad_idx) = result
                    .truncated
                    .iter()
                    .find(|&&idx| idx >= raw_contents.len())
                {
                    return Err(ModelError::internal(format!(
                        "embedding model protocol error: truncated index {bad_idx} out of range for {} inputs",
                        raw_contents.len()
                    ))
                    .shared());
                }
                let expected_dim = model.info().dimension();
                if expected_dim > 0
                    && let Some((idx, vec)) = result.vectors.iter().enumerate().find(|(_, vec)| {
                        vec.len() != expected_dim || vec.iter().any(|x| !x.is_finite())
                    })
                {
                    return Err(ModelError::internal(format!(
                        "embedding model protocol error: vector[{idx}] has invalid dimension {} or non-finite values (expected {expected_dim})",
                        vec.len()
                    ))
                    .shared());
                }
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
    fn new(policy: EmbeddingConcurrencyPolicy) -> Self {
        Self {
            policy,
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
            setup_warning: None,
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
            setup_warning: None,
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

fn validate_context(
    context: &IndexingContext<'_>,
    deferred: &BTreeMap<CollectionKind, EngineError>,
) -> Result<(), EngineError> {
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
    let index = context
        .workspace
        .index()
        .descriptor()
        .expect("enabled workspace");
    let mut expected = index
        .embeddings()
        .into_iter()
        .map(|model| (model.model().reference(), model))
        .collect::<HashMap<_, _>>();
    for model in context.embedding_models {
        let schema = expected
            .remove(&model.info().model().reference())
            .ok_or_else(|| {
                EngineError::invalid_argument("unexpected or duplicate workspace embedding model")
            })?;
        schema
            .ensure_index_compatible(model.info())
            .map_err(|error| error.with_help("Rebuild the index with `zg --index --rebuild`."))?;
        let _ = resolve_index_batch_policy(context.embedding_concurrency, *model)?;
    }
    if !expected.is_empty()
        && index.content_indexes().iter().any(|table| {
            !deferred.contains_key(&table.kind)
                && expected.contains_key(&table.embedding.model().reference())
        })
    {
        return Err(EngineError::invalid_argument(
            "workspace embedding runtime is missing",
        ));
    }
    Ok(())
}

fn host_root(workspace: &Workspace) -> Result<RootSpec, EngineError> {
    ScanPolicy::workspace_root_spec(workspace)
}

fn image_byte_limit(model: &EmbeddingModelInfo) -> u64 {
    let limit = crate::extraction::image::MAX_IMAGE_BYTES;
    model
        .max_image_bytes()
        .map_or(limit, |bytes| limit.min(bytes as u64))
}

#[derive(Default)]
pub(crate) struct PendingEmbeddings {
    /// Collections that will receive workspace data, regardless of query filters.
    pub(crate) kinds: BTreeSet<CollectionKind>,
    /// New fragments visible to a waiting query after applying its filters.
    pub(crate) query_kinds: BTreeSet<CollectionKind>,
    pub(crate) replaced_files: BTreeSet<FileId>,
    /// Changed Word documents with confirmed embedded media in this scan.
    pub(crate) document_media: bool,
}

impl PendingEmbeddings {
    // Word preparation can use an external paginator. Keep preflight offline.
    fn record_word(&mut self, bytes: &[u8], unchanged: bool, visible: bool, check_media: bool) {
        if !unchanged {
            self.kinds.insert(CollectionKind::Text);
            if check_media {
                self.document_media =
                    zg_ooxml::preflight_docx_media_bytes(bytes, zg_ooxml::preflight_ooxml_limits())
                        == zg_ooxml::DocxMediaPreflight::Present;
            }
        }
        if visible {
            self.query_kinds.insert(CollectionKind::Text);
        }
    }
}

/// Reuse the indexer's scan, diff and extraction rules for consent. A waiting
/// query sees replacements, while a background query uses the published rows.
#[allow(
    clippy::too_many_arguments,
    reason = "consent uses the same scan rules and model limits as the index pass"
)]
pub(crate) fn pending_embeddings(
    root: &Path,
    scan: &crate::domain::ScanRules,
    image_model: Option<&EmbeddingModelInfo>,
    changes: &[WorkspaceChange],
    stored: &[FileRecord],
    wanted: &BTreeSet<CollectionKind>,
    query: Option<&ContextOptions>,
    signal: Option<CancellationToken>,
) -> Result<PendingEmbeddings, EngineError> {
    let control = task_control(signal);
    let mut scope = ChangeScope::from_changes(root, changes)?;
    scope.include_unfinished(root, stored);
    let matches = query
        .map(|options| {
            crate::pipelines::indexed_search::service::pending_file_matcher(root, options)
        })
        .transpose()?;
    let diff = preview_diff(root, scan, image_model, &scope, stored, &control)?;
    let mut pending = PendingEmbeddings::default();
    if query.is_some() {
        pending
            .replaced_files
            .extend(diff.deleted.iter().map(FileRecord::id));
    }
    let mut check_documents = image_model.is_some() && wanted.contains(&CollectionKind::Text);
    for candidate in diff.candidates {
        throw_if_cancelled(Some(&control.cancellation))?;
        let previous = candidate.existing.as_ref().filter(|_| query.is_some());
        let file = &candidate.scanned.discovered;
        let path = file.relative_path.as_path();
        if let Some(record) = previous {
            pending.replaced_files.insert(record.id());
        }
        let Some(formats) = candidate.scanned.formats else {
            continue;
        };
        let kind = if FileCategory::Image.matches_any(&formats) {
            CollectionKind::Image
        } else {
            CollectionKind::Text
        };
        let visible = matches
            .as_ref()
            .is_some_and(|test| test(path, file.modified_epoch_ms));
        let needed = (check_documents && formats.contains(&FileFormat::Word))
            || wanted.contains(&kind)
                && (!pending.kinds.contains(&kind)
                    || visible && !pending.query_kinds.contains(&kind));
        if !needed && previous.is_none() {
            continue;
        }
        let Some(source) = preview_source(file, &control)? else {
            continue;
        };
        let unchanged = candidate.kind == CandidateKind::Modified
            && candidate.existing.as_ref().is_some_and(|record| {
                record.snapshot().content_hash.as_deref() == Some(&sha256_hex(&source.bytes))
            });
        if unchanged {
            // An identical file can still enter or leave a modification-time filter.
            if let (Some(record), Some(test)) = (previous, &matches)
                && visible == test(path, record.snapshot().modified_epoch_ms)
            {
                pending.replaced_files.remove(&record.id());
                continue;
            }
            if !visible {
                continue;
            }
        }
        if !needed {
            continue;
        }
        if formats.contains(&FileFormat::Word) {
            pending.record_word(&source.bytes, unchanged, visible, check_documents);
            check_documents &= !pending.document_media;
            continue;
        }
        let entities = match crate::extraction::preview_fragments(
            &candidate.scanned.relative_path,
            &formats,
            source.bytes,
            &control.cancellation,
        ) {
            Ok(entities) => entities,
            Err(error) if error.code() == EngineError::CANCELLED => return Err(error),
            // The indexing pass reports unreadable or corrupt documents.
            Err(_) => continue,
        };
        for entity in entities.iter().filter(|entity| is_indexable_entity(entity)) {
            if !unchanged {
                pending.kinds.insert(kind);
            }
            if visible && query.is_some_and(|options| matches_symbol(options, entity)) {
                pending.query_kinds.insert(kind);
            }
        }
        if !check_documents
            && pending.kinds == *wanted
            && (query.is_none() || pending.query_kinds == *wanted)
        {
            break;
        }
    }
    Ok(pending)
}

fn preview_diff(
    root: &Path,
    scan: &crate::domain::ScanRules,
    image_model: Option<&EmbeddingModelInfo>,
    scope: &ChangeScope,
    stored: &[FileRecord],
    control: &TaskControl,
) -> Result<DiffPlan, EngineError> {
    let snapshot = zg_host_native::discover_sync(
        &ScanRequest {
            roots: vec![ScanPolicy::root_spec(root, scan, image_model.is_some())?],
            scope_paths: scope.scan_paths(),
        },
        control,
    )
    .map_err(map_host_error)?;
    let files = scanned_files(
        root,
        scan.max_file_size_bytes(),
        image_model.map(image_byte_limit),
        snapshot.files,
        stored,
        DerivationCheckPolicy::default(),
        &mut Vec::new(),
        &control.cancellation,
    )?;
    Ok(compute_diff_with_policy(
        scope.filter_scanned(root, files),
        &scope.filter_stored(root, stored),
        DerivationCheckPolicy::default(),
    ))
}

fn matches_symbol(query: &ContextOptions, entity: &ExtractedEntity) -> bool {
    let types = &query.filter.symbol_types;
    types.is_empty()
        || matches!(
            &entity.metadata,
            Some(EntityMetadata::Code(code)) if code.symbol_type.as_ref().is_some_and(|ty| types.contains(ty))
        )
}

fn preview_source(
    file: &DiscoveredFile,
    control: &TaskControl,
) -> Result<Option<HostSource>, EngineError> {
    let batch = zg_host_native::read_batch_sync(
        &ReadBatchRequest {
            files: vec![file.clone()],
        },
        control,
    );
    match batch
        .map_err(map_host_error)
        .and_then(|batch| checked_source(batch, file))
    {
        Ok(source) => Ok(Some(source)),
        Err(error) if matches!(error.code(), EngineError::CANCELLED | EngineError::INTERNAL) => {
            Err(error)
        }
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
async fn classify_files(
    workspace: &Workspace,
    files: Vec<DiscoveredFile>,
    stored: &[FileRecord],
    control: &TaskControl,
) -> Result<(Vec<ScannedFile>, Vec<SkippedFile>), EngineError> {
    classify_files_with_policy(
        workspace,
        files,
        stored,
        DerivationCheckPolicy::default(),
        control,
    )
    .await
}

async fn classify_files_with_policy(
    workspace: &Workspace,
    files: Vec<DiscoveredFile>,
    stored: &[FileRecord],
    policy: DerivationCheckPolicy<'_>,
    control: &TaskControl,
) -> Result<(Vec<ScannedFile>, Vec<SkippedFile>), EngineError> {
    let workspace = workspace.clone();
    let stored = stored.to_vec();
    let expected_word_fingerprint = policy.expected_word_fingerprint.map(str::to_owned);
    let retry_transient_degraded = policy.retry_transient_degraded;
    let signal = control.cancellation.clone();
    tokio::task::spawn_blocking(move || {
        let mut skipped = Vec::new();
        let owned_policy = DerivationCheckPolicy {
            expected_word_fingerprint: expected_word_fingerprint.as_deref(),
            retry_transient_degraded,
        };
        let image_limit = workspace
            .index()
            .descriptor()
            .and_then(|index| index.embedding_model_for(ContentKind::Image))
            .map(image_byte_limit);
        let files = scanned_files(
            workspace.source_root(),
            workspace.scan().max_file_size_bytes(),
            image_limit,
            files,
            &stored,
            owned_policy,
            &mut skipped,
            &signal,
        )?;
        Ok((files, skipped))
    })
    .await
    .map_err(|error| EngineError::internal(format!("file classification worker failed: {error}")))?
}

#[allow(clippy::too_many_arguments)]
fn scanned_files(
    root: &Path,
    explicit_maximum: Option<u64>,
    image_limit: Option<u64>,
    files: Vec<DiscoveredFile>,
    stored: &[FileRecord],
    policy: DerivationCheckPolicy<'_>,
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
        let known_limit = explicit_maximum
            .unwrap_or(MIN_DEFAULT_FILE_SIZE_BYTES)
            .min(image_limit.unwrap_or(u64::MAX));
        if discovered.size_bytes <= known_limit
            && existing
                .get(&relative_path)
                .is_some_and(|file| file_is_unchanged(file, &discovered, policy))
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
        let image = FileCategory::Image.matches_any(&formats);
        let mut maximum = explicit_maximum.unwrap_or_else(|| default_file_size_limit(&formats));
        if image && let Some(limit) = image_limit {
            maximum = maximum.min(limit);
        }
        let supported = (!image || image_limit.is_some())
            && crate::extraction::supports_path(relative_path.as_path(), &formats);
        let reason = if !supported {
            Some(if FileCategory::Binary.matches_any(&formats) {
                SkippedFileReason::Binary
            } else {
                SkippedFileReason::Unsupported
            })
        } else if discovered.size_bytes > maximum {
            Some(SkippedFileReason::TooLarge)
        } else {
            None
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
    if FileCategory::Image.matches_any(formats) {
        crate::extraction::image::MAX_IMAGE_BYTES
    } else if formats.contains(&FileFormat::Word) {
        DEFAULT_WORD_MAX_FILE_SIZE_BYTES
    } else if FileCategory::Data.matches_any(formats) {
        16 * 1024 * 1024
    } else if FileCategory::Code.matches_any(formats) {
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
        SkippedFileReason::Encrypted => "encrypted",
        SkippedFileReason::PdfPasswordRequired => "pdf_password_required",
        SkippedFileReason::PdfUnsupportedSecurityHandler => "pdf_unsupported_security_handler",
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
        HostError::SourceChanged { message, origin } => {
            host_engine_error(EngineError::RESOURCE_BUSY, message, origin)
        }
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
/// clear the failure without naming the skip. Skips are never retried.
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
    use crate::extraction::{
        ExtractedFragment, PdfExtractionError, PdfExtractionPort, PdfMarkdownSource, TextSource,
        extract_for_indexing,
    };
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
                relative_path: Path::new(path),
                formats: &[format],
                text,
            };
            let options = crate::extraction::ChunkOptions::default();
            let extracted = extract_for_indexing(source, options).expect("extract code");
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
            let prepared = prepare_fragments(
                &bound.entities,
                source.relative_path,
                options.max_chunk_chars,
                "standard",
            )
            .expect("index inputs");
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
    fn code_fragment_inputs_include_normalized_relative_path() {
        for (format, path, expected_path, text) in [
            (
                FileFormat::Rust,
                "pathneedle/docs.rs",
                "pathneedle/docs.rs",
                "pub fn verify() -> bool { true }",
            ),
            (
                FileFormat::TypeScript,
                r"pathneedle\nested\docs.ts",
                "pathneedle/nested/docs.ts",
                "export function verify(): boolean { return true; }",
            ),
        ] {
            let source = TextSource {
                relative_path: Path::new(path),
                formats: &[format],
                text,
            };
            let options = crate::extraction::ChunkOptions::default();
            let extracted = extract_for_indexing(source, options).expect("extract code");
            let bound = bind_entities(FileId::new(42), extracted.fragments).expect("bind entities");
            assert_eq!(bound.entities.len(), 1, "{format:?}");
            let entity = &bound.entities[0];
            let Content::Code(content) = entity.content() else {
                panic!("code content expected");
            };
            assert!(!content.contains("pathneedle"));
            assert!(!format!("{:?}", entity.metadata()).contains("pathneedle"));

            let prepared = prepare_fragments(
                &bound.entities,
                source.relative_path,
                options.max_chunk_chars,
                "standard",
            )
            .expect("index inputs");
            assert!(!prepared.is_empty());
            for item in prepared {
                assert!(
                    item.fts_text.starts_with(&format!("{expected_path}\n")),
                    "{format:?}: fts_text missing normalized path prefix: {:?}",
                    item.fts_text
                );
                let [Content::Code(embedding_text)] = item.embedding_content.as_slice() else {
                    panic!("code embedding expected");
                };
                assert!(
                    embedding_text.contains(&format!("file: {expected_path}\n")),
                    "{format:?}: embedding_content missing normalized file header: {embedding_text:?}"
                );
            }
        }

        for (format, path, text) in [
            (FileFormat::Text, "pathneedle/notes.txt", "plain body"),
            (
                FileFormat::Markdown,
                "pathneedle/README.md",
                "# Heading\n\nmarkdown body",
            ),
        ] {
            let source = TextSource {
                relative_path: Path::new(path),
                formats: &[format],
                text,
            };
            let options = crate::extraction::ChunkOptions::default();
            let extracted = extract_for_indexing(source, options).expect("extract non-code");
            let bound = bind_entities(FileId::new(43), extracted.fragments).expect("bind entities");
            let prepared = prepare_fragments(
                &bound.entities,
                source.relative_path,
                options.max_chunk_chars,
                "standard",
            )
            .expect("non-code inputs");
            assert!(!prepared.is_empty());
            for item in prepared {
                assert!(!item.fts_text.contains("pathneedle"), "{format:?}");
                let [Content::Text(embedding_text)] = item.embedding_content.as_slice() else {
                    panic!("text embedding expected");
                };
                assert!(!embedding_text.contains("pathneedle"), "{format:?}");
            }
        }
    }

    #[test]
    fn fallback_code_fragments_fit_chunk_budget_with_path_header() {
        let max_chars = 1_024;
        let fallback_options = crate::extraction::ChunkOptions {
            max_chunk_chars: Some(max_chars),
            chunk_overlap_chars: Some(153),
        };
        for (format, path, expected_path, text) in [
            (
                FileFormat::Rust,
                "pathneedle/x.rs",
                "pathneedle/x.rs",
                format!("//{}tail\n", "a,".repeat(509)),
            ),
            (
                FileFormat::Svelte,
                "pathneedle/view.svelte",
                "pathneedle/view.svelte",
                format!("<p>x{}tail</p>\n", "a,".repeat(506)),
            ),
            (
                FileFormat::Ruby,
                r"pathneedle\script.rb",
                "pathneedle/script.rb",
                format!("# {}tail\n", "a,".repeat(509)),
            ),
        ] {
            let source = TextSource {
                relative_path: Path::new(path),
                formats: &[format],
                text: &text,
            };
            let extracted =
                extract_for_indexing(source, fallback_options).expect("extract fallback code");
            let bound = bind_entities(FileId::new(44), extracted.fragments).expect("bind entities");
            let prepared = prepare_fragments(
                &bound.entities,
                source.relative_path,
                fallback_options.max_chunk_chars,
                "standard",
            )
            .expect("fallback index inputs");
            assert!(
                prepared.len() > 1,
                "{format:?}: near-limit fallback file should split once path budget is reserved"
            );
            for item in &prepared {
                assert!(
                    item.fts_text.starts_with(&format!("{expected_path}\n")),
                    "{format:?}: fts_text missing normalized path"
                );
                let [Content::Code(embedding_text)] = item.embedding_content.as_slice() else {
                    panic!("code embedding expected");
                };
                assert!(
                    embedding_text.starts_with(&format!("file: {expected_path}\n")),
                    "{format:?}: embedding_content missing normalized file header"
                );
                assert!(
                    crate::utils::utf16_len(embedding_text) <= max_chars,
                    "{format:?}: embedding_content length {} exceeded {max_chars}",
                    crate::utils::utf16_len(embedding_text)
                );
            }
            let last = prepared.last().expect("final fragment");
            assert!(last.fts_text.contains("tail"), "{format:?}");
            let [Content::Code(last_embedding)] = last.embedding_content.as_slice() else {
                panic!("code embedding expected");
            };
            assert!(last_embedding.contains("tail"), "{format:?}");
        }
    }

    #[test]
    fn multi_fragment_structured_code_entity_carries_path_and_fits_budget() {
        let body = (0..40)
            .map(|index| format!("    let step_{index} = compute_value({index});"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!("pub fn run() {{\n{body}\n    let final_marker = true;\n}}\n");
        let source = TextSource {
            relative_path: Path::new("pathneedle/long_fn.rs"),
            formats: &[FileFormat::Rust],
            text: &text,
        };
        let max_chars = 512;
        let options = crate::extraction::ChunkOptions {
            max_chunk_chars: Some(max_chars),
            chunk_overlap_chars: Some(64),
        };
        let extracted = extract_for_indexing(source, options).expect("extract structured code");
        let bound = bind_entities(FileId::new(45), extracted.fragments).expect("bind entities");
        assert_eq!(bound.entities.len(), 1);
        let entity = &bound.entities[0];
        assert!(entity.fragments().len() > 1);
        assert!(
            entity
                .fragments()
                .iter()
                .all(|fragment| matches!(fragment.range, Range::Byte(_)))
        );

        let prepared = prepare_fragments(
            &bound.entities,
            source.relative_path,
            options.max_chunk_chars,
            "standard",
        )
        .expect("prepare multi-fragment entity");
        assert_eq!(prepared.len(), entity.fragments().len());
        for item in &prepared {
            assert!(item.fts_text.starts_with("pathneedle/long_fn.rs\n"));
            let [Content::Code(embedding_text)] = item.embedding_content.as_slice() else {
                panic!("code embedding expected");
            };
            assert!(embedding_text.contains("file: pathneedle/long_fn.rs\n"));
            assert!(
                crate::utils::utf16_len(embedding_text) <= max_chars,
                "embedding length {} exceeded {max_chars}",
                crate::utils::utf16_len(embedding_text)
            );
        }
        let last = prepared.last().expect("final fragment");
        assert!(last.fts_text.contains("final_marker"));
        let [Content::Code(last_embedding)] = last.embedding_content.as_slice() else {
            panic!("code embedding expected");
        };
        assert!(last_embedding.contains("final_marker"));
    }

    #[test]
    fn binding_preserves_complete_entities_and_independent_fragment_ids() {
        let source = TextSource {
            relative_path: Path::new("README.md"),
            formats: &[FileFormat::Markdown],
            text: &format!("preamble\n\n# Heading\n\n{}", "source contents ".repeat(80)),
        };
        let options = crate::extraction::ChunkOptions {
            max_chunk_chars: Some(64),
            chunk_overlap_chars: Some(0),
        };
        let extracted = extract_for_indexing(source, options).expect("extract markdown");
        let file_id = FileId::new(42);
        let bound = bind_entities(file_id, extracted.fragments.clone()).expect("bind entities");
        let mut reordered = extracted.fragments;
        reordered.reverse();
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
                            source.text,
                            range.start_byte_offset(),
                            range.end_byte_offset()
                        )
                        .expect("source range")
                        .into()
                    )
                );
            }
        }
        let prepared = prepare_fragments(
            &bound.entities,
            source.relative_path,
            options.max_chunk_chars,
            "standard",
        )
        .expect("embedding inputs");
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
    fn graph_ordinals_skip_empty_entities_and_exclude_trailing_retrieval_chunks() {
        let file_id = FileId::new(42);
        let blank = ExtractedEntity {
            source_range: Range::Full,
            content: Content::Code("  \n".into()),
            metadata: None,
            fragments: vec![ExtractedFragment::from_range(Range::Full)],
            source_map: None,
        };
        let kept = ExtractedEntity {
            source_range: Range::Full,
            content: Content::Code("fn kept() {}".into()),
            metadata: None,
            fragments: vec![ExtractedFragment::from_range(Range::Full)],
            source_map: None,
        };
        let gap = ExtractedEntity {
            content: Content::Code("register(callback);".into()),
            ..kept.clone()
        };
        let bound = bind_entities(file_id, vec![blank, kept, gap]).expect("bind entities");
        assert_eq!(bound.entities.len(), 2);
        assert!(bound.get(0).is_none());
        let kept_id = bound.get(1).expect("kept entity").id().as_str().to_owned();
        // The graph addresses entities by extraction ordinal, so the surviving
        // entity must still answer for ordinal 1 after ordinal 0 left.
        let graph = crate::extraction::PartitionedGraph {
            entity_count: 2,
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
            unchanged_files_digest: None,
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
            unchanged_files_digest: None,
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
                unchanged_files_digest: None,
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
                .is_some_and(IndexDescriptor::graph),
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
            embedding_models: &[model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        })
        .await
        .expect("index workspace");
    }

    #[tokio::test]
    async fn reused_discovery_counts_toward_scan_and_total_time() {
        let directory = tempdir().expect("workspace");
        let scanner = RecordingScanner::new();
        let result = index_workspace_with_snapshot(
            &IndexingContext {
                workspace: &workspace(directory.path()),
                storage: &MemoryStorage::default(),
                scanner: &scanner,
                extractor: &crate::extraction::ExtractionService::default(),
                embedding_models: &[&ConcurrentModel::new()],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            },
            Some(TimedScan {
                snapshot: ScanSnapshot::default(),
                elapsed: Duration::from_secs(60),
            }),
            BTreeMap::new(),
        )
        .await
        .expect("index with precomputed discovery");
        let scan = result
            .timings
            .iter()
            .find(|entry| entry.name == "index_scan")
            .expect("scan");
        assert!(scanner.requests.lock().expect("requests").is_empty());
        assert!(scan.duration_micros >= 60_000_000);
        assert!(result.duration_micros >= scan.duration_micros);
        assert_eq!(scan.count, Some(0));
    }

    #[derive(Clone)]
    struct FixturePdf {
        calls: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
    }

    #[async_trait]
    impl PdfExtractionPort for FixturePdf {
        async fn convert(
            &self,
            path: &SourcePath,
            bytes: Vec<u8>,
            _signal: CancellationToken,
            _progress: Option<Arc<dyn Fn(crate::domain::model::ModelProgress) + Send + Sync>>,
        ) -> Result<PdfMarkdownSource, PdfExtractionError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            if self.fail.load(Ordering::Acquire) {
                return Err(PdfExtractionError::Runtime(EngineError::internal(
                    "PDFium runtime unavailable",
                )));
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
            Ok(PdfMarkdownSource {
                warnings: if bytes.ends_with(b"native-fallback") {
                    vec![format!(
                        "{}: page 3: using native PDF text without layout filtering",
                        path.display()
                    )]
                } else {
                    Vec::new()
                },
                text,
                source_map,
            })
        }
    }

    #[tokio::test]
    async fn pdf_indexing_reuses_unchanged_binary_and_refreshes_modified_content() {
        let directory = tempdir().expect("valid test fixture");
        let path = directory.path().join("manual.pdf");
        std::fs::write(&path, b"%PDF-1.7\nfixture").expect("valid test fixture");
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
            embedding_models: &[&model],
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
                .any(|entry| entry.fts_text.contains("Wait five minutes"))
        );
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
            Some(sha256_hex(&std::fs::read(path).expect("valid test fixture")).as_str())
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
                EntityFragment::simple(
                    FragmentId::new(&entity_id, 0),
                    Range::Byte(ByteRange::new(0, 11).expect("first range")),
                ),
                EntityFragment::simple(
                    FragmentId::new(&entity_id, 1),
                    Range::Byte(ByteRange::new(11, 18).expect("second range")),
                ),
            ],
        )
        .expect("entity");
        let entities = vec![entity];
        let mut fragments = prepare_fragments(&entities, Path::new("README.md"), None, "standard")
            .expect("prepare both projections");
        for (fragment, body) in fragments.iter_mut().zip(bodies) {
            assert_eq!(fragment.fts_text, format!("Heading\nParent\n{body}\n"));
            let [Content::Text(embedding)] = fragment.embedding_content.as_slice() else {
                panic!("text embedding");
            };
            assert!(embedding.starts_with("heading: Heading\n"));
            assert!(embedding.ends_with(body));
            fragment.model = "fixture/model".into();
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
            media_blobs: Vec::new(),
        };
        let vectors = vec![vec![1.0, 0.0], vec![0.0, 1.0]];
        commit_file(
            None,
            &storage,
            prepared,
            vectors.clone(),
            &[],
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
            assert_eq!(entry.model, "fixture/model");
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
        fail_reads: AtomicBool,
    }

    impl RecordingScanner {
        fn new() -> Self {
            Self {
                inner: NativeScanner::default(),
                requests: Mutex::new(Vec::new()),
                reads: AtomicUsize::new(0),
                cancel_reads: AtomicBool::new(false),
                fail_reads: AtomicBool::new(false),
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
            if self.fail_reads.load(Ordering::Acquire) {
                return Err(HostError::storage_failure(
                    "test-scanner",
                    "permission denied while reading source",
                ));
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
            Ok(EmbeddingResult {
                vectors: contents.iter().map(|_| vec![1.0, 0.0]).collect(),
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
            model: "local/test".to_owned(),
            fragment_id: FragmentId::new(&entity_id, ordinal),
            entity_id,
            embedding_content: vec![content],
            fts_text: text.to_owned(),
        }
    }

    fn workspace(root: &Path) -> Workspace {
        Workspace::new(
            root,
            crate::domain::WorkspaceLayout::new(root).expect("layout"),
            crate::domain::ScanRules::default(),
            crate::workspace::CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            None,
            crate::domain::IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    crate::domain::FtsConfig::default(),
                    std::collections::BTreeMap::new(),
                    std::collections::BTreeMap::new(),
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
                    false,
                    crate::domain::ImageIndexing::Auto,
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
        descriptor.set_graph(enabled);
        Workspace::new(
            workspace.source_root(),
            workspace.layout().clone(),
            workspace.scan().clone(),
            workspace.index_version(),
            workspace.storage_generation().map(str::to_owned),
            workspace.created_epoch_ms(),
            workspace.updated_epoch_ms(),
            workspace.model_cache_dir().map(ToOwned::to_owned),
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
            workspace.model_cache_dir().map(ToOwned::to_owned),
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
                embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
        );
        let fragments = vec![
            prepared_fragment("first fragment", 0),
            prepared_fragment("second fragment", 1),
        ];
        let operation = embed_file(&fragments, &[], &model, &scheduler, None, None);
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
    async fn status_preserves_modified_files_resaved_after_discovery() {
        let directory = tempdir().expect("workspace");
        let note = directory.path().join("notes.md");
        std::fs::write(directory.path().join("main.rs"), "fn needle() {}").expect("source");
        std::fs::write(&note, "initial").expect("note");
        let workspace = workspace(directory.path());
        let scanner = RecordingScanner::new();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            embedding_models: &[&model],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        index_workspace(&context).await.expect("initial index");
        std::fs::write(&note, "first edit").expect("edit before discovery");
        let stats = workspace_index_status_from_files(
            &workspace,
            async {
                // The file records are consumed after discovery and before hash verification.
                std::fs::write(&note, "longer second edit").expect("concurrent save");
                storage.list_files()
            },
            &scanner,
            None,
            true,
        )
        .await
        .expect("status after concurrent edit");
        assert_eq!(
            (
                stats.files_scanned,
                stats.files_unchanged,
                stats.files_modified
            ),
            (2, 1, 1)
        );
        scanner.cancel_reads.store(true, Ordering::Release);
        let cancelled = get_workspace_index_status(&workspace, &storage, &scanner, None, true)
            .await
            .expect_err("cancellation must still propagate");
        assert_eq!(cancelled.code(), EngineError::CANCELLED);
        scanner.cancel_reads.store(false, Ordering::Release);
        scanner.fail_reads.store(true, Ordering::Release);
        let failed = get_workspace_index_status(&workspace, &storage, &scanner, None, true)
            .await
            .expect_err("non-change read failures must still propagate");
        assert_eq!(failed.code(), EngineError::STORAGE_FAILURE);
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
            embedding_models: &[&model],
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

        let preview = |request: &ContextOptions| {
            pending_embeddings(
                directory.path(),
                workspace.scan(),
                Some(&model.info),
                &[],
                std::slice::from_ref(&outdated),
                &BTreeSet::from([CollectionKind::Text]),
                Some(request),
                None,
            )
            .expect("preview identical source")
        };
        let mut request = ContextOptions::default();
        let unchanged = preview(&request);
        assert!(unchanged.kinds.is_empty());
        assert!(unchanged.replaced_files.is_empty());
        request.filter.modified_after_epoch_ms = Some(2);
        let newly_visible = preview(&request);
        assert!(newly_visible.kinds.is_empty());
        assert_eq!(
            newly_visible.query_kinds,
            BTreeSet::from([CollectionKind::Text])
        );
        assert_eq!(
            newly_visible.replaced_files,
            BTreeSet::from([outdated.id()])
        );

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

        std::fs::remove_file(directory.path().join("file.txt")).expect("delete source");
        let deleted = preview(&request);
        assert!(deleted.kinds.is_empty());
        assert!(deleted.query_kinds.is_empty());
        assert_eq!(deleted.replaced_files, BTreeSet::from([outdated.id()]));
    }

    fn image_runtime() -> ConcurrentModel {
        let mut image = ConcurrentModel::new();
        let mut metadata = serde_json::to_value(&image.info).expect("model metadata");
        metadata["model"]["name"] = serde_json::json!("image");
        metadata["maxImageBytes"] = serde_json::json!(1024);
        image.info = serde_json::from_value(metadata).expect("valid model metadata");
        image
    }

    fn image_workspace(root: &Path, text: &ConcurrentModel, image: &ConcurrentModel) -> Workspace {
        let descriptor = IndexDescriptor::new(
            crate::domain::FtsConfig::default(),
            std::collections::BTreeMap::new(),
            std::collections::BTreeMap::from([(ContentKind::Image, image.info.clone())]),
            text.info.clone(),
            false,
            crate::domain::ImageIndexing::Auto,
        )
        .expect("index descriptor");
        Workspace::new(
            root,
            crate::domain::WorkspaceLayout::new(root).expect("layout"),
            crate::domain::ScanRules::default(),
            crate::workspace::CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            None,
            crate::domain::IndexState::Enabled(Box::new(descriptor)),
        )
        .expect("workspace")
    }

    #[tokio::test]
    async fn image_binding_routes_whole_images_separately_and_reuses_a_shared_runtime() {
        for shared in [false, true] {
            let directory = tempdir().expect("workspace");
            let root = directory.path();
            std::fs::write(root.join("note.txt"), "text").expect("source");
            std::fs::write(root.join("lib.rs"), "fn f() {}").expect("source");
            let path = root.join("photo.png");
            image::DynamicImage::new_rgb8(2, 2)
                .save(&path)
                .expect("valid PNG");
            let text = ConcurrentModel::new();
            let image = image_runtime();
            let storage = MemoryStorage::default();
            let workspace = image_workspace(root, &text, if shared { &text } else { &image });
            let mut models: Vec<&dyn IndexEmbeddingRuntime> = vec![&text];
            if !shared {
                models.push(&image);
            }
            let context = IndexingContext {
                workspace: &workspace,
                storage: &storage,
                scanner: &NativeScanner::new(),
                extractor: &crate::extraction::ExtractionService::default(),
                embedding_models: &models,
                embedding_concurrency: Some(1),
                on_progress: None,
                signal: None,
                changes: &[],
            };
            let result = index_workspace(&context).await.expect("index mixed files");
            assert_eq!(result.files_failed, 0, "{result:?}");
            assert_eq!(result.files_added, 3);
            assert_eq!(text.prepare_calls.load(Ordering::Acquire), 1);
            assert_eq!(
                image.prepare_calls.load(Ordering::Acquire),
                usize::from(!shared)
            );
            assert_eq!(image.calls.load(Ordering::Acquire), usize::from(!shared));
            let files = storage.list_files().expect("indexed files");
            for file in &files {
                let entries = storage.entries.lock().expect("entries");
                let fragments = &entries[&file.id()];
                if file.relative_path().as_path() == Path::new("photo.png") {
                    assert_eq!(fragments.len(), 1);
                    assert!(fragments[0].fts_text.is_empty());
                    assert_eq!(
                        fragments[0].model,
                        if shared { "local/test" } else { "local/image" }
                    );
                } else {
                    assert!(fragments.iter().all(|f| f.model == "local/test"));
                }
            }
            let pending = || {
                pending_embeddings(
                    root,
                    workspace.scan(),
                    Some(&image.info),
                    &[],
                    &files,
                    &BTreeSet::from([CollectionKind::Text, CollectionKind::Image]),
                    None,
                    None,
                )
                .expect("consent preview")
                .kinds
            };
            assert!(pending().is_empty());
            let denied = || {
                BTreeMap::from([(
                    CollectionKind::Image,
                    EngineError::permission_denied("image consent required"),
                )])
            };
            let unchanged = index_workspace_with_snapshot(&context, None, denied())
                .await
                .expect("no image consent needed for unchanged files");
            assert_eq!(unchanged.files_unchanged, 3);
            image::DynamicImage::new_rgb8(10, 10)
                .save(&path)
                .expect("new PNG");
            assert_eq!(pending(), BTreeSet::from([CollectionKind::Image]));
            let error = index_workspace_with_snapshot(&context, None, denied())
                .await
                .expect_err("new pixels require consent even on a shared runtime");
            assert_eq!(error.code(), EngineError::PERMISSION_DENIED);
            std::fs::write(&path, b"corrupt").expect("broken image");
            assert!(pending().is_empty(), "corrupt images stay local");
            let result = index_workspace_with_snapshot(&context, None, denied())
                .await
                .expect("corrupt file is a local failure");
            assert_eq!(result.files_failed, 1);
            assert_eq!(storage.entries.lock().expect("entries").len(), 2);
        }
    }

    #[tokio::test]
    async fn new_text_after_consent_preview_cannot_reach_a_runtime() {
        let directory = tempdir().expect("workspace");
        let root = directory.path();
        let workspace = workspace(root);
        let storage = MemoryStorage::default();
        let context = IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &NativeScanner::new(),
            extractor: &crate::extraction::ExtractionService::default(),
            embedding_models: &[],
            embedding_concurrency: None,
            on_progress: None,
            signal: None,
            changes: &[],
        };
        let kinds = BTreeSet::from([CollectionKind::Text, CollectionKind::Image]);
        let denied = || {
            kinds
                .iter()
                .map(|&kind| (kind, EngineError::permission_denied("consent required")))
                .collect()
        };
        let model = ConcurrentModel::new();
        std::fs::write(root.join("blank.md"), "  \n").expect("blank");
        std::fs::write(root.join("binary.txt"), b"\0\xff\0\0").expect("binary");
        let pending = pending_embeddings(
            root,
            workspace.scan(),
            Some(&model.info),
            &[],
            &[],
            &kinds,
            None,
            None,
        )
        .expect("preview files");
        assert!(pending.kinds.is_empty());
        index_workspace_with_snapshot(&context, None, denied())
            .await
            .expect("no runtime required for empty or binary files");
        std::fs::write(root.join("main.rs"), "fn main() {}").expect("new code");
        let error = index_workspace_with_snapshot(&context, None, denied())
            .await
            .expect_err("a new code fragment requires consent before batching");
        assert_eq!(error.code(), EngineError::PERMISSION_DENIED);
    }

    #[tokio::test]
    async fn missing_or_duplicate_models_fail_before_embedding_or_storage_writes() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("note.txt"), "text").expect("source");
        let first = ConcurrentModel::new();
        let second = image_runtime();
        let storage = MemoryStorage::default();
        let scanner = NativeScanner::default();
        let workspace = image_workspace(directory.path(), &first, &second);
        for multiple in [true, false] {
            let models: Vec<&dyn IndexEmbeddingRuntime> = if multiple {
                vec![&first, &first]
            } else {
                vec![&second]
            };
            let context = IndexingContext {
                workspace: &workspace,
                storage: &storage,
                scanner: &scanner,
                extractor: &crate::extraction::ExtractionService::default(),
                embedding_models: &models,
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            };
            index_workspace(&context)
                .await
                .expect_err("unsupported model schema");
            assert_eq!(first.calls.load(Ordering::Acquire), 0);
            assert_eq!(second.calls.load(Ordering::Acquire), 0);
            assert!(storage.entries.lock().expect("entries").is_empty());
            assert!(storage.list_files().expect("files").is_empty());
        }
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
            embedding_models: &[&model],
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
        // Phase-1 Word retrieval admits `.docx`, while legacy `.doc` and `.xlsx` remain unsupported.
        std::fs::write(
            directory.path().join("document.doc"),
            b"unsupported legacy document fixture",
        )
        .expect("unsupported document");
        std::fs::write(
            directory.path().join("sheet.xlsx"),
            b"unsupported spreadsheet fixture",
        )
        .expect("unsupported spreadsheet");
        std::fs::write(directory.path().join("drawing.odg"), b"drawing").expect("drawing");
        let workspace = workspace(directory.path());
        let scanner = NativeScanner::default();
        let storage = MemoryStorage::default();
        let model = ConcurrentModel::new();
        let result = index_workspace(&IndexingContext {
            workspace: &workspace,
            storage: &storage,
            scanner: &scanner,
            extractor: &crate::extraction::ExtractionService::default(),
            embedding_models: &[&model],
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
        assert_eq!(result.skipped.len(), 5);
        assert_eq!(
            result
                .skipped
                .iter()
                .map(|file| file.path.clone())
                .collect::<HashSet<_>>(),
            [
                "database",
                "unrecognized",
                "document.doc",
                "sheet.xlsx",
                "drawing.odg"
            ]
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
        let changed = map_host_error(HostError::source_changed("source changed while reading"));
        assert_eq!(changed.code(), EngineError::RESOURCE_BUSY);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn t11_single_media_embedding_failure_rebuilds_aligned_projections_without_shifting() {
        use crate::domain::{
            MediaEntityRef, MediaKind, WordPageCompleteness, WordRange,
            model::{EmbeddingMetric, ModelInfo},
        };

        struct FailingImageModel {
            info: EmbeddingModelInfo,
            bad_byte: u8,
        }

        #[async_trait]
        impl IndexEmbeddingRuntime for FailingImageModel {
            fn info(&self) -> &EmbeddingModelInfo {
                &self.info
            }

            fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
                EmbeddingConcurrencyDefaults {
                    initial: 1,
                    maximum: 2,
                }
            }

            async fn prepare(
                &self,
                _options: EmbeddingPrepareOptions,
                _on_progress: Option<IndexProgressReporter>,
            ) -> Result<(), ModelError> {
                Ok(())
            }

            async fn embed(
                &self,
                inputs: &[Vec<Content>],
                _options: EmbeddingOptions,
                _on_progress: Option<IndexProgressReporter>,
            ) -> Result<EmbeddingResult, ModelError> {
                let mut vectors = Vec::with_capacity(inputs.len());
                for input in inputs {
                    match input.as_slice() {
                        [Content::Image(img)] if img.data().first() == Some(&self.bad_byte) => {
                            return Err(ModelError::new(
                                EngineError::INVALID_ARGUMENT,
                                "simulated bad image payload",
                                None,
                            ));
                        }
                        [Content::Image(img)] => {
                            vectors.push(vec![f32::from(img.data()[0]), 1.0]);
                        }
                        [Content::Text(t)] => {
                            let tag = t
                                .strip_prefix("frag-")
                                .and_then(|s| s.parse::<f32>().ok())
                                .unwrap_or(99.0);
                            vectors.push(vec![tag, 0.0]);
                        }
                        _ => vectors.push(vec![0.0, 0.0]),
                    }
                }
                Ok(EmbeddingResult {
                    vectors,
                    truncated: Vec::new(),
                })
            }
        }

        let model = FailingImageModel {
            info: EmbeddingModelInfo::new(
                ModelInfo::new(
                    "fixture",
                    "t11-mm",
                    [ContentKind::Text, ContentKind::Image],
                    16,
                )
                .expect("model"),
                2,
                EmbeddingMetric::Cosine,
                None,
                Some(4096),
            )
            .expect("info"),
            bad_byte: 3,
        };

        let file_id = FileId::new(1);
        let file = FileRecord::new(
            file_id,
            SourcePath::new("mixed.docx").expect("path"),
            FileSnapshot {
                size_bytes: 100,
                modified_epoch_ms: Some(1),
                content_hash: Some(sha256_hex(b"mixed")),
            },
            FileIndexStatus::NotIndexed,
        )
        .expect("file");

        let mut entities = Vec::new();
        let mut fragments = Vec::new();
        let mut media_blobs = Vec::new();

        for i in 0..10u8 {
            if i == 3 || i == 7 {
                let bytes = vec![i; 16];
                let sha = sha256_hex(&bytes);
                media_blobs.push(ExtractedBlob {
                    sha256: sha.clone(),
                    bytes,
                });
                let mref = MediaEntityRef {
                    occurrence_id: format!("doc_occ:{i}"),
                    kind: MediaKind::Image,
                    blob_sha256: sha,
                    mime: "image/png".to_owned(),
                    width: 16,
                    height: 16,
                    byte_size: 16,
                    proxy_text: None, // Force drop on bad_byte=3; keep healthy i=7!
                };
                let content = Content::MediaRef(mref.clone());
                let range = Range::Word(Arc::new(WordRange {
                    unit_ordinal: u32::from(i),
                    pages: crate::domain::PageLocateAggregate {
                        verified_pages: Vec::new(),
                        coarse_evidence_pages: Vec::new(),
                        completeness: WordPageCompleteness::Unavailable,
                        unavailable_reasons: Vec::new(),
                    },
                }));
                let eid = EntityId::new(file_id, &content, &range).expect("eid");
                let frag = EntityFragment::simple(FragmentId::new(&eid, 0), Range::Full);
                let entity = Entity::new(
                    eid.clone(),
                    file_id,
                    range,
                    content.clone(),
                    None,
                    vec![frag.clone()],
                )
                .expect("entity");
                entities.push(entity);
                fragments.push(PreparedFragment {
                    model: "fixture/t11-mm".to_owned(),
                    entity_id: eid,
                    fragment_id: frag.id,
                    fts_text: String::new(),
                    embedding_content: vec![content],
                });
            } else {
                let text = format!("frag-{i}");
                let content = Content::Text(text.clone());
                let range = Range::Byte(
                    crate::domain::ByteRange::new(u64::from(i), u64::from(i) + 1).expect("br"),
                );
                let eid = EntityId::new(file_id, &content, &range).expect("eid");
                let frag = EntityFragment::simple(FragmentId::new(&eid, 0), Range::Full);
                let entity = Entity::new(
                    eid.clone(),
                    file_id,
                    range,
                    content.clone(),
                    None,
                    vec![frag.clone()],
                )
                .expect("entity");
                entities.push(entity);
                fragments.push(PreparedFragment {
                    model: "fixture/t11-mm".to_owned(),
                    entity_id: eid,
                    fragment_id: frag.id,
                    fts_text: text,
                    embedding_content: vec![content],
                });
            }
        }

        let prepared = PreparedFile {
            file,
            entities,
            fragments,
            graph: FileGraphResult::default(),
            media_blobs,
        };
        let scheduler = Arc::new(EmbeddingScheduler::new(
            resolve_embedding_policy(Some(1), model.concurrency_defaults()).expect("policy"),
        ));
        let outcome = embed_single_file_with_isolation(prepared, &model, &scheduler, None, None)
            .await
            .expect("isolated outcome");
        match outcome {
            EmbeddedFileOutcome::Success { file, vectors, .. } => {
                // Fragment #3 dropped; 9 healthy fragments remain strictly aligned with their exact vectors!
                assert_eq!(file.entities.len(), 9);
                assert_eq!(file.fragments.len(), 9);
                assert_eq!(vectors.len(), 9);
                assert_eq!(
                    file.file.derived_status(),
                    Some(FileDerivedStatus::PermanentPartial)
                );
                // Verify fragment #7 (healthy image) got [7.0, 1.0] and fragment #9 got [9.0, 0.0]!
                let vec_for_7 = file
                    .fragments
                    .iter()
                    .zip(&vectors)
                    .find(|(f, _)| {
                        matches!(
                            f.embedding_content.as_slice(),
                            [Content::MediaRef(m)] if m.occurrence_id == "doc_occ:7"
                        )
                    })
                    .map(|(_, v)| v.clone());
                assert_eq!(vec_for_7, Some(vec![7.0, 1.0]));
                let vec_for_9 = file
                    .fragments
                    .iter()
                    .zip(&vectors)
                    .find(|(f, _)| f.fts_text == "frag-9")
                    .map(|(_, v)| v.clone());
                assert_eq!(vec_for_9, Some(vec![9.0, 0.0]));
            }
            EmbeddedFileOutcome::Failed { reason, .. } => {
                panic!("T11 must not fail entire file for single media failure: {reason}");
            }
        }
    }

    #[test]
    fn t14_derivation_fingerprint_penetrates_all_short_circuit_paths() {
        let mut record = FileRecord::new(
            FileId::new(1),
            SourcePath::new("guide.docx").expect("path"),
            FileSnapshot {
                size_bytes: 1024,
                modified_epoch_ms: Some(1_700_000_000_000),
                content_hash: Some("deadbeef".into()),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1_700_000_000_001,
                entity_count: 1,
            },
        )
        .expect("record");
        record.set_derivation_fingerprint(Some("word:v1:paginator=none".into()));
        record.set_derived_status(Some(FileDerivedStatus::Complete));

        let discovered = DiscoveredFile {
            root: std::path::PathBuf::from("/tmp"),
            relative_path: std::path::PathBuf::from("guide.docx"),
            size_bytes: 1024,
            modified_epoch_ms: Some(1_700_000_000_000),
            source_fingerprint: String::new(),
        };
        let scanned = ScannedFile {
            id: Some(FileId::new(1)),
            relative_path: SourcePath::new("guide.docx").expect("path"),
            formats: Some(vec![FileFormat::Word]),
            discovered: discovered.clone(),
            detection_error: None,
        };

        let idx_none = DerivationCheckPolicy {
            expected_word_fingerprint: Some("word:v1:paginator=none"),
            retry_transient_degraded: true,
        };
        let idx_upgraded = DerivationCheckPolicy {
            expected_word_fingerprint: Some("word:v1:paginator=soffice:24.8"),
            retry_transient_degraded: true,
        };
        let status_none = DerivationCheckPolicy {
            expected_word_fingerprint: Some("word:v1:paginator=none"),
            retry_transient_degraded: false,
        };

        // Same size, same mtime, same fingerprint -> unchanged!
        assert!(file_is_unchanged(&record, &discovered, idx_none));

        // 1. Fingerprint upgrade (e.g., LibreOffice installed!) -> NOT unchanged despite identical size/mtime!
        assert!(!file_is_unchanged(&record, &discovered, idx_upgraded));
        let plan = compute_diff_with_policy(vec![scanned], &[record.clone()], idx_upgraded);
        assert_eq!(plan.modified, 1);
        assert_eq!(plan.unchanged, 0);
        assert_eq!(plan.candidates.len(), 1);
        assert_eq!(plan.candidates[0].kind, CandidateKind::Modified);

        // 2. TransientDegraded (e.g., paginator timeout on prior run):
        //    - Explicit indexing (`retry_transient_degraded: true`) MUST retry even with same fingerprint!
        //    - Status inspection (`retry_transient_degraded: false`) MUST NOT misreport it as a modified file (D20)!
        let mut degraded = record.clone();
        degraded.set_derived_status(Some(FileDerivedStatus::TransientDegraded));
        assert!(!file_is_unchanged(&degraded, &discovered, idx_none));
        assert!(file_is_unchanged(&degraded, &discovered, status_none));

        // 3. Non-docx file is NOT invalidated by a Word derivation fingerprint change!
        let md_record = FileRecord::new(
            FileId::new(2),
            SourcePath::new("notes.md").expect("path"),
            FileSnapshot {
                size_bytes: 100,
                modified_epoch_ms: Some(1_700_000_000_000),
                content_hash: Some("cafebabe".into()),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1_700_000_000_001,
                entity_count: 1,
            },
        )
        .expect("md record");
        let md_discovered = DiscoveredFile {
            root: std::path::PathBuf::from("/tmp"),
            relative_path: std::path::PathBuf::from("notes.md"),
            size_bytes: 100,
            modified_epoch_ms: Some(1_700_000_000_000),
            source_fingerprint: String::new(),
        };
        assert!(file_is_unchanged(&md_record, &md_discovered, idx_upgraded));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn d20_t14_end_to_end_status_same_hash_derivation_upgrade_and_transient_separation() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use crate::domain::{
            FtsConfig, IndexState, ScanRules, WordPageUnavailableReason, WorkspaceLayout,
            model::{EmbeddingMetric, ModelInfo},
        };
        use crate::extraction::{WordExtractionService, WordPaginationResult, WordPaginatorPort};
        use crate::storage::{IndexStore, types::WorkspaceIndexStorageOptions};

        struct SwitchablePaginator {
            tag: std::sync::Mutex<String>,
            fail_transient: AtomicBool,
            calls: AtomicUsize,
        }

        #[async_trait]
        impl WordPaginatorPort for SwitchablePaginator {
            fn fingerprint_tag(&self) -> String {
                self.tag.lock().expect("lock").clone()
            }

            async fn paginate(
                &self,
                _path: &SourcePath,
                _docx_bytes: &[u8],
                _doc: &zg_ooxml::WordDocument,
                _signal: CancellationToken,
            ) -> WordPaginationResult {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_transient.load(Ordering::SeqCst) {
                    WordPaginationResult::unavailable(
                        WordPageUnavailableReason::LayoutTimeout,
                        Some("simulated timeout".to_owned()),
                        true,
                    )
                } else {
                    WordPaginationResult::unavailable(
                        WordPageUnavailableReason::PaginationDisabled,
                        None,
                        false,
                    )
                }
            }
        }

        struct StubTextModel {
            info: EmbeddingModelInfo,
        }

        #[async_trait]
        impl IndexEmbeddingRuntime for StubTextModel {
            fn info(&self) -> &EmbeddingModelInfo {
                &self.info
            }
            fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
                EmbeddingConcurrencyDefaults {
                    initial: 1,
                    maximum: 1,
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
                Ok(EmbeddingResult {
                    vectors: contents.iter().map(|_| vec![1.0, 0.0]).collect(),
                    truncated: Vec::new(),
                })
            }
        }

        // Build a minimal real `.docx` file on disk.
        let dir = tempdir().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canon");
        let mut docx_buf = Vec::new();
        {
            use std::io::Write as _;
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut docx_buf));
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("[Content_Types].xml", opts).expect("ct");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#).expect("w");
            z.start_file("_rels/.rels", opts).expect("rels");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#).expect("w");
            z.start_file("word/document.xml", opts).expect("doc");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Release rollback plan paragraph.</w:t></w:r></w:p></w:body></w:document>"#).expect("w");
            z.finish().expect("finish");
        }
        std::fs::write(root.join("plan.docx"), &docx_buf).expect("write docx");

        let layout = WorkspaceLayout::new(&root).expect("layout");
        std::fs::create_dir_all(layout.storage_dir()).expect("storage dir");
        let schema = EmbeddingModelInfo::new(
            ModelInfo::new("test", "m", [ContentKind::Text], 8).expect("model"),
            2,
            EmbeddingMetric::Cosine,
            Some(512),
            None,
        )
        .expect("schema");
        let fts = FtsConfig::default();
        let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            graph_enabled: false,
            storage_path: layout.index_dir().into(),
            indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
            fts: fts.clone(),
        })
        .expect("store");
        let ws = Workspace::new(
            &root,
            layout.clone(),
            ScanRules::default(),
            crate::workspace::CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            None,
            IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    fts,
                    std::collections::BTreeMap::new(),
                    std::collections::BTreeMap::new(),
                    schema.clone(),
                    false,
                    crate::domain::ImageIndexing::Auto,
                )
                .expect("desc"),
            )),
        )
        .expect("ws");
        let scanner = RecordingScanner::new();
        let model = StubTextModel { info: schema };
        let paginator = Arc::new(SwitchablePaginator {
            tag: std::sync::Mutex::new("paginator:v1".to_owned()),
            fail_transient: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
        });
        let word_svc = WordExtractionService::with_ports(
            paginator.clone(),
            Arc::new(zg_ooxml::formula::LatexRustFormulaRenderer::new()),
        );
        let extractor = crate::extraction::ExtractionService::with_word(word_svc);

        // 1. Initial index with paginator:v1 -> publishes fingerprint fp_v1!
        let fp_v1 = extractor.word_capability_fingerprint(false, None);
        let res1 = index_workspace_with_snapshot_and_auth(
            &IndexingContext {
                workspace: &ws,
                storage: &store,
                scanner: &scanner,
                extractor: &extractor,
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            },
            None,
            None,
        )
        .await
        .expect("initial index");
        assert_eq!(res1.files_added, 1);
        assert_eq!(paginator.calls.load(Ordering::SeqCst), 1);

        // Status with matching fp_v1 reports 0 modified!
        let stored_v1 = store.list_files().expect("list");
        assert_eq!(stored_v1[0].derivation_fingerprint(), Some(fp_v1.as_str()));
        let status_same = workspace_index_status_from_files_with_policy(
            &ws,
            async { Ok(stored_v1.clone()) },
            &scanner,
            None,
            true,
            DerivationCheckPolicy {
                expected_word_fingerprint: Some(fp_v1.as_str()),
                retry_transient_degraded: false,
            },
        )
        .await
        .expect("status same");
        assert_eq!(status_same.files_modified, 0);

        // 2. Upgrade paginator tag to paginator:v2 while DOCX content, size, AND mtime stay IDENTICAL!
        *paginator.tag.lock().expect("lock") = "paginator:v2".to_owned();
        let fp_v2 = extractor.word_capability_fingerprint(false, None);
        assert_ne!(fp_v1, fp_v2);

        // Detailed status (even after SHA-256 content-hash re-check!) MUST detect derivation upgrade!
        let status_upgraded = workspace_index_status_from_files_with_policy(
            &ws,
            async { Ok(stored_v1.clone()) },
            &scanner,
            None,
            true,
            DerivationCheckPolicy {
                expected_word_fingerprint: Some(fp_v2.as_str()),
                retry_transient_degraded: false,
            },
        )
        .await
        .expect("status upgraded");
        assert_eq!(
            status_upgraded.files_modified, 1,
            "D20/T14: detailed status must detect derivation fingerprint change even with identical hash"
        );

        // Explicit index MUST penetrate ALL 4 short-circuits and republish with fp_v2!
        let res2 = index_workspace_with_snapshot_and_auth(
            &IndexingContext {
                workspace: &ws,
                storage: &store,
                scanner: &scanner,
                extractor: &extractor,
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            },
            None,
            None,
        )
        .await
        .expect("republish on derivation upgrade");
        assert_eq!(res2.files_modified, 1);
        assert_eq!(paginator.calls.load(Ordering::SeqCst), 2);
        let stored_v2 = store.list_files().expect("list v2");
        assert_eq!(stored_v2[0].derivation_fingerprint(), Some(fp_v2.as_str()));

        // 3. Simulate transient layout timeout on next upgrade -> status MUST NOT misreport
        //    TransientDegraded as a modified file, while explicit indexing DOES retry & recover!
        paginator.fail_transient.store(true, Ordering::SeqCst);
        *paginator.tag.lock().expect("lock") = "paginator:v3".to_owned();
        let fp_v3 = extractor.word_capability_fingerprint(false, None);
        let _ = index_workspace_with_snapshot_and_auth(
            &IndexingContext {
                workspace: &ws,
                storage: &store,
                scanner: &scanner,
                extractor: &extractor,
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            },
            None,
            None,
        )
        .await
        .expect("transient degraded index");
        let stored_degraded = store.list_files().expect("list degraded");
        assert_eq!(
            stored_degraded[0].derived_status(),
            Some(FileDerivedStatus::TransientDegraded)
        );
        let status_degraded = workspace_index_status_from_files_with_policy(
            &ws,
            async { Ok(stored_degraded.clone()) },
            &scanner,
            None,
            true,
            DerivationCheckPolicy {
                expected_word_fingerprint: Some(fp_v3.as_str()),
                retry_transient_degraded: false,
            },
        )
        .await
        .expect("status degraded");
        assert_eq!(
            status_degraded.files_modified, 0,
            "D20: status must not conflate TransientDegraded extraction health with a modified source file"
        );

        // Explicit indexing retries TransientDegraded even with the exact same fp_v3 and recovers to Complete!
        paginator.fail_transient.store(false, Ordering::SeqCst);
        let res_retry = index_workspace_with_snapshot_and_auth(
            &IndexingContext {
                workspace: &ws,
                storage: &store,
                scanner: &scanner,
                extractor: &extractor,
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            },
            None,
            None,
        )
        .await
        .expect("retry transient");
        assert_eq!(res_retry.files_modified, 1);
        let stored_recovered = store.list_files().expect("list recovered");
        assert_eq!(
            stored_recovered[0].derived_status(),
            Some(FileDerivedStatus::Complete)
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn s02_t24_runtime_media_gate_blocks_image_upload_with_zero_remote_calls() {
        use crate::authorization::{
            AuthorizationDataScope, RemoteMediaAuthGate, grant_with_scopes,
        };
        use crate::domain::model::{EmbeddingMetric, ModelInfo};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingMultimodalModel {
            info: EmbeddingModelInfo,
            calls: AtomicUsize,
            items: AtomicUsize,
        }

        #[async_trait]
        impl IndexEmbeddingRuntime for CountingMultimodalModel {
            fn info(&self) -> &EmbeddingModelInfo {
                &self.info
            }
            fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
                EmbeddingConcurrencyDefaults {
                    initial: 1,
                    maximum: 2,
                }
            }
            async fn prepare(
                &self,
                _options: EmbeddingPrepareOptions,
                _on_progress: Option<IndexProgressReporter>,
            ) -> Result<(), ModelError> {
                Ok(())
            }
            async fn embed(
                &self,
                inputs: &[Vec<Content>],
                _options: EmbeddingOptions,
                _on_progress: Option<IndexProgressReporter>,
            ) -> Result<EmbeddingResult, ModelError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.items.fetch_add(inputs.len(), Ordering::SeqCst);
                Ok(EmbeddingResult {
                    vectors: inputs
                        .iter()
                        .map(|_| vec![1.0_f32; self.info.dimension()])
                        .collect(),
                    truncated: Vec::new(),
                })
            }
        }

        let dir = tempdir().expect("ws");
        let root = std::fs::canonicalize(dir.path()).expect("canon");
        // Write a tiny valid 8x8 PNG so image extraction produces a Content::Image fragment.
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([20, 40, 60, 255]));
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut png_bytes),
                image::ImageFormat::Png,
            )
            .expect("encode png");
        std::fs::write(root.join("notes.txt"), "plain text document").expect("write txt");
        // Also write a pure-text `.docx` (no images, no OMML) so we prove it indexes cleanly
        // under a `TextCode`-only grant without triggering premature media rejection (S02-R2).
        {
            use std::io::Write as _;
            let mut buf = Vec::new();
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("[Content_Types].xml", opts).expect("ct");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#).expect("w");
            z.start_file("_rels/.rels", opts).expect("rels");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#).expect("w");
            z.start_file("word/document.xml", opts).expect("doc");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Pure text Word document</w:t></w:r></w:p></w:body></w:document>"#).expect("w");
            z.finish().expect("finish");
            std::fs::write(root.join("pure_text.docx"), &buf).expect("write pure_text.docx");
        }

        let model_ref = "qwen/qwen3-vl-embedding";
        let endpoint = "https://example.test/multimodal";
        let model = CountingMultimodalModel {
            info: EmbeddingModelInfo::new(
                ModelInfo::new(
                    "qwen",
                    "qwen3-vl-embedding",
                    [ContentKind::Text, ContentKind::Image],
                    16,
                )
                .expect("model info"),
                4,
                EmbeddingMetric::Cosine,
                None,
                Some(2_000_000),
            )
            .expect("info"),
            calls: AtomicUsize::new(0),
            items: AtomicUsize::new(0),
        };

        // 1. Default `grant()` covers TextCode only -> text-only workspace indexes cleanly without premature media re-auth!
        grant_with_scopes(
            &root,
            Some(model_ref),
            Some(endpoint),
            &[AuthorizationDataScope::TextCode],
        )
        .expect("text-only grant");
        let gate_no_media = RemoteMediaAuthGate::new(
            root.clone(),
            model_ref.to_owned(),
            endpoint.to_owned(),
            false,
            Vec::new(),
        );
        let storage = MemoryStorage::default();
        let ws = Workspace::new(
            &root,
            crate::domain::WorkspaceLayout::new(&root).expect("layout"),
            crate::domain::ScanRules::default(),
            crate::workspace::CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            None,
            crate::domain::IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    crate::domain::FtsConfig::default(),
                    std::collections::BTreeMap::new(),
                    std::collections::BTreeMap::new(),
                    model.info.clone(),
                    false,
                    crate::domain::ImageIndexing::Auto,
                )
                .expect("descriptor"),
            )),
        )
        .expect("workspace");
        let scanner = RecordingScanner::new();
        index_workspace_with_snapshot_and_auth(
            &IndexingContext {
                workspace: &ws,
                storage: &storage,
                scanner: &scanner,
                extractor: &crate::extraction::ExtractionService::default(),
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            },
            None,
            Some(&gate_no_media),
        )
        .await
        .expect("text-only workspace succeeds with TextCode grant");
        let calls_after_text = model.calls.load(Ordering::SeqCst);
        let items_after_text = model.items.load(Ordering::SeqCst);
        assert!(
            calls_after_text >= 1 && items_after_text >= 2,
            "both notes.txt and pure_text.docx must embed cleanly (calls={calls_after_text}, items={items_after_text})"
        );
        let indexed_paths: std::collections::HashSet<_> = storage
            .list_files()
            .expect("list files")
            .into_iter()
            .filter(|f| f.index_status().is_indexed())
            .map(|f| f.relative_path().to_path_buf())
            .collect();
        assert!(indexed_paths.contains(&PathBuf::from("notes.txt")));
        assert!(indexed_paths.contains(&PathBuf::from("pure_text.docx")));

        // 2. Now add a `.docx` containing an embedded PNG (simulating watcher/incremental pickup
        //    after a text-only grant): MUST fail with PERMISSION_DENIED and make ZERO remote embed calls!
        let mut docx_buf = Vec::new();
        {
            use std::io::Write as _;
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut docx_buf));
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("[Content_Types].xml", opts).expect("ct");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#).expect("w");
            z.start_file("_rels/.rels", opts).expect("rels");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#).expect("w");
            z.start_file("word/_rels/document.xml.rels", opts)
                .expect("drels");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdImg" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/diagram.png"/></Relationships>"#).expect("w");
            z.start_file("word/document.xml", opts).expect("doc");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><w:body><w:p><w:r><w:t>Architecture diagram</w:t><w:drawing><wp:inline><wp:docPr id="1" name="Diagram"/><a:graphic><a:graphicData><a:blip r:embed="rIdImg"/></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#).expect("w");
            z.start_file("word/media/diagram.png", opts).expect("img");
            z.write_all(&png_bytes).expect("w");
            z.finish().expect("finish zip");
        }
        std::fs::write(root.join("architecture.docx"), &docx_buf).expect("write docx");
        let err = index_workspace_with_snapshot_and_auth(
            &IndexingContext {
                workspace: &ws,
                storage: &storage,
                scanner: &scanner,
                extractor: &crate::extraction::ExtractionService::default(),
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            },
            None,
            Some(&gate_no_media),
        )
        .await
        .expect_err("media upload must be blocked without DocumentMedia scope");
        assert_eq!(err.code(), EngineError::PERMISSION_DENIED);
        assert!(err.message().contains("document_media"));
        assert_eq!(
            model.calls.load(Ordering::SeqCst),
            calls_after_text,
            "ZERO remote image calls allowed without DocumentMedia consent"
        );

        // 3. After explicit `grant_with_scopes` covering DocumentMedia, indexing succeeds!
        grant_with_scopes(
            &root,
            Some(model_ref),
            Some(endpoint),
            &[
                AuthorizationDataScope::TextCode,
                AuthorizationDataScope::DocumentMedia,
            ],
        )
        .expect("media grant");
        index_workspace_with_snapshot_and_auth(
            &IndexingContext {
                workspace: &ws,
                storage: &storage,
                scanner: &scanner,
                extractor: &crate::extraction::ExtractionService::default(),
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            },
            None,
            Some(&gate_no_media),
        )
        .await
        .expect("image indexing succeeds after explicit DocumentMedia grant");
        assert!(model.calls.load(Ordering::SeqCst) > calls_after_text);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn d17_d18_lazy_media_materialization_bounds_peak_bytes_and_isolates_degraded_proxies() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::domain::{
            EntityMetadata, LocalPageLocation, MediaEntityRef, MediaKind,
            WordDocumentPaginationStatus, WordFieldOrigin, WordMetadata, WordPageCompleteness,
            WordPageUnavailableReason, WordRange, WordSourceMap, WordSourcePart, WordUnitKind,
            model::{EmbeddingMetric, ModelInfo},
        };
        use crate::extraction::ExtractedBlob;

        // --- D17: 40 occurrences sharing ONE 16 KiB image blob with max_batch_size=4 & concurrency=2 ---
        // Peak simultaneously materialized image bytes MUST stay <= 2 * 4 * 16 KiB (NEVER 40 * 16 KiB)!
        struct SlowMultimodalModel {
            info: EmbeddingModelInfo,
        }

        struct SelectiveFailModel {
            info: EmbeddingModelInfo,
            calls: AtomicUsize,
        }

        #[async_trait]
        impl IndexEmbeddingRuntime for SelectiveFailModel {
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
                self.calls.fetch_add(1, Ordering::SeqCst);
                for list in contents {
                    for c in list {
                        match c {
                            Content::Text(t) if t.contains("POISON_PROXY") => {
                                return Err(ModelError::new(
                                    EngineError::INVALID_ARGUMENT,
                                    "poison proxy rejected",
                                    None,
                                ));
                            }
                            Content::Image(_) => {
                                return Err(ModelError::new(
                                    EngineError::INVALID_ARGUMENT,
                                    "image rejected -> trigger proxy fallback",
                                    None,
                                ));
                            }
                            _ => {}
                        }
                    }
                }
                Ok(EmbeddingResult {
                    vectors: contents.iter().map(|_| vec![1.0, 2.0]).collect(),
                    truncated: Vec::new(),
                })
            }
        }

        #[async_trait]
        impl IndexEmbeddingRuntime for SlowMultimodalModel {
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
                tokio::time::sleep(Duration::from_millis(5)).await;
                Ok(EmbeddingResult {
                    vectors: contents.iter().map(|_| vec![1.0, 0.0]).collect(),
                    truncated: Vec::new(),
                })
            }
        }

        let blob_bytes = vec![0xABu8; 16 * 1024];
        let blob_sha = sha256_hex(&blob_bytes);
        let blobs = vec![ExtractedBlob {
            sha256: blob_sha.clone(),
            bytes: blob_bytes,
        }];
        let mut fragments = Vec::new();
        for i in 0..40u32 {
            let mref = MediaEntityRef {
                occurrence_id: format!("occ:{i}"),
                kind: MediaKind::Image,
                blob_sha256: blob_sha.clone(),
                mime: "image/png".to_owned(),
                width: 64,
                height: 64,
                byte_size: 16 * 1024,
                proxy_text: None,
            };
            fragments.push(PreparedFragment {
                model: "mm".to_owned(),
                entity_id: EntityId::from_string(format!("ent-{i}")),
                fragment_id: FragmentId::from_string(format!("frag-{i}")),
                fts_text: String::new(),
                embedding_content: vec![Content::MediaRef(mref)],
            });
        }
        let info = EmbeddingModelInfo::new(
            ModelInfo::new(
                "qwen",
                "qwen3-vl-embedding",
                [ContentKind::Text, ContentKind::Image],
                4, // max_batch_size = 4
            )
            .expect("model"),
            2,
            EmbeddingMetric::Cosine,
            None,
            Some(4 * 1024 * 1024),
        )
        .expect("emb info");
        let slow_model = SlowMultimodalModel { info };
        let scheduler = EmbeddingScheduler::new(
            resolve_embedding_policy(Some(2), slow_model.concurrency_defaults()).expect("policy"),
        );
        let (res, peak) = materialization_tracker::scope(|| {
            embed_file(&fragments, &blobs, &slow_model, &scheduler, None, None)
        })
        .await;
        let res = res.expect("embed 40 refs");
        assert_eq!(res.vectors.len(), 40);
        let eager_total = 40 * 16 * 1024;
        let max_allowed = 2 * 4 * 16 * 1024;
        assert!(
            peak > 0 && peak <= max_allowed && peak < eager_total,
            "D17: peak materialized bytes ({peak}) must be bounded by concurrency*batch ({max_allowed}), far below eager total ({eager_total})"
        );

        // --- D18 + S06: Failing already-degraded alt-text `MediaProxy` + visual fallback rewrite + TransientDegraded preservation ---
        let mut file_record = FileRecord::new(
            FileId::new(9),
            SourcePath::new("mixed.docx").expect("path"),
            FileSnapshot {
                size_bytes: 512,
                modified_epoch_ms: Some(1),
                content_hash: Some(sha256_hex(b"mixed")),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 3,
            },
        )
        .expect("file");
        // S06: File already suffered a retryable layout timeout (`TransientDegraded`)!
        file_record.set_derived_status(Some(FileDerivedStatus::TransientDegraded));

        let make_word_ent = |ord: u32,
                             text: &str,
                             kind: WordUnitKind,
                             retrieval_only: bool,
                             origin: WordFieldOrigin| {
            let map = WordSourceMap {
                document_start: 0,
                text_len: text.len(),
                document_pagination: WordDocumentPaginationStatus::Unavailable {
                    reason: WordPageUnavailableReason::LayoutTimeout,
                    detail: None,
                },
                parts: vec![WordSourcePart {
                    range: 0..text.len(),
                    block_id: ord + 1,
                    origin,
                    location: LocalPageLocation::Unavailable {
                        reason: WordPageUnavailableReason::LayoutTimeout,
                    },
                }],
            };
            let range = Range::Word(Arc::new(WordRange {
                unit_ordinal: ord,
                pages: map.locate(0..text.len()).expect("loc").into_aggregate(),
            }));
            let content = Content::Text(text.to_owned());
            let id = EntityId::new(file_record.id(), &content, &range).expect("eid");
            let frag = EntityFragment {
                id: FragmentId::new(&id, 0),
                range: Range::Full,
                field_origin: Some(origin),
                vector_prefix: None,
                embedding_truncated: false,
            };
            let meta = EntityMetadata::Word(WordMetadata {
                unit_kind: kind,
                retrieval_only,
                ..WordMetadata::default()
            });
            Entity::new(id, file_record.id(), range, content, Some(meta), vec![frag])
                .expect("ent")
                .with_source_map(Some(Arc::new(map)))
                .expect("map")
        };

        let core_prose = make_word_ent(
            0,
            "Healthy core prose survives",
            WordUnitKind::Section,
            false,
            WordFieldOrigin::Body,
        );
        let failing_proxy = make_word_ent(
            1,
            "POISON_PROXY degraded alt text",
            WordUnitKind::MediaProxy,
            true,
            WordFieldOrigin::AltText,
        );
        let fallback_mref = MediaEntityRef {
            occurrence_id: "occ:fallback".to_owned(),
            kind: MediaKind::Image,
            blob_sha256: blob_sha.clone(),
            mime: "image/png".to_owned(),
            width: 64,
            height: 64,
            byte_size: 16 * 1024,
            proxy_text: Some("Healthy fallback alt text".to_owned()),
        };
        let fallback_range = Range::Word(Arc::new(WordRange {
            unit_ordinal: 2,
            pages: crate::domain::PageLocateAggregate {
                verified_pages: Vec::new(),
                coarse_evidence_pages: Vec::new(),
                completeness: WordPageCompleteness::Unavailable,
                unavailable_reasons: vec![WordPageUnavailableReason::LayoutTimeout],
            },
        }));
        let fallback_content = Content::MediaRef(fallback_mref.clone());
        let fallback_id =
            EntityId::new(file_record.id(), &fallback_content, &fallback_range).expect("fb id");
        let fallback_frag = EntityFragment::simple(FragmentId::new(&fallback_id, 0), Range::Full);
        let fallback_ent = Entity::new(
            fallback_id.clone(),
            file_record.id(),
            fallback_range,
            fallback_content,
            Some(EntityMetadata::Word(WordMetadata {
                unit_kind: WordUnitKind::Media,
                ..WordMetadata::default()
            })),
            vec![fallback_frag],
        )
        .expect("fb ent");

        let prepared = PreparedFile {
            file: file_record,
            entities: vec![
                core_prose.clone(),
                failing_proxy.clone(),
                fallback_ent.clone(),
            ],
            fragments: vec![
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: core_prose.id().clone(),
                    fragment_id: core_prose.fragments()[0].id.clone(),
                    fts_text: "Healthy core prose survives".to_owned(),
                    embedding_content: vec![Content::Text(
                        "Healthy core prose survives".to_owned(),
                    )],
                },
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: failing_proxy.id().clone(),
                    fragment_id: failing_proxy.fragments()[0].id.clone(),
                    fts_text: "POISON_PROXY degraded alt text".to_owned(),
                    embedding_content: vec![Content::Text(
                        "POISON_PROXY degraded alt text".to_owned(),
                    )],
                },
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: fallback_ent.id().clone(),
                    fragment_id: fallback_ent.fragments()[0].id.clone(),
                    fts_text: String::new(),
                    embedding_content: vec![Content::MediaRef(fallback_mref)],
                },
            ],
            graph: FileGraphResult::default(),
            media_blobs: blobs,
        };
        let fail_model = SelectiveFailModel {
            info: slow_model.info.clone(),
            calls: AtomicUsize::new(0),
        };
        let outcome =
            embed_single_file_with_isolation(prepared, &fail_model, &scheduler, None, None)
                .await
                .expect("isolation succeeds");
        let EmbeddedFileOutcome::Success { file, vectors, .. } = outcome else {
            panic!("D18: failing MediaProxy must NOT fail core document prose");
        };
        // Core prose + degraded fallback survive; ONLY failing_proxy is dropped!
        assert_eq!(file.entities.len(), 2);
        assert_eq!(file.fragments.len(), 2);
        assert_eq!(vectors.len(), 2);
        assert!(file.entities.iter().any(|e| e.id() == core_prose.id()));
        assert!(!file.entities.iter().any(|e| e.id() == failing_proxy.id()));
        // Visual fallback entity MUST now persist as degraded `MediaProxy` (`retrieval_only: true`, `Content::Text`)!
        let degraded = file
            .entities
            .iter()
            .find(|e| e.id() == &fallback_id)
            .expect("degraded entity present");
        assert!(matches!(degraded.content(), Content::Text(t) if t == "Healthy fallback alt text"));
        assert!(matches!(
            degraded.metadata(),
            Some(EntityMetadata::Word(w)) if w.unit_kind == WordUnitKind::MediaProxy && w.retrieval_only
        ));
        // S06: Retryable `TransientDegraded` MUST NOT be clobbered by `PermanentPartial`!
        assert_eq!(
            file.file.derived_status(),
            Some(FileDerivedStatus::TransientDegraded),
            "S06: TransientDegraded must survive PermanentPartial media isolation"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn d18_empty_vector_integrity_error_and_per_occurrence_diagnostics() {
        use crate::domain::{
            FileDerivedStatus, LocalPageLocation, MediaEntityRef, MediaKind, MediaLocation,
            MediaOccurrence, MediaRenderStatus, WordDocumentPaginationStatus, WordFieldOrigin,
            WordMetadata, WordPageUnavailableReason, WordRange, WordSourceMap, WordSourcePart,
            WordUnitKind, model::ModelInfo,
        };
        use crate::extraction::ExtractedBlob;

        // Mock model that returns 0 vectors for `ZERO_VEC_PROSE` (testing strict vector-count
        // integrity failure!) and rejects `Content::Image` (forcing fallback + per-occurrence alert!).
        struct ZeroVecAndVisualFailModel {
            info: EmbeddingModelInfo,
        }
        #[async_trait]
        impl IndexEmbeddingRuntime for ZeroVecAndVisualFailModel {
            fn info(&self) -> &EmbeddingModelInfo {
                &self.info
            }
            fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
                EmbeddingConcurrencyDefaults {
                    initial: 1,
                    maximum: 1,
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
                if contents
                    .iter()
                    .any(|c| c.iter().any(|item| matches!(item, Content::Image(_))))
                {
                    return Err(ModelError::invalid_argument("visual rejected"));
                }
                if contents.len() == 1
                    && contents[0].iter().any(
                        |item| matches!(item, Content::Text(t) if t.contains("ZERO_VEC_PROSE")),
                    )
                {
                    return Ok(EmbeddingResult {
                        vectors: Vec::new(),
                        truncated: Vec::new(),
                    });
                }
                Ok(EmbeddingResult {
                    vectors: vec![vec![1.0, 0.0]; contents.len()],
                    truncated: Vec::new(),
                })
            }
        }

        struct ExtraVectorModel {
            info: EmbeddingModelInfo,
        }
        #[async_trait]
        impl IndexEmbeddingRuntime for ExtraVectorModel {
            fn info(&self) -> &EmbeddingModelInfo {
                &self.info
            }
            fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
                EmbeddingConcurrencyDefaults {
                    initial: 1,
                    maximum: 1,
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
                if contents.len() > 1 {
                    return Err(ModelError::internal("force single-item fallback"));
                }
                // Bogus protocol response: 2 vectors for 1 input!
                Ok(EmbeddingResult {
                    vectors: vec![vec![1.0, 0.0], vec![0.0, 1.0]],
                    truncated: Vec::new(),
                })
            }
        }

        struct ImbalancedSubBatchModel {
            info: EmbeddingModelInfo,
            batch_no: AtomicUsize,
        }
        #[async_trait]
        impl IndexEmbeddingRuntime for ImbalancedSubBatchModel {
            fn info(&self) -> &EmbeddingModelInfo {
                &self.info
            }
            fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
                EmbeddingConcurrencyDefaults {
                    initial: 1,
                    maximum: 1,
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
                _contents: &[Vec<Content>],
                _options: EmbeddingOptions,
                _progress: Option<IndexProgressReporter>,
            ) -> Result<EmbeddingResult, ModelError> {
                let n = self.batch_no.fetch_add(1, Ordering::SeqCst);
                let vecs = if n == 0 {
                    vec![vec![1.0, 0.0]] // 1 vector for 2 inputs!
                } else {
                    vec![vec![0.1, 0.2], vec![0.3, 0.4], vec![0.5, 0.6]] // 3 vectors for 2 inputs!
                };
                Ok(EmbeddingResult {
                    vectors: vecs,
                    truncated: Vec::new(),
                })
            }
        }

        struct FingerprintCountingPort {
            fp_calls: Arc<AtomicUsize>,
        }
        #[async_trait]
        impl crate::extraction::WordExtractionPort for FingerprintCountingPort {
            fn capability_fingerprint(
                &self,
                _multimodal_enabled: bool,
                _requested_max_media_bytes: Option<usize>,
            ) -> String {
                self.fp_calls.fetch_add(1, Ordering::SeqCst);
                "fp-cached-once".to_owned()
            }
            async fn prepare(
                &self,
                _path: &SourcePath,
                _bytes: Vec<u8>,
                _multimodal_enabled: bool,
                _max_raw_file_bytes: Option<u64>,
                _max_media_bytes: Option<usize>,
                _signal: CancellationToken,
            ) -> Result<crate::extraction::WordPrepareOutcome, EngineError> {
                unreachable!()
            }
        }

        let model_info = EmbeddingModelInfo::new(
            ModelInfo::new("test", "mm-d18", [ContentKind::Text, ContentKind::Image], 8)
                .expect("model"),
            2,
            EmbeddingMetric::Cosine,
            Some(512),
            None,
        )
        .expect("schema");
        let model = ZeroVecAndVisualFailModel { info: model_info };
        let scheduler = EmbeddingScheduler::new(
            resolve_embedding_policy(Some(1), model.concurrency_defaults()).expect("policy"),
        );

        let png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let sha = sha256_hex(&png);

        let build_prose = |fid: FileId, text: &str| {
            let sm = WordSourceMap {
                document_start: 0,
                text_len: text.len(),
                document_pagination: WordDocumentPaginationStatus::Unavailable {
                    reason: WordPageUnavailableReason::PaginationDisabled,
                    detail: None,
                },
                parts: vec![WordSourcePart {
                    range: 0..text.len(),
                    block_id: 1,
                    origin: WordFieldOrigin::Body,
                    location: LocalPageLocation::Unavailable {
                        reason: WordPageUnavailableReason::PaginationDisabled,
                    },
                }],
            };
            let range = Range::Word(Arc::new(WordRange {
                unit_ordinal: 0,
                pages: crate::domain::PageLocateAggregate::unavailable(
                    WordPageUnavailableReason::PaginationDisabled,
                ),
            }));
            let content = Content::Text(text.to_owned());
            let eid = EntityId::new(fid, &content, &range).expect("eid");
            let frag = EntityFragment::simple(FragmentId::new(&eid, 0), Range::Full);
            Entity::new(
                eid,
                fid,
                range,
                content,
                Some(EntityMetadata::Word(WordMetadata {
                    unit_kind: WordUnitKind::Section,
                    ..WordMetadata::default()
                })),
                vec![frag],
            )
            .expect("ent")
            .with_source_map(Some(crate::domain::EntitySourceMap::Word(Arc::new(sm))))
            .expect("sm")
        };

        let make_media_ent = |fid: FileId, ord: u32, occ_id: &str, proxy: Option<&str>| {
            let mref = MediaEntityRef {
                occurrence_id: occ_id.to_owned(),
                kind: MediaKind::Image,
                blob_sha256: sha.clone(),
                mime: "image/png".to_owned(),
                width: 16,
                height: 16,
                byte_size: png.len() as u64,
                proxy_text: proxy.map(str::to_owned),
            };
            let range = Range::Word(Arc::new(WordRange {
                unit_ordinal: ord,
                pages: crate::domain::PageLocateAggregate::unavailable(
                    WordPageUnavailableReason::PaginationDisabled,
                ),
            }));
            let content = Content::MediaRef(mref.clone());
            let eid = EntityId::new(fid, &content, &range).expect("eid");
            let frag = EntityFragment::simple(FragmentId::new(&eid, 0), Range::Full);
            let ent = Entity::new(
                eid,
                fid,
                range,
                content,
                Some(EntityMetadata::Word(WordMetadata {
                    unit_kind: WordUnitKind::Media,
                    ..WordMetadata::default()
                })),
                vec![frag],
            )
            .expect("ent");
            (ent, mref)
        };

        let make_occ = |occ_id: &str| MediaOccurrence {
            occurrence_id: occ_id.to_owned(),
            kind: MediaKind::Image,
            blob_sha256: Some(sha.clone()),
            mime: Some("image/png".to_owned()),
            width: Some(16),
            height: Some(16),
            byte_size: Some(png.len() as u64),
            alt_text: None,
            title: None,
            caption: None,
            formula_linear: None,
            formula_label: None,
            section_entity_id: None,
            context_span_refs: Vec::new(),
            location: MediaLocation::Word(LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::PaginationDisabled,
            }),
            render_status: MediaRenderStatus::Ready,
            projection_status: None,
            source_part: None,
        };

        // Case 1: Degraded visual fallback AND dropped media both preserve `render_status: Ready`
        // (valid persisted blob remains readable!) while recording distinct `MediaProjectionStatus`
        // consistently on BOTH `FileRecord::media_occurrences` AND surviving entities' `WordAttachedMedia`!
        let mut rec = FileRecord::new(
            FileId::new(41),
            SourcePath::new("diag.docx").expect("path"),
            FileSnapshot {
                size_bytes: 64,
                modified_epoch_ms: Some(1),
                content_hash: Some(sha256_hex(b"diag")),
            },
            FileIndexStatus::NotIndexed,
        )
        .expect("rec");
        rec.set_media_occurrences(vec![make_occ("occ:fb"), make_occ("occ:drop")]);
        // Attach `occ:fb` onto the owning prose section entity as well to prove status synchronization!
        let prose_base = build_prose(rec.id(), "Core prose text");
        let prose = {
            let Some(EntityMetadata::Word(mut wm)) = prose_base.metadata().cloned() else {
                panic!("word meta");
            };
            wm.attached_media.push(crate::domain::WordAttachedMedia {
                occurrence_id: "occ:fb".to_owned(),
                kind: MediaKind::Image,
                blob_sha256: Some(sha.clone()),
                mime: Some("image/png".to_owned()),
                width: Some(16),
                height: Some(16),
                byte_size: Some(png.len() as u64),
                alt_text: None,
                title: None,
                caption: Some("Fallback caption".to_owned()),
                formula_linear: None,
                formula_label: None,
                location: LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::PaginationDisabled,
                },
                render_status: MediaRenderStatus::Ready,
                projection_status: None,
                anchor_byte_offset: Some(0),
            });
            Entity::new(
                prose_base.id().clone(),
                prose_base.file_id(),
                prose_base.source_range().clone(),
                prose_base.content().clone(),
                Some(EntityMetadata::Word(wm)),
                prose_base.fragments().to_vec(),
            )
            .expect("prose with attached")
            .with_source_map(prose_base.entity_source_map().cloned())
            .expect("sm")
        };
        let (ent_fb, mref_fb) = make_media_ent(rec.id(), 1, "occ:fb", Some("Fallback caption"));
        let (ent_drop, mref_drop) = make_media_ent(rec.id(), 2, "occ:drop", None);
        let prepared = PreparedFile {
            file: rec,
            entities: vec![prose.clone(), ent_fb.clone(), ent_drop.clone()],
            fragments: vec![
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: prose.id().clone(),
                    fragment_id: prose.fragments()[0].id.clone(),
                    fts_text: "Core prose text".to_owned(),
                    embedding_content: vec![Content::Text("Core prose text".to_owned())],
                },
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: ent_fb.id().clone(),
                    fragment_id: ent_fb.fragments()[0].id.clone(),
                    fts_text: String::new(),
                    embedding_content: vec![Content::MediaRef(mref_fb)],
                },
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: ent_drop.id().clone(),
                    fragment_id: ent_drop.fragments()[0].id.clone(),
                    fts_text: String::new(),
                    embedding_content: vec![Content::MediaRef(mref_drop)],
                },
            ],
            graph: FileGraphResult::default(),
            media_blobs: vec![ExtractedBlob {
                sha256: sha.clone(),
                bytes: png.clone(),
            }],
        };
        let EmbeddedFileOutcome::Success {
            file: out_file,
            vectors,
            warnings,
            ..
        } = embed_single_file_with_isolation(prepared, &model, &scheduler, None, None)
            .await
            .expect("isolation")
        else {
            panic!("expected isolated success");
        };
        assert_eq!(out_file.entities.len(), 2);
        assert_eq!(vectors.len(), 2);
        assert_eq!(
            out_file.file.derived_status(),
            Some(FileDerivedStatus::PermanentPartial)
        );
        assert!(
            warnings.iter().any(|w| w.contains("occ:fb")),
            "D18: degraded fallback occurrence must emit traceable warning: {warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("occ:drop")),
            "D18: dropped media occurrence must emit traceable warning: {warnings:?}"
        );
        for occ in out_file.file.media_occurrences() {
            assert_eq!(
                occ.render_status,
                MediaRenderStatus::Ready,
                "D18-R3: valid persisted blob '{}' MUST retain render_status=Ready after embedding failure!",
                occ.occurrence_id
            );
            if occ.occurrence_id == "occ:fb" {
                assert!(
                    matches!(
                        occ.projection_status,
                        Some(crate::domain::MediaProjectionStatus::DegradedToTextProxy { .. })
                    ),
                    "D18-R3: occ:fb must record DegradedToTextProxy projection_status, got {:?}",
                    occ.projection_status
                );
            } else {
                assert!(
                    matches!(
                        occ.projection_status,
                        Some(crate::domain::MediaProjectionStatus::Omitted { .. })
                    ),
                    "D18-R3: occ:drop must record Omitted projection_status, got {:?}",
                    occ.projection_status
                );
            }
        }
        // Verify owning prose entity's `WordAttachedMedia` AND `context_media_for_entity` agree!
        let updated_prose = out_file
            .entities
            .iter()
            .find(|e| e.id() == prose.id())
            .expect("prose present");
        let Some(EntityMetadata::Word(prose_meta)) = updated_prose.metadata() else {
            panic!("word meta");
        };
        assert_eq!(
            prose_meta.attached_media[0].render_status,
            MediaRenderStatus::Ready
        );
        assert!(matches!(
            prose_meta.attached_media[0].projection_status,
            Some(crate::domain::MediaProjectionStatus::DegradedToTextProxy { .. })
        ));
        let ctx_media =
            crate::api::media::context_media_for_entity(None, &out_file.file, updated_prose, &[]);
        assert_eq!(ctx_media[0].render_status, MediaRenderStatus::Ready);
        assert!(matches!(
            ctx_media[0].projection_status,
            Some(crate::domain::MediaProjectionStatus::DegradedToTextProxy { .. })
        ));

        // Case 2a: Model returns Ok with 0 vectors for core prose at index 0 -> `embed_file`
        // catches the wire contract violation and fails fast with a shared integrity error!
        let rec2 = FileRecord::new(
            FileId::new(42),
            SourcePath::new("zero_vec.docx").expect("path"),
            FileSnapshot {
                size_bytes: 64,
                modified_epoch_ms: Some(1),
                content_hash: Some(sha256_hex(b"zero")),
            },
            FileIndexStatus::NotIndexed,
        )
        .expect("rec2");
        let zero_prose = build_prose(rec2.id(), "ZERO_VEC_PROSE");
        let (ent_m, mref_m) = make_media_ent(rec2.id(), 1, "occ:m", None);
        let batch_zero_vec = PreparedFile {
            file: rec2.clone(),
            entities: vec![zero_prose.clone(), ent_m.clone()],
            fragments: vec![
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: zero_prose.id().clone(),
                    fragment_id: zero_prose.fragments()[0].id.clone(),
                    fts_text: "ZERO_VEC_PROSE".to_owned(),
                    embedding_content: vec![Content::Text("ZERO_VEC_PROSE".to_owned())],
                },
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: ent_m.id().clone(),
                    fragment_id: ent_m.fragments()[0].id.clone(),
                    fts_text: String::new(),
                    embedding_content: vec![Content::MediaRef(mref_m.clone())],
                },
            ],
            graph: FileGraphResult::default(),
            media_blobs: vec![ExtractedBlob {
                sha256: sha.clone(),
                bytes: png.clone(),
            }],
        };
        let Err(err_zero_batch) =
            embed_single_file_with_isolation(batch_zero_vec, &model, &scheduler, None, None).await
        else {
            panic!("D18: 0-vector core prose in embed_file must fail fast with integrity error");
        };
        assert!(
            model_error_text(&err_zero_batch).contains("0 vectors"),
            "D18: expected explicit 0-vector protocol error, got: {}",
            model_error_text(&err_zero_batch)
        );

        // Case 2b: Visual failure at index 0 triggers per-fragment isolation loop, then core prose
        // at index 1 returns 0 vectors -> `embed_with_retry_lazy` rejects it immediately as a
        // fail-fast shared protocol error!
        let isolated_zero_vec = PreparedFile {
            file: rec2.clone(),
            entities: vec![ent_m.clone(), zero_prose.clone()],
            fragments: vec![
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: ent_m.id().clone(),
                    fragment_id: ent_m.fragments()[0].id.clone(),
                    fts_text: String::new(),
                    embedding_content: vec![Content::MediaRef(mref_m.clone())],
                },
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: zero_prose.id().clone(),
                    fragment_id: zero_prose.fragments()[0].id.clone(),
                    fts_text: "ZERO_VEC_PROSE".to_owned(),
                    embedding_content: vec![Content::Text("ZERO_VEC_PROSE".to_owned())],
                },
            ],
            graph: FileGraphResult::default(),
            media_blobs: vec![ExtractedBlob {
                sha256: sha.clone(),
                bytes: png.clone(),
            }],
        };
        let Err(err_zero_isolated) =
            embed_single_file_with_isolation(isolated_zero_vec, &model, &scheduler, None, None)
                .await
        else {
            panic!("D18-R3: 0-vector response in isolation loop MUST fail fast as protocol error");
        };
        assert!(
            model_error_text(&err_zero_isolated).contains("0 vectors"),
            "D18-R3: expected 0-vector protocol error, got: {}",
            model_error_text(&err_zero_isolated)
        );

        // Case 2c (Exact R3 counterexample 1): Single input returning 2 vectors during one-by-one
        // retry MUST fail fast immediately (NEVER silently drop the extra vector via `.next()`!).
        let extra_model = ExtraVectorModel {
            info: model.info.clone(),
        };
        let extra_file = PreparedFile {
            file: rec2.clone(),
            entities: vec![zero_prose.clone(), ent_m.clone()],
            fragments: vec![
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: zero_prose.id().clone(),
                    fragment_id: zero_prose.fragments()[0].id.clone(),
                    fts_text: "p1".to_owned(),
                    embedding_content: vec![Content::Text("p1".to_owned())],
                },
                PreparedFragment {
                    model: "mm".to_owned(),
                    entity_id: ent_m.id().clone(),
                    fragment_id: ent_m.fragments()[0].id.clone(),
                    fts_text: String::new(),
                    embedding_content: vec![Content::MediaRef(mref_m.clone())],
                },
            ],
            graph: FileGraphResult::default(),
            media_blobs: vec![ExtractedBlob {
                sha256: sha.clone(),
                bytes: png.clone(),
            }],
        };
        let Err(err_extra) =
            embed_single_file_with_isolation(extra_file, &extra_model, &scheduler, None, None)
                .await
        else {
            panic!("D18-R3: returning 2 vectors for 1 input MUST fail fast immediately!");
        };
        assert!(
            model_error_text(&err_extra).contains("returned 2 vectors for 1 inputs"),
            "D18-R3: expected 2-for-1 cardinality protocol error, got: {}",
            model_error_text(&err_extra)
        );

        // Case 2d (Exact R3 counterexample 2): Two sub-batches of size 2 returning [1, 3] vectors
        // (total 4 == 4!) MUST be caught per-batch inside `embed_with_retry_lazy` and NEVER pass!
        let sub_info = EmbeddingModelInfo::new(
            ModelInfo::new("test", "mm-sub2", [ContentKind::Text], 2).expect("m2"),
            2,
            EmbeddingMetric::Cosine,
            Some(512),
            None,
        )
        .expect("sub_info");
        let imbalanced_model = ImbalancedSubBatchModel {
            info: sub_info,
            batch_no: AtomicUsize::new(0),
        };
        let p4: Vec<Entity> = (0..4)
            .map(|i| build_prose(rec2.id(), &format!("subbatch fragment {i}")))
            .collect();
        let f4: Vec<PreparedFragment> = p4
            .iter()
            .enumerate()
            .map(|(i, e)| PreparedFragment {
                model: "mm".to_owned(),
                entity_id: e.id().clone(),
                fragment_id: e.fragments()[0].id.clone(),
                fts_text: format!("subbatch fragment {i}"),
                embedding_content: vec![Content::Text(format!("subbatch fragment {i}"))],
            })
            .collect();
        let imbalanced_file = PreparedFile {
            file: rec2,
            entities: p4,
            fragments: f4,
            graph: FileGraphResult::default(),
            media_blobs: Vec::new(),
        };
        let Err(err_imb) = embed_single_file_with_isolation(
            imbalanced_file,
            &imbalanced_model,
            &scheduler,
            None,
            None,
        )
        .await
        else {
            panic!("D18-R3: imbalanced [1, 3] sub-batches for [2, 2] inputs MUST fail fast!");
        };
        assert!(
            model_error_text(&err_imb).contains("protocol error"),
            "D18-R3: expected per-batch protocol error, got: {}",
            model_error_text(&err_imb)
        );

        // Case 2e (D20 P2): Operation-scoped Word fingerprint snapshot probes at most ONCE across
        // many repeated queries inside the same `ExtractionOperation`!
        let fp_calls = Arc::new(AtomicUsize::new(0));
        let ext_svc = ExtractionService::with_word(FingerprintCountingPort {
            fp_calls: Arc::clone(&fp_calls),
        });
        let mut op1 = ext_svc.start_operation();
        for _ in 0..50 {
            assert_eq!(
                op1.word_capability_fingerprint(false, None),
                "fp-cached-once"
            );
        }
        assert_eq!(
            fp_calls.load(Ordering::SeqCst),
            1,
            "D20-P2: ExtractionOperation must cache Word derivation fingerprint once per operation"
        );
        // Next indexing operation starts fresh and re-probes once!
        let mut op2 = ext_svc.start_operation();
        assert_eq!(
            op2.word_capability_fingerprint(false, None),
            "fp-cached-once"
        );
        assert_eq!(fp_calls.load(Ordering::SeqCst), 2);

        // Case 3: Final invariant checker rejects visual entity paired with text-only fragment!
        let mismatch_err = validate_rebuilt_projection_invariants(
            std::slice::from_ref(&ent_m),
            &[PreparedFragment {
                model: "mm".to_owned(),
                entity_id: ent_m.id().clone(),
                fragment_id: ent_m.fragments()[0].id.clone(),
                fts_text: "degraded".to_owned(),
                embedding_content: vec![Content::Text("degraded".to_owned())],
            }],
            &[vec![1.0, 0.0]],
        )
        .expect_err(
            "D18: invariant validator must reject MediaRef owner paired with Text fragment",
        );
        assert!(mismatch_err.contains("projection content mismatch"));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn d20_production_default_status_path_uses_published_workspace_derivation_config() {
        use std::io::Write as _;

        use crate::domain::{FtsConfig, IndexState, ScanRules, WorkspaceLayout, model::ModelInfo};

        let dir = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canon");
        let mut docx_buf = Vec::new();
        {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut docx_buf));
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("[Content_Types].xml", opts).expect("ct");
            z.write_all(br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#).expect("w");
            z.start_file("_rels/.rels", opts).expect("rels");
            z.write_all(br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#).expect("w");
            z.start_file("word/document.xml", opts).expect("doc");
            z.write_all(br#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Published workspace config check.</w:t></w:r></w:p></w:body></w:document>"#).expect("w");
            z.finish().expect("finish");
        }
        let docx_path = root.join("spec.docx");
        std::fs::write(&docx_path, &docx_buf).expect("write docx");
        let meta = std::fs::metadata(&docx_path).expect("meta");
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));

        let layout = WorkspaceLayout::new(&root).expect("layout");
        let schema = EmbeddingModelInfo::new(
            ModelInfo::new("test", "m", [ContentKind::Text], 8).expect("model"),
            2,
            EmbeddingMetric::Cosine,
            Some(512),
            None,
        )
        .expect("schema");
        let fts = FtsConfig::default();
        let scanner = RecordingScanner::new();

        let mut stored_file = FileRecord::new(
            FileId::new(1),
            SourcePath::new("spec.docx").expect("path"),
            FileSnapshot {
                size_bytes: docx_buf.len() as u64,
                modified_epoch_ms: mtime,
                content_hash: Some(sha256_hex(&docx_buf)),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 1,
            },
        )
        .expect("stored");
        stored_file.set_derivation_fingerprint(Some("published-indexer-env-fp-v1".to_owned()));

        // Case 1: Workspace manifest publishes `published-indexer-env-fp-v1` (which differs from
        // this local query machine's default WordExtractionService!). Production default status
        // path `workspace_index_status_from_files` MUST report 0 modified!
        let ws_match = Workspace::new(
            &root,
            layout.clone(),
            ScanRules::default(),
            crate::workspace::CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            None,
            IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    fts.clone(),
                    std::collections::BTreeMap::new(),
                    std::collections::BTreeMap::new(),
                    schema.clone(),
                    false,
                    crate::domain::ImageIndexing::Auto,
                )
                .expect("desc")
                .with_word_derivation_fingerprint(Some("published-indexer-env-fp-v1".to_owned())),
            )),
        )
        .expect("ws match");
        let status_match = workspace_index_status_from_files(
            &ws_match,
            async { Ok(vec![stored_file.clone()]) },
            &scanner,
            None,
            true,
        )
        .await
        .expect("default status match");
        assert_eq!(
            status_match.files_modified, 0,
            "D20 / §4.1: production default status path must trust published workspace config without false local drift"
        );

        // Case 2: Workspace manifest publishes upgraded `published-indexer-env-fp-v2` while file
        // still holds `fp-v1`. Production default status path MUST detect 1 modified file!
        let ws_upgraded = Workspace::new(
            &root,
            layout,
            ScanRules::default(),
            crate::workspace::CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            None,
            IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    fts,
                    std::collections::BTreeMap::new(),
                    std::collections::BTreeMap::new(),
                    schema,
                    false,
                    crate::domain::ImageIndexing::Auto,
                )
                .expect("desc")
                .with_word_derivation_fingerprint(Some("published-indexer-env-fp-v2".to_owned())),
            )),
        )
        .expect("ws upgraded");
        let status_drift = workspace_index_status_from_files(
            &ws_upgraded,
            async { Ok(vec![stored_file]) },
            &scanner,
            None,
            true,
        )
        .await
        .expect("default status drift");
        assert_eq!(
            status_drift.files_modified, 1,
            "D20 / §4.1: production default status path must detect per-file lag behind published workspace config"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn d21_encrypted_docx_skips_with_fingerprint_zero_reextract_and_retries_on_edit() {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::domain::{FtsConfig, IndexState, ScanRules, WorkspaceLayout, model::ModelInfo};
        use crate::extraction::{WordExtractionPort, WordPrepareOutcome};
        use crate::storage::{IndexStore, types::WorkspaceIndexStorageOptions};

        struct CountingWordPort {
            inner: crate::extraction::WordExtractionService,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl WordExtractionPort for CountingWordPort {
            fn capability_fingerprint(
                &self,
                multimodal_enabled: bool,
                requested_max_media_bytes: Option<usize>,
            ) -> String {
                self.inner
                    .capability_fingerprint(multimodal_enabled, requested_max_media_bytes)
            }

            async fn prepare(
                &self,
                path: &SourcePath,
                bytes: Vec<u8>,
                multimodal_enabled: bool,
                max_raw_file_bytes: Option<u64>,
                max_media_bytes: Option<usize>,
                signal: CancellationToken,
            ) -> Result<WordPrepareOutcome, EngineError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.inner
                    .prepare(
                        path,
                        bytes,
                        multimodal_enabled,
                        max_raw_file_bytes,
                        max_media_bytes,
                        signal,
                    )
                    .await
            }
        }

        struct StubTextModel {
            info: EmbeddingModelInfo,
        }
        #[async_trait]
        impl IndexEmbeddingRuntime for StubTextModel {
            fn info(&self) -> &EmbeddingModelInfo {
                &self.info
            }
            fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
                EmbeddingConcurrencyDefaults {
                    initial: 1,
                    maximum: 1,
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
                Ok(EmbeddingResult {
                    vectors: vec![vec![1.0, 0.0]; contents.len()],
                    truncated: Vec::new(),
                })
            }
        }

        // Construct a genuine MS-OFFCRYPTO encrypted OOXML CFB container (`EncryptionInfo` +
        // `EncryptedPackage` directory streams in sector 0).
        let mut encrypted_cfb = vec![0u8; 1024];
        encrypted_cfb[..8].copy_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]);
        encrypted_cfb[0x1E..0x20].copy_from_slice(&9u16.to_le_bytes()); // 512B sector
        encrypted_cfb[0x30..0x34].copy_from_slice(&0u32.to_le_bytes()); // first dir sector = 0
        let write_dir_entry = |buf: &mut [u8], slot: usize, name: &str| {
            let entry = &mut buf[512 + slot * 128..512 + (slot + 1) * 128];
            let utf16: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            for (i, unit) in utf16.iter().enumerate() {
                entry[i * 2..i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
            }
            let byte_len = u16::try_from(utf16.len() * 2).expect("u16");
            entry[0x40..0x42].copy_from_slice(&byte_len.to_le_bytes());
            entry[0x42] = 2; // Stream object
        };
        write_dir_entry(&mut encrypted_cfb, 0, "EncryptionInfo");
        write_dir_entry(&mut encrypted_cfb, 1, "EncryptedPackage");

        let dir = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canon");
        let doc_path = root.join("secret.docx");
        std::fs::write(&doc_path, &encrypted_cfb).expect("write encrypted docx");

        let layout = WorkspaceLayout::new(&root).expect("layout");
        std::fs::create_dir_all(layout.storage_dir()).expect("storage");
        let schema = EmbeddingModelInfo::new(
            ModelInfo::new("test", "m", [ContentKind::Text], 8).expect("model"),
            2,
            EmbeddingMetric::Cosine,
            Some(512),
            None,
        )
        .expect("schema");
        let fts = FtsConfig::default();
        let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            graph_enabled: false,
            storage_path: layout.index_dir().into(),
            indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
            fts: fts.clone(),
        })
        .expect("store");
        let calls = Arc::new(AtomicUsize::new(0));
        let inner_word = crate::extraction::WordExtractionService::new();
        let expected_fp = inner_word.capability_fingerprint(false, None);
        let extractor = crate::extraction::ExtractionService::with_word(CountingWordPort {
            inner: inner_word,
            calls: Arc::clone(&calls),
        });
        let ws = Workspace::new(
            &root,
            layout.clone(),
            ScanRules::default(),
            crate::workspace::CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            None,
            IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    fts,
                    std::collections::BTreeMap::new(),
                    std::collections::BTreeMap::new(),
                    schema.clone(),
                    false,
                    crate::domain::ImageIndexing::Auto,
                )
                .expect("desc")
                .with_word_derivation_fingerprint(Some(expected_fp.clone())),
            )),
        )
        .expect("ws");
        let scanner = RecordingScanner::new();
        let model = StubTextModel { info: schema };

        // Step 1: First index skips encrypted `.docx` with `SkippedFileReason::Encrypted` & persists fingerprint!
        let res1 = index_workspace_with_snapshot_and_auth(
            &IndexingContext {
                workspace: &ws,
                storage: &store,
                scanner: &scanner,
                extractor: &extractor,
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            },
            None,
            None,
        )
        .await
        .expect("first index");
        assert_eq!(res1.files_failed, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(res1.skipped_counts.get("encrypted").copied(), Some(1));
        assert!(
            res1.skipped
                .iter()
                .any(|s| s.reason == SkippedFileReason::Encrypted),
            "D21: encrypted docx must report SkippedFileReason::Encrypted, got {:?}",
            res1.skipped
        );
        let stored1 = store.list_files().expect("list1");
        assert_eq!(stored1.len(), 1);
        assert!(stored1[0].index_status().is_skipped());
        assert_eq!(
            stored1[0].derivation_fingerprint(),
            Some(expected_fp.as_str()),
            "D21: skipped docx must persist effective derivation_fingerprint"
        );

        // Step 2: Production default status check reports 0 modified / 0 added / 0 pending!
        let status =
            workspace_index_status_from_files(&ws, async { Ok(stored1) }, &scanner, None, true)
                .await
                .expect("status");
        assert_eq!(status.files_added, 0);
        assert_eq!(status.files_modified, 0);
        assert_eq!(status.files_pending, 0);

        // Step 3: Second index with unchanged encrypted file performs ZERO re-extractions!
        let res2 = index_workspace_with_snapshot_and_auth(
            &IndexingContext {
                workspace: &ws,
                storage: &store,
                scanner: &scanner,
                extractor: &extractor,
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            },
            None,
            None,
        )
        .await
        .expect("second index");
        assert_eq!(res2.files_unchanged, 1);
        assert_eq!(res2.files_modified, 0);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "D21: unchanged skipped encrypted docx MUST NOT re-enter extraction"
        );

        // Step 4: Replace encrypted `.docx` with valid decrypted `.docx` -> retries & indexes!
        let mut valid_docx = Vec::new();
        {
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut valid_docx));
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("[Content_Types].xml", opts).expect("ct");
            z.write_all(br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#).expect("w");
            z.start_file("_rels/.rels", opts).expect("rels");
            z.write_all(br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#).expect("w");
            z.start_file("word/document.xml", opts).expect("doc");
            z.write_all(br#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Decrypted contract clause now readable.</w:t></w:r></w:p></w:body></w:document>"#).expect("w");
            z.finish().expect("finish");
        }
        std::fs::write(&doc_path, &valid_docx).expect("write valid docx");
        let res3 = index_workspace_with_snapshot_and_auth(
            &IndexingContext {
                workspace: &ws,
                storage: &store,
                scanner: &scanner,
                extractor: &extractor,
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            },
            None,
            None,
        )
        .await
        .expect("third index");
        assert_eq!(res3.files_modified, 1);
        assert_eq!(res3.files_failed, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let stored3 = store.list_files().expect("list3");
        assert!(stored3[0].index_status().is_indexed());
        assert!(stored3[0].index_status().entity_count() >= 1);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn d19_qwen_cross_file_mixed_text_and_image_batch_preserves_exact_fragment_mapping() {
        use base64::Engine as _;

        use crate::domain::{MediaEntityRef, MediaKind, model::ModelConfig};
        use crate::extraction::ExtractedBlob;
        use crate::models::{
            EmbeddingModel, QwenConfig, QwenEmbeddingModel, QwenHttpClient, QwenHttpRequest,
            QwenHttpResponse,
        };

        // Mock Qwen multimodal HTTP server returning a unique content-derived 2D vector for every
        // text or base64 image item AND reversing the response `embeddings` array order in every
        // HTTP sub-batch to prove end-to-end index mapping across multiple files & sub-batches!
        struct ContentTaggedShuffledHttp {
            batch_sizes: std::sync::Mutex<Vec<usize>>,
        }

        fn expected_vec_for_text(tag: u16) -> Vec<f32> {
            vec![1.0, f32::from(tag)]
        }

        fn expected_vec_for_image(marker: u8) -> Vec<f32> {
            vec![2.0, f32::from(marker)]
        }

        #[async_trait]
        impl QwenHttpClient for ContentTaggedShuffledHttp {
            async fn post(&self, request: QwenHttpRequest) -> Result<QwenHttpResponse, ModelError> {
                assert_eq!(request.body["parameters"]["enable_fusion"], false);
                let contents = request.body["input"]["contents"]
                    .as_array()
                    .expect("contents array");
                self.batch_sizes.lock().expect("lock").push(contents.len());
                let mut entries: Vec<serde_json::Value> = contents
                    .iter()
                    .enumerate()
                    .map(|(idx, item)| {
                        let vec = if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                            let tag: u16 = text
                                .strip_prefix("TAG:")
                                .expect("TAG prefix")
                                .parse()
                                .expect("u16 tag");
                            expected_vec_for_text(tag)
                        } else if let Some(uri) = item.get("image").and_then(|v| v.as_str()) {
                            let b64 = uri
                                .strip_prefix("data:image/png;base64,")
                                .expect("png data uri");
                            let bytes = base64::engine::general_purpose::STANDARD
                                .decode(b64)
                                .expect("base64");
                            expected_vec_for_image(bytes[0])
                        } else {
                            panic!("unexpected multimodal content: {item:?}");
                        };
                        serde_json::json!({
                            "index": idx,
                            "embedding": vec,
                        })
                    })
                    .collect();
                // Reverse response order in every HTTP sub-batch to verify index reconstruction!
                entries.reverse();
                Ok(QwenHttpResponse {
                    status: 200,
                    retry_after: None,
                    body: serde_json::to_vec(&serde_json::json!({
                        "output": { "embeddings": entries }
                    }))
                    .expect("json"),
                })
            }
        }

        struct QwenIndexAdapter(QwenEmbeddingModel);

        #[async_trait]
        impl IndexEmbeddingRuntime for QwenIndexAdapter {
            fn info(&self) -> &EmbeddingModelInfo {
                self.0.info()
            }
            fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
                self.0.concurrency_defaults()
            }
            async fn prepare(
                &self,
                options: EmbeddingPrepareOptions,
                _progress: Option<IndexProgressReporter>,
            ) -> Result<(), ModelError> {
                self.0.prepare(options).await
            }
            async fn embed(
                &self,
                contents: &[Vec<Content>],
                options: EmbeddingOptions,
                _progress: Option<IndexProgressReporter>,
            ) -> Result<EmbeddingResult, ModelError> {
                self.0.embed(contents, options).await
            }
        }

        let http = Arc::new(ContentTaggedShuffledHttp {
            batch_sizes: std::sync::Mutex::new(Vec::new()),
        });
        let qwen_cfg = QwenConfig {
            kind: "multimodal",
            reference: "qwen/qwen3-vl-embedding",
            provider: "qwen",
            model: "qwen3-vl-embedding",
            dimension: 2,
            metric: EmbeddingMetric::Cosine,
            default_endpoint: "https://example.invalid/multimodal",
            max_batch_size: 20,
            max_input_tokens: 4096,
            max_image_bytes: Some(1024 * 1024),
        };
        let qwen_http: Arc<dyn QwenHttpClient> = Arc::clone(&http) as Arc<dyn QwenHttpClient>;
        let qwen = QwenEmbeddingModel::with_http(
            qwen_cfg,
            ModelConfig {
                api_key: Some("test-key".to_owned()),
                ..ModelConfig::default()
            },
            qwen_http,
        )
        .expect("qwen model");
        let runtime = QwenIndexAdapter(qwen);
        let scheduler = EmbeddingScheduler::new(
            resolve_embedding_policy(Some(2), runtime.concurrency_defaults()).expect("policy"),
        );

        // Build 3 distinct Word files totaling 17 mixed fragments (3 prose texts + 14 media/formula
        // images > MAX_MULTIMODAL_IMAGES = 10), forcing multi-sub-batch HTTP execution across files!
        let make_file = |file_num: u32,
                         name: &str,
                         specs: &[Result<u16, (u8, MediaKind)>]|
         -> (PreparedFile, Vec<Vec<f32>>) {
            let file_id = FileId::new(file_num);
            let record = FileRecord::new(
                file_id,
                SourcePath::new(name).expect("path"),
                FileSnapshot {
                    size_bytes: 128,
                    modified_epoch_ms: Some(1),
                    content_hash: Some(sha256_hex(name.as_bytes())),
                },
                FileIndexStatus::NotIndexed,
            )
            .expect("rec");
            let mut entities = Vec::new();
            let mut fragments = Vec::new();
            let mut blobs = Vec::new();
            let mut expected = Vec::new();
            for (i, spec) in specs.iter().enumerate() {
                let eid = EntityId::from_string(format!("{name}:ent:{i}"));
                let fid = FragmentId::new(&eid, 0);
                let efrag = EntityFragment::simple(fid.clone(), Range::Full);
                match *spec {
                    Ok(tag) => {
                        let text = format!("TAG:{tag}");
                        let content = Content::Text(text.clone());
                        entities.push(
                            Entity::new(
                                eid.clone(),
                                file_id,
                                Range::Full,
                                content.clone(),
                                None,
                                vec![efrag],
                            )
                            .expect("text entity"),
                        );
                        fragments.push(PreparedFragment {
                            model: qwen_cfg.reference.to_owned(),
                            entity_id: eid,
                            fragment_id: fid,
                            fts_text: text,
                            embedding_content: vec![content],
                        });
                        expected.push(expected_vec_for_text(tag));
                    }
                    Err((marker, kind)) => {
                        let bytes = vec![marker; 32];
                        let sha = sha256_hex(&bytes);
                        blobs.push(ExtractedBlob {
                            sha256: sha.clone(),
                            bytes,
                        });
                        let mref = MediaEntityRef {
                            occurrence_id: format!("{name}:occ:{i}"),
                            kind,
                            blob_sha256: sha,
                            mime: "image/png".to_owned(),
                            width: 16,
                            height: 16,
                            byte_size: 32,
                            proxy_text: None,
                        };
                        let content = Content::MediaRef(mref);
                        entities.push(
                            Entity::new(
                                eid.clone(),
                                file_id,
                                Range::Full,
                                content.clone(),
                                None,
                                vec![efrag],
                            )
                            .expect("media entity"),
                        );
                        fragments.push(PreparedFragment {
                            model: qwen_cfg.reference.to_owned(),
                            entity_id: eid,
                            fragment_id: fid,
                            fts_text: String::new(),
                            embedding_content: vec![content],
                        });
                        expected.push(expected_vec_for_image(marker));
                    }
                }
            }
            (
                PreparedFile {
                    file: record,
                    entities,
                    fragments,
                    graph: FileGraphResult::default(),
                    media_blobs: blobs,
                },
                expected,
            )
        };

        let (file_a, exp_a) = make_file(
            1,
            "alpha.docx",
            &[
                Ok(101),
                Err((11, MediaKind::Image)),
                Err((12, MediaKind::Image)),
                Err((13, MediaKind::Formula)),
                Err((14, MediaKind::Image)),
                Err((15, MediaKind::Image)),
                Err((16, MediaKind::Formula)),
            ],
        );
        let (file_b, exp_b) = make_file(
            2,
            "beta.docx",
            &[
                Err((21, MediaKind::Image)),
                Ok(202),
                Err((22, MediaKind::Image)),
                Err((23, MediaKind::Formula)),
                Err((24, MediaKind::Image)),
                Err((25, MediaKind::Image)),
            ],
        );
        let (file_c, exp_c) = make_file(
            3,
            "gamma.docx",
            &[
                Err((31, MediaKind::Formula)),
                Err((32, MediaKind::Formula)),
                Err((33, MediaKind::Image)),
                Ok(303),
            ],
        );

        let batch = embed_prepared_files(
            vec![file_a, file_b, file_c],
            &runtime,
            Arc::new(scheduler),
            None,
            None,
        )
        .await
        .expect("cross-file Qwen mixed batch must succeed");

        assert_eq!(batch.outcomes.len(), 3);
        let sent_batches = http.batch_sizes.lock().expect("lock").clone();
        assert!(
            sent_batches.len() >= 2,
            "§4.1: 14 images across 3 files must split across >=2 Qwen HTTP sub-batches, got {sent_batches:?}"
        );
        assert_eq!(sent_batches.iter().sum::<usize>(), 17);

        let expected_per_file = [
            ("alpha.docx", exp_a),
            ("beta.docx", exp_b),
            ("gamma.docx", exp_c),
        ];
        for (outcome, (expected_name, expected_vecs)) in
            batch.outcomes.into_iter().zip(expected_per_file)
        {
            let EmbeddedFileOutcome::Success { file, vectors, .. } = outcome else {
                panic!("expected Success for {expected_name}");
            };
            assert_eq!(file.file.relative_path().as_os_str(), expected_name);
            assert_eq!(
                vectors, expected_vecs,
                "§4.1: cross-file Qwen mixed batch vector misalignment for {expected_name}"
            );
        }
    }
}
