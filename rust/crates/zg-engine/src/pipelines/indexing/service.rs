use std::{
    collections::{BTreeMap, BTreeSet},
    env, fmt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;
use zg_host_native::{NativeScanner, WorkspaceScannerPort};

use crate::{
    EngineError,
    api::{
        index::{
            IndexOptions, IndexResult,
            embedding::EmbeddingScene,
            options::{EmbeddingModelSpec, ScanRulesUpdate},
            progress::{
                DETAIL_SAVING_INDEX, IndexProgress, IndexProgressPhase, IndexProgressReporter,
            },
        },
        info::{
            DropResult, InfoOptions, InfoResult,
            result::{
                IndexCompatibility, IndexStats, InfoSource, WorkspaceIndexInfo,
                WorkspaceIndexPolicy,
            },
        },
    },
    domain::{
        CollectionKind, ContentKind, EmbeddingModelInfo, FileRecord, FtsConfigUpdate,
        ImageIndexing, IndexDescriptor, IndexState, Workspace, WorkspaceLayout,
        model::{Device, EncryptedApiKey, HttpAuth, HttpEmbeddingConfig, ModelConfig},
    },
    models::{
        ModelError, ModelRuntimeLease, ModelRuntimeManager, ModelRuntimeRequest,
        resolve_index_concurrency,
    },
    storage::{IndexStore, types::WorkspaceIndexStorageOptions},
    utils::{directory_exists, file_exists, resolve_directory},
    workspace::{
        CURRENT_INDEX_VERSION,
        credentials::{decrypt_api_key, delete_credentials_key, encrypt_api_key},
        find_nearest_workspace,
        index::{
            cleanup_committed_build, commit_build, discard_build, drop_index_storage,
            prepare_build, recover_build, recover_build_for_rebuild,
        },
        lock::{LockGuard, LockMode, LockWait},
        manifest::{
            ManifestState, delete_workspace_manifest, inspect_workspace_manifest,
            read_workspace_manifest, write_workspace_manifest,
        },
    },
};

use super::{
    embedding_policy,
    input_budget::embedding_input_budget,
    pipeline::{
        IndexEmbeddingRuntime, IndexingContext, TimedScan, get_workspace_index_status,
        index_workspace_with_snapshot_and_files_digest, workspace_index_status_from_files,
    },
};

#[derive(Clone)]
pub(crate) struct WorkspaceIndexService {
    pub(crate) writers: crate::pipelines::indexed_search::writer::WriterContexts,
    scanner: Arc<dyn WorkspaceScannerPort>,
    #[cfg(test)]
    fail_index_completion: bool,
    #[cfg(test)]
    fragment_count_reads: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    fail_fragment_count: bool,
    #[cfg(test)]
    resolution_sweeps: Arc<std::sync::atomic::AtomicUsize>,
}

impl WorkspaceIndexService {
    pub(crate) fn new() -> Self {
        Self {
            writers: crate::pipelines::indexed_search::writer::WriterContexts::default(),
            scanner: Arc::new(NativeScanner::default()),
            #[cfg(test)]
            fail_index_completion: false,
            #[cfg(test)]
            fragment_count_reads: Arc::default(),
            #[cfg(test)]
            fail_fragment_count: false,
            #[cfg(test)]
            resolution_sweeps: Arc::default(),
        }
    }

    /// Runs the indexing pipeline in one linear sequence: recovery, model
    /// resolution, build, and publication are order-dependent, so the steps
    /// stay visible here instead of behind helpers.
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn index(
        &self,
        models: &ModelRuntimeManager,
        mut options: IndexOptions,
    ) -> Result<IndexResult, EngineError> {
        normalize_model_paths(&mut options)?;
        options = crate::workspace::location::prepare_index_request(options).await?;
        let requested_root = resolve_directory(options.root.as_deref())?;
        let layout = WorkspaceLayout::at(
            options
                .expected_index_dir
                .clone()
                .expect("prepared index location"),
        )?;
        options.root = Some(requested_root.clone());
        if options.require_existing_index && !layout.has_manifest()? {
            return Err(missing_refresh_index(&requested_root));
        }
        if options.index_dir.is_some() || layout.storage_dir() == requested_root.join(".zvec-grep")
        {
            std::fs::create_dir_all(layout.storage_dir())
                .map_err(|error| EngineError::from_io("create index directory", &error))?;
        }
        let home_lock = Arc::new(
            LockWait::new(options.signal.as_ref(), options.lock_timeout_ms)?
                .acquire(
                    &requested_root,
                    &layout,
                    LockMode::Exclusive,
                    if options.rebuild {
                        "index.rebuild"
                    } else {
                        "index"
                    },
                )
                .await?,
        );
        // Revalidate after waiting for another process using this same storage directory.
        crate::workspace::location::prepare_index(&mut options)?;
        // Check the on-disk version before any recovery or storage mutation.
        let manifest = inspect_workspace_manifest(&requested_root, &layout)?;
        let existing = index_workspace_from_manifest(&requested_root, manifest, &options)?;
        let previous_fts = existing
            .as_ref()
            .and_then(|workspace| workspace.index().descriptor())
            .map(IndexDescriptor::fts);
        let has_previous_fts = previous_fts.is_some();
        let base_fts = match previous_fts {
            Some(config) => config,
            None => crate::config::fts_defaults()?,
        };
        let mut fts = match &options.fts {
            Some(update) => update.apply(&base_fts)?,
            None => base_fts.clone(),
        };
        let rebuilding =
            options.rebuild || !existing.as_ref().is_some_and(Workspace::index_enabled);
        // A refresh inherits the saved filters unless a list or language preset was supplied.
        let resolve_filters = rebuilding
            || options
                .fts
                .as_ref()
                .is_some_and(FtsConfigUpdate::specifies_filters);
        let auto_code =
            resolve_filters && options.auto_code_filter != Some(false) && !fts.has_code_filter();
        // Validate selection before recovery, storage, or model mutations.
        options.scan.normalize_ignore_paths(&requested_root)?;
        let scan = resolve_scan(existing.as_ref().map(Workspace::scan), &options)?;
        crate::file_selection::ScanPolicy::new(&requested_root, &scan)?;
        let (selection, mut snapshot) = embedding_policy::select_for_index(
            self.scanner.as_ref(),
            &requested_root,
            &scan,
            existing.as_ref(),
            &options,
        )
        .await?;
        let collections = resolve_collections(existing.as_ref(), &options, Some(&selection.model))?;
        let mut code_warning = None;
        if auto_code {
            // Interactive setup can choose a different model without changing
            // the workspace that was analyzed for the recommendation.
            let analysis = selection.analysis.as_ref().or_else(|| {
                options
                    .embedding_default
                    .as_ref()
                    .filter(|_| existing.is_none())
                    .and_then(|choice| choice.analysis.as_ref())
            });
            let scene = if let Some(analysis) = analysis {
                analysis.scene
            } else {
                // An explicit or saved model needs no recommendation. Reuse
                // this discovery for indexing without changing model progress.
                let (analysis, files) = embedding_policy::analyze(
                    self.scanner.as_ref(),
                    &requested_root,
                    &scan,
                    collections.image.is_some(),
                    options.signal.clone(),
                )
                .await?;
                snapshot = Some(files);
                analysis.scene
            };
            if scene == EmbeddingScene::Code {
                fts.prepend_code_filter();
                code_warning = rebuilding.then(|| format!(
                    "Code-dominant workspace detected. Automatically added 'code' to workspace FTS filters [{}]. Use --no-auto-code-filter to disable automatic insertion.",
                    fts.filters.join(", ")
                ));
            }
        }
        if !options.rebuild && has_previous_fts && options.fts.is_some() {
            base_fts.ensure_index_compatible(&fts).map_err(|error| {
                error.with_help("Repeat the FTS options with `zg --index --rebuild` to change the workspace analysis.")
            })?;
        }
        if rebuilding || options.fts.is_some() {
            crate::storage::validate_fts(&fts)?;
        }
        if options.rebuild {
            recover_build_for_rebuild(&layout)?;
        } else {
            recover_build(&layout)?;
            if existing.is_none() {
                // Rollback can restore an older index directory without a manifest.
                // Confirm this is still a first build before replacing any storage.
                read_workspace_manifest(&requested_root, &layout)?;
            }
        }
        // One workspace setting drives extraction, assembly, and storage. A
        // flipped switch is a configuration change like a different embedding
        // model: it is applied only by an explicit rebuild, and a plain refresh
        // is rejected by the descriptor compatibility check below.
        let graph = resolve_graph_indexing(existing.as_ref(), &options);
        if options.reset_paths || options.scan != ScanRulesUpdate::default() {
            // A changed selection can admit files outside a watcher's narrow change scope.
            options.changes.clear();
        }
        if (options.embedding.is_none() || code_warning.is_some())
            && let Some(reporter) = options.on_progress.take()
        {
            let explanation = (options.embedding.is_none() && collections.text_override.is_none())
                .then(|| selection.clone());
            let warning = code_warning.as_deref().map(Arc::<str>::from);
            // Daemon clients consume coalesced snapshots. Keep setup decisions on
            // every event, including completion, rather than a lossy one-off event.
            let reporter = IndexProgressReporter::new(move |mut progress| {
                if let Some(explanation) = &explanation {
                    progress.embedding.get_or_insert_default().selection =
                        Some(explanation.clone());
                }
                progress.setup_warning.clone_from(&warning);
                reporter.report(progress);
            });
            reporter.report(IndexProgress::scanning());
            options.on_progress = Some(reporter);
        }
        if options.embedding.is_none() {
            // Freeze this operation's choice before acquiring models. Auto device
            // and absent runtime overrides preserve the saved workspace settings.
            options.embedding = Some(EmbeddingModelSpec {
                reference: selection.model,
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Auto,
            });
        }
        // Keep llama.cpp context parallelism out of the other backend's batch
        // settings. A local model resolves its own context limit at acquisition.
        let text = collections.text.as_deref().expect("selected model");
        let batch_model = collections
            .image
            .as_deref()
            .filter(|reference| {
                !matches!(
                    crate::models::get_embedding_model_catalog_entry(reference),
                    Some(crate::models::EmbeddingCatalogEntry::LlamaCpp(_))
                )
            })
            .unwrap_or(text);
        options.embedding_concurrency =
            resolve_index_concurrency(batch_model, options.embedding_concurrency)
                .map_err(ModelError::into_engine_error)?;
        // Extraction models are local even when embeddings use an HTTP backend.
        let extraction_cache =
            index_model_cache(&crate::config::read()?, existing.as_ref(), &options);
        let acquired = acquire_index_models(
            models,
            existing.as_ref(),
            &options,
            &collections,
            fts,
            graph,
        )?;
        let descriptor = &acquired.descriptor;
        if !rebuilding
            && let Some(previous) = existing
                .as_ref()
                .and_then(|workspace| workspace.index().descriptor())
        {
            previous
                .ensure_index_compatible(descriptor)
                .map_err(|error| {
                    error.with_help(if descriptor.graph() {
                        "Rebuild the index with `zg --index --rebuild --graph`."
                    } else {
                        "Rebuild the index with `zg --index --rebuild`."
                    })
                })?;
        }
        let extractor = crate::extraction::ExtractionService::new(models.clone(), extraction_cache);
        let word_image_model = descriptor.word_image_model();
        let word_derivation_fp = extractor.word_capability_fingerprint(
            word_image_model.is_some(),
            word_image_model.and_then(crate::domain::EmbeddingModelInfo::max_image_bytes),
        );
        let descriptor = descriptor
            .clone()
            .with_word_derivation_fingerprint(Some(word_derivation_fp));
        let mut workspace = index_workspace_state(
            &requested_root,
            &layout,
            existing.as_ref(),
            &options,
            &descriptor,
            scan,
            rebuilding,
        )?;
        if rebuilding {
            options.changes.clear();
            if let Err(error) = prepare_build(&workspace) {
                if existing.is_none() && !layout.has_manifest().unwrap_or(true) {
                    let _ = delete_credentials_key(&layout);
                }
                return Err(error);
            }
        }
        let result = self
            .run_index(
                &workspace,
                rebuilding,
                acquired,
                extractor,
                &options,
                Arc::clone(&home_lock),
                // A full discovery snapshot includes diagnostics outside a scoped refresh.
                snapshot.filter(|_| options.changes.is_empty()),
            )
            .await;
        if result.is_err() && rebuilding {
            let _ = discard_build(&workspace);
        }
        let (mut indexed, completed) = result?;
        indexed.warnings.extend(code_warning);
        let now = epoch_millis();
        let existing_default = existing.as_ref().is_some_and(Workspace::index_enabled)
            && layout.storage_dir() == requested_root.join(".zvec-grep");
        let wait = LockWait::new(options.signal.as_ref(), options.lock_timeout_ms)?;
        let publication = crate::workspace::location::publish(
            &requested_root,
            &layout,
            &options,
            existing_default,
            &wait,
            || {
                if rebuilding {
                    commit_build(workspace.clone(), now)
                } else {
                    workspace.record_update(now);
                    write_workspace_manifest(workspace.layout().manifest_path(), &workspace)
                }
            },
        )
        .await;
        if publication.is_err() && rebuilding {
            // A losing registration owns only its unpublished generation, never another index.
            let _ = discard_build(&workspace);
        }
        publication?;
        if rebuilding {
            cleanup_committed_build(&layout);
        }
        // Before registration, status and revoke cannot find an external grant.
        if options.save_workspace_grant
            && let Some(target) = options
                .authorized_remote
                .iter()
                .find(|target| target.root == requested_root && target.index_dir.is_some())
            && let Err(error) = crate::authorization::grant_index(target)
        {
            indexed.warnings.push(format!(
                "Index published, but workspace authorization was not saved: {error}"
            ));
        }
        if let (Some(reporter), Some(progress)) = (&options.on_progress, completed) {
            reporter.report(progress);
        }
        Ok(indexed)
    }

    /// Opens the pass storage, runs the pipeline, sweeps cross-file references,
    /// and publishes. The steps are order-dependent — storage closes before the
    /// manifest selects the new generation — so they stay visible in one place.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    async fn run_index(
        &self,
        workspace: &Workspace,
        rebuilding: bool,
        models: IndexModels,
        extractor: crate::extraction::ExtractionService,
        options: &IndexOptions,
        home_lock: Arc<LockGuard>,
        snapshot: Option<TimedScan>,
    ) -> Result<(IndexResult, Option<IndexProgress>), EngineError> {
        let storage_path = if rebuilding {
            workspace.layout().staged_index_dir()
        } else {
            workspace.layout().index_dir()
        };
        let descriptor = workspace.index().descriptor().expect("indexed workspace");
        let storage = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            graph_enabled: descriptor.graph(),
            storage_path: storage_path.to_path_buf(),
            indexes: descriptor.content_indexes(),
            fts: descriptor.fts(),
        })
        .map_err(|mut error| {
            if let Some(help) = error.help() {
                let help = format!(
                    "{help} Run this command in workspace '{}'.",
                    workspace.source_root().display()
                );
                error = error.with_help(help);
            }
            error.with_workspace_root(workspace.source_root())
        })?;
        let writer = self.writers.register(
            crate::pipelines::indexed_search::writer::WriterSession::new(
                storage,
                models.runtimes,
                workspace.clone(),
                home_lock,
            ),
            !rebuilding,
        );
        let embedding_models = writer
            .session
            .models
            .iter()
            .map(|model| model as &dyn IndexEmbeddingRuntime)
            .collect::<Vec<_>>();
        let completion = Arc::new(Mutex::new(None));
        let pipeline_progress = options.on_progress.as_ref().map(|reporter| {
            let reporter = reporter.clone();
            let completion = Arc::clone(&completion);
            crate::api::index::progress::IndexProgressReporter::new(move |progress| {
                if progress.phase == IndexProgressPhase::Done {
                    *completion
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(progress);
                } else {
                    reporter.report(progress);
                }
            })
        });
        let remote_media_auth = resolve_remote_media_auth_gate(workspace, options)?;
        // Keep the indexing future out of the stack frame of queries that refresh.
        let result = Box::pin(index_workspace_with_snapshot_and_files_digest(
            &IndexingContext {
                workspace,
                storage: &writer.session.storage,
                scanner: self.scanner.as_ref(),
                extractor: &extractor,
                embedding_models: &embedding_models,
                embedding_concurrency: options.embedding_concurrency,
                on_progress: pipeline_progress,
                signal: options.signal.clone(),
                changes: &options.changes,
            },
            snapshot,
            remote_media_auth.as_ref(),
            models.deferred,
        ))
        .await;
        // Cross-file resolution runs once per pass, after every file snapshot is
        // durable. A failed sweep degrades to "still pending": unresolved
        // references stay queued for the next pass instead of failing an index
        // whose zvec side has already been published. The sweep honors the
        // pass's signal, so a cancelled pass stops resolving, keeps the
        // remaining references queued, and releases this writer below.
        let result = result.and_then(|(indexed, unchanged_files_digest)| {
            if !writer.session.storage.graph_enabled() {
                return Ok(indexed);
            }
            let mut needs_sweep = rebuilding
                || indexed.files_added > 0
                || indexed.files_modified > 0
                || indexed.files_pending > 0
                || indexed.files_deleted > 0;
            // An incremental pass patches the previous graph: rows it resolved
            // in an earlier pass are invisible to the sweep, so a changed name
            // candidate set or import path would never reach them. Requeue
            // them first. A rebuild writes a fresh staging graph and has none,
            // so clear the stale evidence accumulated during the build instead;
            // fail the rebuild if clearing fails so stale evidence is never
            // published into the active generation.
            if rebuilding {
                writer.session.storage.clear_stale_resolutions()?;
            } else {
                match writer.session.storage.requeue_stale_resolutions() {
                    Ok(0) => {}
                    Ok(requeued) => {
                        needs_sweep = true;
                        tracing::debug!(requeued, "requeued stale references");
                    }
                    Err(error) => {
                        needs_sweep = true;
                        tracing::warn!(%error, "reference requeue failed; resolutions stay stale");
                    }
                }
            }
            if !needs_sweep {
                needs_sweep = match super::graph_resolver::needs_resolution_sweep_with_files_digest(
                    &writer.session.storage,
                    Some(workspace.source_root()),
                    unchanged_files_digest.as_deref(),
                    options.signal.as_ref(),
                ) {
                    Ok(needed) => needed,
                    Err(error) if error.code() == EngineError::CANCELLED => {
                        tracing::debug!(%error, "graph sweep check stopped for cancellation");
                        return Ok(indexed);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "graph sweep check failed; running full sweep");
                        true
                    }
                };
            }
            if !needs_sweep {
                tracing::debug!(
                    "skipping graph resolution sweep; no workspace or resolver changes"
                );
                return Ok(indexed);
            }
            #[cfg(test)]
            self.resolution_sweeps
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            match super::graph_resolver::resolve_pending(
                &writer.session.storage,
                Some(workspace.source_root()),
                options.signal.as_ref(),
            ) {
                Ok(sweep) => tracing::debug!(sweep = ?sweep, "graph resolution sweep"),
                Err(error) if error.code() == EngineError::CANCELLED => {
                    // The cancellation itself is reported after storage closes;
                    // degrading here would double-report a failed sweep.
                    tracing::debug!(%error, "graph resolution sweep stopped for cancellation");
                }
                Err(error) => {
                    tracing::warn!(%error, "graph resolution sweep failed; references stay pending");
                }
            }
            Ok(indexed)
        });
        #[cfg(test)]
        let result = result.and_then(|indexed| {
            // Exercise service cleanup when the indexing pipeline fails to finalize storage.
            if self.fail_index_completion {
                Err(EngineError::storage_failure(
                    "injected finalization failure",
                ))
            } else {
                Ok(indexed)
            }
        });
        let completed = completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if result.is_ok()
            && let (Some(reporter), Some(progress)) = (&options.on_progress, &completed)
        {
            // Optimization has finished, but closing storage and publishing the
            // manifest still take time. Keep that work visible without reporting
            // Done before the active generation is durable.
            reporter.report(IndexProgress {
                phase: IndexProgressPhase::Finalizing,
                detail: Some(DETAIL_SAVING_INDEX.to_owned()),
                ..progress.clone()
            });
        }
        // Flush writes and close storage before the active manifest can select
        // the completed generation.
        writer.retire().await;
        let close_result = writer.session.storage.close();
        let indexed = result?;
        close_result?;
        if options
            .signal
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Err(EngineError::cancelled(
                "indexing was cancelled before publication",
            ));
        }
        Ok((indexed, completed))
    }

    pub(in crate::pipelines) async fn workspace_needs_refresh(
        &self,
        source_root: &Path,
        layout: &WorkspaceLayout,
        wait: &LockWait<'_>,
        signal: Option<CancellationToken>,
    ) -> Result<bool, EngineError> {
        let _lock = wait
            .acquire(source_root, layout, LockMode::Shared, "context.refresh")
            .await?;
        let Some(workspace) = read_workspace_manifest(source_root, layout)? else {
            return Ok(false);
        };
        if !workspace.index_enabled() {
            return Ok(false);
        }
        let storage = IndexStore::open(WorkspaceIndexStorageOptions::ReadOnly {
            graph_enabled: workspace
                .index()
                .descriptor()
                .is_some_and(IndexDescriptor::graph),
            storage_path: workspace.layout().index_dir().to_path_buf(),
        })?;
        let status =
            get_workspace_index_status(&workspace, &storage, self.scanner.as_ref(), signal, false)
                .await;
        let close = storage.close();
        let status = status?;
        close?;
        Ok(status.files_added > 0
            || status.files_modified > 0
            || status.files_deleted > 0
            || status.files_pending > 0
            || status.files_failed > 0)
    }

    pub(in crate::pipelines) async fn detailed_status(
        &self,
        workspace: &Workspace,
        stored_files: impl Future<Output = Result<Vec<FileRecord>, EngineError>>,
        signal: Option<CancellationToken>,
    ) -> Result<IndexStats, EngineError> {
        let started = std::time::Instant::now();
        tracing::debug!("starting workspace index status scan");
        let stats = workspace_index_status_from_files(
            workspace,
            stored_files,
            self.scanner.as_ref(),
            signal,
            true,
        )
        .await?;
        tracing::debug!(
            elapsed_us = started.elapsed().as_micros(),
            "checked workspace index status"
        );
        Ok(stats)
    }

    pub(crate) async fn info(&self, options: InfoOptions) -> Result<InfoResult, EngineError> {
        let requested_root = resolve_directory(options.root.as_deref())?;
        let Some((source_root, layout)) = find_nearest_workspace(&requested_root)? else {
            return Ok(unindexed_info(
                &requested_root,
                &crate::workspace::location::unindexed_layout(&requested_root)?,
                WorkspaceIndexPolicy::Uninitialized,
            ));
        };
        let _lock = LockWait::new(None, None)?
            .acquire(&source_root, &layout, LockMode::Shared, "info")
            .await?;
        let workspace = match inspect_workspace_manifest(&source_root, &layout)? {
            ManifestState::Current(workspace) => workspace,
            ManifestState::Missing => {
                return Ok(unindexed_info(
                    &source_root,
                    &layout,
                    WorkspaceIndexPolicy::Uninitialized,
                ));
            }
            ManifestState::RebuildRequired {
                actual_version,
                reason,
                ..
            } => {
                let mut info = unindexed_info(&source_root, &layout, WorkspaceIndexPolicy::Enabled);
                info.compatibility = IndexCompatibility::RebuildRequired {
                    actual_version,
                    expected_version: CURRENT_INDEX_VERSION,
                    reason,
                };
                info.suggestion = Some("rebuild the index with `zg --index --rebuild`".to_owned());
                return Ok(info);
            }
        };
        let metadata_indexed = workspace.index_enabled();
        let storage_exists = directory_exists(workspace.layout().index_dir())?;
        let indexed = metadata_indexed && storage_exists;
        let status = if options.include_status && indexed {
            let storage = IndexStore::open(WorkspaceIndexStorageOptions::ReadOnly {
                graph_enabled: workspace
                    .index()
                    .descriptor()
                    .is_some_and(IndexDescriptor::graph),
                storage_path: workspace.layout().index_dir().to_path_buf(),
            })?;
            let status = self
                .detailed_status(&workspace, async { storage.list_files() }, None)
                .await
                .and_then(|mut status| {
                    if options.include_counts {
                        #[cfg(test)]
                        {
                            self.fragment_count_reads
                                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                            if self.fail_fragment_count {
                                return Err(EngineError::storage_failure(
                                    "injected fragment count failure",
                                ));
                            }
                        }
                        status.fragments_indexed = Some(storage.count_fragments()?);
                    }
                    Ok(status)
                });
            let close = storage.close();
            let status = status?;
            close?;
            Some(status)
        } else {
            None
        };

        Ok(InfoResult {
            compatibility: if metadata_indexed {
                IndexCompatibility::Compatible {
                    version: CURRENT_INDEX_VERSION,
                }
            } else {
                IndexCompatibility::Unbuilt
            },
            root: source_root,
            indexed,
            index_policy: workspace.index().into(),
            home: layout.storage_dir().to_path_buf(),
            index_path: workspace.layout().index_dir().to_path_buf(),
            source: if indexed {
                InfoSource::Index
            } else {
                InfoSource::Unindexed
            },
            workspace_index: Some(workspace_index_info(&workspace, &options, indexed)),
            status,
            suggestion: workspace_suggestion(&workspace, indexed),
        })
    }

    pub(crate) async fn drop_index(
        &self,
        options: &InfoOptions,
    ) -> Result<DropResult, EngineError> {
        let root = crate::workspace::location::resolve_drop_root(options.root.as_deref())?;
        let missing_source = !directory_exists(&root)?;
        let (layout, registered) = crate::workspace::location::drop_layout(&root)?;
        if !layout.has_index_data()? && !file_exists(layout.credentials_key_path())? && !registered
        {
            return Ok(false.into());
        }
        let wait = LockWait::new(None, None)?;
        loop {
            if directory_exists(layout.storage_dir())? {
                let _lock = wait.acquire_write(&layout, "index.drop").await?;
                crate::workspace::location::verify_drop_target(&root, &layout)?;
                // Hold authorization.lock across destructive cleanup and unregistration so
                // concurrent `zg --auth grant` cannot write grants back into dropped external
                // storage, and invalid grant entries fail before deleting index data.
                let auth_lock = if registered {
                    Some(crate::authorization::lock_for_drop(&layout)?)
                } else {
                    None
                };
                // Delete index data only while holding the storage-local write lock,
                // so the global config lock only covers updating workspaceStorage.
                let has_data = layout.has_index_data()?;
                if has_data {
                    drop_index_storage(&layout)?;
                    delete_workspace_manifest(&layout)?;
                }
                let removed_key = delete_credentials_key(&layout)?;
                if registered {
                    crate::authorization::remove_locked_grants(&layout)?;
                }
                let removed_data = has_data || removed_key;
                let removed_mapping = if registered {
                    crate::workspace::location::unregister_storage(&root, &layout, &wait).await?
                } else {
                    false
                };
                drop(auth_lock);
                return Ok(DropResult {
                    removed: removed_data || removed_mapping,
                    removed_data,
                    removed_mapping,
                    missing_source,
                    root: Some(root),
                    storage_dir: removed_mapping.then(|| layout.storage_dir().to_path_buf()),
                });
            }
            if !registered {
                return Ok(false.into());
            }
            // A missing external directory has no storage to lock or recreate.
            // Never delete data without holding the storage-local write lock; if the
            // directory reappears while still owned by `root`, retry the same target
            // through the locked path without following any subsequent relocation.
            match crate::workspace::location::unregister_missing_storage(&root, &layout, &wait)
                .await?
            {
                crate::workspace::location::MissingStorageUnregister::Removed => {
                    return Ok(DropResult {
                        removed: true,
                        removed_data: false,
                        removed_mapping: true,
                        missing_source,
                        root: Some(root),
                        storage_dir: Some(layout.storage_dir().to_path_buf()),
                    });
                }
                crate::workspace::location::MissingStorageUnregister::StorageReappeared => {
                    wait.wait_for_retry(layout.storage_dir(), "index.drop")
                        .await?;
                }
            }
        }
    }
}

