//! Workspace-local consent shared by direct, daemon, and MCP operations.
//!
//! Consent preflight and grant-file management are the explicit exception to
//! the `ZvecGrep` operation boundary described in `rust/CONTRIBUTING.md`.
//! They operate before engine work and never load models or send remote data.

use crate::{
    EngineError,
    domain::{CollectionKind, Workspace, WorkspaceLayout},
    models::{EmbeddingCatalogEntry, get_embedding_model_catalog_entry},
    pipelines::indexing::{pipeline::PendingEmbeddings, service},
    utils::{
        atomic_write, current_username, directory_exists, ensure_directory, file_exists,
        resolve_directory, sync_directory,
    },
    workspace::{
        find_nearest_workspace,
        manifest::{inspect_workspace_manifest, read_workspace_manifest},
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
};

/// Resolved workspace and destination disclosed before an index operation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IndexAuthorization {
    /// This destination is allowed to receive image bytes in addition to text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub images: bool,
    /// Candidate storage disclosed with consent; omitted uses the saved location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_dir: Option<PathBuf>,
    pub root: PathBuf,
    pub workspace_roots: Vec<PathBuf>,
    pub model: String,
    pub endpoint: String,
    pub endpoint_host: String,
}

/// Workspace consent matching the current environment, without terminal presentation details.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthorizationStatus {
    pub root: PathBuf,
    pub path: PathBuf,
    pub grants: Vec<AuthorizationGrantStatus>,
}

/// A remote destination approved for a workspace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthorizationGrantStatus {
    pub images: bool,
    pub model: String,
    pub endpoint: String,
    pub endpoint_host: String,
}

/// Resolves required consent without loading models, writing state, or sending data.
///
/// # Errors
/// Returns errors for invalid workspace state, models, endpoints, or authorization records.
pub fn index_authorization(
    options: &crate::api::index::IndexOptions,
) -> Result<Option<IndexAuthorization>, EngineError> {
    Ok(index_authorizations(options)?.into_iter().next())
}

/// Resolve the remote destination used by the workspace embedding model.
/// # Errors
/// Returns invalid configuration, workspace or authorization errors.
pub fn index_authorizations(
    options: &crate::api::index::IndexOptions,
) -> Result<Vec<IndexAuthorization>, EngineError> {
    let requested_root = resolve_directory(options.root.as_deref())?;
    let layout =
        crate::workspace::location::candidate(&requested_root, options.index_dir.as_deref())?;
    let existing =
        inspect_workspace_manifest(&requested_root, &layout)?.into_workspace(options.rebuild)?;
    let (targets, _) = pending_authorizations(
        options,
        &requested_root,
        existing.as_ref(),
        BTreeSet::new(),
        None,
    )?;
    // An image grant also covers text sent to the same destination.
    if let [text, image] = &targets[..]
        && text.model == image.model
        && text.endpoint == image.endpoint
    {
        return Ok(vec![image.clone()]);
    }
    Ok(targets)
}

/// Keep text and image permissions separate until the scan has determined
/// which kinds will actually leave the workspace.
fn pending_authorizations(
    options: &crate::api::index::IndexOptions,
    root: &Path,
    existing: Option<&Workspace>,
    mut wanted: BTreeSet<CollectionKind>,
    waiting: Option<&crate::api::context::ContextOptions>,
) -> Result<(Vec<IndexAuthorization>, PendingEmbeddings), EngineError> {
    let models = service::effective_models(existing, options)?;
    let mut targets = Vec::new();
    for (kind, model) in [
        (CollectionKind::Text, &models.text),
        (CollectionKind::Image, &models.image),
    ] {
        if let Some(model) = model
            && let Some(target) = authorization_for_model(
                options,
                root,
                existing,
                model.clone(),
                kind == CollectionKind::Image,
            )?
        {
            wanted.insert(kind);
            targets.push((kind, target));
        }
    }
    if wanted.is_empty() {
        return Ok((Vec::new(), PendingEmbeddings::default()));
    }
    let pending = service::pending_embeddings(existing, options, &models, &wanted, waiting)?;
    let targets = targets
        .into_iter()
        .filter_map(|(kind, target)| pending.kinds.contains(&kind).then_some(target))
        .collect();
    Ok((targets, pending))
}

fn authorization_for_model(
    options: &crate::api::index::IndexOptions,
    workspace_root: &Path,
    existing: Option<&Workspace>,
    model: String,
    images: bool,
) -> Result<Option<IndexAuthorization>, EngineError> {
    let saved = existing
        .and_then(|m| m.index().descriptor())
        .and_then(|index| index.embedding_config(&model));
    let explicit_endpoint = options.endpoint.as_deref().or_else(|| {
        options
            .embedding
            .as_ref()
            .filter(|embedding| embedding.reference == model)
            .and_then(|embedding| embedding.endpoint.as_deref())
    });
    let http = crate::config::resolve_http_model(
        &crate::config::read()?,
        &model,
        saved,
        explicit_endpoint,
        options.rebuild,
    )?;
    if options.allow_remote || model.starts_with("local/") {
        return Ok(None);
    }
    let endpoint = remote_endpoint(
        &model,
        http.as_ref()
            .and_then(|config| config.endpoint.as_deref())
            .or(explicit_endpoint)
            .or_else(|| saved.and_then(|runtime| runtime.endpoint.as_deref())),
    )?;
    let root = fs::canonicalize(workspace_root).map_err(io)?;
    if approved_destination(&root, &model, &endpoint, &options.authorized_remote, images)
        || read_grants_at(
            &root,
            &crate::workspace::location::candidate(&root, options.index_dir.as_deref())?,
        )?
        .iter()
        .any(|g| g.model == model && g.endpoint == endpoint && (!images || g.images))
    {
        return Ok(None);
    }
    let url = reqwest::Url::parse(&endpoint)
        .map_err(|_| EngineError::invalid_argument("Invalid embedding endpoint"))?;
    let endpoint_host = format_endpoint_host(&url);
    let workspace_roots = vec![root.clone()];
    Ok(Some(IndexAuthorization {
        images,
        index_dir: options.index_dir.clone(),
        root,
        workspace_roots,
        model,
        endpoint,
        endpoint_host,
    }))
}

fn format_endpoint_host(url: &reqwest::Url) -> String {
    match url.port() {
        Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
        None => url.host_str().unwrap_or_default().to_owned(),
    }
}

/// Destination and data categories requiring consent for an indexed query.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "consent must disclose each independently authorized data category"
)]
pub struct QueryAuthorization {
    pub target: IndexAuthorization,
    pub query_text: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub query_image: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workspace_images: bool,
    pub workspace_content: bool,
}

/// Resolves query consent without embedding text or updating the index.
/// # Errors
/// Returns invalid request, workspace, endpoint, or authorization record errors.
pub fn query_authorization(
    options: &crate::api::context::ContextOptions,
) -> Result<Option<QueryAuthorization>, EngineError> {
    Ok(query_authorizations(options)?.into_iter().next())
}

/// Resolve the query and optional refresh destination before sending data.
/// # Errors
/// Returns invalid request, workspace or consent errors.
pub fn query_authorizations(
    options: &crate::api::context::ContextOptions,
) -> Result<Vec<QueryAuthorization>, EngineError> {
    use crate::api::context::options::RefreshPolicy;
    use crate::{
        api::index::IndexOptions,
        pipelines::indexed_search::{
            context::QueryInput,
            service::{populated_targets, query_targets},
        },
    };
    if options.rg {
        return Ok(Vec::new());
    }
    let input = QueryInput::inspect(options)?;
    let refresh = options
        .refresh
        .map_or(options.auto_update, |policy| policy != RefreshPolicy::Off);
    let root = resolve_directory(options.root.as_deref())?;
    let Some((root, layout)) = find_nearest_workspace(&root)? else {
        return Ok(Vec::new());
    };
    let Some(manifest) = read_workspace_manifest(&root, &layout)? else {
        return Ok(Vec::new());
    };
    let Some(index) = manifest.index().descriptor() else {
        return Ok(Vec::new());
    };
    let targets = query_targets(index, options, input)?;
    if options.allow_remote {
        return Ok(Vec::new());
    }
    let mut authorizations = if input.uses_vectors() {
        query_input_authorizations(options, &root, &manifest, &targets)?
    } else {
        Vec::new()
    };
    let (workspace, pending) = if refresh {
        let request = IndexOptions {
            root: Some(root.clone()),
            authorized_remote: options.refresh_authorizations().to_vec(),
            signal: options.signal.clone(),
            ..IndexOptions::default()
        };
        let waiting = options.waits_for_refresh() && !authorizations.is_empty();
        let wanted = targets
            .iter()
            .filter(|table| {
                waiting
                    && authorizations
                        .iter()
                        .any(|auth| auth.target.model == table.embedding.model().reference())
            })
            .map(|table| table.kind)
            .collect();
        pending_authorizations(
            &request,
            &root,
            Some(&manifest),
            wanted,
            waiting.then_some(options),
        )?
    } else {
        (Vec::new(), PendingEmbeddings::default())
    };
    // Waiting queries see replacements and deletions. Background queries only
    // search the published snapshot. Execution checks consent again if busy.
    if !authorizations.is_empty()
        && let Some(mut populated) =
            crate::storage::IndexStore::inspect_published(&layout, |store| {
                populated_targets(
                    manifest.source_root(),
                    store,
                    options,
                    &targets,
                    &pending.replaced_files,
                )
            })?
    {
        populated.extend(pending.query_kinds);
        authorizations.retain(|auth| {
            targets.iter().any(|table| {
                populated.contains(&table.kind)
                    && auth.target.model == table.embedding.model().reference()
            })
        });
    }
    for target in workspace {
        merge_refresh_target(&mut authorizations, target);
    }
    Ok(authorizations)
}

