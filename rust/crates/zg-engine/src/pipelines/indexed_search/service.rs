//! Resolve the indexed workspace, refresh it when requested, and execute retrieval.

use std::{
    collections::{BTreeSet, HashSet},
    path::{Path, PathBuf},
};

use crate::{
    EngineError,
    api::{
        context::{ContextOptions, ContextResult},
        index::IndexOptions,
    },
    domain::{
        ContentIndex, ContentKind, IndexDescriptor, IndexState, Workspace, model::ModelConfig,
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
    context::{QueryInput, context_from_index, normalize_context_request},
    pipeline::{RequestEmbeddingRuntime, SearchEmbeddingRuntime},
};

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
    if !refresh_completed && (!options.target_kinds.is_empty() || options.query_image.is_some()) {
        validate_existing_targets(&source_root, &layout, options, request.input())?;
    }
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
    let _lock = match acquire_read_source(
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
            return query_storage(
                models,
                context,
                &lease.session.workspace,
                &lease.session.storage,
                options,
                &request,
            )
            .await;
        }
        ReadSource::Read(lock) => lock,
    };
    let workspace = read_ready_workspace(&source_root, &layout)?;
    let graph_enabled = workspace
        .index()
        .descriptor()
        .is_some_and(IndexDescriptor::graph_indexing);
    let storage = match read_sessions {
        Some(cache) => cache.acquire(
            &layout,
            workspace.layout().index_dir(),
            workspace
                .storage_generation()
                .expect("published index generation"),
            graph_enabled,
        )?,
        None => ReadSessionLease::open(workspace.layout().index_dir(), graph_enabled)?,
    };
    let plan = query_plan(&workspace, storage.storage(), options, &request)?;
    let result = query_storage(
        models,
        plan,
        &workspace,
        storage.storage(),
        options,
        &request,
    )
    .await;
    let close = storage.close();
    let result = result?;
    close?;
    Ok(result)
}

fn read_ready_workspace(
    source_root: &Path,
    layout: &crate::domain::WorkspaceLayout,
) -> crate::EngineResult<Workspace> {
    let workspace = read_workspace_manifest(source_root, layout)?.ok_or_else(|| {
        workspace_index_unavailable(source_root, "workspace manifest disappeared")
    })?;
    if workspace.index() == &IndexState::Disabled {
        return Err(EngineError::unsupported(format!(
            "workspace indexing is disabled at {}",
            source_root.display()
        )));
    }
    if !workspace.index_enabled() {
        return Err(workspace_index_unavailable(
            source_root,
            "workspace index has not been built",
        ));
    }
    if !directory_exists(workspace.layout().index_dir())? {
        return Err(workspace_index_unavailable(
            source_root,
            "index storage is missing",
        ));
    }
    Ok(workspace)
}

fn prepare_writer_context(
    options: &ContextOptions,
    request: &super::context::NormalizedContextRequest,
    writer: &super::writer::WriterSession,
) -> Result<Option<QueryPlan>, EngineError> {
    let plan = query_plan(&writer.workspace, &writer.storage, options, request)?;
    if plan
        .requests
        .iter()
        .any(|request| !writer.matches_query_request(request))
    {
        return Ok(None);
    }
    Ok(Some(plan))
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
                ContentKind::Image => "images",
                other => other.as_str(),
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
        if table.kind == ContentKind::Image && !input.uses_vectors() {
            if !options.can_use_fts_only() {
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
    Ok(targets)
}

/// Capture the same populated kinds for runtime acquisition and retrieval. An
/// incremental writer may publish its first fragment while a query is in flight.
struct QueryPlan {
    targets: Vec<ContentIndex>,
    populated_kinds: BTreeSet<ContentKind>,
    requests: Vec<ModelRuntimeRequest>,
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
    let mut plan = QueryPlan {
        targets: query_targets(descriptor, options, request.input())?,
        populated_kinds: storage.populated_kinds(&[])?,
        requests: Vec::new(),
    };
    if !request.uses_vectors() {
        return Ok(plan);
    }
    storage.validate_vector_targets(&plan.targets)?;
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
    let mut seen = HashSet::new();
    plan.requests = plan
        .targets
        .iter()
        .filter(|target| plan.populated_kinds.contains(&target.kind))
        .map(|table| &table.embedding)
        .filter(|schema| seen.insert(schema.model().reference()))
        .map(|schema| search_model_request(workspace, schema, options))
        .collect::<Result<_, _>>()?;
    Ok(plan)
}

fn acquire_query_models(
    models: &ModelRuntimeManager,
    workspace: &Workspace,
    requests: Vec<ModelRuntimeRequest>,
) -> crate::EngineResult<Vec<ModelRuntimeLease>> {
    requests
        .into_iter()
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
) -> Result<ContextResult, EngineError> {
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
        allow_remote: options.allow_remote,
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
        .map(crate::domain::IndexDescriptor::default_embedding_model)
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
    let is_default = workspace.index().descriptor().is_some_and(|descriptor| {
        descriptor.default_embedding_model().model().reference() == reference
    });
    let override_endpoint = options.endpoint.as_deref().filter(|_| is_default);
    let override_key = options.api_key.as_deref().filter(|_| is_default);
    let runtime = workspace
        .index()
        .descriptor()
        .and_then(|index| index.embedding_configs().get(&reference))
        .cloned()
        .unwrap_or_default();
    let config = crate::config::read()?;
    let local = schema.model().provider() == "local";
    let endpoint = if local {
        None
    } else {
        let endpoint = crate::authorization::indexed_query_endpoint(
            &config,
            &reference,
            Some(&runtime),
            override_endpoint,
        )?;
        crate::authorization::require_with_targets(
            workspace.source_root(),
            &reference,
            &endpoint,
            options.allow_remote,
            &options.authorized_remote,
        )?;
        Some(endpoint)
    };
    let api_key = resolve_remote_api_key(
        &config,
        &reference,
        runtime.http.as_ref(),
        Some(workspace),
        Some(&runtime),
        override_key,
        endpoint.as_deref(),
    )?;
    let cache_dir = if runtime.http.is_some() {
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
            http: runtime.http,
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
