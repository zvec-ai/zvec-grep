//! Resolve the indexed workspace, refresh it when requested, and execute retrieval.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::{
    EngineError,
    api::{
        context::{ContextOptions, ContextResult, result::ContextIndexingStatus},
        index::IndexOptions,
    },
    domain::{
        CollectionKind, ContentIndex, ContentKind, FileId, FileRecord, IndexDescriptor, IndexState,
        Workspace,
        model::{HttpHeaders, ModelConfig},
    },
    models::{ModelError, ModelRuntimeLease, ModelRuntimeManager, ModelRuntimeRequest},
    pipelines::{
        indexing::service::{
            WorkspaceIndexService, assert_embedding_compatible, resolve_remote_api_key,
        },
        read_access::{ReadSource, acquire_read_source},
    },
    storage::{
        IndexStore,
        read_session::{ReadSessionCache, ReadSessionLease},
    },
    utils::{directory_exists, resolve_directory},
    workspace::{find_nearest_workspace, lock::LockWait, manifest::read_workspace_manifest},
};

use super::{
    context::{NormalizedContextRequest, QueryInput, context_from_index},
    pipeline::{RequestEmbeddingRuntime, SearchEmbeddingRuntime},
};

#[allow(clippy::too_many_lines)]
pub(crate) async fn context(
    indexing: &WorkspaceIndexService,
    models: &ModelRuntimeManager,
    options: &ContextOptions,
    read_sessions: Option<&ReadSessionCache>,
    prepared: Option<NormalizedContextRequest>,
) -> Result<ContextResult, EngineError> {
    let mut options = std::borrow::Cow::Borrowed(options);
    if let Some(cache_dir) = &options.model_cache {
        let cache_dir = std::path::absolute(cache_dir).map_err(|error| {
            EngineError::from_io("failed to resolve model cache directory", &error)
        })?;
        options.to_mut().model_cache = Some(cache_dir);
    }
    let options = options.as_ref();
    let wait = LockWait::new(options.signal.as_ref(), options.lock_timeout_ms)?;
    wait.check_cancelled()?;
    let requested_root = resolve_directory(options.root.as_deref())?;
    let refresh_completed = prepared.is_some();
    let request = super::context::prepare_search(options, prepared).await?;
    // Enforce pure-FTS offline validation BEFORE workspace lookup or refresh scheduling (S01 / T25).
    let effective_refresh = options.effective_refresh_policy(
        request.uses_vectors(),
        crate::api::context::options::RefreshPolicy::Wait,
    )?;
    let Some((source_root, layout)) = find_nearest_workspace(&requested_root)? else {
        return Err(workspace_index_unavailable(
            &requested_root,
            "no workspace manifest was found",
        ));
    };
    if !refresh_completed
        && effective_refresh == crate::api::context::options::RefreshPolicy::Wait
        && indexing
            .workspace_needs_refresh(&source_root, &layout, &wait, options.signal.clone())
            .await?
    {
        // The freshness check waits for previous writers. Only a refresh needs
        // this extra check, since query_plan validates the actual read snapshot.
        if !options.target_kinds.is_empty() || options.query_image.is_some() {
            validate_existing_targets(&source_root, &layout, options, request.input())?;
        }
        indexing
            .index(models, refresh_options(options, source_root.clone()))
            .await?;
    }
    let wait = LockWait::new(options.signal.as_ref(), options.lock_timeout_ms)?;
    let allows_writer = effective_refresh != crate::api::context::options::RefreshPolicy::Wait;
    let lock = match acquire_read_source(
        &source_root,
        &layout,
        &wait,
        "context",
        allows_writer.then_some(&indexing.writers),
        |writer| prepare_writer_context(options, &request, writer),
    )
    .await?
    {
        ReadSource::Writer { lease, context } => {
            // The scan needs only the workspace snapshot after retrieval releases the writer.
            let snapshot = Arc::clone(&lease.session.workspace);
            let workspace = snapshot.as_ref();
            return with_index_status(indexing, workspace, options, true, async move |files| {
                let storage = &lease.session.storage;
                query_storage(
                    models, context, workspace, storage, options, &request, files,
                )
                .await
            })
            .await;
        }
        ReadSource::Read(lock) => lock,
    };
    let workspace = read_workspace_manifest(&source_root, &layout)?.ok_or_else(|| {
        workspace_index_unavailable(&source_root, "workspace manifest disappeared")
    })?;
    if workspace.index() == &IndexState::Disabled {
        return Err(EngineError::unsupported(format!(
            "workspace indexing is disabled at {}",
            source_root.display()
        )));
    }
    if !workspace.index_enabled() {
        return Err(workspace_index_unavailable(
            &source_root,
            "workspace index has not been built",
        ));
    }
    if !directory_exists(workspace.layout().index_dir())? {
        return Err(workspace_index_unavailable(
            &source_root,
            "index storage is missing",
        ));
    }
    with_index_status(indexing, &workspace, options, false, async |files| {
        // The status scan owns its file records and can outlive this read session.
        let _lock = lock;
        let storage = ReadSessionLease::for_workspace(&workspace, read_sessions)?;
        let result = query_storage(
            models,
            query_plan(&workspace, storage.storage(), options, &request)?,
            &workspace,
            storage.storage(),
            options,
            &request,
            files,
        )
        .await;
        let close = storage.close();
        let result = result?;
        close?;
        Ok(result)
    })
    .await
}