fn query_input_authorizations(
    options: &crate::api::context::ContextOptions,
    root: &Path,
    manifest: &Workspace,
    targets: &[crate::domain::ContentIndex],
) -> Result<Vec<QueryAuthorization>, EngineError> {
    use crate::api::index::IndexOptions;
    let mut authorizations = Vec::new();

    let request = IndexOptions {
        root: Some(root.to_owned()),
        endpoint: options.endpoint.clone(),
        authorized_remote: options.authorized_remote.clone(),
        ..IndexOptions::default()
    };
    let mut seen = BTreeSet::new();
    for table in targets {
        let model = table.embedding.model().reference();
        if !seen.insert(model.clone()) || table.embedding.model().provider() == "local" {
            continue;
        }
        let image = options.query_image.is_some();
        if let Some(target) = authorization_for_model(&request, root, Some(manifest), model, image)?
        {
            authorizations.push(QueryAuthorization {
                target,
                query_text: !image,
                query_image: image,
                workspace_images: false,
                workspace_content: false,
            });
        }
    }
    Ok(authorizations)
}

fn merge_refresh_target(authorizations: &mut Vec<QueryAuthorization>, target: IndexAuthorization) {
    // As for --index, workspace image consent also authorizes text at this
    // destination. Query input permissions remain separate.
    let workspace_images = target.images;
    if let Some(previous) = authorizations
        .iter_mut()
        .find(|item| item.target.model == target.model && item.target.endpoint == target.endpoint)
    {
        previous.workspace_content = true;
        previous.workspace_images |= workspace_images;
        previous.target.images |= workspace_images;
    } else {
        authorizations.push(QueryAuthorization {
            target,
            query_text: false,
            query_image: false,
            workspace_content: true,
            workspace_images,
        });
    }
}

/// Persists a destination explicitly approved by the terminal user.
///
/// # Errors
/// Returns errors for invalid destinations, an unknown username, or inaccessible consent.
pub fn grant_index(target: &IndexAuthorization) -> Result<(), EngineError> {
    let root = fs::canonicalize(&target.root).map_err(io)?;
    let endpoint = remote_endpoint(&target.model, Some(&target.endpoint))?;
    let (layout, was_registered) = crate::workspace::location::candidate_with_registration(
        &root,
        target.index_dir.as_deref(),
    )?;
    persist_grant_at(
        Grant {
            images: target.images,
            version: 1,
            root,
            username: authorization_username()?,
            capability: "embedding".into(),
            scope: "workspace".into(),
            model: target.model.clone(),
            endpoint,
        },
        &layout,
        target.index_dir.as_deref(),
        was_registered,
    )
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    images: bool,
    version: u32,
    root: PathBuf,
    /// Username at explicit authorization; independent of manifest updates.
    username: String,
    capability: String,
    scope: String,
    model: String,
    endpoint: String,
}

fn authorization_username() -> Result<String, EngineError> {
    current_username().ok_or_else(|| {
        EngineError::invalid_argument(
            "Cannot determine the current username for persistent authorization; pass --allow-remote for this command only",
        )
    })
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "used directly by Result::map_err"
)]
fn io(error: std::io::Error) -> EngineError {
    EngineError::from_io("workspace authorization", &error)
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "used directly by Result::map_err"
)]
fn json(error: serde_json::Error) -> EngineError {
    EngineError::invalid_argument(format!("Invalid workspace authorization: {error}"))
}

fn unindexed_target_layout(
    requested: &Path,
    config: &serde_json::Value,
    allow_unindexed_global_home: bool,
) -> Result<WorkspaceLayout, EngineError> {
    if allow_unindexed_global_home {
        crate::workspace::location::unindexed_layout_in_config(requested, config)
    } else {
        let (storage, _) = crate::workspace::location::storage_dir_in_config(requested, config)?;
        WorkspaceLayout::at(storage)
    }
}

fn workspace_target(
    root: &Path,
    allow_unindexed_global_home: bool,
) -> Result<(PathBuf, WorkspaceLayout, bool), EngineError> {
    let requested = resolve_directory(Some(root))?;
    let config = crate::config::read()?;
    let mut current = requested.clone();
    loop {
        if let Some((storage, registered)) =
            crate::workspace::location::discover_storage_in_config(&current, &config)?
        {
            let layout = WorkspaceLayout::at(storage)?;
            let has_grants = file_exists(layout.authorization_path())?;
            let has_lock = file_exists(layout.authorization_lock_path())?;
            if registered
                || has_grants
                || has_lock
                || layout.has_manifest()?
                || layout.has_build_record()?
                || layout.has_index_data()?
            {
                return Ok((current, layout, registered));
            }
        } else if current == requested {
            // Directly targeting $HOME while centralized storage exists under ~/.zvec-grep/...
            // resolves against $HOME itself rather than walking up into an ancestor workspace.
            let layout = unindexed_target_layout(&requested, &config, allow_unindexed_global_home)?;
            return Ok((requested, layout, false));
        }
        if !current.pop() {
            let layout = unindexed_target_layout(&requested, &config, allow_unindexed_global_home)?;
            return Ok((requested, layout, false));
        }
    }
}

fn remote_model_is_text(reference: &str) -> Result<bool, EngineError> {
    let http = reference.strip_prefix("http/").is_some_and(|alias| {
        !alias.is_empty()
            && alias
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    });
    if http {
        Ok(true)
    } else if let Some(EmbeddingCatalogEntry::Qwen(entry)) =
        get_embedding_model_catalog_entry(reference)
    {
        Ok(entry.kind == "text")
    } else {
        Err(EngineError::invalid_argument(
            "Authorization requires a supported remote embedding model",
        ))
    }
}

pub(crate) fn remote_endpoint(
    reference: &str,
    endpoint: Option<&str>,
) -> Result<String, EngineError> {
    remote_model_is_text(reference)?;
    // An already-resolved saved destination must not depend on global config.
    let endpoint = if let Some(endpoint) = endpoint {
        endpoint.to_owned()
    } else {
        let config = crate::config::read()?;
        crate::config::string(&config, &["models", reference, "endpoint"])
            .or_else(|| env::var("ZVEC_GREP_ENDPOINT").ok())
            .or_else(|| match get_embedding_model_catalog_entry(reference) {
                Some(EmbeddingCatalogEntry::Qwen(entry)) => Some(entry.default_endpoint.to_owned()),
                _ => None,
            })
            .ok_or_else(|| EngineError::invalid_argument("Remote embedding endpoint is missing"))?
    };
    canonical_remote_endpoint(reference, &endpoint)
}