/// Validate explicit storage requests before registration; execution validates again under its lock.
pub(crate) fn validate_location_options(options: &mut IndexOptions) -> Result<(), EngineError> {
    normalize_model_paths(options)?;
    let root = resolve_directory(options.root.as_deref())?;
    let layout = crate::workspace::location::candidate(&root, options.index_dir.as_deref())?;
    let manifest = inspect_workspace_manifest(&root, &layout)?;
    let existing = index_workspace_from_manifest(&root, manifest, options)?;
    validate_index_rules(&root, existing.as_ref(), options)?;
    Ok(())
}

fn validate_index_rules(
    root: &Path,
    existing: Option<&Workspace>,
    options: &mut IndexOptions,
) -> Result<(crate::domain::FtsConfig, crate::domain::ScanRules), EngineError> {
    let previous_fts = existing
        .and_then(|workspace| workspace.index().descriptor())
        .map(IndexDescriptor::fts);
    let has_previous_fts = previous_fts.is_some();
    let base_fts = match previous_fts {
        Some(config) => config,
        None => crate::config::fts_defaults()?,
    };
    let fts = match &options.fts {
        Some(update) => update.apply(&base_fts)?,
        None => base_fts.clone(),
    };
    if options.rebuild || !has_previous_fts || options.fts.is_some() {
        crate::storage::validate_fts(&fts)?;
    }
    // Effective filter compatibility is checked after automatic code analysis at writer admission.
    // Validate selection before recovery, storage, or model mutations.
    options.scan.normalize_ignore_paths(root)?;
    let scan = resolve_scan(existing.map(Workspace::scan), options)?;
    crate::file_selection::ScanPolicy::new(root, &scan)?;
    Ok((fts, scan))
}

pub(crate) async fn resolve_index_embedding(
    mut options: IndexOptions,
) -> Result<crate::api::index::embedding::EmbeddingSelection, EngineError> {
    let root = resolve_directory(options.root.as_deref())?;
    let layout = crate::workspace::location::candidate(&root, options.index_dir.as_deref())?;
    let manifest = inspect_workspace_manifest(&root, &layout)?;
    let existing = index_workspace_from_manifest(&root, manifest, &options)?;
    options.scan.normalize_ignore_paths(&root)?;
    let scan = resolve_scan(existing.as_ref().map(Workspace::scan), &options)?;
    crate::file_selection::ScanPolicy::new(&root, &scan)?;
    embedding_policy::select(&root, &scan, existing.as_ref(), &options).await
}

fn index_workspace_from_manifest(
    root: &Path,
    manifest: ManifestState,
    options: &IndexOptions,
) -> Result<Option<Workspace>, EngineError> {
    let existing = manifest.into_workspace(options.rebuild)?;
    // Recheck after admission: a queued refresh must not become a first build.
    if options.require_existing_index && !existing.as_ref().is_some_and(Workspace::index_enabled) {
        return Err(missing_refresh_index(root));
    }
    Ok(existing)
}

fn missing_refresh_index(root: &Path) -> EngineError {
    EngineError::not_found(format!(
        "No index found in {}. Run `zg --index --embedding <model>` to build it before refreshing.",
        root.display()
    ))
}

/// A saved workspace graph setting applies unless the request overrides it.
fn resolve_graph_indexing(existing: Option<&Workspace>, options: &IndexOptions) -> bool {
    options.graph_indexing.unwrap_or_else(|| {
        existing
            .and_then(|workspace| workspace.index().descriptor())
            .is_some_and(IndexDescriptor::graph)
    })
}

fn index_workspace_state(
    source_root: &Path,
    layout: &WorkspaceLayout,
    active: Option<&Workspace>,
    options: &IndexOptions,
    descriptor: &IndexDescriptor,
    scan: crate::domain::ScanRules,
    rebuilding: bool,
) -> Result<Workspace, EngineError> {
    let generation = if rebuilding {
        uuid::Uuid::new_v4().to_string()
    } else {
        active
            .and_then(Workspace::storage_generation)
            .expect("existing index generation")
            .to_owned()
    };
    let now = epoch_millis();
    // Persist the selected destinations and overrides independently of which
    // runtimes were authorized for this refresh.
    let mut configs = descriptor.embedding_configs().clone();
    for model in descriptor.embeddings() {
        let settings = saved_embedding_config(layout, descriptor, options, model)?;
        configs.insert(model.model().reference(), settings);
    }
    let descriptor = IndexDescriptor::new(
        descriptor.fts(),
        configs,
        descriptor.embedding_routes().clone(),
        descriptor.default_embedding_model().clone(),
        descriptor.graph(),
        descriptor.image_indexing(),
    )?
    .with_word_derivation_fingerprint(descriptor.word_derivation_fingerprint().map(str::to_owned));
    Workspace::new(
        source_root,
        layout.clone(),
        scan,
        CURRENT_INDEX_VERSION,
        Some(generation),
        active.map_or(now, Workspace::created_epoch_ms),
        now,
        saved_model_cache(active, options),
        IndexState::Enabled(Box::new(descriptor)),
    )
}

impl Default for WorkspaceIndexService {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for WorkspaceIndexService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkspaceIndexService")
            .finish_non_exhaustive()
    }
}

fn normalize_model_paths(options: &mut IndexOptions) -> Result<(), EngineError> {
    for cache_dir in options
        .model_cache
        .as_mut()
        .or_else(|| {
            options
                .embedding
                .as_mut()
                .and_then(|spec| spec.cache_dir.as_mut())
        })
        .into_iter()
        .chain(options.runtime_model_cache.iter_mut())
    {
        *cache_dir = std::path::absolute(&*cache_dir).map_err(|error| {
            EngineError::from_io("failed to resolve model cache directory", &error)
        })?;
    }
    let saved_cache_dir = options.model_cache.as_ref().or_else(|| {
        options
            .embedding
            .as_ref()
            .and_then(|embedding| embedding.cache_dir.as_ref())
    });
    if let Some(cache_dir) = saved_cache_dir
        && cache_dir.to_str().is_none()
    {
        return Err(EngineError::invalid_argument(format!(
            "cannot save model cache directory '{}': path is not valid Unicode",
            cache_dir.display(),
        )));
    }
    Ok(())
}

struct IndexModels {
    runtimes: Vec<ModelRuntimeLease>,
    descriptor: IndexDescriptor,
    deferred: BTreeMap<CollectionKind, EngineError>,
}

fn index_model_cache(
    config: &serde_json::Value,
    existing: Option<&Workspace>,
    options: &IndexOptions,
) -> Option<std::path::PathBuf> {
    let saved = existing
        .and_then(Workspace::model_cache_dir)
        .map(Path::to_path_buf);
    crate::config::model_cache(
        config,
        options
            .runtime_model_cache
            .clone()
            .or_else(|| options.model_cache.clone())
            .or_else(|| options.embedding.as_ref().and_then(|e| e.cache_dir.clone())),
        saved,
    )
}

fn saved_model_cache(
    existing: Option<&Workspace>,
    options: &IndexOptions,
) -> Option<std::path::PathBuf> {
    options
        .model_cache
        .clone()
        .or_else(|| options.embedding.as_ref().and_then(|e| e.cache_dir.clone()))
        .or_else(|| {
            existing
                .and_then(Workspace::model_cache_dir)
                .map(Path::to_path_buf)
        })
}

fn index_descriptor(
    config: &serde_json::Value,
    existing: Option<&Workspace>,
    options: &IndexOptions,
    collections: &EffectiveModels,
    fts: crate::domain::FtsConfig,
    graph: bool,
) -> Result<IndexDescriptor, EngineError> {
    if options
        .embedding
        .as_ref()
        .is_some_and(|spec| spec.revision.is_some())
    {
        return Err(EngineError::unsupported(
            "embedding revision overrides are not supported by the catalog-backed runtime",
        ));
    }
    let text = collections.text.as_deref().expect("selected text model");
    let image = collections.image.as_deref();
    let default = options
        .embedding
        .as_ref()
        .expect("selected default model")
        .reference
        .as_str();
    let mut configs = BTreeMap::new();
    let mut describe = |reference: &str| -> Result<EmbeddingModelInfo, EngineError> {
        let active = reference == text || image == Some(reference);
        let (info, mut settings) = describe_model(config, existing, options, reference, active)?;
        if active
            && settings.api_key.is_none()
            && options.api_key.is_none()
            && let Some(workspace) = existing
            && official_qwen(reference, settings.endpoint.as_deref())
        {
            settings.api_key = reuse_official_qwen_key(workspace, reference)?;
        }
        configs.insert(reference.to_owned(), settings);
        Ok(info)
    };
    let fallback = describe(default)?;
    let mut routes = BTreeMap::new();
    for (kind, reference) in [
        (ContentKind::Text, &collections.text_override),
        (ContentKind::Image, &collections.image_override),
    ] {
        if let Some(reference) = reference {
            routes.insert(
                kind,
                if reference == default {
                    fallback.clone()
                } else {
                    describe(reference)?
                },
            );
        }
    }
    let descriptor = IndexDescriptor::new(
        fts,
        configs,
        routes,
        fallback,
        graph,
        collections.image_indexing,
    )?;
    if descriptor.embedding_model_for(ContentKind::Text).is_none() {
        return Err(EngineError::unsupported(
            "text indexing requires a model that supports text content",
        ));
    }
    Ok(descriptor)
}

fn resolve_remote_media_auth_gate(
    workspace: &Workspace,
    options: &IndexOptions,
) -> Result<Option<crate::authorization::RemoteMediaAuthGate>, EngineError> {
    let Some(descriptor) = workspace.index().descriptor() else {
        return Ok(None);
    };
    let Some(model) = descriptor.word_image_model() else {
        return Ok(None);
    };
    let reference = model.model().reference();
    if reference.starts_with("local/") {
        return Ok(None);
    }
    let endpoint = descriptor
        .embedding_config(&reference)
        .and_then(|config| config.endpoint.as_deref());
    let endpoint = crate::authorization::remote_endpoint(&reference, endpoint)?;
    Ok(Some(crate::authorization::RemoteMediaAuthGate::new(
        workspace.source_root().to_path_buf(),
        reference,
        endpoint,
        options.allow_remote_media,
        options.authorized_remote.clone(),
    )))
}

fn official_qwen(reference: &str, endpoint: Option<&str>) -> bool {
    matches!(crate::models::get_embedding_model_catalog_entry(reference),
        Some(crate::models::EmbeddingCatalogEntry::Qwen(entry)) if endpoint == Some(entry.default_endpoint))
}

// The official text and vision APIs share a provider credential, but encrypted
// workspace keys are bound to the model reference. Never guess between keys.
fn reuse_official_qwen_key(
    workspace: &Workspace,
    reference: &str,
) -> Result<Option<EncryptedApiKey>, EngineError> {
    let Some(descriptor) = workspace.index().descriptor() else {
        return Ok(None);
    };
    let mut saved = descriptor
        .embedding_configs()
        .iter()
        .filter_map(|(model, config)| {
            let key = config.api_key.as_ref()?;
            official_qwen(model, config.endpoint.as_deref()).then_some((model, key))
        });
    let Some((model, key)) = saved.next() else {
        return Ok(None);
    };
    let value = decrypt_api_key(key, workspace.layout(), model)?;
    for (model, key) in saved {
        if decrypt_api_key(key, workspace.layout(), model)? != value {
            return Ok(None);
        }
    }
    encrypt_api_key(workspace.layout(), reference, &value).map(Some)
}