async fn with_index_status(
    indexing: &WorkspaceIndexService,
    workspace: &Workspace,
    options: &ContextOptions,
    writer_active: bool,
    query: impl AsyncFnOnce(
        Option<oneshot::Sender<Vec<FileRecord>>>,
    ) -> Result<ContextResult, EngineError>,
) -> Result<ContextResult, EngineError> {
    if !options.inspect_index_status {
        return query(None).await;
    }
    let signal = options
        .signal
        .as_ref()
        .map(CancellationToken::child_token)
        .unwrap_or_default();
    let _cancel_on_drop = signal.clone().drop_guard();
    let (sender, records) = oneshot::channel();
    let check_workspace = indexing.detailed_status(
        workspace,
        async {
            records
                .await
                .map_err(|_| EngineError::cancelled("query ended before reading index files"))
        },
        Some(signal.clone()),
    );
    // Poll discovery first so the native scanner dispatches its walk before synchronous index loading.
    let (stats, result) = tokio::join!(biased; check_workspace, async {
        let result = query(Some(sender)).await;
        if result.is_err() {
            signal.cancel();
        }
        result
    });
    let mut result = result?;
    result.indexing = ContextIndexingStatus::from_inspection(&stats?, writer_active);
    let stale = result.indexing.is_some() || result.has_stale_items();
    result.freshness = Some(if stale { "possibly_stale" } else { "fresh" }.to_owned());
    Ok(result)
}

pub(crate) fn validate_existing_targets(
    root: &Path,
    layout: &crate::domain::WorkspaceLayout,
    options: &ContextOptions,
    input: QueryInput,
) -> crate::EngineResult<()> {
    if let Some(workspace) = read_workspace_manifest(root, layout)?
        && let Some(descriptor) = workspace.index().descriptor()
    {
        query_targets(descriptor, options, input)?;
    }
    Ok(())
}