/// Canonicalization shared by config validation, consent and backend requests.
pub(crate) fn canonical_remote_endpoint(
    reference: &str,
    endpoint: &str,
) -> Result<String, EngineError> {
    let text = remote_model_is_text(reference)?;
    let http = reference.starts_with("http/");
    let mut url = reqwest::Url::parse(endpoint.trim())
        .map_err(|_| EngineError::invalid_argument("Invalid remote embedding endpoint"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || (http && url.query().is_some())
    {
        return Err(EngineError::invalid_argument(
            "Embedding endpoint must be an HTTP(S) URL without credentials or fragment",
        ));
    }
    // SDK examples provide an API base URL. Resolve it before consent is
    // checked so the approved destination and the actual request URL agree.
    let path = url.path().trim_end_matches('/');
    if text && path.ends_with("/v1") {
        url.set_path(&format!("{path}/embeddings"));
    }
    Ok(url.to_string())
}

/// Persists explicit workspace consent without loading a model or contacting a provider.
///
/// # Errors
/// Returns an error for invalid models, roots, an unknown username, or inaccessible consent.
pub fn grant(
    root: &Path,
    model: Option<&str>,
    endpoint: Option<&str>,
) -> Result<String, EngineError> {
    let images = model.is_some_and(|m| m.starts_with("image="));
    let model = model.map(|m| m.strip_prefix("image=").unwrap_or(m));
    let (root, layout, was_registered) = workspace_target(root, false)?;
    let manifest = inspect_workspace_manifest(&root, &layout)?.into_workspace(true)?;
    let config = crate::config::read()?;
    let model = model
        .map(str::to_owned)
        .or_else(|| {
            manifest
                .as_ref()
                .and_then(|m| m.index().descriptor())
                .map(crate::domain::IndexDescriptor::text_embedding_model)
                .map(|e| e.model().reference())
        })
        .or_else(|| {
            env::var("ZVEC_GREP_EMBEDDING")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| crate::config::string(&config, &["defaults", "embedding"]))
        .ok_or_else(|| {
            EngineError::invalid_argument(
                "Choose a remote model with --embedding or ZVEC_GREP_EMBEDDING",
            )
        })?;
    if images && remote_model_is_text(&model)? {
        return Err(EngineError::invalid_argument(
            "Image authorization requires a remote embedding model that accepts images",
        ));
    }
    let endpoint = remote_endpoint(
        &model,
        endpoint.or_else(|| {
            manifest
                .as_ref()
                .and_then(|m| m.index().descriptor())
                .and_then(|index| index.embedding_config(&model))
                .and_then(|runtime| runtime.endpoint.as_deref())
        }),
    )?;
    let grant = Grant {
        images,
        version: 1,
        root: root.clone(),
        username: authorization_username()?,
        capability: "embedding".into(),
        scope: "workspace".into(),
        model,
        endpoint,
    };
    persist_grant_at(grant, &layout, None, was_registered)?;
    status(&root)
}

#[cfg(test)]
fn persist_grant(grant: Grant) -> Result<(), EngineError> {
    let (layout, was_registered) =
        crate::workspace::location::candidate_with_registration(&grant.root, None)?;
    persist_grant_at(grant, &layout, None, was_registered)
}

fn persist_grant_at(
    grant: Grant,
    layout: &WorkspaceLayout,
    explicit_index_dir: Option<&Path>,
    was_registered: bool,
) -> Result<(), EngineError> {
    if was_registered {
        if !directory_exists(layout.storage_dir())? {
            return Err(EngineError::resource_busy(
                "Workspace storage registration changed; retry authorization",
            ));
        }
    } else if explicit_index_dir.is_some() {
        fs::create_dir_all(layout.storage_dir()).map_err(io)?;
    } else {
        ensure_directory(layout.storage_dir())?;
    }
    let _ = file_exists(layout.authorization_lock_path())?;
    let _lock = if was_registered {
        match crate::workspace::lock::try_acquire_existing_file_lock(
            layout.authorization_lock_path(),
            crate::workspace::lock::LockMode::Exclusive,
            "authorization.grant",
        ) {
            Ok(guard) => guard,
            Err(error) if error.code() == EngineError::NOT_FOUND => {
                return Err(EngineError::resource_busy(
                    "Workspace storage registration changed; retry authorization",
                ));
            }
            Err(error) => return Err(error),
        }
    } else {
        crate::workspace::lock::try_acquire_file_lock(
            layout.authorization_lock_path(),
            crate::workspace::lock::LockMode::Exclusive,
            "authorization.grant",
        )?
    };
    if was_registered
        && !crate::workspace::location::is_registered_at(
            &grant.root,
            layout.storage_dir(),
            &crate::config::read()?,
        )
    {
        return Err(EngineError::resource_busy(
            "Workspace storage registration changed; retry authorization",
        ));
    }
    let (current, is_registered_now) =
        crate::workspace::location::candidate_with_registration(&grant.root, explicit_index_dir)?;
    if current.storage_dir() != layout.storage_dir() || (was_registered && !is_registered_now) {
        return Err(EngineError::resource_busy(
            "Workspace storage registration changed; retry authorization",
        ));
    }
    // Another workspace may have requested this empty directory during consent preflight.
    if explicit_index_dir.is_some()
        && read_grant_records(&grant.root, layout)?
            .iter()
            .any(|saved| saved.root != grant.root)
    {
        return Err(EngineError::invalid_argument(
            "Index directory belongs to another workspace",
        ));
    }
    let mut grants = read_grants_at(&grant.root, layout)?;
    grants.retain(|previous| previous.model != grant.model || previous.endpoint != grant.endpoint);
    grants.push(grant);
    let bytes = serde_json::to_vec_pretty(&grants).map_err(json)?;
    atomic_write(layout.authorization_path(), &bytes)?;
    sync_directory(layout.storage_dir())
}

#[cfg(test)]
fn read_grants(root: &Path) -> Result<Vec<Grant>, EngineError> {
    let layout = WorkspaceLayout::at(crate::workspace::location::resolve(root)?)?;
    read_grants_at(root, &layout)
}

fn read_grant_records(root: &Path, layout: &WorkspaceLayout) -> Result<Vec<Grant>, EngineError> {
    let _ = file_exists(layout.authorization_lock_path())?;
    let path = layout.authorization_path();
    if !file_exists(path)? {
        return Ok(Vec::new());
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io(e)),
    };
    let records: Vec<Grant> = serde_json::from_slice(&bytes).map_err(|error| {
        EngineError::invalid_argument(format!(
            "Invalid workspace authorization format: {error}; run `zg --auth revoke \"{}\"`, then authorize again with `zg --auth grant`",
            root.display()
        ))
    })?;
    Ok(records)
}

fn read_grants_at(root: &Path, layout: &WorkspaceLayout) -> Result<Vec<Grant>, EngineError> {
    let records = read_grant_records(root, layout)?;
    let Some(username) = current_username() else {
        return Ok(Vec::new());
    };
    records
        .into_iter()
        .filter(|grant| grant.root == root && grant.username == username)
        .map(|grant| {
            if grant.version != 1
                || grant.capability != "embedding"
                || grant.scope != "workspace"
            {
                return Err(EngineError::permission_denied(format!(
                    "Invalid workspace authorization version, capability, or scope; run `zg --auth revoke \"{}\"`, then authorize again with `zg --auth grant`",
                    root.display()
                )));
            }
            Ok(grant)
        })
        .collect()
}

/// Reports consent matching the current environment without creating any state.
///
/// # Errors
/// Returns an error if existing consent cannot be read or validated.
pub fn status_snapshot(root: &Path) -> Result<AuthorizationStatus, EngineError> {
    let (root, layout, _) = workspace_target(root, true)?;
    let grants = read_grants_at(&root, &layout)?
        .into_iter()
        .map(|grant| {
            let endpoint_host = reqwest::Url::parse(&grant.endpoint)
                .map_or_else(|_| grant.endpoint.clone(), |url| format_endpoint_host(&url));
            AuthorizationGrantStatus {
                images: grant.images,
                model: grant.model,
                endpoint: grant.endpoint,
                endpoint_host,
            }
        })
        .collect();
    Ok(AuthorizationStatus {
        path: layout.authorization_path().to_path_buf(),
        root,
        grants,
    })
}

/// Reports consent matching the current environment without creating any state.
///
/// # Errors
/// Returns an error if existing consent cannot be read or validated.
pub fn status(root: &Path) -> Result<String, EngineError> {
    let status = status_snapshot(root)?;
    if status.grants.is_empty() {
        return Ok(format!(
            "Remote Embedding: not authorized\nRoot: {}",
            status.root.display()
        ));
    }
    let destinations = status
        .grants
        .iter()
        .map(|grant| {
            format!(
                "Model: {}{}\nEndpoint: {}",
                grant.model,
                if grant.images {
                    " (includes images)"
                } else {
                    ""
                },
                grant.endpoint
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(format!(
        "Remote Embedding: authorized\nRoot: {}\nScope: workspace\n{destinations}",
        status.root.display()
    ))
}

/// Removes workspace consent. Repeated revocations are harmless.
///
/// # Errors
/// Returns an error when the authorization file cannot be removed or its deletion synced.
pub fn revoke(root: &Path) -> Result<String, EngineError> {
    let (root, layout, was_registered) = workspace_target(root, true)?;
    revoke_all_at(&root, &layout, was_registered)?;
    Ok(format!(
        "Remote Embedding: not authorized\nRoot: {}",
        root.display()
    ))
}

/// Removes all workspace grants and reports how many records were removed.
/// Invalid consent can still be removed without a matching environment.
/// Returns `None` when removed consent could not be read or parsed to count records.
///
/// # Errors
/// Returns an error when authorization state cannot be removed or synced.
pub fn revoke_all(root: &Path) -> Result<Option<usize>, EngineError> {
    let (root, layout, was_registered) = workspace_target(root, true)?;
    revoke_all_at(&root, &layout, was_registered)
}

/// Acquire the authorization lock and validate grant paths before destructive external drop.
pub(crate) fn lock_for_drop(
    layout: &WorkspaceLayout,
) -> Result<crate::workspace::lock::LockGuard, EngineError> {
    let _ = file_exists(layout.authorization_path())?;
    let _ = file_exists(layout.authorization_lock_path())?;
    match crate::workspace::lock::try_acquire_existing_file_lock(
        layout.authorization_lock_path(),
        crate::workspace::lock::LockMode::Exclusive,
        "authorization.drop",
    ) {
        Ok(guard) => Ok(guard),
        Err(error) if error.code() == EngineError::NOT_FOUND => Err(EngineError::resource_busy(
            "Workspace storage disappeared while preparing drop; retry",
        )),
        Err(error) => Err(error),
    }
}

/// Remove authorization grants while the caller already holds `lock_for_drop`.
pub(crate) fn remove_locked_grants(layout: &WorkspaceLayout) -> Result<(), EngineError> {
    let path = layout.authorization_path();
    if !file_exists(path)? {
        return Ok(());
    }
    match fs::remove_file(path) {
        Ok(()) => sync_directory(layout.storage_dir()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io(e)),
    }
}

fn revoke_all_at(
    root: &Path,
    layout: &WorkspaceLayout,
    was_registered: bool,
) -> Result<Option<usize>, EngineError> {
    if was_registered && !directory_exists(layout.storage_dir())? {
        return Err(EngineError::resource_busy(
            "Workspace storage registration changed; retry revocation",
        ));
    }
    let _ = file_exists(layout.authorization_lock_path())?;
    let path = layout.authorization_path();
    if !file_exists(path)? {
        return Ok(Some(0));
    }
    let _lock = match crate::workspace::lock::try_acquire_existing_file_lock(
        layout.authorization_lock_path(),
        crate::workspace::lock::LockMode::Exclusive,
        "authorization.revoke",
    ) {
        Ok(guard) => guard,
        Err(error) if error.code() == EngineError::NOT_FOUND => {
            if was_registered {
                return Err(EngineError::resource_busy(
                    "Workspace storage registration changed; retry revocation",
                ));
            }
            return Ok(Some(0));
        }
        Err(error) => return Err(error),
    };
    let config = crate::config::read()?;
    if was_registered {
        if !crate::workspace::location::is_registered_at(root, layout.storage_dir(), &config) {
            return Err(EngineError::resource_busy(
                "Workspace storage registration changed; retry revocation",
            ));
        }
    } else {
        let current = crate::workspace::location::unindexed_layout_in_config(root, &config)?;
        if current.storage_dir() != layout.storage_dir() {
            return Err(EngineError::resource_busy(
                "Workspace storage registration changed; retry revocation",
            ));
        }
    }
    let count = match fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Vec<Grant>>(&bytes) {
            Ok(records) => Some(records.len()),
            // Explicit revocation remains the recovery path for malformed consent.
            Err(_) => None,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Some(0)),
        // Revocation must also work when existing consent cannot be read.
        Err(_) => None,
    };
    match fs::remove_file(path) {
        Ok(()) => sync_directory(layout.storage_dir())?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Some(0)),
        Err(e) => return Err(io(e)),
    }
    Ok(count)
}

fn approved_destination(
    root: &Path,
    model: &str,
    endpoint: &str,
    targets: &[IndexAuthorization],
    images: bool,
) -> bool {
    targets.iter().any(|target| {
        target.root == root
            && target.model == model
            && target.endpoint == endpoint
            && (!images || target.images)
    })
}

pub(crate) fn require_with_targets(
    root: &Path,
    model: &str,
    endpoint: &str,
    once: bool,
    targets: &[IndexAuthorization],
    index_dir: Option<&Path>,
    images: bool,
) -> Result<(), EngineError> {
    let root = fs::canonicalize(root).map_err(io)?;
    if once || approved_destination(&root, model, endpoint, targets, images) {
        return Ok(());
    }
    // The first external build reads consent before its storage is registered.
    let layout = crate::workspace::location::candidate(&root, index_dir)?;
    if read_grants_at(&root, &layout)?
        .iter()
        .any(|g| g.model == model && g.endpoint == endpoint && (!images || g.images))
    {
        return Ok(());
    }
    if index_dir.is_some() && !crate::workspace::location::is_registered(&root)? {
        return Err(EngineError::permission_denied(format!(
            "Remote embedding authorization required for {model} at {endpoint}. Pass --allow-remote for this command only, or approve remote embedding interactively."
        )));
    }
    let prefix = if images { "image=" } else { "" };
    Err(EngineError::permission_denied(format!(
        "Remote embedding authorization required for {model} at {endpoint}. Run zg --auth grant \"{}\" --capability embedding --scope workspace --embedding {prefix}{model} --endpoint \"{endpoint}\", or pass --allow-remote for this command only.",
        root.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::index::{IndexOptions, options::EmbeddingModelSpec},
        domain::model::Device,
    };

    #[cfg(unix)]
    #[test]
    fn unrelated_storage_symlinks_do_not_block_authorization() {
        use std::os::unix::fs::symlink;

        for name in ["index", "temp/new"] {
            let directory = tempfile::tempdir().expect("workspace");
            let root = directory.path().join("source");
            let home = root.join(".zvec-grep");
            fs::create_dir_all(home.join("temp")).expect("workspace home");
            let external = directory.path().join("external");
            fs::create_dir(&external).expect("external directory");
            symlink(&external, home.join(name)).expect("storage alias");

            assert!(read_grants(&root).expect("read missing grants").is_empty());
            let path = home.join("authorization.json");
            fs::write(&path, b"invalid consent").expect("malformed consent");
            assert_eq!(revoke_all(&root).expect("revoke malformed consent"), None);
            assert!(!path.exists());
            assert!(
                fs::symlink_metadata(home.join(name))
                    .expect("storage alias remains")
                    .is_symlink()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn authorization_rejects_symlinked_home_and_grants() {
        use std::os::unix::fs::symlink;

        for home_alias in [true, false] {
            let directory = tempfile::tempdir().expect("workspace");
            let root = directory.path().join("source");
            fs::create_dir(&root).expect("source directory");
            let home = root.join(".zvec-grep");
            let external = directory.path().join("external");
            fs::create_dir(&external).expect("external directory");
            let external_grants = external.join("authorization.json");
            fs::write(&external_grants, b"external consent").expect("external grants");
            let alias = if home_alias {
                symlink(&external, &home).expect("home alias");
                home.clone()
            } else {
                fs::create_dir(&home).expect("workspace home");
                let path = home.join("authorization.json");
                symlink(&external_grants, &path).expect("grants alias");
                path
            };

            assert!(
                read_grants(&root)
                    .err()
                    .expect("reject reading alias")
                    .message()
                    .contains("symbolic link")
            );
            assert!(
                revoke_all(&root)
                    .expect_err("reject revoking alias")
                    .message()
                    .contains("symbolic link")
            );
            assert!(
                persist_grant(Grant {
                    images: false,
                    version: 1,
                    root,
                    username: "authorization-test".into(),
                    capability: "embedding".into(),
                    scope: "workspace".into(),
                    model: "qwen/text-embedding-v4".into(),
                    endpoint: "https://example.test/embeddings".into(),
                })
                .expect_err("reject writing alias")
                .message()
                .contains("symbolic link")
            );
            assert_eq!(
                fs::read(&external_grants).expect("external grants"),
                b"external consent"
            );
            assert!(
                fs::symlink_metadata(alias)
                    .expect("alias remains")
                    .is_symlink()
            );
        }
    }

    fn isolated_authorization_root(test_name: &str) -> Option<PathBuf> {
        const FIXTURE_ENV: &str = "ZG_AUTHORIZATION_RECOVERY_TEST_ROOT";
        if let Some(root) = env::var_os(FIXTURE_ENV) {
            return Some(PathBuf::from(root));
        }
        // Child-process configuration keeps usernames and global settings isolated
        // without changing environment variables while other unit tests are running.
        let workspace = tempfile::tempdir().expect("workspace");
        let state = tempfile::tempdir().expect("authorization state");
        let output = std::process::Command::new(env::current_exe().expect("test executable"))
            .args(["--exact", test_name, "--nocapture"])
            .env(FIXTURE_ENV, workspace.path())
            .env("HOME", state.path())
            .env("USERPROFILE", state.path())
            .env("USER", "authorization-test")
            .env("USERNAME", "authorization-test")
            .env_remove("ZVEC_GREP_MODE")
            .env_remove("ZVEC_GREP_EMBEDDING")
            .env_remove("ZVEC_GREP_DEVICE")
            .env_remove("ZVEC_GREP_API_KEY")
            .env_remove("ZVEC_GREP_ENDPOINT")
            .env_remove("ZVEC_GREP_MODEL_CACHE")
            .output()
            .expect("isolated authorization test");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        None
    }

    #[test]
    fn authorization_management_preserves_nested_boundaries() {
        let Some(root) = isolated_authorization_root(
            "authorization::tests::authorization_management_preserves_nested_boundaries",
        ) else {
            return;
        };
        let root = fs::canonicalize(root).expect("parent root");
        persist_grant(Grant {
            images: false,
            version: 1,
            root: root.clone(),
            username: authorization_username().expect("username"),
            capability: "embedding".into(),
            scope: "workspace".into(),
            model: "qwen/text-embedding-v4".into(),
            endpoint: "https://parent.test/embeddings".into(),
        })
        .expect("parent grant");
        fs::write(root.join(".zvec-grep/manifest.json"), b"{}").expect("parent workspace marker");

        for (name, orphaned_index) in [("grants-only", false), ("orphaned-index", true)] {
            let child = root.join(name);
            let nested = child.join("src/nested");
            fs::create_dir_all(&nested).expect("nested source");
            let layout = WorkspaceLayout::new(&child).expect("child layout");
            if orphaned_index {
                fs::create_dir_all(layout.index_dir()).expect("orphaned index");
                let status = status_snapshot(&nested).expect("status without manifest");
                assert_eq!(status.root, child);
                assert!(status.grants.is_empty());
            } else {
                fs::create_dir(layout.storage_dir()).expect("child storage");
                fs::write(layout.authorization_path(), b"[]")
                    .expect("child authorization boundary");
            }
            grant(
                &child,
                Some("qwen/text-embedding-v4"),
                Some("https://child.test/embeddings"),
            )
            .expect("child grant");
            if !orphaned_index {
                fs::remove_file(layout.authorization_lock_path())
                    .expect("copied grants lack a lock");
            }
            let status = status_snapshot(&nested).expect("child status");
            assert_eq!(status.root, child);
            assert_eq!(status.grants.len(), 1);
            assert_eq!(status.grants[0].endpoint_host, "child.test");
            assert_eq!(revoke_all(&nested).expect("revoke child"), Some(1));
            assert_eq!(revoke_all(&nested).expect("repeat revoke"), Some(0));
            let status = status_snapshot(&nested).expect("revoked child status");
            assert_eq!(status.root, child);
            assert!(status.grants.is_empty());
            assert!(layout.authorization_lock_path().is_file());
            assert_eq!(layout.index_dir().exists(), orphaned_index);
            assert_eq!(
                status_snapshot(&root).expect("parent status").grants.len(),
                1
            );
        }
    }

    #[test]
    fn text_embedding_base_urls_resolve_before_authorization() {
        let Some(_root) = isolated_authorization_root(
            "authorization::tests::text_embedding_base_urls_resolve_before_authorization",
        ) else {
            return;
        };
        assert!(
            remote_endpoint("local/potion-code-16m-v2", None)
                .expect_err("local model cannot authorize remote access")
                .to_string()
                .contains("supported remote embedding model")
        );
        for model in ["qwen/text-embedding-v4", "qwen/qwen3.7-text-embedding"] {
            for (input, expected) in [
                ("/v1", "/v1/embeddings"),
                ("/v1/", "/v1/embeddings"),
                ("/compatible-mode/v1", "/compatible-mode/v1/embeddings"),
                ("/compatible-mode/v1/", "/compatible-mode/v1/embeddings"),
                (
                    "/gateway/v1/?api-version=2026-01",
                    "/gateway/v1/embeddings?api-version=2026-01",
                ),
                ("/v1/embeddings", "/v1/embeddings"),
                ("/custom-embeddings", "/custom-embeddings"),
                ("/v10", "/v10"),
            ] {
                let expected = format!("https://example.test{expected}");
                let resolved =
                    remote_endpoint(model, Some(&format!(" https://example.test{input} ")))
                        .expect("valid text endpoint");
                assert_eq!(resolved, expected);
                assert_eq!(
                    remote_endpoint(model, Some(&resolved)).expect("idempotent endpoint"),
                    expected
                );
            }
        }
        assert_eq!(
            remote_endpoint("qwen/qwen3-vl-embedding", Some("https://example.test/v1/"))
                .expect("multimodal endpoint"),
            "https://example.test/v1/"
        );
        for endpoint in [
            "ftp://example.test/v1",
            "https://user:password@example.test/v1",
            "https://example.test/v1#fragment",
        ] {
            assert!(remote_endpoint("qwen/qwen3.7-text-embedding", Some(endpoint)).is_err());
        }
    }

    #[test]
    fn legacy_or_corrupt_authorization_requires_revoke_before_regrant() {
        let Some(root) = isolated_authorization_root(
            "authorization::tests::legacy_or_corrupt_authorization_requires_revoke_before_regrant",
        ) else {
            return;
        };
        let home = root.join(".zvec-grep");
        fs::create_dir(&home).expect("workspace home");
        let path = home.join("authorization.json");
        let legacy = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "grants": [{
                "version": 1,
                "id": "node-grant",
                "capability": "embedding",
                "scope": "workspace",
                "workspaceRoots": [root],
                "workspaceFingerprint": "node-workspace",
                "provider": "qwen",
                "model": "text-embedding-v4",
                "endpoint": "https://provider.test/embeddings",
                "targetFingerprint": "node-target",
                "grantedAt": 1,
                "signature": "0123456789abcdef"
            }]
        }))
        .expect("Node authorization fixture");
        for bytes in [legacy, b"{broken authorization".to_vec()] {
            fs::write(&path, &bytes).expect("authorization fixture");
            let options = IndexOptions {
                root: Some(root.clone()),
                rebuild: true,
                embedding: Some(EmbeddingModelSpec {
                    reference: "qwen/text-embedding-v4".into(),
                    revision: None,
                    cache_dir: None,
                    endpoint: Some("https://provider.test/embeddings".into()),
                    device: Device::Auto,
                }),
                ..IndexOptions::default()
            };
            let error = index_authorizations(&options).expect_err("old consent is not trusted");
            assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
            assert!(error.message().contains("zg --auth revoke"));
            assert!(error.message().contains("zg --auth grant"));
            assert!(
                grant(
                    &root,
                    Some("qwen/text-embedding-v4"),
                    Some("https://provider.test/embeddings")
                )
                .is_err()
            );
            assert_eq!(fs::read(&path).expect("preserved consent"), bytes);
            revoke(&root).expect("explicitly revoke incompatible consent");
            assert!(!path.exists());
            grant(
                &root,
                Some("qwen/text-embedding-v4"),
                Some("https://provider.test/embeddings"),
            )
            .expect("grant after revoke");
            assert!(
                index_authorizations(&options)
                    .expect("new grant is valid")
                    .is_empty()
            );
        }
    }

    #[test]
    fn explicit_grant_works_before_rebuilding_a_node_index() {
        let Some(root) = isolated_authorization_root(
            "authorization::tests::explicit_grant_works_before_rebuilding_a_node_index",
        ) else {
            return;
        };
        let home = root.join(".zvec-grep");
        fs::create_dir(&home).expect("workspace home");
        let path = home.join("manifest.json");
        let bytes = serde_json::to_vec(&serde_json::json!({
            "manifestVersion": 1,
            "indexVersion": 1,
            "id": "node-index",
            "name": "workspace",
            "path": home,
            "rootPaths": [{ "absolutePath": root, "recursive": true }],
            "indexPolicy": "enabled",
            "embedding": { "provider": "qwen", "model": "text-embedding-v3", "dimension": 1024, "metric": "cosine" },
            "createdTime": 1,
            "updatedTime": 1,
            "embeddingRuntime": {}
        })).expect("Node manifest fixture");
        fs::write(&path, &bytes).expect("old manifest");
        grant(
            &root,
            Some("qwen/text-embedding-v4"),
            Some("https://provider.test/embeddings"),
        )
        .expect("explicit authorization before rebuild");
        let grants = read_grants(&fs::canonicalize(&root).expect("canonical root"))
            .expect("verified grants");
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].model, "qwen/text-embedding-v4");
        assert_eq!(grants[0].endpoint, "https://provider.test/embeddings");
        assert_eq!(fs::read(&path).expect("unchanged manifest"), bytes);
    }

    #[test]
    fn invalid_version_capability_or_scope_explains_revoke_before_regrant() {
        let Some(root) = isolated_authorization_root(
            "authorization::tests::invalid_version_capability_or_scope_explains_revoke_before_regrant",
        ) else {
            return;
        };
        let root = fs::canonicalize(root).expect("canonical root");
        let path = WorkspaceLayout::new(&root)
            .expect("layout")
            .authorization_path()
            .to_path_buf();
        for field in ["version", "capability", "scope"] {
            grant(
                &root,
                Some("qwen/text-embedding-v4"),
                Some("https://provider.test/embeddings"),
            )
            .expect("valid authorization");
            let mut records: Vec<Grant> =
                serde_json::from_slice(&fs::read(&path).expect("grant")).expect("grant list");
            match field {
                "version" => records[0].version = 0,
                "capability" => records[0].capability = "unknown".into(),
                _ => records[0].scope = "once".into(),
            }
            let bytes = serde_json::to_vec(&records).expect("invalid authorization fixture");
            fs::write(&path, &bytes).expect("invalid authorization");
            let error = read_grants(&root)
                .err()
                .expect("reject invalid authorization");
            assert_eq!(error.code(), EngineError::PERMISSION_DENIED);
            assert!(error.message().contains("zg --auth revoke"));
            assert!(error.message().contains("zg --auth grant"));
            assert_eq!(fs::read(&path).expect("preserved invalid consent"), bytes);
            revoke(&root).expect("revoke invalid authorization");
        }
    }

    #[test]
    fn single_model_discloses_one_remote_destination() {
        let directory = tempfile::tempdir().expect("workspace");
        fs::write(directory.path().join("app.rs"), "fn main() {}").expect("code");
        let spec = |reference: &str, endpoint: &str| EmbeddingModelSpec {
            reference: reference.into(),
            revision: None,
            cache_dir: None,
            endpoint: Some(endpoint.into()),
            device: Device::Auto,
        };
        let options = IndexOptions {
            root: Some(directory.path().into()),
            embedding: Some(spec(
                "qwen/text-embedding-v4",
                "https://text.example.test/embeddings",
            )),
            ..IndexOptions::default()
        };
        let targets = index_authorizations(&options).expect("destination");
        assert_eq!(targets.len(), 1);
        assert!(
            targets
                .iter()
                .any(|target| target.model == "qwen/text-embedding-v4"
                    && target.endpoint_host == "text.example.test")
        );
        assert!(
            !directory.path().join(".zvec-grep").exists(),
            "disclosure is read-only"
        );
        let approved = IndexOptions {
            authorized_remote: targets.clone(),
            ..options.clone()
        };
        assert!(
            index_authorizations(&approved)
                .expect("approved destinations")
                .is_empty()
        );
        let target = &targets[0];
        require_with_targets(
            directory.path(),
            &target.model,
            &target.endpoint,
            false,
            &targets,
            None,
            false,
        )
        .expect("exact approved destination");
        let other_root = tempfile::tempdir().expect("different workspace");
        for (root, model, endpoint) in [
            (
                directory.path(),
                target.model.as_str(),
                "https://changed.example.test/embeddings",
            ),
            (
                directory.path(),
                "qwen/unapproved-model",
                target.endpoint.as_str(),
            ),
            (
                other_root.path(),
                target.model.as_str(),
                target.endpoint.as_str(),
            ),
        ] {
            assert!(
                require_with_targets(root, model, endpoint, false, &targets, None, false).is_err()
            );
        }
        let once = IndexOptions {
            allow_remote: true,
            ..options
        };
        assert!(
            index_authorizations(&once)
                .expect("explicit invocation grant")
                .is_empty()
        );
    }

    async fn empty_remote_index(root: &Path, model: &str) {
        let engine = crate::ZvecGrep::new();
        engine
            .index(IndexOptions {
                root: Some(root.into()),
                api_key: Some("test-key".into()),
                embedding: Some(EmbeddingModelSpec {
                    reference: model.into(),
                    revision: None,
                    cache_dir: None,
                    endpoint: None,
                    device: Device::Auto,
                }),
                endpoint: Some("https://query.test/embeddings".into()),
                ..IndexOptions::default()
            })
            .await
            .expect("empty index without network");
        engine.close();
    }

    #[tokio::test]
    async fn query_disclosure_uses_index_destination_and_actual_refresh_policy() {
        use crate::api::context::{
            ContextOptions,
            options::{ContextRoute, ContextRouteMode, RefreshPolicy},
        };
        let directory = tempfile::tempdir().expect("workspace");
        empty_remote_index(directory.path(), "qwen/text-embedding-v4").await;
        let manifest = directory.path().join(".zvec-grep/manifest.json");
        let before = fs::read(&manifest).expect("manifest");
        let child = directory.path().join("docs");
        fs::create_dir(&child).expect("child directory");
        let mut request = ContextOptions {
            root: Some(child.clone()),
            query: Some("bookstore".into()),
            refresh: Some(RefreshPolicy::Off),
            ..ContextOptions::default()
        };
        assert!(
            query_authorization(&request)
                .expect("empty query")
                .is_none()
        );
        fs::write(child.join("new.md"), "bookstore").expect("pending text");
        assert!(
            query_authorization(&request)
                .expect("refresh off")
                .is_none()
        );
        request.refresh = Some(RefreshPolicy::Wait);
        let plan = query_authorization(&request)
            .expect("preflight")
            .expect("consent");
        assert!(plan.query_text && plan.workspace_content);
        assert_eq!(
            plan.target.root,
            fs::canonicalize(directory.path()).expect("root")
        );
        assert_eq!(plan.target.endpoint_host, "query.test");
        assert_eq!(fs::read(&manifest).expect("manifest"), before);
        assert!(
            !directory
                .path()
                .join(".zvec-grep/authorization.json")
                .exists()
        );
        request.refresh = Some(RefreshPolicy::Background);
        let background = query_authorization(&request)
            .expect("background")
            .expect("consent");
        assert!(background.workspace_content && !background.query_text);
        request.refresh = Some(RefreshPolicy::Wait);
        request.endpoint = Some("https://temporary.test/embeddings".into());
        let plans = query_authorizations(&request).expect("separate query and refresh consent");
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].target.endpoint_host, "temporary.test");
        assert!(plans[0].query_text && !plans[0].workspace_content);
        assert_eq!(plans[1].target.endpoint_host, "query.test");
        assert!(!plans[1].query_text && plans[1].workspace_content);
        request.authorized_remote = vec![plans[0].target.clone()];
        assert_eq!(
            query_authorizations(&request).expect("query-only consent"),
            vec![plans[1].clone()]
        );
        request.authorized_remote.clear();
        request.query = None;
        request.routes = vec![ContextRoute {
            mode: ContextRouteMode::Fts,
            query: "bookstore".into(),
        }];
        request.refresh = Some(RefreshPolicy::Off);
        assert!(query_authorization(&request).expect("FTS").is_none());
        request.refresh = Some(RefreshPolicy::Wait);
        let plan = query_authorization(&request)
            .expect("wait")
            .expect("refresh consent");
        assert!(!plan.query_text && plan.workspace_content);
        assert_eq!(plan.target.endpoint_host, "query.test");
        assert_eq!(
            fs::read(&manifest).expect("manifest unchanged by preflight"),
            before
        );
        request.allow_remote = true;
        assert!(
            query_authorization(&request)
                .expect("explicit consent")
                .is_none()
        );
    }

    #[tokio::test]
    async fn shared_vision_model_keeps_refresh_and_query_permissions_separate() {
        use crate::api::context::{
            ContextOptions,
            options::{QueryImage, RefreshPolicy},
        };
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        empty_remote_index(root, "qwen/qwen3-vl-embedding").await;

        let photo = root.join("photo.png");
        image::RgbImage::new(2, 2).save(&photo).expect("image");
        let mut request = ContextOptions {
            root: Some(root.into()),
            query: Some("search".into()),
            refresh: Some(RefreshPolicy::Wait),
            ..ContextOptions::default()
        };
        let plan = |options: &ContextOptions| {
            let plans = query_authorizations(options).expect("preflight");
            assert_eq!(plans.len(), 1, "{plans:?}");
            plans.into_iter().next().expect("shared destination")
        };
        let image = plan(&request);
        assert!(image.query_text && image.workspace_images && image.target.images);
        assert!(image.workspace_content && !image.query_image);

        request.target_kinds = vec![CollectionKind::Text];
        let filtered = plan(&request);
        assert!(filtered.workspace_images && filtered.workspace_content && !filtered.query_text);
        request.target_kinds.clear();
        request.filter.globs = vec![crate::domain::GlobRule::from("*.rs")];
        let filtered = plan(&request);
        assert!(filtered.workspace_images && filtered.workspace_content && !filtered.query_text);

        fs::write(root.join("main.rs"), "fn main() {}").expect("code");
        let both = plan(&request);
        assert!(both.workspace_images && both.workspace_content && both.query_text);
        let mut approved = request.clone();
        approved.authorize_once(&both);
        assert!(
            query_authorizations(&approved)
                .expect("one-time grant")
                .is_empty()
        );
        approved.query = None;
        approved.query_image = Some(QueryImage::Path {
            path: photo.clone(),
        });
        let changed_input = plan(&approved);
        assert!(changed_input.query_image && !changed_input.query_text);
        assert!(!changed_input.workspace_content && !changed_input.workspace_images);

        fs::remove_file(photo).expect("remove pending image");
        let code = plan(&request);
        assert!(code.query_text && code.workspace_content);
        assert!(!code.workspace_images && !code.target.images);
    }

    #[tokio::test]
    async fn index_preflight_respects_saved_and_requested_ignore_rules() {
        let directory = tempfile::tempdir().expect("fixture");
        let root = directory.path().join("source");
        fs::create_dir(&root).expect("source");
        let ignored = directory.path().join("external.ignore");
        fs::write(&ignored, "*.log\n").expect("external ignore");
        let engine = crate::ZvecGrep::new();
        engine
            .index(IndexOptions {
                root: Some(root.clone()),
                embedding: Some(EmbeddingModelSpec {
                    reference: "qwen/text-embedding-v4".into(),
                    revision: None,
                    cache_dir: None,
                    endpoint: None,
                    device: Device::Auto,
                }),
                api_key: Some("test-key".into()),
                endpoint: Some("https://provider.test/embeddings".into()),
                allow_remote: true,
                scan: crate::api::index::options::ScanRulesUpdate {
                    ignore_files: Some(vec![ignored.clone()]),
                    ..Default::default()
                },
                ..IndexOptions::default()
            })
            .await
            .expect("empty index");
        engine.close();
        let manifest = root.join(".zvec-grep/manifest.json");
        let before = fs::read(&manifest).expect("manifest");
        fs::write(&ignored, "README.md\n").expect("update external ignore");
        fs::write(root.join("README.md"), "guide").expect("new source");
        let mut request = IndexOptions {
            root: Some(root.clone()),
            ..IndexOptions::default()
        };
        assert!(
            index_authorizations(&request)
                .expect("ignored source")
                .is_empty()
        );
        request.changes = vec![crate::api::index::options::WorkspaceChange::Upsert(
            "elsewhere.rs".into(),
        )];
        request.reset_paths = true;
        let plans = index_authorizations(&request).expect("reset preflight");
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].endpoint_host, "provider.test");
        request.reset_paths = false;
        let replacement = root.join("new.ignore");
        fs::write(&replacement, "*.tmp\n").expect("replacement");
        request.scan.ignore_files = Some(vec![replacement]);
        assert_eq!(
            index_authorizations(&request).expect("replacement can reach authorization"),
            plans
        );
        assert_eq!(fs::read(&manifest).expect("unmodified manifest"), before);
    }

    fn remote_workspace(layout: WorkspaceLayout, endpoint: &str) -> Workspace {
        use crate::domain::{
            IndexDescriptor, IndexState,
            model::{EmbeddingMetric, EmbeddingModelInfo},
        };
        let source_root = layout
            .storage_dir()
            .parent()
            .expect("source root")
            .to_path_buf();
        Workspace::new(
            &source_root,
            layout,
            crate::domain::ScanRules::default(),
            crate::workspace::CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            None,
            IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    crate::domain::FtsConfig::default(),
                    std::collections::BTreeMap::from([(
                        "qwen/text-embedding-v4".into(),
                        crate::domain::model::ModelConfig {
                            endpoint: Some(endpoint.into()),
                            ..Default::default()
                        },
                    )]),
                    std::collections::BTreeMap::new(),
                    EmbeddingModelInfo::new(
                        crate::domain::model::ModelInfo::new(
                            "qwen",
                            "text-embedding-v4",
                            [
                                crate::domain::ContentKind::Text,
                                crate::domain::ContentKind::Code,
                                crate::domain::ContentKind::Image,
                            ],
                            32,
                        )
                        .expect("valid model metadata"),
                        1024,
                        EmbeddingMetric::Cosine,
                        None,
                        None,
                    )
                    .expect("valid embedding metadata"),
                    false,
                )
                .expect("index descriptor"),
            )),
        )
        .expect("manifest")
    }

    #[test]
    fn saving_a_moved_workspace_does_not_refresh_authorization() {
        let Some(directory) = isolated_authorization_root(
            "authorization::tests::saving_a_moved_workspace_does_not_refresh_authorization",
        ) else {
            return;
        };
        let original = directory.join("original");
        fs::create_dir(&original).expect("source directory");
        fs::write(original.join("source.md"), "document").expect("source");
        let endpoint = "https://provider.test/embeddings";
        grant(&original, Some("qwen/text-embedding-v4"), Some(endpoint)).expect("original consent");
        let moved = directory.join("moved");
        fs::rename(original, &moved).expect("move source and storage");
        let layout = WorkspaceLayout::new(&moved).expect("moved layout");
        let before = fs::read(layout.authorization_path()).expect("carried consent");

        // Saving current source history must not approve the new location.
        let workspace = remote_workspace(layout.clone(), endpoint);
        crate::workspace::manifest::write_workspace_manifest(layout.manifest_path(), &workspace)
            .expect("save current environment");
        let options = IndexOptions {
            root: Some(moved.clone()),
            ..IndexOptions::default()
        };
        assert_eq!(
            index_authorizations(&options)
                .expect("new consent needed")
                .len(),
            1
        );
        assert_eq!(
            fs::read(layout.authorization_path()).expect("unchanged consent"),
            before
        );

        grant(&moved, None, None).expect("explicitly approve new location");
        assert!(
            index_authorizations(&options)
                .expect("new grant applies")
                .is_empty()
        );
    }

    #[test]
    fn abandoned_build_does_not_override_active_authorization() {
        use crate::{
            api::context::{ContextOptions, options::RefreshPolicy},
            workspace::{index::prepare_build, manifest::write_workspace_manifest},
        };
        let directory = tempfile::tempdir().expect("workspace");
        let layout = WorkspaceLayout::new(directory.path()).expect("layout");
        let active = remote_workspace(layout.clone(), "https://active.test/embeddings");
        fs::write(directory.path().join("note.md"), "note").expect("source");
        fs::create_dir_all(active.layout().index_dir()).expect("active generation");
        write_workspace_manifest(active.layout().manifest_path(), &active).expect("write active");
        let target = remote_workspace(layout, "https://staging.test/embeddings");
        prepare_build(&target).expect("staged build");
        let index = index_authorization(&IndexOptions {
            root: Some(directory.path().into()),
            ..IndexOptions::default()
        })
        .expect("index disclosure")
        .expect("remote index");
        assert_eq!(index.endpoint_host, "active.test");
        let query = query_authorization(&ContextOptions {
            root: Some(directory.path().into()),
            query: Some("query".into()),
            refresh: Some(RefreshPolicy::Wait),
            ..ContextOptions::default()
        })
        .expect("query disclosure")
        .expect("remote query");
        assert_eq!(query.target.endpoint_host, "active.test");
        assert!(query.query_text);
        assert!(query.workspace_content);

        // An abandoned initial build must not silently select its remote model.
        fs::remove_file(active.layout().manifest_path()).expect("unpublished workspace");
        let child = directory.path().join("src/nested");
        fs::create_dir_all(&child).expect("nested source directory");
        assert!(
            index_authorization(&IndexOptions {
                root: Some(child),
                ..IndexOptions::default()
            })
            .expect("default local model")
            .is_none()
        );
    }

    #[test]
    fn index_disclosure_matches_destination_without_creating_state() {
        let directory = tempfile::tempdir().expect("workspace");
        fs::write(directory.path().join("note.md"), "note").expect("source");
        let mut options = IndexOptions {
            root: Some(directory.path().into()),
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                cache_dir: None,
                endpoint: Some("https://provider.test:8443/v1/embeddings".into()),
                device: Device::Auto,
            }),
            ..IndexOptions::default()
        };
        let target = index_authorization(&options)
            .expect("plan")
            .expect("remote consent");
        assert_eq!(target.endpoint_host, "provider.test:8443");
        assert_eq!(target.workspace_roots, vec![target.root.clone()]);
        assert_eq!(target.model, "qwen/text-embedding-v4");
        assert!(!directory.path().join(".zvec-grep").exists());
        options.endpoint = Some("https://override.test/embeddings".into());
        assert_eq!(
            index_authorization(&options)
                .expect("override")
                .expect("consent")
                .endpoint_host,
            "override.test"
        );
        options.allow_remote = true;
        assert!(index_authorization(&options).expect("once").is_none());
        options.allow_remote = false;
        options.embedding.as_mut().expect("model").reference = "local/potion-code-16m-v2".into();
        assert!(index_authorization(&options).expect("local").is_none());
    }

    #[test]
    fn disclosure_and_status_use_the_same_endpoint_host() {
        let Some(root) = isolated_authorization_root(
            "authorization::tests::disclosure_and_status_use_the_same_endpoint_host",
        ) else {
            return;
        };
        fs::write(root.join("note.md"), "note").expect("source");
        for (endpoint, expected) in [
            ("https://provider.test/v1/embeddings", "provider.test"),
            ("https://provider.test:443/v1/embeddings", "provider.test"),
            (
                "https://provider.test:8443/v1/embeddings",
                "provider.test:8443",
            ),
            ("http://[::1]:8080/v1/embeddings", "[::1]:8080"),
        ] {
            let target = index_authorization(&IndexOptions {
                root: Some(root.clone()),
                embedding: Some(EmbeddingModelSpec {
                    reference: "qwen/text-embedding-v4".into(),
                    revision: None,
                    cache_dir: None,
                    endpoint: Some(endpoint.into()),
                    device: Device::Auto,
                }),
                ..IndexOptions::default()
            })
            .expect("disclosure")
            .expect("consent required");
            assert_eq!(target.endpoint_host, expected);
            grant_index(&target).expect("grant");
            let status = status_snapshot(&root).expect("verified status");
            assert_eq!(status.grants.len(), 1);
            assert_eq!(status.grants[0].endpoint_host, target.endpoint_host);
            assert_eq!(revoke_all(&root).expect("revoke"), Some(1));
        }
    }

    #[tokio::test]
    async fn nested_index_authorization_ignores_parent_manifest_and_grants() {
        let Some(root) = isolated_authorization_root(
            "authorization::tests::nested_index_authorization_ignores_parent_manifest_and_grants",
        ) else {
            return;
        };
        let engine = crate::ZvecGrep::new();
        let parent_options = IndexOptions {
            root: Some(root.clone()),
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                cache_dir: None,
                endpoint: Some("https://parent.test/embeddings".into()),
                device: Device::Auto,
            }),
            api_key: Some("parent-test-key".into()),
            allow_remote: true,
            ..IndexOptions::default()
        };
        engine
            .index(parent_options.clone())
            .await
            .expect("empty parent index");
        engine.close();
        let parent_manifest = root.join(".zvec-grep/manifest.json");
        let before = fs::read(&parent_manifest).expect("parent manifest");
        let mut unapproved = parent_options;
        unapproved.allow_remote = false;
        fs::write(root.join("parent.md"), "parent").expect("parent source");
        let parent_target = index_authorization(&unapproved)
            .expect("parent plan")
            .expect("parent consent");
        grant_index(&parent_target).expect("parent grant");

        let child = root.join("sub");
        fs::create_dir(&child).expect("child directory");
        fs::write(child.join("child.md"), "child").expect("child source");
        let mut options = IndexOptions {
            root: Some(child.clone()),
            ..unapproved.clone()
        };
        let target = index_authorization(&options)
            .expect("child plan")
            .expect("parent grant does not authorize child");
        assert_eq!(target.root, fs::canonicalize(&child).expect("child root"));
        assert_eq!(target.workspace_roots, vec![target.root.clone()]);
        options.embedding.as_mut().expect("child model").reference =
            "qwen/qwen3.7-text-embedding".into();
        options.endpoint = Some("https://child.test/embeddings".into());
        for rebuild in [false, true] {
            options.rebuild = rebuild;
            let target = index_authorization(&options)
                .expect("independent child plan")
                .expect("child consent");
            assert_eq!(target.root, fs::canonicalize(&child).expect("child root"));
            assert_eq!(target.model, "qwen/qwen3.7-text-embedding");
            assert_eq!(target.endpoint, "https://child.test/embeddings");
        }
        assert_eq!(
            fs::read(parent_manifest).expect("parent manifest unchanged"),
            before
        );
        assert!(
            !child.join(".zvec-grep").exists(),
            "preflight does not create child state"
        );
    }

    #[tokio::test]
    async fn external_auth_mutations_recheck_registration_after_locking() {
        let Some(root) = isolated_authorization_root(
            "authorization::tests::external_auth_mutations_recheck_registration_after_locking",
        ) else {
            return;
        };
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir(&first).expect("first root");
        fs::create_dir(&second).expect("second root");
        let first = fs::canonicalize(&first).expect("canonical first");
        let second = fs::canonicalize(&second).expect("canonical second");
        let storage = first.parent().expect("parent").join("shared-storage");
        let engine = crate::ZvecGrep::new();
        engine
            .index(IndexOptions {
                root: Some(first.clone()),
                index_dir: Some(storage.clone()),
                ..IndexOptions::default()
            })
            .await
            .expect("index first");
        let layout = WorkspaceLayout::at(storage.clone()).expect("storage layout");
        engine
            .drop_index(crate::api::info::InfoOptions {
                root: Some(first.clone()),
                ..Default::default()
            })
            .await
            .expect("drop first");

        // P1: A stale explicit grant resolved while registered must not write back after drop.
        let stale_first_grant = Grant {
            images: false,
            version: 1,
            root: first.clone(),
            username: authorization_username().expect("username"),
            capability: "embedding".into(),
            scope: "workspace".into(),
            model: "qwen/text-embedding-v4".into(),
            endpoint: "https://provider.test/embeddings".into(),
        };
        let err = persist_grant_at(stale_first_grant, &layout, Some(storage.as_path()), true)
            .expect_err("stale explicit grant after drop must fail");
        assert_eq!(err.code(), EngineError::RESOURCE_BUSY);
        assert!(!storage.join("authorization.json").exists());

        // P2-2: A stale registered grant must never recreate a removed external directory.
        let missing = first.parent().expect("parent").join("removed-storage");
        let missing_layout = WorkspaceLayout::at(missing.clone()).expect("missing layout");
        let stale_missing_grant = Grant {
            images: false,
            version: 1,
            root: first.clone(),
            username: authorization_username().expect("username"),
            capability: "embedding".into(),
            scope: "workspace".into(),
            model: "qwen/text-embedding-v4".into(),
            endpoint: "https://provider.test/embeddings".into(),
        };
        let err = persist_grant_at(stale_missing_grant, &missing_layout, None, true)
            .expect_err("missing external directory must fail");
        assert_eq!(err.code(), EngineError::RESOURCE_BUSY);
        assert!(!missing.exists(), "must not recreate missing external dir");

        // P2-1: A stale revoke for the previous owner must not delete a reusing workspace's grants.
        engine
            .index(IndexOptions {
                root: Some(second.clone()),
                index_dir: Some(storage.clone()),
                ..IndexOptions::default()
            })
            .await
            .expect("second reuses storage");
        grant(
            &second,
            Some("qwen/text-embedding-v4"),
            Some("https://provider.test/embeddings"),
        )
        .expect("grant second");
        let err = revoke_all_at(&first, &layout, true)
            .expect_err("stale revoke for previous owner must fail");
        assert_eq!(err.code(), EngineError::RESOURCE_BUSY);
        assert_eq!(
            status_snapshot(&second)
                .expect("second status")
                .grants
                .len(),
            1
        );
        engine.close();
    }
}