fn acquire_index_models(
    models: &ModelRuntimeManager,
    existing: Option<&Workspace>,
    options: &IndexOptions,
    collections: &EffectiveModels,
    fts: crate::domain::FtsConfig,
    graph: bool,
) -> Result<IndexModels, EngineError> {
    let config = crate::config::read()?;
    let descriptor = index_descriptor(&config, existing, options, collections, fts, graph)?;
    let text = descriptor.text_embedding_model().model().reference();
    let mut runtimes = Vec::new();
    let mut deferred = BTreeMap::new();
    for index in descriptor.content_indexes() {
        let reference = index.embedding.model().reference();
        let settings = descriptor
            .embedding_config(&reference)
            .expect("resolved model");
        let acquire = || -> Result<Option<ModelRuntimeLease>, EngineError> {
            if let Some(endpoint) = &settings.endpoint {
                crate::authorization::require_with_targets(
                    &resolve_directory(options.root.as_deref())?,
                    &reference,
                    endpoint,
                    options.allow_remote,
                    &options.authorized_remote,
                    options.index_dir.as_deref(),
                    index.kind == CollectionKind::Image,
                )?;
            }
            // Check both permissions even when a single backend serves both collections.
            if index.kind == CollectionKind::Image && reference == text && !runtimes.is_empty() {
                return Ok(None);
            }
            acquire_runtime(
                models,
                existing,
                options,
                &config,
                &reference,
                settings,
                collections.image.is_some(),
            )
            .map(Some)
        };
        match acquire() {
            Ok(Some(model)) => runtimes.push(model),
            Ok(None) => {}
            Err(error) if error.code() == EngineError::PERMISSION_DENIED => {
                // Only actual embedding work requires permission, including files
                // added after the caller previewed the pending changes.
                deferred.insert(index.kind, error);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(IndexModels {
        runtimes,
        descriptor,
        deferred,
    })
}

/// Resolve metadata without credentials. A saved fallback may have no active collection.
fn describe_model(
    config: &serde_json::Value,
    existing: Option<&Workspace>,
    options: &IndexOptions,
    reference: &str,
    active: bool,
) -> Result<(EmbeddingModelInfo, ModelConfig<EncryptedApiKey>), EngineError> {
    let saved = existing
        .and_then(|workspace| workspace.index().descriptor())
        .and_then(|index| index.embedding_config(reference));
    let endpoint = options
        .endpoint
        .as_deref()
        .or_else(|| {
            options
                .embedding
                .as_ref()
                .filter(|spec| spec.reference == reference)
                .and_then(|spec| spec.endpoint.as_deref())
        })
        .filter(|_| active);
    let mut settings = saved.cloned().unwrap_or_default();
    let info = if let Some(http) = crate::config::resolve_http_model(
        config,
        reference,
        saved,
        endpoint,
        active && options.rebuild,
    )? {
        settings.endpoint = http.endpoint;
        settings.http = http.http;
        settings.headers = http.headers;
        settings
            .http
            .as_ref()
            .expect("resolved HTTP model")
            .model_info(reference)?
    } else {
        let entry =
            crate::models::get_embedding_model_catalog_entry(reference).ok_or_else(|| {
                EngineError::not_found("Embedding model is not in the zvec-grep catalog")
            })?;
        if active && !reference.starts_with("local/") {
            settings.endpoint = Some(crate::authorization::remote_endpoint(
                reference,
                endpoint.or(settings.endpoint.as_deref()),
            )?);
        }
        entry.embedding_info()
    };
    // Changing a destination is a configuration change even when there is
    // nothing to upload. Validate before deferring any transfer permission.
    if active {
        if let Some((model, destination)) = &options.expected_key_destination
            && let Some(endpoint) = &settings.endpoint
            && (reference != model || endpoint != destination)
        {
            return Err(EngineError::permission_denied(
                "Embedding destination changed while waiting for indexing. Retry with the intended model and endpoint.",
            ));
        }
        if options.configured_endpoints_only
            && let Some(endpoint) = settings.endpoint.as_deref()
        {
            crate::authorization::require_configured_endpoint(config, reference, endpoint)?;
        }
        if let Some(saved) = saved
            && saved.api_key.is_some()
            && saved.endpoint != settings.endpoint
            && settings
                .http
                .as_ref()
                .is_none_or(|http| http.auth == HttpAuth::Bearer)
            && options.runtime_api_key.is_none()
            && options.api_key.is_none()
            && configured_api_key(config, reference, settings.endpoint.as_deref())?.is_none()
        {
            return Err(different_key_destination());
        }
    }
    if saved.and_then(|s| s.endpoint.as_deref()) != settings.endpoint.as_deref()
        || settings
            .http
            .as_ref()
            .is_some_and(|http| http.auth == HttpAuth::None)
    {
        settings.api_key = None;
    }
    Ok((info, settings))
}

fn acquire_runtime(
    models: &ModelRuntimeManager,
    existing: Option<&Workspace>,
    options: &IndexOptions,
    config: &serde_json::Value,
    reference: &str,
    settings: &ModelConfig<EncryptedApiKey>,
    mixed: bool,
) -> Result<ModelRuntimeLease, EngineError> {
    let api_key = resolve_remote_api_key(
        config,
        reference,
        settings.http.as_ref(),
        existing,
        Some(settings),
        settings.endpoint.as_deref(),
        options
            .runtime_api_key
            .as_deref()
            .or(options.api_key.as_deref()),
    )?;
    let local = reference.starts_with("local/");
    let device = if local {
        crate::config::runtime_device(
            config,
            reference,
            options.runtime_device.or(options.device).or_else(|| {
                options
                    .embedding
                    .as_ref()
                    .filter(|spec| spec.reference == reference)
                    .map(|e| e.device)
                    .filter(|device| *device != Device::Auto)
            }),
            settings.device,
        )?
    } else {
        None
    };
    let cache_dir = if settings.http.is_some() {
        None
    } else {
        index_model_cache(config, existing, options)
    };
    let concurrency = if local && mixed {
        resolve_index_concurrency(reference, options.embedding_concurrency)
            .map_err(ModelError::into_engine_error)?
    } else {
        options.embedding_concurrency
    };
    let request = ModelRuntimeRequest::new(
        reference.to_owned(),
        ModelConfig {
            http: settings.http.clone(),
            api_key,
            endpoint: settings.endpoint.clone(),
            headers: settings.headers.clone(),
            device,
        },
        concurrency,
    )
    .with_cache_dir(cache_dir);
    models
        .acquire(request)
        .map_err(ModelError::into_engine_error)
}

#[cfg(test)]
fn acquire_model(
    models: &ModelRuntimeManager,
    existing: Option<&Workspace>,
    options: &IndexOptions,
) -> Result<ModelRuntimeLease, EngineError> {
    let config = crate::config::read()?;
    let text = effective_models(existing, options)?
        .text
        .expect("text model");
    let (_, settings) = describe_model(&config, existing, options, &text, true)?;
    acquire_runtime(models, existing, options, &config, &text, &settings, false)
}

fn different_key_destination() -> EngineError {
    EngineError::invalid_argument(
        "A saved API key cannot be forwarded to a different endpoint. Supply an explicit API key for this destination.",
    )
}

fn configured_api_key(
    config: &serde_json::Value,
    reference: &str,
    endpoint: Option<&str>,
) -> Result<Option<String>, EngineError> {
    if endpoint.is_none()
        || crate::authorization::configured_endpoint(config, reference)?.as_deref() != endpoint
    {
        return Ok(None);
    }
    if reference.starts_with("http/") {
        // The workspace descriptor cannot select a variable from the host environment.
        return Ok(
            crate::config::string(config, &["models", reference, "apiKeyEnv"])
                .as_deref()
                .and_then(non_empty_env_var),
        );
    }
    let provider = reference.split('/').next().unwrap_or_default();
    Ok(
        crate::config::string(config, &["providers", provider, "apiKey"])
            .or_else(|| (provider == "qwen").then(environment_api_key).flatten()),
    )
}

pub(in crate::pipelines) fn resolve_remote_api_key(
    config: &serde_json::Value,
    reference: &str,
    http: Option<&HttpEmbeddingConfig>,
    workspace: Option<&Workspace>,
    saved_runtime: Option<&ModelConfig<EncryptedApiKey>>,
    endpoint: Option<&str>,
    explicit_key: Option<&str>,
) -> Result<Option<String>, EngineError> {
    if reference.starts_with("local/") || http.is_some_and(|http| http.auth == HttpAuth::None) {
        return Ok(None);
    }
    if let Some(key) = explicit_key {
        return Ok(Some(key.to_owned()));
    }
    if let (Some(workspace), Some(runtime)) = (workspace, saved_runtime)
        && let Some(encrypted) = runtime.api_key.as_ref()
    {
        if runtime.endpoint.as_deref() == endpoint {
            return decrypt_api_key(encrypted, workspace.layout(), reference).map(Some);
        }
        return configured_api_key(config, reference, endpoint)?
            .map(Some)
            .ok_or_else(different_key_destination);
    }
    let key = configured_api_key(config, reference, endpoint)?;
    if key.is_none()
        && crate::authorization::configured_endpoint(config, reference)?.as_deref() != endpoint
    {
        return Err(EngineError::permission_denied(format!(
            "{reference} requires an API key for this endpoint. Supply --api-key for this destination or configure the endpoint locally."
        )));
    }
    Ok(key)
}

fn non_empty_env_var(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub(in crate::pipelines) fn environment_api_key() -> Option<String> {
    ["ZVEC_GREP_API_KEY", "DASHSCOPE_API_KEY", "QWEN_API_KEY"]
        .into_iter()
        .find_map(non_empty_env_var)
}

pub(in crate::pipelines) fn assert_embedding_compatible(
    existing: Option<&IndexDescriptor>,
    model: &crate::domain::EmbeddingModelInfo,
) -> Result<(), EngineError> {
    let Some(existing) = existing else {
        return Ok(());
    };
    let schema = existing
        .embeddings()
        .into_iter()
        .find(|schema| schema.model().reference() == model.model().reference())
        .ok_or_else(|| {
            EngineError::invalid_argument(
                "model is not part of the workspace index; rebuild the index",
            )
        })?;
    schema
        .ensure_index_compatible(model)
        .map_err(|error| error.with_help("Rebuild the index with `zg --index --rebuild`."))
}

fn resolve_scan(
    existing: Option<&crate::domain::ScanRules>,
    options: &IndexOptions,
) -> Result<crate::domain::ScanRules, EngineError> {
    let scan = if options.reset_paths {
        crate::domain::ScanRules::default()
    } else {
        existing.cloned().unwrap_or_default()
    };
    options.scan.apply(&scan)
}

/// References used by discovery and authorization, before any backend is opened.
/// An automatic local default can still be unknown during consent preview.
pub(crate) struct EffectiveModels {
    pub(crate) text: Option<String>,
    pub(crate) image: Option<String>,
    text_override: Option<String>,
    image_override: Option<String>,
    image_indexing: ImageIndexing,
}

pub(crate) fn effective_models(
    existing: Option<&Workspace>,
    options: &IndexOptions,
) -> Result<EffectiveModels, EngineError> {
    let selection = embedding_policy::configured_selection(existing, options)?;
    resolve_collections(
        existing,
        options,
        selection.as_ref().map(|s| s.model.as_str()),
    )
}

pub(super) fn resolve_collections(
    existing: Option<&Workspace>,
    options: &IndexOptions,
    default: Option<&str>,
) -> Result<EffectiveModels, EngineError> {
    let saved = existing.and_then(|workspace| workspace.index().descriptor());
    let route = |kind, binding: Option<&str>| match binding {
        Some("default") => None,
        Some(reference) => Some(reference.to_owned()),
        None => saved
            .and_then(|index| index.embedding_routes().get(&kind))
            .map(|model| model.model().reference()),
    };
    let text_override = route(ContentKind::Text, options.text_embedding.as_deref());
    let text = text_override.as_deref().or(default).map(str::to_owned);
    let image_indexing = options
        .image_indexing
        .or_else(|| saved.map(IndexDescriptor::image_indexing))
        .unwrap_or_default();
    // Disabling image indexing drops a saved override, so Auto cannot silently
    // restore an old destination. An explicit conflicting model is an error.
    let image_override = if image_indexing == ImageIndexing::Disabled {
        if options
            .image_embedding
            .as_deref()
            .is_some_and(|model| model != "default")
        {
            return Err(EngineError::invalid_argument(
                "Image indexing is disabled. To set an image model, use --image=auto or --image=true (set MCP imageIndexing to auto or enabled).",
            ));
        }
        None
    } else {
        route(ContentKind::Image, options.image_embedding.as_deref())
    };
    let image = match image_override.as_deref() {
        Some(reference) => {
            image_model(reference)?;
            Some(reference.to_owned())
        }
        None if image_indexing == ImageIndexing::Disabled => None,
        None => default
            .filter(|reference| image_catalog_info(reference).is_some())
            .map(str::to_owned),
    };
    if image_indexing == ImageIndexing::Enabled && image.is_none() {
        return Err(EngineError::invalid_argument(
            "Image indexing requires an image-capable model. Set --embedding local/embeddinggemma-2 or --embedding image=local/embeddinggemma-2 (MCP embedding or embeddingRoutes.image).",
        ));
    }
    // Detect a collection change before requesting consent or queuing a build.
    if !options.rebuild
        && let Some(index) = saved
        && index.embedding_model_for(ContentKind::Image).is_some() != image.is_some()
    {
        return Err(EngineError::invalid_argument(
            "Adding or removing the image collection requires a rebuild.",
        )
        .with_help("Repeat the same index request with --rebuild or set rebuild=true in MCP."));
    }
    // Consent and execution must validate the same active routes. An unresolved
    // automatic text model is always local.
    let remote = |model: &str| !model.starts_with("local/");
    let text_remote = text.as_deref().is_some_and(remote);
    let image_remote = image.as_deref().is_some_and(remote);
    if options.device.is_some() && text_remote && (image.is_none() || image_remote) {
        return Err(EngineError::invalid_argument(
            "device requires a local model",
        ));
    }
    if options.endpoint.is_some() && !text_remote && !image_remote {
        return Err(EngineError::invalid_argument(
            "endpoint requires a remote model",
        ));
    }
    if text_remote
        && image_remote
        && text != image
        && (options.endpoint.is_some()
            || options.api_key.is_some()
            || options.runtime_api_key.is_some())
    {
        return Err(EngineError::invalid_argument(
            "Configure credentials and endpoints per model when indexing with two remote models.",
        ));
    }
    Ok(EffectiveModels {
        text,
        image,
        text_override,
        image_override,
        image_indexing,
    })
}

fn image_catalog_info(reference: &str) -> Option<EmbeddingModelInfo> {
    crate::models::get_embedding_model_catalog_entry(reference)
        .map(crate::models::EmbeddingCatalogEntry::embedding_info)
        .filter(|info| info.model().supports_content(ContentKind::Image))
}

fn image_model(reference: &str) -> Result<EmbeddingModelInfo, EngineError> {
    image_catalog_info(reference).ok_or_else(|| EngineError::invalid_argument(
            "Image indexing requires an image-capable embedding model, e.g. local/embeddinggemma-2.",
        ))
}

/// Preview only. Files discovered at execution still need authorization.
pub(crate) fn pending_embeddings(
    existing: Option<&Workspace>,
    options: &IndexOptions,
    models: &EffectiveModels,
    wanted: &BTreeSet<CollectionKind>,
    query: Option<&crate::api::context::ContextOptions>,
) -> Result<super::pipeline::PendingEmbeddings, EngineError> {
    let model = models.image.as_deref().map(image_model).transpose()?;
    let root = resolve_directory(options.root.as_deref())?;
    let mut options = options.clone();
    options.scan.normalize_ignore_paths(&root)?;
    let scan = resolve_scan(existing.map(Workspace::scan), &options)?;
    let stored = match existing {
        Some(workspace) if !options.rebuild && workspace.index_enabled() => {
            IndexStore::inspect_published(workspace.layout(), IndexStore::list_files)?
                .unwrap_or_default()
        }
        _ => Vec::new(),
    };
    if options.rebuild || options.reset_paths || options.scan != ScanRulesUpdate::default() {
        options.changes.clear();
    }
    super::pipeline::pending_embeddings(
        &root,
        &scan,
        model.as_ref(),
        &options.changes,
        &stored,
        wanted,
        query,
        options.signal,
    )
}

fn saved_embedding_config(
    layout: &WorkspaceLayout,
    descriptor: &IndexDescriptor,
    options: &IndexOptions,
    model: &EmbeddingModelInfo,
) -> Result<ModelConfig<EncryptedApiKey>, EngineError> {
    let reference = model.model().reference();
    let mut stored = descriptor
        .embedding_config(&reference)
        .cloned()
        .unwrap_or_default();
    if model.model().provider() == "local" {
        stored.device = options
            .device
            .or_else(|| {
                options
                    .embedding
                    .as_ref()
                    .filter(|spec| spec.reference == reference)
                    .map(|embedding| embedding.device)
                    .filter(|device| *device != Device::Auto)
            })
            .or(stored.device);
    } else if let Some(key) = &options.api_key
        && stored
            .http
            .as_ref()
            .is_none_or(|http| http.auth == HttpAuth::Bearer)
    {
        stored.api_key = Some(encrypt_api_key(layout, &reference, key)?);
    }
    Ok(stored)
}

fn workspace_index_info(
    workspace: &Workspace,
    options: &InfoOptions,
    indexed: bool,
) -> WorkspaceIndexInfo {
    let mut info = WorkspaceIndexInfo::from_workspace(workspace);
    if options.include_status
        && options.include_counts
        && indexed
        && let (Some(embedding), Some(descriptor)) =
            (&mut info.embedding, workspace.index().descriptor())
    {
        embedding.input_budget =
            embedding_input_budget(descriptor.text_embedding_model().max_input_tokens());
    }
    info
}

fn unindexed_info(
    source_root: &Path,
    layout: &WorkspaceLayout,
    policy: WorkspaceIndexPolicy,
) -> InfoResult {
    InfoResult {
        compatibility: IndexCompatibility::Unbuilt,
        root: source_root.to_path_buf(),
        indexed: false,
        index_policy: policy,
        home: layout.storage_dir().to_path_buf(),
        index_path: layout.index_dir().to_path_buf(),
        source: InfoSource::Unindexed,
        workspace_index: None,
        status: None,
        suggestion: Some("run zg --index to create a workspace index".to_owned()),
    }
}

fn workspace_suggestion(workspace: &Workspace, indexed: bool) -> Option<String> {
    if workspace.index() == &IndexState::Disabled {
        Some("indexing is disabled for this workspace".to_owned())
    } else if !indexed {
        Some("workspace manifest exists but index storage is missing".to_owned())
    } else {
        None
    }
}

fn epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().try_into().unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use tempfile::tempdir;

    use crate::{
        api::{
            index::{
                IndexOptions,
                options::{EmbeddingModelSpec, ScanRulesUpdate},
            },
            info::InfoOptions,
        },
        domain::{IndexDescriptor, IndexState, Workspace, WorkspaceLayout, model::Device},
    };

    use super::{ModelRuntimeManager, WorkspaceIndexService};

    #[test]
    fn extraction_model_cache_is_independent_of_embedding_backend() {
        let directory = tempdir().expect("cache preferences");
        let runtime = directory.path().join("runtime");
        let explicit = directory.path().join("explicit");
        let embedding = directory.path().join("embedding");
        let global = directory.path().join("global");
        let config = serde_json::json!({"defaults": {"modelCacheDir": global}});
        for reference in [
            "local/potion-code-16m-v2",
            "http/fixture",
            "qwen/text-embedding-v4",
        ] {
            let mut options = IndexOptions {
                runtime_model_cache: Some(runtime.clone()),
                model_cache: Some(explicit.clone()),
                embedding: Some(EmbeddingModelSpec {
                    reference: reference.into(),
                    revision: None,
                    cache_dir: Some(embedding.clone()),
                    endpoint: None,
                    device: Device::Auto,
                }),
                ..Default::default()
            };
            let resolve = |options: &IndexOptions| super::index_model_cache(&config, None, options);
            assert_eq!(resolve(&options), Some(runtime.clone()), "{reference}");
            options.runtime_model_cache = None;
            assert_eq!(resolve(&options), Some(explicit.clone()), "{reference}");
            options.model_cache = None;
            assert_eq!(resolve(&options), Some(embedding.clone()), "{reference}");
            options.embedding.as_mut().expect("embedding").cache_dir = None;
            assert_eq!(
                resolve(&options),
                std::env::var_os("ZVEC_GREP_MODEL_CACHE")
                    .map(PathBuf::from)
                    .or_else(|| Some(global.clone())),
                "{reference}",
            );
        }
    }

    #[test]
    fn normalizes_selected_model_cache_paths() {
        let mut options = IndexOptions {
            runtime_model_cache: Some("temporary-models".into()),
            embedding: Some(EmbeddingModelSpec {
                reference: "local/potion-code-16m-v2".into(),
                revision: None,
                cache_dir: Some("embedding-models".into()),
                endpoint: None,
                device: Device::Auto,
            }),
            ..IndexOptions::default()
        };
        super::normalize_model_paths(&mut options).expect("normalize cache paths");
        for (actual, relative) in [
            (options.runtime_model_cache.as_deref(), "temporary-models"),
            (
                options
                    .embedding
                    .as_ref()
                    .and_then(|model| model.cache_dir.as_deref()),
                "embedding-models",
            ),
        ] {
            assert_eq!(
                actual,
                Some(
                    std::path::absolute(relative)
                        .expect("absolute path")
                        .as_path()
                )
            );
        }

        options.model_cache = Some("saved-models".into());
        options.embedding.as_mut().expect("embedding").cache_dir = Some(PathBuf::new());
        super::normalize_model_paths(&mut options).expect("ignore overridden empty cache path");
        assert_eq!(
            options.model_cache,
            Some(std::path::absolute("saved-models").expect("absolute cache path"))
        );
        assert_eq!(
            options.embedding.expect("embedding").cache_dir,
            Some(PathBuf::new())
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_non_unicode_saved_cache_paths_but_allows_temporary_overrides() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let cache_dir = std::path::PathBuf::from(OsString::from_vec(b"models-\xff".to_vec()));
        let embedding = EmbeddingModelSpec {
            reference: "local/potion-code-16m-v2".into(),
            revision: None,
            cache_dir: Some(cache_dir.clone()),
            endpoint: None,
            device: Device::Auto,
        };
        for mut options in [
            IndexOptions {
                model_cache: Some(cache_dir.clone()),
                ..Default::default()
            },
            IndexOptions {
                embedding: Some(embedding.clone()),
                ..Default::default()
            },
        ] {
            let error = super::normalize_model_paths(&mut options).expect_err("saved cache path");
            assert!(
                error
                    .message()
                    .contains("cannot save model cache directory")
            );
            assert!(error.message().contains("not valid Unicode"));
        }

        let mut temporary = IndexOptions {
            runtime_model_cache: Some(cache_dir.clone()),
            ..Default::default()
        };
        super::normalize_model_paths(&mut temporary).expect("temporary native path");
        assert_eq!(
            temporary.runtime_model_cache,
            Some(std::path::absolute(&cache_dir).expect("absolute native path"))
        );

        let mut overridden = IndexOptions {
            model_cache: Some("saved-models".into()),
            embedding: Some(embedding),
            ..Default::default()
        };
        super::normalize_model_paths(&mut overridden).expect("explicit cache takes precedence");
    }

    fn build_target(active: &Workspace) -> Workspace {
        Workspace::new(
            active.source_root(),
            active.layout().clone(),
            active.scan().clone(),
            active.index_version(),
            Some(uuid::Uuid::new_v4().to_string()),
            active.created_epoch_ms(),
            active.updated_epoch_ms(),
            active.model_cache_dir().map(ToOwned::to_owned),
            active.index().clone(),
        )
        .expect("build target")
    }

    #[test]
    fn saved_credentials_are_decrypted_only_when_selected_for_execution() {
        let directory = tempdir().expect("workspace");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        std::fs::create_dir(layout.storage_dir()).expect("storage directory");
        let models = ModelRuntimeManager::new();
        let options = IndexOptions {
            root: Some(directory.path().to_path_buf()),
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                device: Device::Auto,
                cache_dir: None,
                endpoint: None,
            }),
            api_key: Some("saved-private-token".into()),
            endpoint: Some("https://example.test/embeddings".into()),
            allow_remote: true,
            ..IndexOptions::default()
        };
        let acquired = super::acquire_index_models(
            &models,
            None,
            &options,
            &super::effective_models(None, &options).expect("effective models"),
            crate::domain::FtsConfig::default(),
            false,
        )
        .expect("model metadata");
        let workspace = super::index_workspace_state(
            directory.path(),
            &layout,
            None,
            &options,
            &acquired.descriptor,
            crate::domain::ScanRules::default(),
            true,
        )
        .expect("workspace");
        super::write_workspace_manifest(layout.manifest_path(), &workspace).expect("save");
        let bytes = std::fs::read_to_string(layout.manifest_path()).expect("manifest");
        assert!(!bytes.contains("saved-private-token"));
        std::fs::remove_file(layout.credentials_key_path()).expect("remove key");
        let loaded = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("metadata does not decrypt")
        .expect("workspace");
        assert_eq!(loaded, workspace);
        let mut request = IndexOptions {
            root: options.root.clone(),
            allow_remote: true,
            ..IndexOptions::default()
        };
        let error = super::acquire_model(&models, Some(&loaded), &request)
            .err()
            .expect("selected saved key must decrypt");
        assert!(error.message().contains("credentials.key"));
        request.runtime_api_key = Some("override-private-token".into());
        let model = super::acquire_model(&models, Some(&loaded), &request)
            .expect("runtime key bypasses missing saved key");
        let stored = super::saved_embedding_config(
            &layout,
            loaded.index().descriptor().expect("index"),
            &request,
            model.info(),
        )
        .expect("runtime key preserves saved settings");
        assert_eq!(
            Some(&stored),
            loaded
                .index()
                .descriptor()
                .expect("descriptor")
                .embedding_config("qwen/text-embedding-v4")
        );
        assert_eq!(
            std::fs::read_to_string(layout.manifest_path()).expect("unchanged manifest"),
            bytes
        );
        assert!(!layout.credentials_key_path().exists());
        models.close();
    }

    #[test]
    fn every_embedding_provider_persists_model_cache_without_temporary_overrides() {
        let models = ModelRuntimeManager::new();
        for entry in crate::models::list_embedding_models() {
            let config = if matches!(entry, crate::models::EmbeddingCatalogEntry::Qwen(_)) {
                super::ModelConfig {
                    api_key: Some("fixture-token".into()),
                    endpoint: Some("http://127.0.0.1:9/v1/embeddings".into()),
                    ..Default::default()
                }
            } else {
                super::ModelConfig::default()
            };
            let model = models
                .acquire(super::ModelRuntimeRequest::new(
                    entry.reference(),
                    config,
                    None,
                ))
                .expect("catalog metadata without loading models");
            assert_model_cache_persistence(&model);
        }
        for auth in ["none", "bearer"] {
            let http = serde_json::from_value(serde_json::json!({
                "model": "served-model", "dimension": 4, "maxInputTokens": 128, "auth": auth
            }))
            .expect("HTTP descriptor");
            let model = models
                .acquire(super::ModelRuntimeRequest::new(
                    "http/fixture",
                    super::ModelConfig {
                        http: Some(http),
                        api_key: (auth == "bearer").then(|| "fixture-token".into()),
                        endpoint: Some("http://127.0.0.1:9/v1/embeddings".into()),
                        ..Default::default()
                    },
                    None,
                ))
                .expect("HTTP metadata without loading models");
            assert_model_cache_persistence(&model);
        }
        models.close();
    }

    fn assert_model_cache_persistence(model: &super::ModelRuntimeLease) {
        let directory = tempdir().expect("workspace");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let reference = model.info().model().reference();
        let cache = directory.path().join("models");
        let replacement = directory.path().join("replacement-models");
        let mut workspace = None;
        for (options, expected) in [
            (IndexOptions::default(), None),
            (
                IndexOptions {
                    runtime_model_cache: Some(directory.path().join("temporary-models")),
                    ..Default::default()
                },
                None,
            ),
            (
                IndexOptions {
                    model_cache: Some(cache.clone()),
                    ..Default::default()
                },
                Some(&cache),
            ),
            (IndexOptions::default(), Some(&cache)),
            (
                IndexOptions {
                    runtime_model_cache: Some(directory.path().join("temporary-models")),
                    ..Default::default()
                },
                Some(&cache),
            ),
            (
                IndexOptions {
                    model_cache: Some(replacement.clone()),
                    ..Default::default()
                },
                Some(&replacement),
            ),
            (IndexOptions::default(), Some(&replacement)),
        ] {
            let descriptor = IndexDescriptor::new(
                crate::domain::FtsConfig::default(),
                std::collections::BTreeMap::from([(
                    reference.clone(),
                    super::ModelConfig {
                        http: model.configured_http().cloned(),
                        endpoint: model.configured_endpoint().map(str::to_owned),
                        ..Default::default()
                    },
                )]),
                std::collections::BTreeMap::new(),
                model.info().clone(),
                false,
                crate::domain::ImageIndexing::Auto,
            )
            .expect("index descriptor");
            let updated = super::index_workspace_state(
                directory.path(),
                &layout,
                workspace.as_ref(),
                &options,
                &descriptor,
                crate::domain::ScanRules::default(),
                true,
            )
            .expect("workspace");
            assert_eq!(
                updated.model_cache_dir(),
                expected.map(PathBuf::as_path),
                "{reference}"
            );
            let saved = updated
                .index()
                .descriptor()
                .expect("index")
                .embedding_config(&reference)
                .expect("saved model settings");
            assert!(
                serde_json::to_value(saved)
                    .expect("saved model settings")
                    .get("cacheDir")
                    .is_none()
            );
            super::write_workspace_manifest(layout.manifest_path(), &updated).expect("write");
            workspace = super::read_workspace_manifest(directory.path(), &layout).expect("read");
            assert_eq!(workspace.as_ref(), Some(&updated));
        }
    }

    #[test]
    fn http_bearer_key_precedence_and_workspace_persistence_follow_qwen_policy() {
        let directory = tempdir().expect("workspace");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        std::fs::create_dir(layout.storage_dir()).expect("storage directory");
        let http: super::HttpEmbeddingConfig = serde_json::from_value(serde_json::json!({
            "model": "served-model", "dimension": 4, "maxInputTokens": 128,
            "auth": "bearer", "apiKeyEnv": "ZG_TEST_UNUSED_ENV"
        }))
        .expect("HTTP descriptor");
        let model_info = http.model_info("http/private").expect("model info");
        let encrypted =
            super::encrypt_api_key(&layout, "http/private", "saved-http-token").expect("encrypt");
        let saved_config = super::ModelConfig {
            api_key: Some(encrypted.clone()),
            endpoint: Some("https://example.test/v1/embeddings".into()),
            http: Some(http.clone()),
            ..Default::default()
        };
        let descriptor = IndexDescriptor::new(
            crate::domain::FtsConfig::default(),
            std::collections::BTreeMap::from([("http/private".into(), saved_config.clone())]),
            std::collections::BTreeMap::new(),
            model_info.clone(),
            false,
            crate::domain::ImageIndexing::Auto,
        )
        .expect("bearer HTTP index may store encrypted API key");
        let workspace = Workspace::new(
            directory.path(),
            layout.clone(),
            crate::domain::ScanRules::default(),
            crate::workspace::CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            None,
            IndexState::Enabled(Box::new(descriptor)),
        )
        .expect("workspace");

        assert_http_key_selection(&workspace, &saved_config, &http);

        // runtime_api_key overrides without altering the saved encrypted key.
        let models = ModelRuntimeManager::new();
        let mut request = IndexOptions {
            root: Some(directory.path().to_path_buf()),
            runtime_api_key: Some("temporary-runtime-key".into()),
            allow_remote: true,
            ..IndexOptions::default()
        };
        let lease = super::acquire_model(&models, Some(&workspace), &request).expect("lease");
        let preserved = super::saved_embedding_config(
            &layout,
            workspace.index().descriptor().expect("index"),
            &request,
            lease.info(),
        )
        .expect("runtime key preserves saved key");
        assert_eq!(preserved.api_key, Some(encrypted.clone()));
        request.api_key = Some("rotated-saved-key".into());
        let rotated = super::saved_embedding_config(
            &layout,
            workspace.index().descriptor().expect("index"),
            &request,
            lease.info(),
        )
        .expect("explicit index api_key rotates saved key");
        assert_eq!(
            super::decrypt_api_key(
                rotated.api_key.as_ref().expect("rotated"),
                &layout,
                "http/private"
            )
            .expect("decrypt"),
            "rotated-saved-key"
        );

        // auth: none rejects persisted API keys in index metadata.
        let mut none_http = http;
        none_http.auth = super::HttpAuth::None;
        none_http.api_key_env = None;
        let none_config = super::ModelConfig {
            api_key: Some(encrypted),
            endpoint: Some("https://example.test/v1/embeddings".into()),
            http: Some(none_http),
            ..Default::default()
        };
        assert!(
            IndexDescriptor::new(
                crate::domain::FtsConfig::default(),
                std::collections::BTreeMap::from([("http/private".into(), none_config)]),
                std::collections::BTreeMap::new(),
                model_info,
                false,
                crate::domain::ImageIndexing::Auto
            )
            .is_err()
        );
        models.close();
    }

    fn assert_http_key_selection(
        workspace: &Workspace,
        saved_config: &super::ModelConfig<super::EncryptedApiKey>,
        http: &super::HttpEmbeddingConfig,
    ) {
        // Global provider keys must never be applied to http/ models.
        let global = serde_json::json!({
            "providers": {"http": {"apiKey": "provider-key"}},
            "models": {"http/private": {"endpoint": saved_config.endpoint}}
        });
        let resolve = |ws, saved, explicit| {
            super::resolve_remote_api_key(
                &global,
                "http/private",
                Some(http),
                ws,
                saved,
                saved_config.endpoint.as_deref(),
                explicit,
            )
            .expect("resolve bearer key")
        };
        assert_eq!(
            resolve(Some(workspace), Some(saved_config), Some("override")),
            Some("override".into())
        );
        assert_eq!(
            resolve(Some(workspace), Some(saved_config), None),
            Some("saved-http-token".into())
        );
        assert_eq!(resolve(None, None, None), None);
        let mut new_config = serde_json::json!({
            "models": {"qwen/text-embedding-v4": {"endpoint":"https://company.test/v1"}},
            "providers": {"qwen": {"apiKey":"company-key"}}
        });
        let destination = "https://company.test/v1/embeddings";
        let select = |config: &serde_json::Value, explicit: Option<&str>| {
            super::resolve_remote_api_key(
                config,
                "qwen/text-embedding-v4",
                None,
                Some(workspace),
                Some(saved_config),
                Some(destination),
                explicit,
            )
        };
        assert_eq!(
            select(&new_config, None)
                .expect("configured replacement")
                .as_deref(),
            Some("company-key")
        );
        new_config["models"]["qwen/text-embedding-v4"]["endpoint"] = "https://other.test/v1".into();
        assert!(select(&new_config, None).is_err());
        assert_eq!(
            select(&new_config, Some("explicit-key"))
                .expect("explicit replacement")
                .as_deref(),
            Some("explicit-key")
        );
        assert!(
            super::resolve_remote_api_key(
                &global,
                "http/private",
                Some(http),
                Some(workspace),
                Some(saved_config),
                Some("https://elsewhere.test/v1/embeddings"),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_incompatible_index_versions() {
        crate::workspace::manifest::require_current_index_version(super::CURRENT_INDEX_VERSION)
            .expect("current index");
        for version in [
            0,
            super::CURRENT_INDEX_VERSION - 1,
            super::CURRENT_INDEX_VERSION + 1,
            u32::MAX,
        ] {
            assert_ne!(
                version,
                super::CURRENT_INDEX_VERSION,
                "samples must stay incompatible with the current version"
            );
            let error = crate::workspace::manifest::require_current_index_version(version)
                .expect_err("incompatible index format");
            assert_eq!(error.code(), crate::EngineError::INDEX_INCOMPATIBLE);
            assert!(
                error
                    .help()
                    .expect("rebuild guidance")
                    .contains("zg --index --rebuild")
            );
        }
    }

    #[test]
    fn selection_updates_preserve_omitted_settings_and_clear_explicit_values() {
        let directory = tempdir().expect("workspace");
        let manifest = Workspace::new(
            directory.path(),
            WorkspaceLayout::new(directory.path()).expect("layout"),
            ScanRulesUpdate {
                globs: Some(vec!["*.rs".into()]),
                include_hidden: Some(true),
                max_depth: Some(Some(3)),
                ..ScanRulesUpdate::default()
            }
            .apply(&crate::domain::ScanRules::default())
            .expect("scan rules"),
            super::CURRENT_INDEX_VERSION,
            None,
            0,
            0,
            None,
            IndexState::Uninitialized,
        )
        .expect("manifest");
        let mut options = IndexOptions::default();
        assert_eq!(
            super::resolve_scan(Some(manifest.scan()), &options).expect("scan rules"),
            manifest.scan().clone()
        );
        options.scan.globs = Some(Vec::new());
        options.scan.include_hidden = Some(false);
        options.scan.max_depth = Some(None);
        let scan = super::resolve_scan(Some(manifest.scan()), &options).expect("scan rules");
        assert!(scan.globs().is_empty());
        assert!(!scan.include_hidden());
        assert_eq!(scan.max_depth(), None);
        options = IndexOptions {
            reset_paths: true,
            ..IndexOptions::default()
        };
        assert_eq!(
            super::resolve_scan(Some(manifest.scan()), &options).expect("scan rules"),
            crate::domain::ScanRules::default()
        );
    }

    #[tokio::test]
    async fn a_file_cannot_be_a_workspace_root() {
        let directory = tempdir().expect("workspace");
        let file = directory.path().join("file.txt");
        std::fs::write(&file, "text").expect("source file");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let error = service
            .index(
                &models,
                IndexOptions {
                    root: Some(file),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect_err("workspace requires a directory");
        assert!(error.message().contains("path must be a directory"));
        assert_eq!(models.snapshot().cached_runtimes, 0);
    }

    #[tokio::test]
    async fn completion_progress_is_sent_only_after_successful_publication() {
        use crate::api::index::progress::{
            DETAIL_FINALIZING_INDEX, DETAIL_SAVING_INDEX, IndexProgressPhase, IndexProgressReporter,
        };
        for fail in [false, true] {
            let directory = tempdir().expect("workspace");
            let mut service = WorkspaceIndexService::new();
            service.fail_index_completion = fail;
            let models = ModelRuntimeManager::new();
            let layout = WorkspaceLayout::new(directory.path()).expect("layout");
            let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let captured = observed.clone();
            let finalizing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let captured_finalizing = finalizing.clone();
            let result = service
                .index(
                    &models,
                    IndexOptions {
                        root: Some(directory.path().to_path_buf()),
                        embedding: Some(EmbeddingModelSpec {
                            reference: "local/potion-code-16m-v2".into(),
                            revision: None,
                            cache_dir: None,
                            endpoint: None,
                            device: Device::Cpu,
                        }),
                        on_progress: Some(IndexProgressReporter::new(move |progress| {
                            if progress.detail.as_deref() == Some(DETAIL_SAVING_INDEX) {
                                assert_eq!(progress.phase, IndexProgressPhase::Finalizing);
                                assert!(!layout.manifest_path().exists());
                            }
                            if progress.phase == IndexProgressPhase::Finalizing {
                                captured_finalizing
                                    .store(true, std::sync::atomic::Ordering::Release);
                            }
                            if progress.phase == IndexProgressPhase::Done {
                                assert!(
                                    captured_finalizing.load(std::sync::atomic::Ordering::Acquire)
                                );
                                assert!(
                                    super::read_workspace_manifest(
                                        layout.storage_dir().parent().expect("source root"),
                                        &layout
                                    )
                                    .expect("published metadata")
                                    .is_some()
                                );
                            }
                            if matches!(
                                progress.detail.as_deref(),
                                Some(DETAIL_FINALIZING_INDEX | DETAIL_SAVING_INDEX)
                            ) || progress.phase == IndexProgressPhase::Done
                            {
                                captured.lock().expect("observed progress").push(
                                    serde_json::to_value(&progress).expect("progress wire value")
                                        ["detail"]
                                        .clone(),
                                );
                            }
                        })),
                        ..Default::default()
                    },
                )
                .await;
            assert_eq!(result.is_err(), fail);
            assert!(finalizing.load(std::sync::atomic::Ordering::Acquire));
            assert_eq!(
                *observed.lock().expect("observed progress"),
                if fail {
                    vec![serde_json::json!("finalizing index")]
                } else {
                    vec![
                        serde_json::json!("finalizing index"),
                        serde_json::json!("saving index"),
                        serde_json::json!("indexing complete"),
                    ]
                }
            );
            models.close();
        }
    }

    #[tokio::test]
    async fn reopening_a_moved_workspace_uses_its_current_root() {
        let directory = tempdir().expect("temporary directory");
        let original = directory.path().join("original");
        let moved = directory.path().join("moved");
        std::fs::create_dir(&original).expect("workspace root");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        service
            .index(
                &models,
                IndexOptions {
                    root: Some(original.clone()),
                    scan: ScanRulesUpdate {
                        globs: Some(vec!["*.rs".into()]),
                        ..ScanRulesUpdate::default()
                    },
                    embedding: Some(EmbeddingModelSpec {
                        reference: "local/potion-code-16m-v2".into(),
                        revision: None,
                        cache_dir: None,
                        endpoint: None,
                        device: Device::Cpu,
                    }),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect("empty workspace index");
        let before = super::read_workspace_manifest(
            &original,
            &WorkspaceLayout::new(&original).expect("layout"),
        )
        .expect("manifest read")
        .expect("manifest");
        std::fs::rename(&original, &moved).expect("move workspace");
        let info = service
            .info(InfoOptions {
                root: Some(moved.clone()),
                include_status: true,
                include_counts: false,
            })
            .await
            .expect("moved workspace info");
        let workspace = info.workspace_index.expect("workspace index");
        assert_eq!(
            workspace.root,
            std::fs::canonicalize(&moved).expect("moved root")
        );
        assert_eq!(workspace.path, workspace.root.join(".zvec-grep"));
        assert_eq!(
            workspace.scan.globs(),
            vec![crate::domain::GlobRule::from("*.rs")]
        );
        assert_eq!(info.status.expect("status").files_scanned, 0);
        service
            .index(
                &models,
                IndexOptions {
                    root: Some(moved.clone()),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect("update moved workspace");
        let after =
            super::read_workspace_manifest(&moved, &WorkspaceLayout::new(&moved).expect("layout"))
                .expect("manifest read")
                .expect("manifest");
        assert_eq!(after.scan(), before.scan());
        assert_eq!(
            after.source_root(),
            moved.canonicalize().expect("moved root")
        );
        models.close();
    }

    #[tokio::test]
    async fn dropping_a_missing_index_is_an_idempotent_no_op() {
        let directory = tempdir().expect("temporary directory");

        assert!(
            !WorkspaceIndexService::new()
                .drop_index(&InfoOptions {
                    root: Some(directory.path().to_path_buf()),
                    include_status: false,
                    include_counts: false,
                })
                .await
                .expect("missing index should be an idempotent no-op")
                .removed
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drop_rejects_symlinked_storage_without_removing_external_data() {
        use std::{fs, os::unix::fs::symlink};

        for name in ["credentials.key", "temp"] {
            let directory = tempdir().expect("workspace");
            let external = tempdir().expect("external data");
            let home = directory.path().join(".zvec-grep");
            fs::create_dir_all(home.join("index")).expect("index directory");
            fs::write(home.join("manifest.json"), b"saved manifest").expect("manifest");
            fs::write(home.join("index/keep"), b"saved index").expect("index data");
            fs::write(external.path().join("keep"), b"external data").expect("external data");
            symlink(external.path(), home.join(name)).expect("cleanup target alias");

            let error = WorkspaceIndexService::new()
                .drop_index(&InfoOptions {
                    root: Some(directory.path().to_path_buf()),
                    include_status: false,
                    include_counts: false,
                })
                .await
                .expect_err("reject storage alias");

            assert!(error.message().contains("symbolic link"), "{name}");
            assert_eq!(
                fs::read(external.path().join("keep")).expect("external data"),
                b"external data"
            );
        }
    }

    #[tokio::test]
    async fn retrying_drop_removes_a_leftover_credentials_key() {
        let root = tempdir().expect("workspace");
        let layout = WorkspaceLayout::new(root.path()).expect("layout");
        std::fs::create_dir(layout.storage_dir()).expect("workspace storage");
        std::fs::write(layout.credentials_key_path(), [0; 32]).expect("leftover key");
        std::fs::write(layout.authorization_path(), b"consent").expect("consent record");
        let service = WorkspaceIndexService::new();
        let options = InfoOptions {
            root: Some(root.path().to_owned()),
            ..Default::default()
        };
        assert!(
            service
                .drop_index(&options)
                .await
                .expect("finish drop")
                .removed
        );
        assert!(!layout.credentials_key_path().exists());
        assert_eq!(
            std::fs::read(layout.authorization_path()).expect("consent"),
            b"consent"
        );
        assert!(
            !service
                .drop_index(&options)
                .await
                .expect("repeat drop")
                .removed
        );
    }

    #[tokio::test]
    async fn dropping_orphaned_index_storage_does_not_require_a_manifest() {
        let directory = tempdir().expect("workspace");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let home = layout.storage_dir().to_path_buf();
        let storage = home.join("index");
        std::fs::create_dir_all(&storage).expect("orphaned index");
        let service = WorkspaceIndexService::new();
        let options = InfoOptions {
            root: Some(directory.path().to_path_buf()),
            include_status: false,
            include_counts: false,
        };
        assert!(!home.join("manifest.json").exists());
        assert!(!layout.has_build_record().expect("build record"));
        assert!(
            service
                .drop_index(&options)
                .await
                .expect("drop orphaned storage")
                .removed
        );
        assert!(!storage.exists());
        assert!(
            !service
                .drop_index(&options)
                .await
                .expect("empty container is not an index")
                .removed
        );
    }

    #[tokio::test]
    async fn cancellation_discards_stage_and_normal_index_keeps_active_storage() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let options = empty_index_options(directory.path());
        service
            .index(&models, options.clone())
            .await
            .expect("initial index");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let active = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("manifest")
        .expect("active");
        let signal = tokio_util::sync::CancellationToken::new();
        signal.cancel();
        service
            .index(
                &models,
                IndexOptions {
                    rebuild: true,
                    signal: Some(signal),
                    ..options.clone()
                },
            )
            .await
            .expect_err("cancelled rebuild");
        assert_eq!(
            super::read_workspace_manifest(
                layout.storage_dir().parent().expect("source root"),
                &layout
            )
            .expect("manifest"),
            Some(active.clone())
        );
        assert!(active.layout().index_dir().exists());
        assert!(!layout.has_build_record().expect("build record"));
        let refresh = crate::pipelines::indexed_search::service::refresh_options(
            &crate::api::context::ContextOptions::default(),
            directory.path().to_path_buf(),
        );
        service
            .index(&models, refresh)
            .await
            .expect("ordinary refresh updates active index");
        let updated = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("manifest")
        .expect("active");
        assert_eq!(updated.storage_generation(), active.storage_generation());
        assert!(active.layout().index_dir().exists());
        service
            .index(
                &models,
                IndexOptions {
                    rebuild: true,
                    ..options
                },
            )
            .await
            .expect("fresh rebuild");
        let rebuilt = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("manifest")
        .expect("active");
        assert_ne!(rebuilt.storage_generation(), active.storage_generation());
        assert_eq!(rebuilt.layout().index_dir(), active.layout().index_dir());
        assert!(rebuilt.layout().index_dir().exists());
        models.close();
    }

    #[tokio::test]
    async fn model_cache_survives_switching_embedding_models() {
        let directory = tempdir().expect("workspace");
        let cache = directory.path().join("shared-models");
        std::fs::create_dir(&cache).expect("cached models");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let mut options = empty_index_options(directory.path());
        options.model_cache = Some(cache.clone());
        service
            .index(&models, options.clone())
            .await
            .expect("model A");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let active = super::read_workspace_manifest(directory.path(), &layout)
            .expect("read")
            .expect("workspace");
        options.rebuild = true;
        options.model_cache = None;
        options.embedding.as_mut().expect("model B").reference = "local/all-minilm-l6-v2".into();
        let expected =
            std::env::var_os("ZVEC_GREP_MODEL_CACHE").map_or_else(|| cache.clone(), PathBuf::from);
        assert_eq!(
            super::index_model_cache(&serde_json::json!({}), Some(&active), &options),
            Some(expected.clone()),
        );
        service
            .index(&models, options)
            .await
            .expect("rebuild with model B");
        let rebuilt = super::read_workspace_manifest(directory.path(), &layout)
            .expect("read")
            .expect("workspace");
        assert_eq!(
            super::index_model_cache(
                &serde_json::json!({}),
                Some(&rebuilt),
                &IndexOptions::default()
            ),
            Some(expected),
        );
        assert_eq!(rebuilt.model_cache_dir(), Some(cache.as_path()));
        let serialized = serde_json::to_value(&rebuilt).expect("manifest");
        assert_eq!(serialized["modelCacheDir"], serde_json::json!(cache));
        assert!(!serialized.to_string().contains("\"cacheDir\""));
        let cached_runtimes = models.snapshot().cached_runtimes;
        let query = crate::pipelines::indexed_search::service::acquire_search_model(
            &models,
            &rebuilt,
            &crate::api::context::ContextOptions::default(),
        )
        .expect("query uses shared cache");
        assert_eq!(models.snapshot().cached_runtimes, cached_runtimes);
        drop(query);
        models.close();
    }

    #[tokio::test]
    async fn model_preferences_save_index_changes_but_not_query_overrides() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(directory.path()))
            .await
            .expect("initial index");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let manifest = super::read_workspace_manifest(directory.path(), &layout)
            .expect("read")
            .expect("manifest");
        let request = crate::api::context::ContextOptions {
            device: Some(Device::Auto),
            model_cache: Some(directory.path().join("temporary-models")),
            ..Default::default()
        };
        let options = crate::pipelines::indexed_search::service::refresh_options(
            &request,
            directory.path().to_path_buf(),
        );
        service.index(&models, options).await.expect("refresh");
        let refreshed = super::read_workspace_manifest(directory.path(), &layout)
            .expect("read")
            .expect("manifest");
        assert_eq!(refreshed.index(), manifest.index());
        assert_eq!(refreshed.model_cache_dir(), manifest.model_cache_dir());
        service
            .index(
                &models,
                IndexOptions {
                    root: Some(directory.path().to_path_buf()),
                    device: Some(Device::Auto),
                    model_cache: Some(directory.path().join("saved-models")),
                    ..Default::default()
                },
            )
            .await
            .expect("explicit configuration update");
        let configured = super::read_workspace_manifest(directory.path(), &layout)
            .expect("read")
            .expect("manifest");
        assert_eq!(
            configured.storage_generation(),
            manifest.storage_generation()
        );
        let saved = serde_json::to_value(&configured).expect("manifest serialization");
        assert_eq!(
            saved["modelCacheDir"],
            serde_json::json!(directory.path().join("saved-models"))
        );
        for runtime in saved["index"]["descriptor"]["embeddingConfigs"]
            .as_object()
            .expect("runtimes")
            .values()
        {
            assert_eq!(runtime["device"], "auto");
            assert!(runtime.get("cacheDir").is_none());
        }
        let replacement = directory.path().join("replacement-models");
        service
            .index(
                &models,
                IndexOptions {
                    root: Some(directory.path().to_path_buf()),
                    model_cache: Some(replacement.clone()),
                    ..Default::default()
                },
            )
            .await
            .expect("replace saved cache preference");
        let replaced = super::read_workspace_manifest(directory.path(), &layout)
            .expect("read")
            .expect("manifest");
        assert_eq!(
            replaced.storage_generation(),
            configured.storage_generation()
        );
        assert_eq!(replaced.model_cache_dir(), Some(replacement.as_path()));
        models.close();
    }

    #[tokio::test]
    async fn abandoned_rebuild_does_not_change_normal_index_settings_or_storage() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let options = empty_index_options(directory.path());
        service
            .index(&models, options.clone())
            .await
            .expect("initial index");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let active = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("read")
        .expect("active");
        let mut target = build_target(&active);
        let mut globs = target.scan().globs().to_vec();
        globs.push("*.rs".into());
        target = crate::domain::Workspace::new(
            target.source_root(),
            target.layout().clone(),
            ScanRulesUpdate {
                globs: Some(globs),
                ..ScanRulesUpdate::default()
            }
            .apply(target.scan())
            .expect("scan rules"),
            target.index_version(),
            target.storage_generation().map(str::to_owned),
            target.created_epoch_ms(),
            target.updated_epoch_ms(),
            target.model_cache_dir().map(ToOwned::to_owned),
            target.index().clone(),
        )
        .expect("workspace");
        target = {
            let index = target.index().descriptor().expect("index");
            let reference = index.default_embedding_model().model().reference();
            let mut config = index.embedding_config(&reference).expect("runtime").clone();
            config.endpoint = Some("https://abandoned.test/embeddings".into());
            let index = crate::domain::IndexDescriptor::new(
                index.fts(),
                std::collections::BTreeMap::from([(reference, config)]),
                index.embedding_routes().clone(),
                index.default_embedding_model().clone(),
                index.graph(),
                index.image_indexing(),
            )
            .expect("descriptor");
            crate::domain::Workspace::new(
                target.source_root(),
                target.layout().clone(),
                target.scan().clone(),
                target.index_version(),
                target.storage_generation().map(str::to_owned),
                target.created_epoch_ms(),
                target.updated_epoch_ms(),
                target.model_cache_dir().map(ToOwned::to_owned),
                crate::domain::IndexState::Enabled(Box::new(index)),
            )
            .expect("workspace")
        };
        let abandoned = target;
        super::prepare_build(&abandoned).expect("crashed build");
        std::fs::write(
            abandoned
                .layout()
                .staged_index_dir()
                .join("unfinished-data"),
            "discard me",
        )
        .expect("unfinished build data");
        service
            .index(&models, options.clone())
            .await
            .expect("ordinary index uses active settings");
        let updated = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("read")
        .expect("active");
        assert_eq!(updated.storage_generation(), active.storage_generation());
        assert_eq!(updated.scan(), active.scan());
        assert_eq!(updated.index(), active.index());
        assert!(!abandoned.layout().staged_index_dir().exists());
        assert!(!layout.has_build_record().expect("build record"));
        models.close();
    }

    #[tokio::test]
    async fn explicit_rebuild_starts_over_after_a_completed_publication() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let options = empty_index_options(directory.path());
        service
            .index(&models, options.clone())
            .await
            .expect("initial index");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let active = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("read")
        .expect("active");
        let published = build_target(&active);
        super::prepare_build(&published).expect("build");
        crate::workspace::index::publish_build(published.clone(), super::epoch_millis())
            .expect("publish completed build");
        service
            .index(
                &models,
                IndexOptions {
                    rebuild: true,
                    ..options
                },
            )
            .await
            .expect("fresh explicit rebuild");
        let rebuilt = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("read")
        .expect("active");
        assert_ne!(rebuilt.storage_generation(), published.storage_generation());
        assert_eq!(active.layout().index_dir(), rebuilt.layout().index_dir());
        assert!(!published.layout().staged_index_dir().exists());
        assert!(rebuilt.layout().index_dir().exists());
        assert!(!layout.has_build_record().expect("build record"));
        models.close();
    }

    #[tokio::test]
    async fn failed_finalization_does_not_publish_an_incomplete_rebuild() {
        let directory = tempdir().expect("workspace");
        let mut service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let options = empty_index_options(directory.path());
        service
            .index(&models, options.clone())
            .await
            .expect("initial index");
        let root = super::resolve_directory(Some(directory.path())).expect("root");
        let layout = WorkspaceLayout::new(&root).expect("layout");
        let active = super::read_workspace_manifest(&root, &layout)
            .expect("manifest")
            .expect("active");
        service.fail_index_completion = true;
        let error = service
            .index(
                &models,
                IndexOptions {
                    rebuild: true,
                    ..options
                },
            )
            .await
            .expect_err("finalization fails");
        assert!(error.message().contains("finalization"));
        assert_eq!(
            super::read_workspace_manifest(&root, &layout).expect("manifest"),
            Some(active.clone())
        );
        assert!(active.layout().index_dir().exists());
        assert!(!layout.has_build_record().expect("build record"));
        // The unchanged active index does not need a query-driven refresh.
        assert!(
            !service
                .workspace_needs_refresh(
                    directory.path(),
                    &layout,
                    &super::LockWait::new(None, None).expect("wait"),
                    None,
                )
                .await
                .expect("refresh decision")
        );
        assert!(
            service
                .drop_index(&InfoOptions {
                    root: Some(directory.path().to_path_buf()),
                    include_status: false,
                    include_counts: false,
                })
                .await
                .expect("drop incomplete build")
                .removed
        );
        assert!(!layout.has_build_record().expect("build record"));
        assert!(!active.layout().index_dir().exists());
        models.close();
    }

    #[tokio::test]
    async fn cancelled_refresh_scan_releases_its_read_lock() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(directory.path()))
            .await
            .expect("initial index");
        let root = super::resolve_directory(Some(directory.path())).expect("root");
        let layout = WorkspaceLayout::new(&root).expect("layout");
        let signal = super::CancellationToken::new();
        signal.cancel();
        // Admission stays uncancelled so this exercises the scanner's token.
        let wait = super::LockWait::new(None, None).expect("wait");
        let error = service
            .workspace_needs_refresh(directory.path(), &layout, &wait, Some(signal))
            .await
            .expect_err("cancelled scan");
        assert_eq!(error.code(), crate::EngineError::CANCELLED);
        let _writer = super::LockWait::new(None, Some(0))
            .expect("immediate acquisition")
            .acquire(
                directory.path(),
                &layout,
                super::LockMode::Exclusive,
                "after cancelled scan",
            )
            .await
            .expect("scan releases its storage and read lock");
        models.close();
    }

    fn empty_index_options(root: &Path) -> IndexOptions {
        IndexOptions {
            root: Some(root.to_path_buf()),
            embedding: Some(EmbeddingModelSpec {
                reference: "local/potion-code-16m-v2".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Cpu,
            }),
            ..IndexOptions::default()
        }
    }

    #[tokio::test]
    async fn queued_key_cannot_follow_a_changed_workspace_endpoint() {
        let directory = tempdir().expect("workspace");
        let root = directory.path();
        let models = ModelRuntimeManager::new();
        let service = WorkspaceIndexService::new();
        let mut initial = empty_index_options(root);
        initial.embedding.as_mut().expect("model").reference = "qwen/text-embedding-v4".into();
        initial.endpoint = Some("https://first.test/embeddings".into());
        service.index(&models, initial.clone()).await.expect("seed");
        let queued = crate::workspace::location::prepare_index_request(IndexOptions {
            root: Some(root.to_owned()),
            api_key: Some("first-only".into()),
            ..Default::default()
        })
        .await
        .expect("queue key update");
        initial.endpoint = Some("https://second.test/embeddings".into());
        service
            .index(&models, initial)
            .await
            .expect("publish new destination");
        let error = service
            .index(&models, queued)
            .await
            .expect_err("changed destination");
        assert!(error.message().contains("destination changed"));
        models.close();
    }

    #[tokio::test]
    async fn official_qwen_models_reuse_only_official_workspace_keys() {
        use crate::models::{EmbeddingCatalogEntry, get_embedding_model_catalog_entry};
        let directory = tempdir().expect("workspace");
        let root = directory.path();
        let layout = WorkspaceLayout::new(root).expect("layout");
        let models = ModelRuntimeManager::new();
        let service = WorkspaceIndexService::new();
        let mut options = empty_index_options(root);
        options.api_key = Some("workspace-provider-key".into());
        for model in [
            "qwen/text-embedding-v4",
            "qwen/qwen3-vl-embedding",
            "qwen/text-embedding-v4",
        ] {
            let Some(EmbeddingCatalogEntry::Qwen(entry)) = get_embedding_model_catalog_entry(model)
            else {
                panic!("expected Qwen")
            };
            options.embedding.as_mut().expect("spec").reference = model.to_owned();
            options.endpoint = Some(entry.default_endpoint.to_owned());
            service
                .index(&models, options.clone())
                .await
                .expect("switch model");
            let workspace = super::read_workspace_manifest(root, &layout)
                .expect("manifest")
                .expect("workspace");
            let settings = workspace
                .index()
                .descriptor()
                .expect("descriptor")
                .embedding_config(model)
                .expect("model");
            let key = settings.api_key.as_ref().expect("saved key");
            assert_eq!(
                super::decrypt_api_key(key, &layout, model).expect("decrypt"),
                "workspace-provider-key"
            );
            options.api_key = None;
            options.rebuild = true;
        }
        options.embedding.as_mut().expect("spec").reference = "qwen/qwen3-vl-embedding".into();
        options.endpoint = Some("https://company.test/embeddings".into());
        service.index(&models, options).await.expect("no uploads");
        let workspace = super::read_workspace_manifest(root, &layout)
            .expect("manifest")
            .expect("workspace");
        let settings = workspace
            .index()
            .descriptor()
            .expect("descriptor")
            .embedding_config("qwen/qwen3-vl-embedding")
            .expect("vision");
        assert!(settings.api_key.is_none());
        models.close();
    }

    #[tokio::test]
    async fn image_keys_are_bound_to_one_remote_destination_even_without_image_work() {
        const VL: &str = "qwen/qwen3-vl-embedding";
        let directory = tempdir().expect("workspace");
        let root = directory.path();
        let models = ModelRuntimeManager::new();
        let service = WorkspaceIndexService::new();
        let mut options = empty_index_options(root);
        options.image_embedding = Some(VL.into());
        options.endpoint = Some("https://images.example.test/v1/embeddings".into());
        options.api_key = Some("image-secret".into());
        let layout = WorkspaceLayout::new(root).expect("layout");
        let image_config = || {
            let saved = super::read_workspace_manifest(root, &layout)
                .expect("manifest")
                .expect("workspace");
            let descriptor = saved.index().descriptor().expect("descriptor");
            assert!(
                descriptor
                    .embedding_config("local/potion-code-16m-v2")
                    .expect("local")
                    .api_key
                    .is_none()
            );
            descriptor.embedding_config(VL).expect("image").clone()
        };
        service
            .index(&models, options.clone())
            .await
            .expect("save image destination");
        let original = image_config();
        assert!(original.api_key.is_some());
        options.api_key = None;
        options.endpoint = None;
        service
            .index(&models, options.clone())
            .await
            .expect("refresh");
        assert_eq!(image_config(), original);
        options.endpoint = Some("https://other.example.test/v1/embeddings".into());
        let error = service
            .index(&models, options.clone())
            .await
            .expect_err("changing destination needs explicit credentials");
        assert!(error.message().contains("different endpoint"));
        assert_eq!(image_config(), original);
        options.runtime_api_key = Some("temporary".into());
        service
            .index(&models, options.clone())
            .await
            .expect("temporary credential for new destination");
        options.runtime_api_key = None;
        let changed = image_config();
        assert_eq!(changed.endpoint, options.endpoint);
        assert!(changed.api_key.is_none());
        for (endpoint, key, temporary) in [
            (options.endpoint.clone(), None, None),
            (None, Some("saved".into()), None),
            (None, None, Some("temporary".into())),
        ] {
            let mut request = options.clone();
            request.embedding.as_mut().expect("text").reference = "qwen/text-embedding-v4".into();
            request.endpoint = endpoint;
            request.api_key = key;
            request.runtime_api_key = temporary;
            request.rebuild = true;
            request.allow_remote = true;
            let error = service
                .index(&models, request)
                .await
                .expect_err("ambiguous destination");
            assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
            assert!(error.message().contains("two remote models"));
        }
        assert_eq!(image_config(), changed);
    }

    #[test]
    fn explicit_text_model_cannot_enable_images_or_replace_the_default() {
        for model in ["qwen/qwen3-vl-embedding", "local/embeddinggemma-2"] {
            let options = IndexOptions {
                text_embedding: Some(model.into()),
                ..IndexOptions::default()
            };
            for default in [Some("local/potion-code-16m-v2"), None] {
                let models =
                    super::resolve_collections(None, &options, default).expect("text only");
                assert_eq!(models.text, options.text_embedding);
                assert_eq!(models.image, None);
            }
        }
    }

    #[test]
    fn automatic_text_selection_accepts_a_device_alongside_remote_images() {
        let options = IndexOptions {
            device: Some(Device::Cpu),
            endpoint: Some("https://images.example.test/embeddings".into()),
            image_embedding: Some("qwen/qwen3-vl-embedding".into()),
            ..IndexOptions::default()
        };
        let models = super::resolve_collections(None, &options, None).expect("mixed routes");
        assert!(models.text.is_none());
        assert_eq!(models.image, options.image_embedding);
    }

    #[tokio::test]
    async fn runtime_settings_follow_active_local_and_remote_collections() {
        const LOCAL: &str = "local/embeddinggemma-2";
        const REMOTE: &str = "qwen/text-embedding-v4";
        let directory = tempdir().expect("workspace");
        let root = directory.path();
        let models = ModelRuntimeManager::new();
        let service = WorkspaceIndexService::new();
        let mut options = empty_index_options(root);
        options.embedding.as_mut().expect("default").reference = LOCAL.into();
        options.device = Some(Device::Cpu);
        options.endpoint = Some("https://text.example.test/v1/embeddings".into());
        let error = service
            .index(&models, options.clone())
            .await
            .expect_err("no remote model");
        assert!(
            error
                .to_string()
                .contains("endpoint requires a remote model")
        );
        // The default is remote but inactive. Only the text route may receive credentials.
        let unused = "qwen/qwen3-vl-embedding";
        options.embedding.as_mut().expect("default").reference = unused.into();
        options.text_embedding = Some(REMOTE.into());
        options.image_embedding = Some(LOCAL.into());
        options.api_key = Some("text-secret".into());
        service
            .index(&models, options)
            .await
            .expect("remote text and local images");
        let layout = WorkspaceLayout::new(root).expect("layout");
        let saved = super::read_workspace_manifest(root, &layout)
            .expect("manifest")
            .expect("workspace");
        let descriptor = saved.index().descriptor().expect("descriptor");
        let fallback = descriptor.embedding_config(unused).expect("default");
        assert!(fallback.api_key.is_none() && fallback.endpoint.is_none());
        let local = descriptor.embedding_config(LOCAL).expect("local");
        assert_eq!(local.device, Some(Device::Cpu));
        assert!(local.api_key.is_none() && local.endpoint.is_none());
        let remote = descriptor.embedding_config(REMOTE).expect("remote");
        assert!(remote.device.is_none());
        assert!(remote.api_key.is_some());
        assert_eq!(
            remote.endpoint.as_deref(),
            Some("https://text.example.test/v1/embeddings")
        );
    }

    #[tokio::test]
    async fn image_override_persists_until_default_inheritance_is_restored() {
        const VL: &str = "qwen/qwen3-vl-embedding";
        let directory = tempdir().expect("workspace");
        let root = directory.path();
        let models = ModelRuntimeManager::new();
        let service = WorkspaceIndexService::new();
        let mut options = empty_index_options(root);
        let layout = WorkspaceLayout::new(root).expect("layout");
        let binding = || {
            let saved = super::read_workspace_manifest(root, &layout).expect("manifest");
            super::effective_models(saved.as_ref(), &IndexOptions::default())
                .expect("effective models")
                .image
        };
        for model in [VL, "local/embeddinggemma-2"] {
            let mut shared = options.clone();
            shared.embedding.as_mut().expect("model").reference = model.into();
            if model == VL {
                shared.api_key = Some("test-credential".into());
                shared.allow_remote = true;
            }
            let acquired = super::acquire_index_models(
                &models,
                None,
                &shared,
                &super::effective_models(None, &shared).expect("effective models"),
                crate::domain::FtsConfig::default(),
                false,
            )
            .expect("embedding metadata");
            assert_eq!(acquired.descriptor.content_indexes().len(), 2);
            assert_eq!(acquired.runtimes.len(), 1);
        }
        options.image_embedding = Some("local/potion-code-16m-v2".into());
        let error = service
            .index(&models, options.clone())
            .await
            .expect_err("not an image model");
        assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
        options.image_embedding = Some(VL.into());
        service
            .index(&models, options.clone())
            .await
            .expect("no pixels require no credentials");
        assert_eq!(binding().as_deref(), Some(VL));
        options.image_embedding = None;
        for rebuild in [false, true] {
            options.rebuild = rebuild;
            service
                .index(&models, options.clone())
                .await
                .expect("preserve image binding");
            assert_eq!(binding().as_deref(), Some(VL));
        }
        options.rebuild = false;
        options.image_embedding = Some("default".into());
        let error = service
            .index(&models, options.clone())
            .await
            .expect_err("rebuild required");
        assert!(error.help().is_some_and(|help| help.contains("--rebuild")));
        assert_eq!(binding().as_deref(), Some(VL));
        options.rebuild = true;
        service
            .index(&models, options)
            .await
            .expect("return to text-only default");
        assert_eq!(binding(), None);
    }

    #[tokio::test]
    async fn auto_code_filter_shares_one_walk_and_skips_unneeded_analysis() {
        use std::sync::{Arc, Mutex};
        use zg_host_native::{
            HostError, NativeScanner, ReadBatchRequest, ScanRequest, ScanSnapshot, SourceFile,
            TaskControl, WorkspaceScannerPort,
        };

        #[derive(Default)]
        struct Walks(Mutex<Vec<bool>>);

        #[async_trait::async_trait]
        impl WorkspaceScannerPort for Walks {
            async fn discover(
                &self,
                request: &ScanRequest,
                control: &TaskControl,
            ) -> Result<ScanSnapshot, HostError> {
                // Only analysis runs before the staged index has been prepared.
                let layout = WorkspaceLayout::new(&request.roots[0].path).expect("layout");
                self.0
                    .lock()
                    .expect("walks")
                    .push(layout.has_build_record().expect("build record"));
                NativeScanner::new().discover(request, control).await
            }

            async fn read_batch(
                &self,
                request: &ReadBatchRequest,
                control: &TaskControl,
            ) -> Result<Vec<SourceFile>, HostError> {
                NativeScanner::new().read_batch(request, control).await
            }
        }

        let walks = Arc::new(Walks::default());
        let mut service = WorkspaceIndexService::new();
        service.scanner = walks.clone();
        let models = ModelRuntimeManager::new();
        for (filters, opt_out, automatic_model, preflight, expect_analysis) in [
            (vec!["lowercase"], false, false, false, true),
            (vec!["lowercase"], false, true, false, true),
            (vec!["lowercase"], false, true, true, false),
            (vec!["lowercase"], false, false, true, false),
            (vec!["lowercase", "code"], false, false, false, false),
            (vec!["lowercase"], true, false, false, false),
        ] {
            let root = tempdir().expect("workspace");
            std::fs::write(root.path().join("lib.rs"), "  \n").expect("code");
            let mut options = empty_index_options(root.path());
            options.fts = Some(
                crate::domain::FtsConfigUpdate::new(
                    None,
                    Some(filters.iter().copied().map(String::from).collect()),
                    None,
                )
                .expect("filter override"),
            );
            options.auto_code_filter = opt_out.then_some(false);
            if automatic_model {
                options.embedding = None;
            }
            if preflight {
                options.embedding_default = Some(
                    super::resolve_index_embedding(IndexOptions {
                        embedding: None,
                        ..options.clone()
                    })
                    .await
                    .expect("preflight"),
                );
            }
            let result = service.index(&models, options).await.expect("build");
            assert_eq!(result.files_scanned, 1);
            assert_eq!(
                !result.warnings.is_empty(),
                !opt_out && !filters.contains(&"code")
            );
            assert_eq!(
                std::mem::take(&mut *walks.0.lock().expect("walks")),
                [!expect_analysis],
                "{filters:?} opt_out={opt_out} automatic_model={automatic_model} preflight={preflight}"
            );
        }
    }

    mod query_status {
        mod shared_scanner;

        use std::{
            fs::File,
            path::{Path, PathBuf},
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            time::Duration,
        };
        use tempfile::tempdir;
        use tokio::sync::Notify;
        use zg_host_native::{
            HostError, NativeScanner, ReadBatchRequest, ScanRequest, ScanSnapshot, SourceFile,
            TaskControl, WorkspaceScannerPort,
        };

        use super::{
            ModelRuntimeManager, WorkspaceIndexService, WorkspaceLayout, empty_index_options,
        };
        use crate::api::{
            context::{
                ContextOptions,
                options::{ContextRoute, ContextRouteMode},
            },
            index::progress::IndexProgressReporter,
        };
        use crate::{
            domain::{
                Content,
                model::{EmbeddingModelInfo, EmbeddingResult},
            },
            models::{
                EmbeddingConcurrencyDefaults, EmbeddingOptions, EmbeddingPrepareOptions, ModelError,
            },
            pipelines::{
                indexed_search::service::context,
                indexing::pipeline::{IndexEmbeddingRuntime, IndexingContext, index_workspace},
            },
            storage::{IndexStore, types::WorkspaceIndexStorageOptions},
            workspace::{
                lock::{LockMode, LockWait},
                manifest::read_workspace_manifest,
            },
        };

        #[derive(Default)]
        struct GatedScanner {
            storage_lock: Option<File>,
            entered: Notify,
            release: Notify,
        }

        #[async_trait::async_trait]
        impl WorkspaceScannerPort for GatedScanner {
            async fn discover(
                &self,
                request: &ScanRequest,
                control: &TaskControl,
            ) -> Result<ScanSnapshot, HostError> {
                let scanner = NativeScanner::new();
                // Dispatch the real walk before signaling entry, then let the test
                // control when discovery may return.
                let (snapshot, ()) = tokio::join!(biased; scanner.discover(request, control), async {
                    if let Some(lock) = &self.storage_lock {
                        lock.unlock().expect("allow index open");
                    }
                    self.entered.notify_one();
                    self.release.notified().await;
                });
                snapshot
            }

            async fn read_batch(
                &self,
                request: &ReadBatchRequest,
                control: &TaskControl,
            ) -> Result<Vec<SourceFile>, HostError> {
                NativeScanner::new().read_batch(request, control).await
            }
        }

        fn inspected_fts(root: &Path) -> ContextOptions {
            ContextOptions {
                root: Some(root.to_path_buf()),
                auto_update: false,
                inspect_index_status: true,
                routes: vec![ContextRoute {
                    mode: ContextRouteMode::Fts,
                    query: "needle".into(),
                }],
                ..ContextOptions::default()
            }
        }

        #[tokio::test]
        async fn direct_query_opens_and_releases_index_during_status_discovery() {
            let directory = tempdir().expect("workspace");
            let root = directory.path();
            let mut service = WorkspaceIndexService::new();
            let models = ModelRuntimeManager::new();
            service
                .index(&models, empty_index_options(root))
                .await
                .expect("initial index");
            std::fs::write(root.join("added.txt"), "new file").expect("workspace drift");
            let layout = WorkspaceLayout::new(root).expect("layout");
            let storage_lock = File::options()
                .read(true)
                .write(true)
                .open(layout.index_dir().join("storage.lock"))
                .expect("index lock");
            storage_lock.try_lock().expect("prevent early index open");
            let scanner = Arc::new(GatedScanner {
                storage_lock: Some(storage_lock),
                ..GatedScanner::default()
            });
            service.scanner = scanner.clone();
            let options = inspected_fts(root);
            let query = context(&service, &models, &options, None, None);
            let writer = async {
                scanner.entered.notified().await;
                let _writer = LockWait::new(None, None)?
                    .acquire(root, &layout, LockMode::Exclusive, "queued writer")
                    .await?;
                scanner.release.notify_one();
                Ok(())
            };
            let operations = Box::pin(async { tokio::try_join!(biased; query, writer) });
            let (result, ()) = tokio::time::timeout(Duration::from_secs(30), operations)
                .await
                .expect("writer admitted while discovery is paused")
                .expect("query and writer");
            let status = result.indexing.expect("observed drift");
            assert_eq!(
                (status.state.as_str(), status.completed, status.total),
                ("idle", Some(0), Some(1))
            );
        }

        struct FixtureEmbedding(EmbeddingModelInfo);

        #[async_trait::async_trait]
        impl IndexEmbeddingRuntime for FixtureEmbedding {
            fn info(&self) -> &EmbeddingModelInfo {
                &self.0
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
                let dims = self.0.dimension();
                Ok(EmbeddingResult {
                    vectors: contents.iter().map(|_| vec![1.0; dims]).collect(),
                    truncated: Vec::new(),
                })
            }
        }

        struct ResavingScanner {
            note: PathBuf,
            second_edit: &'static str,
            reads: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl WorkspaceScannerPort for ResavingScanner {
            async fn discover(
                &self,
                request: &ScanRequest,
                control: &TaskControl,
            ) -> Result<ScanSnapshot, HostError> {
                let snapshot = NativeScanner::new().discover(request, control).await?;
                // Simulate a second save landing between discovery and hash verification.
                std::fs::write(&self.note, self.second_edit).expect("concurrent save");
                Ok(snapshot)
            }

            async fn read_batch(
                &self,
                request: &ReadBatchRequest,
                control: &TaskControl,
            ) -> Result<Vec<SourceFile>, HostError> {
                self.reads.fetch_add(1, Ordering::AcqRel);
                NativeScanner::new().read_batch(request, control).await
            }
        }

        #[tokio::test]
        async fn direct_query_retains_hits_and_stale_status_when_modified_file_is_resaved() {
            let directory = tempdir().expect("workspace");
            let root = directory.path();
            let note = root.join("notes.md");
            let mut service = WorkspaceIndexService::new();
            let models = ModelRuntimeManager::new();
            service
                .index(&models, empty_index_options(root))
                .await
                .expect("empty index");
            std::fs::write(root.join("main.rs"), "fn needle() {}\n").expect("source");
            std::fs::write(&note, "initial\n").expect("note");
            let layout = WorkspaceLayout::new(root).expect("layout");
            let workspace = read_workspace_manifest(root, &layout)
                .expect("manifest")
                .expect("workspace");
            let descriptor = workspace.index().descriptor().expect("descriptor");
            let model_info = descriptor.default_embedding_model().clone();
            let storage = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
                fts: descriptor.fts(),
                graph_enabled: false,
                storage_path: workspace.layout().index_dir().to_path_buf(),
                indexes: descriptor.content_indexes(),
            })
            .expect("seed storage");
            let model = FixtureEmbedding(model_info);
            let native_scanner = NativeScanner::new();
            let indexed = index_workspace(&IndexingContext {
                workspace: &workspace,
                storage: &storage,
                scanner: &native_scanner,
                extractor: &crate::extraction::ExtractionService::default(),
                embedding_models: &[&model],
                embedding_concurrency: None,
                on_progress: None,
                signal: None,
                changes: &[],
            })
            .await
            .expect("seed index");
            assert_eq!((indexed.files_added, indexed.files_failed), (2, 0));
            storage.close().expect("close seed storage");

            std::fs::write(&note, "first edit\n").expect("first edit");
            let scanner = Arc::new(ResavingScanner {
                note,
                second_edit: "longer second edit\n",
                reads: AtomicUsize::new(0),
            });
            service.scanner = scanner.clone();
            let options = inspected_fts(root);
            let result = context(&service, &models, &options, None, None)
                .await
                .expect("query must keep hits across concurrent save");
            assert_eq!(scanner.reads.load(Ordering::Acquire), 1);
            assert_eq!(
                result
                    .items
                    .iter()
                    .map(|item| item.relative_path.as_path())
                    .collect::<Vec<_>>(),
                vec![Path::new("main.rs")]
            );
            let status = result.indexing.expect("stale index status");
            assert_eq!(result.freshness.as_deref(), Some("possibly_stale"));
            assert_eq!(
                (status.state.as_str(), status.completed, status.total),
                ("idle", Some(1), Some(2))
            );
        }

        #[tokio::test]
        async fn incremental_writer_publishes_while_borrowing_query_scans() {
            let directory = tempdir().expect("workspace");
            let root = directory.path();
            let models = ModelRuntimeManager::new();
            let mut updating = WorkspaceIndexService::new();
            updating
                .index(&models, empty_index_options(root))
                .await
                .expect("initial index");

            // Both services see the same writer registration. Pause their walks independently.
            let mut querying = updating.clone();
            let update_scan = Arc::new(GatedScanner::default());
            let status_scan = Arc::new(GatedScanner::default());
            updating.scanner = update_scan.clone();
            querying.scanner = status_scan.clone();

            let layout = WorkspaceLayout::new(root).expect("layout");
            let mut update_options = empty_index_options(root);
            update_options.scan.include_hidden = Some(true);
            let publish = async {
                updating.index(&models, update_options).await?;
                let workspace =
                    read_workspace_manifest(root, &layout)?.expect("published workspace");
                assert!(
                    workspace.scan().include_hidden(),
                    "incremental settings published"
                );
                let _next_writer = LockWait::new(None, Some(0))?
                    .acquire(root, &layout, LockMode::Exclusive, "after publication")
                    .await?;
                status_scan.release.notify_one();
                Ok(())
            };
            let options = inspected_fts(root);
            let query = async {
                update_scan.entered.notified().await;
                context(&querying, &models, &options, None, None).await
            };
            let resume_update = async {
                status_scan.entered.notified().await;
                update_scan.release.notify_one();
                Ok(())
            };
            let operations = Box::pin(async { tokio::try_join!(publish, query, resume_update) });
            let ((), result, ()) = tokio::time::timeout(Duration::from_secs(30), operations)
                .await
                .expect("incremental writer publishes while status discovery is paused")
                .expect("update and query");
            assert_eq!(result.indexing.expect("borrowed writer").state, "running");
        }
    }

    /// Reads the saved graph switch the way production does: from the published
    /// index descriptor, which is its only home.
    fn graph_indexing_enabled(workspace: &Workspace) -> bool {
        workspace
            .index()
            .descriptor()
            .is_some_and(IndexDescriptor::graph)
    }

    #[tokio::test]
    async fn workspace_setting_controls_graph_writes_and_cached_and_uncached_reads() {
        use crate::api::relationships::{Direction, RelationshipOptions};
        for graph_enabled in [false, true] {
            let directory = tempdir().expect("workspace");
            let engine = crate::ZvecGrep::new();
            engine
                .index(IndexOptions {
                    graph_indexing: Some(graph_enabled),
                    ..empty_index_options(directory.path())
                })
                .await
                .expect("index empty workspace");
            let layout = WorkspaceLayout::new(directory.path()).expect("layout");
            let workspace = super::read_workspace_manifest(directory.path(), &layout)
                .expect("manifest")
                .expect("published index");
            assert_eq!(
                workspace
                    .layout()
                    .index_dir()
                    .join("graph/graph.sqlite")
                    .exists(),
                graph_enabled
            );
            for cached in [false, true] {
                if cached {
                    engine.enable_read_session_cache().expect("enable cache");
                }
                for direction in [Direction::In, Direction::Out] {
                    let result = engine
                        .relationships(
                            direction,
                            RelationshipOptions {
                                root: Some(directory.path().to_path_buf()),
                                symbol: "missing".into(),
                                ..RelationshipOptions::default()
                            },
                        )
                        .await;
                    if graph_enabled {
                        let result = result.expect("enabled graph read");
                        assert!(result.matches.is_empty());
                        assert!(result.suggestions.is_empty());
                    } else {
                        let error = result.expect_err("disabled graph read");
                        assert_eq!(error.code(), crate::EngineError::UNSUPPORTED);
                        assert!(
                            error
                                .help()
                                .is_some_and(|help| help.contains("zg --index --rebuild --graph"))
                        );
                    }
                }
            }
            engine.close();
        }
    }

    #[tokio::test]
    async fn automatic_refresh_does_not_create_a_missing_index() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let refresh = crate::pipelines::indexed_search::service::refresh_options(
            &crate::api::context::ContextOptions::default(),
            directory.path().to_path_buf(),
        );
        let error = service
            .index(&models, refresh)
            .await
            .expect_err("refresh needs an existing index");
        assert_eq!(error.code(), crate::EngineError::NOT_FOUND);
        assert!(!directory.path().join(".zvec-grep").exists());
        models.close();
    }

    #[tokio::test]
    async fn automatic_refresh_rechecks_index_after_waiting_for_a_writer() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(directory.path()))
            .await
            .expect("initial index");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let writer = super::LockWait::new(None, None)
            .expect("lock wait")
            .acquire(
                directory.path(),
                &layout,
                super::LockMode::Exclusive,
                "fixture writer",
            )
            .await
            .expect("hold writer admission");
        let options = crate::pipelines::indexed_search::service::refresh_options(
            &crate::api::context::ContextOptions::default(),
            directory.path().to_path_buf(),
        );
        let refresh = service.index(&models, options);
        tokio::pin!(refresh);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), refresh.as_mut())
                .await
                .is_err(),
            "refresh must wait for the writer"
        );
        std::fs::remove_dir_all(layout.storage_dir()).expect("delete queued refresh's index");
        drop(writer);

        let error = refresh.await.expect_err("index disappeared while queued");
        assert_eq!(error.code(), crate::EngineError::NOT_FOUND);
        assert!(!layout.manifest_path().exists());
        models.close();
    }

    #[tokio::test]
    async fn unrelated_workspaces_can_share_a_directory_name() {
        let directory = tempdir().expect("workspaces");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        for parent in ["first", "second"] {
            let root = directory.path().join(parent).join("docs");
            std::fs::create_dir_all(&root).expect("workspace directory");
            service
                .index(&models, empty_index_options(&root))
                .await
                .expect("unrelated docs workspace is addressed by its root");
            let info = service
                .info(InfoOptions {
                    root: Some(root.clone()),
                    include_status: false,
                    include_counts: false,
                })
                .await
                .expect("workspace info");
            let workspace = info.workspace_index.expect("workspace index");
            assert_eq!(workspace.root, root.canonicalize().expect("canonical root"));
        }
        models.close();
    }

    async fn assert_nested_index_keeps_parent(model: &str, rebuild: bool) {
        let directory = tempdir().expect("nested workspaces");
        let root = std::fs::canonicalize(directory.path()).expect("parent root");
        let child = root.join("sub");
        std::fs::create_dir(root.join("docs")).expect("parent sources");
        std::fs::create_dir_all(child.join("src")).expect("child sources");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let mut parent_options = empty_index_options(&root);
        parent_options.embedding.as_mut().expect("model").reference =
            "local/potion-retrieval-32m".into();
        parent_options.scan.globs = Some(vec!["docs/**".into()]);
        service
            .index(&models, parent_options)
            .await
            .expect("parent index");
        let parent_layout = WorkspaceLayout::new(&root).expect("layout");
        let parent_home = parent_layout.storage_dir().to_path_buf();
        let parent_bytes =
            std::fs::read(parent_home.join("manifest.json")).expect("parent manifest");
        let parent = super::read_workspace_manifest(
            parent_layout.storage_dir().parent().expect("source root"),
            &parent_layout,
        )
        .expect("manifest read")
        .expect("parent manifest");
        assert_eq!(
            service
                .info(InfoOptions {
                    root: Some(child.clone()),
                    include_status: false,
                    include_counts: false,
                })
                .await
                .expect("ancestor info")
                .root,
            root
        );

        let mut options = empty_index_options(&child);
        options.embedding.as_mut().expect("model").reference = model.into();
        options.scan.globs = Some(vec!["src/**".into()]);
        options.rebuild = rebuild;
        service
            .index(&models, options)
            .await
            .expect("independent child index");
        let child_layout = WorkspaceLayout::new(&child).expect("layout");
        let indexed = super::read_workspace_manifest(
            child_layout.storage_dir().parent().expect("source root"),
            &child_layout,
        )
        .expect("child manifest read")
        .expect("child owns its manifest");
        assert_eq!(
            indexed.source_root(),
            child.canonicalize().expect("child root")
        );
        assert_eq!(
            indexed
                .index()
                .descriptor()
                .map(crate::domain::IndexDescriptor::default_embedding_model)
                .expect("child model")
                .model()
                .reference(),
            model
        );
        assert_eq!(
            indexed.scan().globs(),
            vec![crate::domain::GlobRule::from("src/**")]
        );
        assert_eq!(
            std::fs::read(parent_home.join("manifest.json")).expect("parent manifest"),
            parent_bytes
        );
        assert!(
            super::directory_exists(parent.layout().index_dir()).expect("parent storage remains")
        );
        assert_eq!(
            service
                .info(InfoOptions {
                    root: Some(child.clone()),
                    include_status: true,
                    include_counts: false,
                })
                .await
                .expect("child info")
                .root,
            child
        );

        let mut incompatible = empty_index_options(&child);
        incompatible.embedding.as_mut().expect("model").reference =
            if model == "local/potion-retrieval-32m" {
                "local/potion-code-16m-v2".into()
            } else {
                "local/potion-retrieval-32m".into()
            };
        service
            .index(&models, incompatible)
            .await
            .expect_err("existing child model still requires rebuild");
        models.close();
    }

    #[tokio::test]
    async fn nested_index_with_same_model_keeps_parent() {
        assert_nested_index_keeps_parent("local/potion-retrieval-32m", false).await;
    }

    #[tokio::test]
    async fn nested_index_with_different_model_does_not_require_rebuild() {
        assert_nested_index_keeps_parent("local/potion-code-16m-v2", false).await;
    }

    #[tokio::test]
    async fn nested_index_rebuild_keeps_parent() {
        assert_nested_index_keeps_parent("local/potion-code-16m-v2", true).await;
    }

    #[tokio::test]
    async fn dropping_a_deleted_source_directory_reports_missing_without_recreating_it() {
        let directory = tempdir().expect("workspace roots");
        let deleted = directory.path().join("deleted");
        let replacement = directory.path().join("replacement");
        std::fs::create_dir(&deleted).expect("original root");
        std::fs::create_dir(&replacement).expect("replacement root");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&deleted))
            .await
            .expect("original workspace index");
        std::fs::remove_dir_all(&deleted).expect("source directory deleted externally");
        let options = InfoOptions {
            root: Some(deleted.clone()),
            include_status: false,
            include_counts: false,
        };
        for _ in 0..2 {
            let error = service
                .drop_index(&options)
                .await
                .expect_err("source directory is missing");
            assert_eq!(error.code(), crate::EngineError::NOT_FOUND);
            assert!(!deleted.exists());
        }
        service
            .index(&models, empty_index_options(&replacement))
            .await
            .expect("replacement workspace has its own index");
        models.close();
    }

    #[tokio::test]
    async fn dropping_a_moved_workspace_removes_its_local_index() {
        let directory = tempdir().expect("workspace roots");
        let original = directory.path().join("original");
        let moved = directory.path().join("moved");
        let replacement = directory.path().join("replacement");
        std::fs::create_dir(&original).expect("original root");
        std::fs::create_dir(&replacement).expect("replacement root");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&original))
            .await
            .expect("original workspace index");
        std::fs::rename(&original, &moved).expect("move without reopening index");
        assert!(
            service
                .drop_index(&InfoOptions {
                    root: Some(moved.clone()),
                    include_status: false,
                    include_counts: false,
                })
                .await
                .expect("drop moved workspace")
                .removed
        );
        assert!(!moved.join(".zvec-grep/manifest.json").exists());

        service
            .index(&models, empty_index_options(&replacement))
            .await
            .expect("another root can be indexed");
        models.close();
    }

    #[tokio::test]
    async fn retry_without_a_manifest_preserves_a_preexisting_index() {
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        for had_index in [false, true] {
            let directory = tempdir().expect("workspace");
            let root = directory.path();
            let options = empty_index_options(root);
            service
                .index(&models, options.clone())
                .await
                .expect("fixture index");
            let layout = WorkspaceLayout::new(root).expect("layout");
            let active = super::read_workspace_manifest(root, &layout)
                .expect("read manifest")
                .expect("active index");
            std::fs::remove_file(layout.manifest_path()).expect("remove manifest");
            let marker = layout.index_dir().join("original");
            if had_index {
                std::fs::write(&marker, b"old index").expect("mark orphaned index");
            } else {
                super::IndexStore::delete(layout.index_dir()).expect("simulate first build");
            }
            super::prepare_build(&build_target(&active)).expect("start interrupted build");

            let retry = service.index(&models, options).await;
            if had_index {
                let error = retry.expect_err("replacing the orphaned index requires --rebuild");
                assert_eq!(error.code(), crate::EngineError::INDEX_INCOMPATIBLE);
                assert!(marker.exists());
                assert!(!layout.has_manifest().expect("manifest"));
            } else {
                retry.expect("retry interrupted first build");
                assert!(layout.has_manifest().expect("manifest"));
            }
        }
        models.close();
    }

    #[tokio::test]
    async fn copied_pending_first_build_uses_its_root_without_changing_the_original() {
        let directory = tempdir().expect("workspace roots");
        let original = directory.path().join("original");
        let copy = directory.path().join("copy");
        std::fs::create_dir(&original).expect("original root");
        std::fs::create_dir_all(copy.join(".zvec-grep/temp")).expect("copy home");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(&original))
            .await
            .expect("create workspace fixture");
        let layout = WorkspaceLayout::new(&original).expect("layout");
        let home = layout.storage_dir().to_path_buf();
        let manifest = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("read")
        .expect("manifest");
        super::prepare_build(&build_target(&manifest)).expect("simulate crashed first build");
        std::fs::remove_file(home.join("manifest.json")).expect("unpublished fixture");
        let original_build = original.join(".zvec-grep/temp/build.json");
        let original_bytes = std::fs::read(&original_build).expect("original pending build");
        assert!(!original.join(".zvec-grep/manifest.json").exists());
        std::fs::copy(&original_build, copy.join(".zvec-grep/temp/build.json"))
            .expect("copy pending metadata");
        service
            .index(&models, empty_index_options(&copy))
            .await
            .expect("a copy is addressed by its own root");
        let copied =
            super::read_workspace_manifest(&copy, &WorkspaceLayout::new(&copy).expect("layout"))
                .expect("copied manifest")
                .expect("published copy");
        assert_eq!(
            copied.source_root(),
            copy.canonicalize().expect("copy root")
        );
        assert_eq!(
            std::fs::read(original_build).expect("original build unchanged"),
            original_bytes
        );
        models.close();
    }

    #[tokio::test]
    async fn index_normalizes_requested_ignore_paths_before_saving() {
        let directory = tempdir().expect("workspace");
        let root = directory.path().join("source");
        std::fs::create_dir_all(root.join("config")).expect("source directory");
        let root = root.canonicalize().expect("source root");
        let external = root.parent().expect("parent").join("external.ignore");
        std::fs::write(&external, "").expect("external rules");
        std::fs::write(root.join("config/rules.ignore"), "*\n").expect("internal rules");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        service
            .index(
                &models,
                IndexOptions {
                    scan: ScanRulesUpdate {
                        ignore_files: Some(vec![
                            "../external.ignore".into(),
                            root.join("config/rules.ignore"),
                            "missing.ignore".into(),
                            "../missing.ignore".into(),
                        ]),
                        ..ScanRulesUpdate::default()
                    },
                    ..empty_index_options(&root)
                },
            )
            .await
            .expect("index with normalized ignore paths");
        let layout = WorkspaceLayout::new(&root).expect("layout");
        let manifest = super::read_workspace_manifest(&root, &layout)
            .expect("read manifest")
            .expect("published workspace");
        let missing_external = external.with_file_name("missing.ignore");
        assert_eq!(
            manifest.scan().ignore_files().collect::<Vec<_>>(),
            [
                external.as_path(),
                Path::new("config/rules.ignore"),
                Path::new("missing.ignore"),
                missing_external.as_path(),
            ]
        );
        models.close();
    }

    #[tokio::test]
    async fn zero_size_limit_persists_and_indexes_no_files() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("source.txt"), "source text").expect("source file");
        std::fs::write(directory.path().join("empty.txt"), "").expect("empty file");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let result = service
            .index(
                &models,
                IndexOptions {
                    scan: ScanRulesUpdate {
                        max_file_size_bytes: Some(Some(0)),
                        ..ScanRulesUpdate::default()
                    },
                    ..empty_index_options(directory.path())
                },
            )
            .await
            .expect("index with zero size limit");
        assert_eq!(result.files_added, 0);
        assert_eq!(result.files_failed, 0);
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let manifest = super::read_workspace_manifest(directory.path(), &layout)
            .expect("read manifest")
            .expect("published workspace");
        assert_eq!(manifest.scan().max_file_size_bytes(), Some(0));
        let result = service
            .index(&models, empty_index_options(directory.path()))
            .await
            .expect("reuse saved zero limit");
        assert_eq!(result.files_added, 0);
        assert_eq!(result.files_failed, 0);
        models.close();
    }

    // One workspace has to be walked through reject, apply, reject, apply to
    // prove the published index survives each rejected switch.
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn graph_indexing_switch_requires_an_explicit_rebuild() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let published = |layout: &WorkspaceLayout| {
            super::read_workspace_manifest(
                layout.storage_dir().parent().expect("source root"),
                layout,
            )
            .expect("manifest read")
            .expect("published workspace")
        };

        service
            .index(&models, empty_index_options(directory.path()))
            .await
            .expect("initial index");
        let initial = published(&layout);
        assert!(
            !graph_indexing_enabled(&initial),
            "graph indexing stays off unless the request asks for it"
        );
        assert!(
            !layout.index_dir().join("graph").exists(),
            "a graph-free workspace must not create graph storage"
        );

        // An ordinary refresh keeps the saved setting, so it does not rebuild.
        service
            .index(&models, empty_index_options(directory.path()))
            .await
            .expect("refresh");
        let refreshed = published(&layout);
        assert_eq!(refreshed.storage_generation(), initial.storage_generation());
        assert!(!graph_indexing_enabled(&refreshed));

        // Flipping the switch is a configuration change, not a refresh: without
        // an explicit rebuild it is rejected and the published index is kept.
        let error = service
            .index(
                &models,
                IndexOptions {
                    graph_indexing: Some(true),
                    ..empty_index_options(directory.path())
                },
            )
            .await
            .expect_err("enabling graph indexing needs an explicit rebuild");
        assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
        assert!(
            error
                .message()
                .contains("graph indexing would change from disabled to enabled"),
            "{}",
            error.message()
        );
        assert_eq!(
            error.help(),
            Some("Rebuild the index with `zg --index --rebuild --graph`.")
        );
        let rejected = published(&layout);
        assert!(
            !graph_indexing_enabled(&rejected),
            "the saved switch stays off"
        );
        assert_eq!(
            rejected.storage_generation(),
            initial.storage_generation(),
            "a rejected switch must not replace the published index"
        );
        assert!(!layout.index_dir().join("graph").exists());

        // The explicit rebuild applies the switch; a graph only describes the
        // files indexed alongside it, so the generation changes.
        service
            .index(
                &models,
                IndexOptions {
                    graph_indexing: Some(true),
                    rebuild: true,
                    ..empty_index_options(directory.path())
                },
            )
            .await
            .expect("enable graph indexing");
        let enabled = published(&layout);
        assert!(graph_indexing_enabled(&enabled));
        assert_ne!(enabled.storage_generation(), initial.storage_generation());
        assert!(
            layout.index_dir().join("graph").exists(),
            "an enabled workspace keeps graph storage"
        );

        // The reverse direction is rejected the same way and keeps the graph.
        let error = service
            .index(
                &models,
                IndexOptions {
                    graph_indexing: Some(false),
                    ..empty_index_options(directory.path())
                },
            )
            .await
            .expect_err("disabling graph indexing needs an explicit rebuild");
        assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
        assert!(
            error
                .message()
                .contains("graph indexing would change from enabled to disabled"),
            "{}",
            error.message()
        );
        assert_eq!(
            error.help(),
            Some("Rebuild the index with `zg --index --rebuild`.")
        );
        let still_enabled = published(&layout);
        assert!(
            graph_indexing_enabled(&still_enabled),
            "the saved switch stays on"
        );
        assert_eq!(
            still_enabled.storage_generation(),
            enabled.storage_generation(),
            "a rejected switch must not replace the published index"
        );
        assert!(layout.index_dir().join("graph").exists());

        // Disabling with an explicit rebuild drops the stale graph with the
        // previous generation.
        service
            .index(
                &models,
                IndexOptions {
                    graph_indexing: Some(false),
                    rebuild: true,
                    ..empty_index_options(directory.path())
                },
            )
            .await
            .expect("disable graph indexing");
        let disabled = published(&layout);
        assert!(!graph_indexing_enabled(&disabled));
        assert_ne!(disabled.storage_generation(), enabled.storage_generation());
        assert!(
            !layout.index_dir().join("graph").exists(),
            "disabling graph indexing must not leave the old graph behind"
        );
        models.close();
    }

    #[tokio::test]
    async fn invalid_scan_rules_do_not_create_index_or_acquire_models() {
        let directory = tempdir().expect("workspace");
        std::fs::write(directory.path().join("invalid.ignore"), "[z-a]\n")
            .expect("invalid ignore rules");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        for scan in [
            ScanRulesUpdate {
                globs: Some(vec!["[".into()]),
                ..ScanRulesUpdate::default()
            },
            ScanRulesUpdate {
                ignore_files: Some(vec!["invalid.ignore".into()]),
                ..ScanRulesUpdate::default()
            },
        ] {
            let error = service
                .index(
                    &models,
                    IndexOptions {
                        scan,
                        ..empty_index_options(directory.path())
                    },
                )
                .await
                .expect_err("invalid scan rules");
            assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
            let layout = WorkspaceLayout::new(directory.path()).expect("layout");
            let home = layout.storage_dir().to_path_buf();
            assert!(!home.join("manifest.json").exists());
            assert!(!layout.has_build_record().expect("build record"));
            assert!(!layout.has_index_data().expect("no index data"));
            assert_eq!(models.snapshot().cached_runtimes, 0);
        }
    }

    #[tokio::test]
    async fn invalid_scan_update_preserves_manifest_and_pending_rebuild() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(directory.path()))
            .await
            .expect("initial index");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let active = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("read")
        .expect("active index");
        let pending = build_target(&active);
        super::prepare_build(&pending).expect("pending rebuild");
        std::fs::write(directory.path().join("invalid.ignore"), "[z-a]\n")
            .expect("invalid ignore rules");
        let error = service
            .index(
                &models,
                IndexOptions {
                    scan: ScanRulesUpdate {
                        ignore_files: Some(vec!["invalid.ignore".into()]),
                        ..ScanRulesUpdate::default()
                    },
                    ..empty_index_options(directory.path())
                },
            )
            .await
            .expect_err("invalid explicit ignore rules");
        assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
        assert_eq!(
            super::read_workspace_manifest(
                layout.storage_dir().parent().expect("source root"),
                &layout
            )
            .expect("unchanged manifest"),
            Some(active.clone())
        );
        assert!(layout.has_build_record().expect("build record"));
        assert!(pending.layout().staged_index_dir().exists());
        models.close();
    }

    #[tokio::test]
    async fn initial_model_failure_leaves_no_workspace_metadata() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let mut options = empty_index_options(directory.path());
        options.embedding.as_mut().expect("model spec").revision = Some("unsupported".into());
        let error = service
            .index(&models, options)
            .await
            .expect_err("model acquisition fails");
        assert_eq!(error.code(), crate::EngineError::UNSUPPORTED);
        assert_eq!(models.snapshot().cached_runtimes, 0);
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let home = layout.storage_dir().to_path_buf();
        assert!(!home.join("manifest.json").exists());
        assert!(!layout.has_build_record().expect("build record"));
        assert!(
            !service
                .drop_index(&InfoOptions {
                    root: Some(directory.path().to_path_buf()),
                    include_status: false,
                    include_counts: false,
                })
                .await
                .expect("no index to drop")
                .removed
        );
        service
            .index(&models, empty_index_options(directory.path()))
            .await
            .expect("retry");
        let manifest = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("manifest")
        .expect("index");
        assert_eq!(
            manifest.source_root(),
            directory.path().canonicalize().expect("root")
        );
        models.close();
    }

    #[tokio::test]
    async fn initial_build_cancellation_leaves_no_published_or_pending_index() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let signal = tokio_util::sync::CancellationToken::new();
        signal.cancel();
        service
            .index(
                &models,
                IndexOptions {
                    signal: Some(signal),
                    ..empty_index_options(directory.path())
                },
            )
            .await
            .expect_err("initial build cancelled");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let home = layout.storage_dir().to_path_buf();
        assert!(!home.join("manifest.json").exists());
        assert!(!layout.has_build_record().expect("build record"));
        assert!(!layout.has_index_data().expect("no abandoned index data"));
        service
            .index(&models, empty_index_options(directory.path()))
            .await
            .expect("fresh initial build");
        assert!(
            super::read_workspace_manifest(
                layout.storage_dir().parent().expect("source root"),
                &layout
            )
            .expect("manifest")
            .is_some()
        );
        models.close();
    }

    #[tokio::test]
    async fn zero_index_concurrency_is_rejected_for_every_backend() {
        let service = WorkspaceIndexService::new();
        for reference in [
            "local/all-minilm-l6-v2",
            "local/embeddinggemma-300m",
            "local/potion-code-16m-v2",
            "qwen/text-embedding-v4",
        ] {
            let directory = tempdir().expect("workspace");
            let models = ModelRuntimeManager::new();
            let mut options = empty_index_options(directory.path());
            let model = options.embedding.as_mut().expect("model");
            model.reference = reference.into();
            model.cache_dir = Some(directory.path().join("model-cache"));
            options.embedding_concurrency = Some(0);
            let result = service.index(&models, options).await;
            assert_eq!(
                result.expect_err("zero concurrency").code(),
                crate::EngineError::INVALID_ARGUMENT,
                "{reference}"
            );
            assert_eq!(models.snapshot().cached_runtimes, 0);
            assert!(!directory.path().join("model-cache").exists());
            models.close();
        }
    }

    #[tokio::test]
    async fn index_concurrency_is_ephemeral_and_queries_ignore_refresh_overrides() {
        let directory = tempdir().expect("workspace");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let mut options = empty_index_options(directory.path());
        options.embedding.as_mut().expect("model").reference = "local/all-minilm-l6-v2".into();
        options.embedding.as_mut().expect("model").cache_dir =
            Some(directory.path().join("model-cache"));
        options.embedding_concurrency = Some(8);
        service
            .index(&models, options)
            .await
            .expect("empty index with override");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let manifest = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("manifest")
        .expect("index");
        let serialized = serde_json::to_string(&manifest).expect("manifest serialization");
        assert!(!serialized.contains("embedding_concurrency"));
        assert!(!serialized.contains("embeddingConcurrency"));
        let default = crate::api::context::ContextOptions {
            model_cache: Some(directory.path().join("model-cache")),
            ..Default::default()
        };
        let first = crate::pipelines::indexed_search::service::acquire_search_model(
            &models, &manifest, &default,
        )
        .expect("query default");
        let second = crate::pipelines::indexed_search::service::acquire_search_model(
            &models,
            &manifest,
            &crate::api::context::ContextOptions {
                embedding_concurrency: Some(24),
                ..default
            },
        )
        .expect("query with refresh override");
        // Retire any idle indexing runtime so only the two query leases remain.
        models.close();
        assert_eq!(
            models.snapshot().cached_runtimes,
            1,
            "queries share their default budget"
        );
        assert_eq!(models.snapshot().active_leases, 2);
        assert!(
            !directory.path().join("model-cache").exists(),
            "empty work does not load a model"
        );
        drop(first);
        drop(second);
        assert_eq!(models.snapshot().cached_runtimes, 0);
    }

    #[tokio::test]
    async fn input_budget_diagnostics_use_saved_limits_without_loading_models_or_changing_metadata()
    {
        let directory = tempdir().expect("workspace");
        let root = directory.path();
        let cache = root.join("model-cache");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let mut options = empty_index_options(root);
        options.embedding.as_mut().expect("model").cache_dir = Some(cache.clone());
        service.index(&models, options).await.expect("empty index");
        models.close();
        assert!(!cache.exists(), "empty indexing must not prepare a model");
        let layout = WorkspaceLayout::new(root).expect("layout");
        let original = std::fs::read(layout.manifest_path()).expect("saved manifest");

        // A saved limit that differs from the catalog proves that diagnostics
        // describe this index rather than constructing a new model runtime.
        for saved_limit in [Some(17), None] {
            let mut manifest: serde_json::Value =
                serde_json::from_slice(&original).expect("manifest JSON");
            manifest["index"]["descriptor"]["defaultEmbeddingModel"]["maxInputTokens"] =
                serde_json::json!(saved_limit);
            let bytes = serde_json::to_vec(&manifest).expect("updated metadata");
            std::fs::write(layout.manifest_path(), &bytes).expect("save test limit");
            for (include_status, include_counts) in
                [(true, false), (false, true), (true, true), (true, false)]
            {
                let info = service
                    .info(InfoOptions {
                        root: Some(root.to_path_buf()),
                        include_status,
                        include_counts,
                    })
                    .await
                    .expect("read-only inspection");
                let budget = info
                    .workspace_index
                    .expect("workspace")
                    .embedding
                    .expect("embedding")
                    .input_budget;
                assert_eq!(
                    budget,
                    if include_status && include_counts {
                        super::embedding_input_budget(saved_limit)
                    } else {
                        None
                    }
                );
                if let Some(budget) = budget {
                    assert_eq!(budget.max_input_tokens, 17);
                    assert_eq!(budget.normal.max_length, 31);
                    assert_eq!(budget.normal.overlap, 4);
                }
                assert_eq!(
                    std::fs::read(layout.manifest_path()).expect("manifest"),
                    bytes
                );
                assert!(!cache.exists(), "inspection must not prepare a model");
            }
        }
        std::fs::write(layout.manifest_path(), &original).expect("restore model metadata");
        std::fs::remove_dir_all(layout.index_dir()).expect("remove test index");
        let missing = service
            .info(InfoOptions {
                root: Some(root.to_path_buf()),
                include_status: true,
                include_counts: true,
            })
            .await
            .expect("missing index inspection");
        assert!(!missing.indexed);
        assert_eq!(
            missing
                .workspace_index
                .expect("workspace")
                .embedding
                .expect("model")
                .input_budget,
            None
        );
    }

    #[tokio::test]
    async fn only_explicit_info_counts_fragments_once_and_isolates_count_failures() {
        use std::sync::atomic::Ordering;

        let directory = tempdir().expect("workspace");
        let root = directory.path();
        let mut service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        service
            .index(&models, empty_index_options(root))
            .await
            .expect("empty index");
        assert_eq!(service.fragment_count_reads.load(Ordering::Acquire), 0);
        let options = InfoOptions {
            root: Some(root.to_path_buf()),
            include_status: true,
            include_counts: false,
        };
        for expected in 1..=2 {
            let plain = service
                .info(options.clone())
                .await
                .expect("ordinary status");
            assert_eq!(plain.status.expect("status").fragments_indexed, None);
            assert_eq!(
                service.fragment_count_reads.load(Ordering::Acquire),
                expected - 1
            );
            let diagnostic = service
                .info(InfoOptions {
                    include_counts: true,
                    ..options.clone()
                })
                .await
                .expect("explicit counts");
            assert_eq!(
                diagnostic.status.expect("status").fragments_indexed,
                Some(0)
            );
            assert_eq!(
                service.fragment_count_reads.load(Ordering::Acquire),
                expected
            );
        }

        service.fail_fragment_count = true;
        service
            .info(options.clone())
            .await
            .expect("ordinary status skips failed count");
        let layout = WorkspaceLayout::new(root).expect("layout");
        let wait = super::LockWait::new(None, None).expect("lock wait");
        assert!(
            !service
                .workspace_needs_refresh(root, &layout, &wait, None)
                .await
                .expect("freshness skips failed count")
        );
        assert_eq!(service.fragment_count_reads.load(Ordering::Acquire), 2);
        let error = service
            .info(InfoOptions {
                include_counts: true,
                ..options.clone()
            })
            .await
            .expect_err("explicit count failure");
        assert!(error.message().contains("injected fragment count failure"));
        assert_eq!(service.fragment_count_reads.load(Ordering::Acquire), 3);
        let plain = service
            .info(options)
            .await
            .expect("ordinary status after failure");
        assert_eq!(plain.status.expect("status").fragments_indexed, None);
        assert_eq!(service.fragment_count_reads.load(Ordering::Acquire), 3);
        models.close();
    }

    #[tokio::test]
    async fn composes_workspace_lifecycle_around_the_indexing_pipeline() {
        let directory = tempdir().expect("temporary directory");
        let sources = directory.path().join("sources");
        std::fs::create_dir(&sources).expect("source directory");
        std::fs::create_dir(directory.path().join("model-cache")).expect("saved model cache");
        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let mut options = empty_index_options(directory.path());
        options.scan.globs = Some(vec!["sources/**".into()]);
        options.graph_indexing = Some(true);
        options.embedding.as_mut().expect("local model").cache_dir =
            Some(directory.path().join("model-cache"));
        let result = service
            .index(&models, options.clone())
            .await
            .expect("empty workspace should index");
        assert_eq!(result.files_scanned, 0);

        let info_options = InfoOptions {
            root: Some(directory.path().to_path_buf()),
            include_status: true,
            include_counts: false,
        };
        let info = service
            .info(info_options.clone())
            .await
            .expect("workspace info");
        assert!(info.indexed);
        assert_eq!(info.status.expect("index status").files_stored, 0);
        assert!(info.workspace_index.is_some());
        let layout = WorkspaceLayout::new(&info.root).expect("layout");
        let manifest = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("manifest read")
        .expect("manifest");
        let serialized = serde_json::to_value(&manifest).expect("manifest serialization");
        assert_eq!(
            serialized["modelCacheDir"],
            serde_json::json!(directory.path().join("model-cache"))
        );
        let lease = crate::pipelines::indexed_search::service::acquire_search_model(
            &models,
            &manifest,
            &crate::api::context::ContextOptions {
                model_cache: manifest.model_cache_dir().map(Path::to_path_buf),
                ..Default::default()
            },
        )
        .expect("search model");
        assert_eq!(
            models.snapshot().cached_runtimes,
            1,
            "search reuses the configured model cache"
        );
        drop(lease);

        // An incompatible physical index requires an explicit rebuild.
        let mut previous = serialized;
        previous["indexVersion"] = serde_json::json!(super::CURRENT_INDEX_VERSION - 1);
        std::fs::write(
            layout.manifest_path(),
            serde_json::to_vec(&previous).expect("manifest JSON"),
        )
        .expect("write incompatible manifest");
        let error = service
            .index(
                &models,
                IndexOptions {
                    root: Some(directory.path().to_path_buf()),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect_err("previous index needs rebuild");
        assert_eq!(error.code(), crate::EngineError::INDEX_INCOMPATIBLE);
        assert!(
            error
                .help()
                .expect("rebuild guidance")
                .contains("zg --index --rebuild")
        );

        service
            .index(
                &models,
                IndexOptions {
                    root: options.root.clone(),
                    rebuild: true,
                    embedding: Some(EmbeddingModelSpec {
                        reference: "local/all-minilm-l6-v2".into(),
                        device: Device::Auto,
                        cache_dir: None,
                        endpoint: None,
                        revision: None,
                    }),
                    ..IndexOptions::default()
                },
            )
            .await
            .expect("rebuild with the requested model and fresh workspace settings");
        let rebuilt = super::read_workspace_manifest(
            layout.storage_dir().parent().expect("source root"),
            &layout,
        )
        .expect("manifest read")
        .expect("manifest");
        assert_eq!(rebuilt.index_version(), super::CURRENT_INDEX_VERSION);
        assert_eq!(rebuilt.source_root(), manifest.source_root());
        assert_eq!(rebuilt.scan(), &crate::domain::ScanRules::default());
        assert_eq!(rebuilt.model_cache_dir(), None);
        let descriptor = rebuilt.index().descriptor().expect("indexed workspace");
        assert!(!descriptor.graph());
        assert_eq!(
            descriptor.fts(),
            crate::config::fts_defaults().expect("defaults")
        );
        assert_eq!(
            descriptor.default_embedding_model().model().reference(),
            "local/all-minilm-l6-v2"
        );
        assert_eq!(
            descriptor
                .embedding_config("local/all-minilm-l6-v2")
                .expect("model config")
                .device,
            None
        );
        assert!(rebuilt.created_epoch_ms() >= manifest.created_epoch_ms());
        assert_ne!(rebuilt.storage_generation(), manifest.storage_generation());

        assert!(
            service
                .drop_index(&info_options)
                .await
                .expect("drop index")
                .removed
        );
        assert!(
            !super::directory_exists(rebuilt.layout().index_dir()).expect("storage was deleted")
        );
        models.close();
    }

    fn start_mock_embedding_server() -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_server = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_server.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut request = Vec::new();
                let mut buf = [0_u8; 4096];
                let (header_end, content_length) = loop {
                    let n = stream.read(&mut buf).expect("read request");
                    if n == 0 {
                        break (0, 0);
                    }
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                        let len = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .expect("content-length")
                            .trim()
                            .parse::<usize>()
                            .expect("usize");
                        break (end + 4, len);
                    }
                };
                if content_length == 0 {
                    continue;
                }
                while request.len() < header_end + content_length {
                    let n = stream.read(&mut buf).expect("read body");
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                let body: serde_json::Value =
                    serde_json::from_slice(&request[header_end..header_end + content_length])
                        .expect("json body");
                let count = body["input"].as_array().expect("inputs").len();
                let dim =
                    usize::try_from(body["dimensions"].as_u64().expect("dimensions")).expect("dim");
                let data: Vec<_> = (0..count)
                    .map(|index| serde_json::json!({ "index": index, "embedding": vec![0.1_f32; dim] }))
                    .collect();
                let payload =
                    serde_json::to_vec(&serde_json::json!({ "data": data })).expect("json");
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                )
                .expect("write headers");
                stream.write_all(&payload).expect("write body");
            }
        });
        (address, stop, server)
    }

    fn workspace_graph_db_path(root: &Path) -> PathBuf {
        let layout = WorkspaceLayout::new(root).expect("layout");
        let workspace = super::read_workspace_manifest(root, &layout)
            .expect("manifest")
            .expect("workspace");
        workspace.layout().index_dir().join("graph/graph.sqlite")
    }

    fn stale_name_count(root: &Path) -> i64 {
        let conn = rusqlite::Connection::open(workspace_graph_db_path(root)).expect("graph db");
        conn.query_row("SELECT count(*) FROM zg_stale_names", [], |row| row.get(0))
            .expect("count stale names")
    }

    fn assert_zero_mutations(indexed: &crate::IndexResult) {
        assert_eq!(
            (
                indexed.files_added,
                indexed.files_modified,
                indexed.files_deleted,
                indexed.files_pending
            ),
            (0, 0, 0, 0)
        );
    }

    #[tokio::test]
    async fn full_build_clears_stale_names_and_unchanged_incremental_pass_skips_sweep() {
        use std::net::TcpStream;
        use std::sync::atomic::Ordering;

        let (address, stop, server) = start_mock_embedding_server();
        let directory = tempdir().expect("workspace");
        let root = directory.path();
        std::fs::write(
            root.join("lib.rs"),
            "pub fn foo() { bar(); unknown_external(); }\npub fn bar() {}\npub fn baz() {}\n",
        )
        .expect("write source");

        let service = WorkspaceIndexService::new();
        let models = ModelRuntimeManager::new();
        let mut options = IndexOptions {
            root: Some(root.to_path_buf()),
            graph_indexing: Some(true),
            allow_remote: true,
            api_key: Some("local-test-key".into()),
            endpoint: Some(format!("http://{address}/embeddings")),
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Auto,
            }),
            ..IndexOptions::default()
        };

        // 1. Initial build (rebuilding = true) clears zg_stale_names and completes 1 sweep.
        let initial = service
            .index(&models, options.clone())
            .await
            .expect("build");
        assert_eq!((initial.files_added, initial.files_failed), (1, 0));
        assert_eq!(service.resolution_sweeps.load(Ordering::Acquire), 1);
        assert_eq!(stale_name_count(root), 0);

        // 2. A 0-change incremental rescan skips resolve_pending completely.
        let mut incremental = IndexOptions {
            root: Some(root.to_path_buf()),
            allow_remote: true,
            api_key: Some("local-test-key".into()),
            changes: vec![crate::api::index::options::WorkspaceChange::Rescan],
            ..IndexOptions::default()
        };
        let noop = service
            .index(&models, incremental.clone())
            .await
            .expect("0-change rescan");
        assert_zero_mutations(&noop);
        assert_eq!(service.resolution_sweeps.load(Ordering::Acquire), 1);

        // 2b. An mtime-only touch (same bytes, snapshot refreshed to Unchanged)
        // also skips resolve_pending and reuses the canonical file-store digest.
        let lib_path = root.join("lib.rs");
        let existing_bytes = std::fs::read(&lib_path).expect("read lib.rs");
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&lib_path, existing_bytes).expect("rewrite identical bytes");
        let mtime_only = service
            .index(&models, incremental.clone())
            .await
            .expect("mtime-only rescan");
        assert_zero_mutations(&mtime_only);
        assert_eq!(service.resolution_sweeps.load(Ordering::Acquire), 1);

        // 3. Clearing the completion marker (simulating a previously interrupted sweep)
        // forces the next 0-change pass to finish resolving and re-mark completion.
        rusqlite::Connection::open(workspace_graph_db_path(root))
            .expect("graph db")
            .execute(
                "DELETE FROM zg_resolver_state WHERE key = 'sweep_complete'",
                [],
            )
            .expect("clear completion marker");
        service
            .index(&models, incremental.clone())
            .await
            .expect("recovery");
        assert_eq!(service.resolution_sweeps.load(Ordering::Acquire), 2);
        service
            .index(&models, incremental.clone())
            .await
            .expect("settled");
        assert_eq!(service.resolution_sweeps.load(Ordering::Acquire), 2);

        // 4. Explicit --rebuild also clears zg_stale_names before publication.
        options.rebuild = true;
        service.index(&models, options).await.expect("rebuild");
        assert_eq!(service.resolution_sweeps.load(Ordering::Acquire), 3);
        assert_eq!(stale_name_count(root), 0);
        incremental.changes.clear();
        service.index(&models, incremental).await.expect("noop");
        assert_eq!(service.resolution_sweeps.load(Ordering::Acquire), 3);

        models.close();
        stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(address);
        server.join().expect("server thread");
    }
}