/// Resolve configured targets in stable order, including kinds that have no fragments yet.
pub(crate) fn query_targets(
    descriptor: &IndexDescriptor,
    options: &ContextOptions,
    input: QueryInput,
) -> crate::EngineResult<Vec<ContentIndex>> {
    let enabled = descriptor.content_indexes();
    for kind in &options.target_kinds {
        if !enabled.iter().any(|table| table.kind == *kind) {
            let target = match kind {
                CollectionKind::Image => "images",
                CollectionKind::Text => "text",
            };
            return Err(EngineError::unsupported(format!(
                "This index is not configured to search {target}."
            )));
        }
    }
    let explicit = !options.target_kinds.is_empty();
    let mut targets = Vec::new();
    for table in enabled {
        if explicit && !options.target_kinds.contains(&table.kind) {
            continue;
        }
        let model = table.embedding.model();
        if table.kind == CollectionKind::Image && !input.uses_vectors() {
            if explicit {
                return Err(EngineError::unsupported(
                    "Image search requires a vector query.",
                ));
            }
            continue;
        }
        let incompatible = match input {
            QueryInput::ImageVector(_) if !model.supports_content(ContentKind::Image) => {
                Some(format!(
                    "{} does not support image query input for {} content",
                    model.reference(),
                    table.kind.as_str()
                ))
            }
            QueryInput::TextVector if !model.supports_content(ContentKind::Text) => Some(format!(
                "{} does not support text query input for {} content",
                model.reference(),
                table.kind.as_str()
            )),
            QueryInput::ImageVector(size)
                if table
                    .embedding
                    .max_image_bytes()
                    .is_some_and(|max| size > max as u64) =>
            {
                Some(format!(
                    "query image exceeds the image size limit for {}",
                    model.reference()
                ))
            }
            _ => None,
        };
        if let Some(message) = incompatible {
            if explicit {
                return Err(EngineError::unsupported(message));
            }
        } else {
            targets.push(table);
        }
    }
    if matches!(input, QueryInput::ImageVector(_)) && targets.is_empty() {
        return Err(EngineError::unsupported(
            "No configured search model can accept this query image.",
        ));
    }
    if input.uses_vectors() && (options.api_key.is_some() || options.endpoint.is_some()) {
        let mut remotes = targets
            .iter()
            .map(|target| target.embedding.model())
            .filter(|model| model.provider() != "local");
        if let Some(first) = remotes.next()
            && remotes.any(|model| model.reference() != first.reference())
        {
            return Err(EngineError::invalid_argument(
                "Choose one remote model with --kind before overriding the API key or endpoint.",
            ));
        }
    }
    Ok(targets)
}

fn prepare_writer_context(
    options: &ContextOptions,
    request: &super::context::NormalizedContextRequest,
    writer: &super::writer::WriterSession,
) -> Result<Option<QueryPlan>, EngineError> {
    let plan = query_plan(&writer.workspace, &writer.storage, options, request)?;
    // Writers acquire only the models needed for their changes. A missing
    // model can be loaded for this query. A conflicting writer key must wait.
    if plan.requests.iter().any(|(reference, request)| {
        writer.models.iter().any(|model| {
            model.info().model().reference() == *reference && !model.matches_query_request(request)
        })
    }) {
        return Ok(None);
    }
    Ok(Some(plan))
}

/// Capture the same populated kinds for runtime acquisition and retrieval. An
/// incremental writer may publish its first fragment while a query is in flight.
struct QueryPlan {
    targets: Vec<ContentIndex>,
    populated_kinds: BTreeSet<CollectionKind>,
    requests: BTreeMap<String, ModelRuntimeRequest>,
}

/// Apply the same file selection to files that a waiting refresh may publish.
pub(in crate::pipelines) fn pending_file_matcher<'a>(
    root: &Path,
    options: &'a ContextOptions,
) -> crate::EngineResult<impl Fn(&Path, Option<u64>) -> bool + 'a> {
    let filter = &options.filter;
    let globs = crate::file_selection::GlobMatcher::new(root, &filter.globs)?;
    let types = crate::file_selection::file_types(&filter.file_types, &filter.excluded_file_types)?;
    let formats = super::format_filter::compile_format_filter(filter);
    Ok(move |path: &Path, modified: Option<u64>| {
        globs.matches_path(path)
            && super::pipeline::matches_file_filters(
                filter,
                &types,
                formats.as_ref(),
                path,
                modified,
            )
    })
}

