//! Resolve the indexed workspace, refresh it when requested, and execute retrieval.

use std::{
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
    domain::{FileRecord, IndexDescriptor, IndexState, Workspace, model::ModelConfig},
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
    context::{context_from_index, normalize_context_request},
    pipeline::{RequestEmbeddingRuntime, SearchEmbeddingRuntime},
};

#[allow(clippy::too_many_lines)]
pub(crate) async fn context(
    indexing: &WorkspaceIndexService,
    models: &ModelRuntimeManager,
    options: &ContextOptions,
    read_sessions: Option<&ReadSessionCache>,
    refresh_completed: bool,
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
    let request = normalize_context_request(options)?;
    let Some((source_root, layout)) = find_nearest_workspace(&requested_root)? else {
        return Err(workspace_index_unavailable(
            &requested_root,
            "no workspace manifest was found",
        ));
    };
    if !refresh_completed
        && options.refresh.map_or(options.auto_update, |policy| {
            policy == crate::api::context::options::RefreshPolicy::Wait
        })
        && indexing
            .workspace_needs_refresh(&source_root, &layout, &wait, options.signal.clone())
            .await?
    {
        indexing
            .index(models, refresh_options(options, source_root.clone()))
            .await?;
    }
    let wait = LockWait::new(options.signal.as_ref(), options.lock_timeout_ms)?;
    let allows_writer = options.refresh.map_or(!options.auto_update, |policy| {
        policy != crate::api::context::options::RefreshPolicy::Wait
    });
    let lock = match acquire_read_source(
        &source_root,
        &layout,
        &wait,
        "context",
        Some(&indexing.writers),
        |writer| {
            if !allows_writer && !writer.is_idle() {
                return Ok(None);
            }
            prepare_writer_context(models, options, &request, writer)
        },
    )
    .await?
    {
        ReadSource::Writer { lease, context } => {
            // The scan needs only the workspace snapshot after retrieval releases the writer.
            let snapshot = Arc::clone(&lease.session.workspace);
            let workspace = snapshot.as_ref();
            let writer_active = !lease.session.is_idle();
            return with_index_status(
                indexing,
                workspace,
                options,
                writer_active,
                async move |files| {
                    let storage = &lease.session.storage;
                    query_storage(&context, workspace, storage, options, &request, files).await
                },
            )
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
        let acquired = query_models(models, &workspace, options, &request)?;
        let storage = ReadSessionLease::for_workspace(&workspace, read_sessions)?;
        let result = query_storage(
            &acquired,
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

fn prepare_writer_context(
    models: &ModelRuntimeManager,
    options: &ContextOptions,
    request: &super::context::NormalizedContextRequest,
    writer: &super::writer::WriterSession,
) -> Result<Option<Vec<ModelRuntimeLease>>, EngineError> {
    let workspace = &writer.workspace;
    let acquired = if uses_vectors(request) {
        let schema = workspace
            .index()
            .descriptor()
            .map(IndexDescriptor::default_embedding_model)
            .ok_or_else(|| {
                workspace_index_unavailable(
                    workspace.source_root(),
                    "writer model information is missing",
                )
            })?;
        let model_request = search_model_request(workspace, schema, options)?;
        if !writer
            .models
            .first()
            .is_some_and(|model| model.matches_query_request(&model_request))
        {
            return Ok(None);
        }
        // Reuse the configuration that passed authorization and the writer-key check.
        let model = models
            .acquire(model_request)
            .map_err(ModelError::into_engine_error)?;
        assert_embedding_compatible(workspace.index().descriptor(), model.info())?;
        vec![model]
    } else {
        Vec::new()
    };
    Ok(Some(acquired))
}

fn uses_vectors(request: &super::context::NormalizedContextRequest) -> bool {
    request
        .routes
        .iter()
        .any(|route| route.mode == crate::api::context::options::ContextRouteMode::Vector)
}

fn query_models(
    models: &ModelRuntimeManager,
    workspace: &Workspace,
    options: &ContextOptions,
    request: &super::context::NormalizedContextRequest,
) -> Result<Vec<ModelRuntimeLease>, EngineError> {
    if !uses_vectors(request) {
        return Ok(Vec::new());
    }
    let model = acquire_search_model(models, workspace, options)?;
    assert_embedding_compatible(workspace.index().descriptor(), model.info())?;
    Ok(vec![model])
}

async fn query_storage(
    acquired: &[ModelRuntimeLease],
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
        workspace.source_root(),
        workspace,
        storage,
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
        allow_remote: options.allow_remote,
        authorized_remote: options.authorized_remote.clone(),
        embedding_concurrency: options.embedding_concurrency,
        lock_timeout_ms: options.lock_timeout_ms,
        runtime_device: options.device,
        runtime_model_cache: options.model_cache.clone(),
        ..IndexOptions::default()
    }
}

pub(in crate::pipelines) fn acquire_search_model(
    models: &ModelRuntimeManager,
    workspace: &Workspace,
    options: &ContextOptions,
) -> Result<ModelRuntimeLease, EngineError> {
    let schema = workspace
        .index()
        .descriptor()
        .map(IndexDescriptor::default_embedding_model)
        .ok_or_else(|| {
            workspace_index_unavailable(
                workspace.layout().storage_dir(),
                "embedding model information is missing",
            )
        })?;
    acquire_search_model_for(models, workspace, schema, options)
}

fn acquire_search_model_for(
    models: &ModelRuntimeManager,
    workspace: &Workspace,
    schema: &crate::domain::EmbeddingModelInfo,
    options: &ContextOptions,
) -> Result<ModelRuntimeLease, EngineError> {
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
    if options
        .authorization_model
        .as_ref()
        .is_some_and(|expected| expected != &reference)
    {
        return Err(EngineError::permission_denied(
            "Workspace embedding model changed after authorization; retry the query",
        ));
    }
    let runtime = workspace
        .index()
        .descriptor()
        .and_then(|index| index.embedding_configs().get(&reference))
        .cloned()
        .unwrap_or_default();
    let config = crate::config::read()?;
    let local = schema.model().provider() == "local";
    if !local && options.device.is_some() {
        return Err(EngineError::invalid_argument(
            "--device is only supported for local embedding models",
        ));
    }
    let http = crate::config::resolve_http_model(
        &config,
        &reference,
        Some(&runtime),
        options.endpoint.as_deref(),
        false,
    )?;
    let (http_descriptor, endpoint) = if let Some(http) = http {
        let endpoint = http.endpoint.expect("resolved HTTP endpoint");
        crate::authorization::require_with_targets(
            workspace.source_root(),
            &reference,
            &endpoint,
            options.allow_remote,
            &options.authorized_remote,
        )?;
        (http.http, Some(endpoint))
    } else if local {
        (None, None)
    } else {
        let endpoint = crate::authorization::remote_endpoint(
            &reference,
            options.endpoint.as_deref().or(runtime.endpoint.as_deref()),
        )?;
        crate::authorization::require_with_targets(
            workspace.source_root(),
            &reference,
            &endpoint,
            options.allow_remote,
            &options.authorized_remote,
        )?;
        (None, Some(endpoint))
    };
    let api_key = resolve_remote_api_key(
        &config,
        &reference,
        http_descriptor.as_ref(),
        Some(workspace),
        Some(&runtime),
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
            device: if local {
                crate::config::runtime_device(&config, &reference, options.device, runtime.device)?
            } else {
                None
            },
            cache_dir,
        },
        None,
    ))
}

#[track_caller]
fn workspace_index_unavailable(root: &Path, reason: &str) -> EngineError {
    EngineError::not_found(format!("workspace index at {}: {reason}", root.display()))
}