/// Use the same file selection during remote consent, model acquisition and recall.
/// Without this check a search scoped to code could send text to a vision model.
pub(crate) fn populated_targets(
    root: &Path,
    storage: &IndexStore,
    options: &ContextOptions,
    targets: &[ContentIndex],
    replaced: &BTreeSet<FileId>,
) -> crate::EngineResult<BTreeSet<CollectionKind>> {
    let kinds = targets.iter().map(|target| target.kind).collect::<Vec<_>>();
    // Local text-only searches do not need an extra lookup for remote consent.
    if kinds == [CollectionKind::Text]
        && targets[0].embedding.model().provider() == "local"
        && options.query_image.is_none()
    {
        return Ok(BTreeSet::from([CollectionKind::Text]));
    }
    let mut filter = super::pipeline::compile_search_filter(root, &options.filter, storage)?;
    if !replaced.is_empty() {
        let filter = filter.get_or_insert_default();
        if let Some(ids) = &mut filter.file_ids {
            ids.retain(|id| !replaced.contains(id));
        } else {
            filter.file_ids = Some(
                storage
                    .list_file_paths()?
                    .into_iter()
                    .filter_map(|(id, _)| (!replaced.contains(&id)).then_some(id))
                    .collect(),
            );
        }
    }
    storage.filtered_kinds(&kinds, filter.as_ref())
}

fn query_plan(
    workspace: &Workspace,
    storage: &IndexStore,
    options: &ContextOptions,
    request: &super::context::NormalizedContextRequest,
) -> crate::EngineResult<QueryPlan> {
    let descriptor = workspace.index().descriptor().ok_or_else(|| {
        workspace_index_unavailable(
            workspace.source_root(),
            "embedding model information is missing",
        )
    })?;
    let targets = query_targets(descriptor, options, request.input())?;
    let mut plan = QueryPlan {
        populated_kinds: if request.uses_vectors() {
            populated_targets(
                workspace.source_root(),
                storage,
                options,
                &targets,
                &BTreeSet::new(),
            )?
        } else {
            BTreeSet::from([CollectionKind::Text])
        },
        targets,
        requests: BTreeMap::new(),
    };
    if !request.uses_vectors() {
        return Ok(plan);
    }

    if options.device.is_some()
        && !plan
            .targets
            .iter()
            .any(|t| t.embedding.model().provider() == "local")
    {
        return Err(EngineError::invalid_argument(
            "--device is only supported for local embedding models",
        ));
    }
    for target in &plan.targets {
        if plan.populated_kinds.contains(&target.kind)
            && let std::collections::btree_map::Entry::Vacant(entry) =
                plan.requests.entry(target.embedding.model().reference())
        {
            entry.insert(search_model_request(workspace, &target.embedding, options)?);
        }
    }
    Ok(plan)
}

fn acquire_query_models(
    models: &ModelRuntimeManager,
    workspace: &Workspace,
    requests: BTreeMap<String, ModelRuntimeRequest>,
) -> crate::EngineResult<Vec<ModelRuntimeLease>> {
    requests
        .into_values()
        .map(|request| {
            let model = models
                .acquire(request)
                .map_err(ModelError::into_engine_error)?;
            assert_embedding_compatible(workspace.index().descriptor(), model.info())?;
            Ok(model)
        })
        .collect()
}

async fn query_storage(
    models: &ModelRuntimeManager,
    plan: QueryPlan,
    workspace: &Workspace,
    storage: &IndexStore,
    options: &ContextOptions,
    request: &super::context::NormalizedContextRequest,
    status_files: Option<oneshot::Sender<Vec<FileRecord>>>,
) -> Result<ContextResult, EngineError> {
    if let Some(sender) = status_files {
        let _ = sender.send(storage.list_files()?);
        // Let the status check start classifying files while retrieval uses the index.
        tokio::task::yield_now().await;
    }
    let acquired = acquire_query_models(models, workspace, plan.requests)?;
    let runtimes = acquired
        .iter()
        .map(|model| RequestEmbeddingRuntime {
            model,
            signal: options.signal.clone(),
        })
        .collect::<Vec<_>>();
    let embedding_models = runtimes
        .iter()
        .map(|runtime| runtime as &dyn SearchEmbeddingRuntime)
        .collect::<Vec<_>>();
    context_from_index(
        workspace,
        storage,
        &plan.targets,
        &plan.populated_kinds,
        &embedding_models,
        options,
        request,
    )
    .await
}

pub(in crate::pipelines) fn refresh_options(
    options: &ContextOptions,
    root: PathBuf,
) -> IndexOptions {
    IndexOptions {
        root: Some(root),
        require_existing_index: true,
        // Refresh reconciles the active index against the whole source tree.
        changes: vec![crate::api::index::options::WorkspaceChange::Rescan],
        on_progress: options.on_progress.clone(),
        signal: options.signal.clone(),
        configured_endpoints_only: options.configured_endpoints_only,
        allow_remote: options.allow_remote,
        allow_remote_media: options.allow_remote_media,
        authorized_remote: options.refresh_authorizations().to_vec(),
        embedding_concurrency: options.embedding_concurrency,
        lock_timeout_ms: options.lock_timeout_ms,
        runtime_device: options.device,
        runtime_model_cache: options.model_cache.clone(),
        ..IndexOptions::default()
    }
}

#[cfg(test)]
pub(in crate::pipelines) fn acquire_search_model(
    models: &ModelRuntimeManager,
    workspace: &Workspace,
    options: &ContextOptions,
) -> Result<ModelRuntimeLease, EngineError> {
    let schema = workspace
        .index()
        .descriptor()
        .map(IndexDescriptor::text_embedding_model)
        .ok_or_else(|| {
            workspace_index_unavailable(
                workspace.layout().storage_dir(),
                "embedding model information is missing",
            )
        })?;
    models
        .acquire(search_model_request(workspace, schema, options)?)
        .map_err(ModelError::into_engine_error)
}

fn search_model_request(
    workspace: &Workspace,
    schema: &crate::domain::EmbeddingModelInfo,
    options: &ContextOptions,
) -> Result<ModelRuntimeRequest, EngineError> {
    let reference = schema.model().reference();
    let runtime = workspace
        .index()
        .descriptor()
        .and_then(|index| index.embedding_config(&reference))
        .cloned()
        .unwrap_or_default();
    let config = crate::config::read()?;
    let local = schema.model().provider() == "local";
    let http = crate::config::resolve_http_model(
        &config,
        &reference,
        Some(&runtime),
        options.endpoint.as_deref(),
        false,
    )?;
    let (http_descriptor, headers, endpoint) = if let Some(http) = http {
        (http.http, http.headers, http.endpoint)
    } else if local {
        (None, HttpHeaders::default(), None)
    } else {
        (
            None,
            HttpHeaders::default(),
            Some(crate::authorization::remote_endpoint(
                &reference,
                options.endpoint.as_deref().or(runtime.endpoint.as_deref()),
            )?),
        )
    };
    if let Some(endpoint) = endpoint.as_deref() {
        if options.configured_endpoints_only {
            crate::authorization::require_configured_endpoint(&config, &reference, endpoint)?;
        }
        crate::authorization::require_with_targets(
            workspace.source_root(),
            &reference,
            endpoint,
            options.allow_remote,
            &options.authorized_remote,
            None,
            options.query_image.is_some(),
        )?;
    }
    let api_key = resolve_remote_api_key(
        &config,
        &reference,
        http_descriptor.as_ref(),
        Some(workspace),
        Some(&runtime),
        endpoint.as_deref(),
        options.api_key.as_deref(),
    )?;
    let cache_dir = if http_descriptor.is_some() {
        None
    } else {
        crate::config::model_cache(
            &config,
            options.model_cache.clone(),
            workspace.model_cache_dir().map(Path::to_path_buf),
        )
    };
    Ok(ModelRuntimeRequest::new(
        reference.clone(),
        ModelConfig {
            http: http_descriptor,
            api_key,
            endpoint,
            headers,
            device: if local {
                crate::config::runtime_device(&config, &reference, options.device, runtime.device)?
            } else {
                None
            },
        },
        None,
    )
    .with_cache_dir(cache_dir))
}

#[track_caller]
fn workspace_index_unavailable(root: &Path, reason: &str) -> EngineError {
    EngineError::not_found(format!("workspace index at {}: {reason}", root.display()))
}
