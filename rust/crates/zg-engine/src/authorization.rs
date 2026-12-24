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

/// Data categories covered by a remote workspace authorization grant (v2.2 §7.3 / T24).
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorizationDataScope {
    TextCode,
    DocumentMedia,
}

fn default_legacy_data_scopes() -> Vec<AuthorizationDataScope> {
    vec![AuthorizationDataScope::TextCode]
}

/// Required data scopes for indexing/refreshing workspace content with `model` when
/// document media (embedded images / rendered formulas / standalone images) are present.
#[must_use]
pub fn required_data_scopes_for_model(model: &str) -> Vec<AuthorizationDataScope> {
    if matches!(remote_model_is_text(model), Ok(false)) {
        vec![
            AuthorizationDataScope::TextCode,
            AuthorizationDataScope::DocumentMedia,
        ]
    } else {
        vec![AuthorizationDataScope::TextCode]
    }
}

/// Result of bounded workspace-level media preflight inspection for remote authorization (S02).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceMediaPreflight {
    /// Confirmed media-bearing file (standalone image, referenced DOCX drawing, or OMML math).
    Present,
    /// All inspected files within preflight budgets contain no media projections.
    Absent,
    /// At least one `.docx` or workspace scan cap reached preflight limits without finding
    /// confirmed media; final media consent is enforced at runtime by [`RemoteMediaAuthGate`].
    Uncertain,
}

/// Inspects `root` under bounded preflight budgets to classify whether the workspace contains
/// confirmed media-bearing files (standalone images, or `.docx` files with referenced non-hidden
/// drawings or OMML math elements — S02).
///
/// Pure-text `.docx` files (including prose mentioning `"GeoMath"` or unreferenced `word/media/`
/// entries) return [`WorkspaceMediaPreflight::Absent`] so authorization preflight does not
/// prematurely demand `document_media` consent. Oversized `.docx` files return
/// [`WorkspaceMediaPreflight::Uncertain`], deferring final enforcement to the runtime hard gate.
#[must_use]
pub fn workspace_media_preflight(root: &Path) -> WorkspaceMediaPreflight {
    const MAX_PREFLIGHT_ENTRIES: usize = 8_192;
    let walker = ripgrep::ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .filter_entry(|entry| {
            entry
                .file_name()
                .to_str()
                .is_none_or(|name| name != ".git" && name != ".zvec-grep")
        })
        .build();
    let mut saw_uncertain = false;
    for (seen, entry) in walker.enumerate() {
        if seen >= MAX_PREFLIGHT_ENTRIES {
            saw_uncertain = true;
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        if crate::domain::is_phase1_supported_docx_path(path) {
            match zg_ooxml::preflight_docx_media(path) {
                zg_ooxml::DocxMediaPreflight::Present => return WorkspaceMediaPreflight::Present,
                zg_ooxml::DocxMediaPreflight::Uncertain => saw_uncertain = true,
                zg_ooxml::DocxMediaPreflight::Absent => {}
            }
        } else if crate::domain::FileFormat::from_path(path)
            .is_ok_and(|fmts| crate::domain::FileCategory::Image.matches_any(&fmts))
        {
            return WorkspaceMediaPreflight::Present;
        }
    }
    if saw_uncertain {
        WorkspaceMediaPreflight::Uncertain
    } else {
        WorkspaceMediaPreflight::Absent
    }
}

/// Required data scopes for `root` with `model`: only demands `DocumentMedia` upfront when BOTH
/// the model supports images AND workspace media preflight confirms media presence (S02).
/// When preflight is [`WorkspaceMediaPreflight::Uncertain`], indexing starts under `TextCode`
/// and enforces `DocumentMedia` via [`RemoteMediaAuthGate`] before any visual payload is uploaded.
#[must_use]
pub fn required_data_scopes_for_workspace(root: &Path, model: &str) -> Vec<AuthorizationDataScope> {
    if matches!(remote_model_is_text(model), Ok(false))
        && workspace_media_preflight(root) == WorkspaceMediaPreflight::Present
    {
        vec![
            AuthorizationDataScope::TextCode,
            AuthorizationDataScope::DocumentMedia,
        ]
    } else {
        vec![AuthorizationDataScope::TextCode]
    }
}

fn scopes_cover(granted: &[AuthorizationDataScope], required: &[AuthorizationDataScope]) -> bool {
    required.iter().all(|req| granted.contains(req))
}

fn one_time_covers_scope(
    scope: AuthorizationDataScope,
    allow_remote_text: bool,
    allow_remote_media: bool,
) -> bool {
    match scope {
        // Strictly independent one-time scopes (v2.2 §7.3 / S02-R2 / T24):
        // `--allow-remote` authorizes `text_code` only; `--allow-remote-media` authorizes `document_media` only.
        AuthorizationDataScope::TextCode => allow_remote_text,
        AuthorizationDataScope::DocumentMedia => allow_remote_media,
    }
}

struct ScopeAuthCheck<'a> {
    root: &'a Path,
    model: &'a str,
    endpoint: &'a str,
    allow_remote_text: bool,
    allow_remote_media: bool,
    targets: &'a [IndexAuthorization],
}

fn all_scopes_authorized(
    check: &ScopeAuthCheck<'_>,
    grants: &[ScopedGrant],
    required_scopes: &[AuthorizationDataScope],
) -> bool {
    required_scopes.iter().all(|&scope| {
        one_time_covers_scope(scope, check.allow_remote_text, check.allow_remote_media)
            || approved_destination_for_scopes(
                check.root,
                check.model,
                check.endpoint,
                check.targets,
                &[scope],
            )
            || grants.iter().any(|g| {
                g.model == check.model
                    && g.endpoint == check.endpoint
                    && g.data_scopes.contains(&scope)
            })
    })
}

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
    #[serde(default = "default_legacy_data_scopes")]
    pub data_scopes: Vec<AuthorizationDataScope>,
}

/// Workspace consent matching the current environment, without terminal presentation details.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthorizationStatus {
    pub root: PathBuf,
    pub path: PathBuf,
    pub granted: bool,
    pub grants: Vec<AuthorizationGrantStatus>,
}

/// A remote destination approved for a workspace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthorizationGrantStatus {
    pub model: String,
    pub endpoint: String,
    pub endpoint_host: String,
    pub data_scopes: Vec<AuthorizationDataScope>,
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
    // A single disclosure covers both kinds sent to the same destination.
    if let [text, image] = &targets[..]
        && text.model == image.model
        && text.endpoint == image.endpoint
    {
        let mut target = image.clone();
        target.data_scopes.clone_from(&text.data_scopes);
        return Ok(vec![target]);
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
    let mut document_target = None;
    if let Some(model) = &models.text
        && models.image.as_ref() == Some(model)
        && !model.starts_with("local/")
        && !options.allow_remote_media
    {
        let endpoint = index_endpoint(options, existing, model)?;
        let layout = crate::workspace::location::candidate(root, options.index_dir.as_deref())?;
        let check = ScopeAuthCheck {
            root,
            model,
            endpoint: &endpoint,
            allow_remote_text: options.allow_remote,
            allow_remote_media: options.allow_remote_media,
            targets: &options.authorized_remote,
        };
        if !all_scopes_authorized(
            &check,
            &scoped_grants_at(root, &layout)?,
            &[AuthorizationDataScope::DocumentMedia],
        ) {
            let url = reqwest::Url::parse(&endpoint)
                .map_err(|_| EngineError::invalid_argument("Invalid embedding endpoint"))?;
            document_target = Some(IndexAuthorization {
                root: root.to_owned(),
                workspace_roots: vec![root.to_owned()],
                model: model.clone(),
                endpoint_host: format_endpoint_host(&url),
                endpoint,
                images: false,
                index_dir: options.index_dir.clone(),
                data_scopes: vec![
                    AuthorizationDataScope::TextCode,
                    AuthorizationDataScope::DocumentMedia,
                ],
            });
            wanted.insert(CollectionKind::Text);
        }
    }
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
    let mut targets: Vec<_> = targets
        .into_iter()
        .filter_map(|(kind, target)| pending.kinds.contains(&kind).then_some(target))
        .collect();
    if let Some(target) = document_target.filter(|_| pending.document_media) {
        if let Some(existing) = targets
            .iter_mut()
            .find(|t| t.model == target.model && t.endpoint == target.endpoint)
        {
            existing.data_scopes = target.data_scopes;
        } else {
            targets.push(target);
        }
    }
    Ok((targets, pending))
}

pub(crate) fn bind_index_key(
    options: &mut crate::api::index::IndexOptions,
    existing: Option<&Workspace>,
) -> Result<(), EngineError> {
    let models = service::effective_models(existing, options)?;
    let remote = [models.text, models.image]
        .into_iter()
        .flatten()
        .find(|model| !model.starts_with("local/"));
    if let Some(model) = remote {
        let endpoint = index_endpoint(options, existing, &model)?;
        options.expected_key_destination = Some((model, endpoint));
    } else {
        // A queued local build must not accidentally provide a key to a later configuration.
        options.api_key = None;
        options.runtime_api_key = None;
    }
    Ok(())
}

fn index_endpoint(
    options: &crate::api::index::IndexOptions,
    existing: Option<&Workspace>,
    model: &str,
) -> Result<String, EngineError> {
    let saved = existing
        .and_then(|m| m.index().descriptor())
        .and_then(|index| index.embedding_config(model));
    let explicit_endpoint = options.endpoint.as_deref().or_else(|| {
        options
            .embedding
            .as_ref()
            .filter(|embedding| embedding.reference == model)
            .and_then(|embedding| embedding.endpoint.as_deref())
    });
    let config = crate::config::read()?;
    let http = crate::config::resolve_http_model(
        &config,
        model,
        saved,
        explicit_endpoint,
        options.rebuild,
    )?;
    let endpoint = remote_endpoint(
        model,
        http.as_ref()
            .and_then(|config| config.endpoint.as_deref())
            .or(explicit_endpoint)
            .or_else(|| saved.and_then(|runtime| runtime.endpoint.as_deref())),
    )?;
    if options.configured_endpoints_only {
        require_configured_endpoint(&config, model, &endpoint)?;
    }
    Ok(endpoint)
}

fn authorization_for_model(
    options: &crate::api::index::IndexOptions,
    workspace_root: &Path,
    existing: Option<&Workspace>,
    model: String,
    images: bool,
) -> Result<Option<IndexAuthorization>, EngineError> {
    if model.starts_with("local/") {
        return Ok(None);
    }
    let endpoint = index_endpoint(options, existing, &model)?;
    if options.allow_remote {
        return Ok(None);
    }
    let root = fs::canonicalize(workspace_root).map_err(io)?;
    if (!images
        && scoped_grants_at(
            &root,
            &crate::workspace::location::candidate(&root, options.index_dir.as_deref())?,
        )?
        .iter()
        .any(|g| {
            g.model == model
                && g.endpoint == endpoint
                && g.data_scopes.contains(&AuthorizationDataScope::TextCode)
        }))
        || approved_destination(&root, &model, &endpoint, &options.authorized_remote, images)
        || workspace_authorized(
            &root,
            &crate::workspace::location::candidate(&root, options.index_dir.as_deref())?,
        )?
    {
        return Ok(None);
    }
    let url = reqwest::Url::parse(&endpoint)
        .map_err(|_| EngineError::invalid_argument("Invalid embedding endpoint"))?;
    let endpoint_host = format_endpoint_host(&url);
    let workspace_roots = vec![root.clone()];
    Ok(Some(IndexAuthorization {
        images,
        data_scopes: default_legacy_data_scopes(),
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

/// Resolve the effective refresh policy for a search request across direct, daemon, and MCP paths,
/// enforcing pure-FTS offline semantics (v2.2 §7.3(2), T25).
///
/// # Errors
/// Returns an error if the request is malformed or explicitly requests refresh on a remote
/// workspace during a pure-FTS query.
pub fn resolve_search_refresh_policy(
    options: &crate::api::context::ContextOptions,
    default_auto_policy: crate::api::context::options::RefreshPolicy,
) -> Result<crate::api::context::options::RefreshPolicy, EngineError> {
    if options.rg {
        return Ok(crate::api::context::options::RefreshPolicy::Off);
    }
    let request = crate::pipelines::indexed_search::context::QueryInput::inspect(options)?;
    options.effective_refresh_policy(request.uses_vectors(), default_auto_policy)
}

/// Resolve consent against the index a waiting query will use. The scan can
/// read changed files, so keep it off the async executor.
///
/// # Errors
/// Returns admission, invalid request, workspace or consent errors.
pub async fn preflight_query(
    mut options: crate::api::context::ContextOptions,
) -> Result<Vec<QueryAuthorization>, EngineError> {
    if options.rg {
        return Ok(Vec::new());
    }
    if options.is_pure_fts() {
        resolve_search_refresh_policy(&options, crate::api::context::options::RefreshPolicy::Wait)?;
        return Ok(Vec::new());
    }
    if options.waits_for_refresh() {
        let root = resolve_directory(options.root.as_deref())?;
        if let Some((_, layout)) = find_nearest_workspace(&root)? {
            crate::workspace::lock::LockWait::new(
                options.signal.as_ref(),
                options.lock_timeout_ms,
            )?
            .wait_for_writers(&layout)
            .await?;
        }
    }
    let signal = options
        .signal
        .as_ref()
        .map(tokio_util::sync::CancellationToken::child_token)
        .unwrap_or_default();
    let _guard = signal.clone().drop_guard();
    options.signal = Some(signal.clone());
    tokio::select! {
        biased;
        () = signal.cancelled() => Err(EngineError::cancelled("Query authorization was cancelled")),
        result = tokio::task::spawn_blocking(move || query_authorizations(&options)) => {
            result.map_err(|error| EngineError::internal(format!("Authorization worker failed: {error}")))?
        }
    }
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
    let refresh = options.effective_refresh_policy(input.uses_vectors(), RefreshPolicy::Wait)?
        != RefreshPolicy::Off;
    if !input.uses_vectors() && !refresh {
        return Ok(Vec::new());
    }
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
    let mut authorizations = if !options.allow_remote && input.uses_vectors() {
        query_input_authorizations(options, &root, &manifest, &targets)?
    } else {
        Vec::new()
    };
    let (workspace, pending) = if refresh {
        let request = IndexOptions {
            root: Some(root.clone()),
            configured_endpoints_only: options.configured_endpoints_only,
            allow_remote: options.allow_remote,
            allow_remote_media: options.allow_remote_media,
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
        configured_endpoints_only: options.configured_endpoints_only,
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
        if target
            .data_scopes
            .contains(&AuthorizationDataScope::DocumentMedia)
        {
            previous.target.data_scopes = target.data_scopes;
        }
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

/// Approves remote embedding for the workspace disclosed by the current operation,
/// including future text and image requests to other remote models and endpoints.
///
/// # Errors
/// Returns errors for invalid destinations, an unknown username, or inaccessible consent.
pub fn grant_index(target: &IndexAuthorization) -> Result<(), EngineError> {
    let root = fs::canonicalize(&target.root).map_err(io)?;
    remote_endpoint(&target.model, Some(&target.endpoint))?;
    let (layout, was_registered) = crate::workspace::location::candidate_with_registration(
        &root,
        target.index_dir.as_deref(),
    )?;
    let scoped = if target
        .data_scopes
        .contains(&AuthorizationDataScope::DocumentMedia)
    {
        Some(ScopedGrant {
            version: 1,
            root: root.clone(),
            username: authorization_username()?,
            capability: "embedding".into(),
            scope: "workspace".into(),
            model: target.model.clone(),
            endpoint: target.endpoint.clone(),
            data_scopes: target.data_scopes.clone(),
        })
    } else {
        None
    };
    persist_grant_at(
        &root,
        &layout,
        target.index_dir.as_deref(),
        was_registered,
        GrantMode::Workspace(scoped),
    )
}

const GRANT_VERSION: u32 = 2;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    version: u32,
    root: PathBuf,
    /// Username at explicit authorization; independent of manifest updates.
    username: String,
    capability: String,
    scope: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    destinations: Vec<ScopedGrant>,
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
    if let Some(endpoint) = endpoint {
        return canonical_remote_endpoint(reference, endpoint);
    }
    configured_endpoint(&crate::config::read()?, reference)?
        .ok_or_else(|| EngineError::invalid_argument("Remote embedding endpoint is missing"))
}

/// A request override or saved manifest must never define where implicit credentials can go.
pub(crate) fn configured_endpoint(
    config: &serde_json::Value,
    reference: &str,
) -> Result<Option<String>, EngineError> {
    let endpoint =
        crate::config::string(config, &["models", reference, "endpoint"]).or_else(|| {
            match get_embedding_model_catalog_entry(reference) {
                Some(EmbeddingCatalogEntry::Qwen(entry)) => Some(
                    env::var("ZVEC_GREP_ENDPOINT")
                        .unwrap_or_else(|_| entry.default_endpoint.to_owned()),
                ),
                _ => None,
            }
        });
    endpoint
        .map(|url| canonical_remote_endpoint(reference, &url))
        .transpose()
}

pub(crate) fn require_configured_endpoint(
    config: &serde_json::Value,
    reference: &str,
    endpoint: &str,
) -> Result<(), EngineError> {
    if configured_endpoint(config, reference)?.as_deref() != Some(endpoint) {
        return Err(EngineError::permission_denied(format!(
            "Cannot use an unconfigured endpoint for {reference} from MCP or a watcher. Configure the service locally first."
        )));
    }
    Ok(())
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

#[derive(Serialize, Deserialize, Clone)]
struct ScopedGrant {
    version: u32,
    root: PathBuf,
    username: String,
    capability: String,
    scope: String,
    model: String,
    endpoint: String,
    #[serde(default = "default_legacy_data_scopes")]
    data_scopes: Vec<AuthorizationDataScope>,
}

fn read_grants(root: &Path) -> Result<Vec<ScopedGrant>, EngineError> {
    let layout = crate::workspace::location::candidate(root, None)?;
    scoped_grants_at(root, &layout)
}

fn scoped_grants_at(
    root: &Path,
    layout: &WorkspaceLayout,
) -> Result<Vec<ScopedGrant>, EngineError> {
    let Some(username) = current_username() else {
        return Ok(Vec::new());
    };
    let grants = match read_grant(layout.authorization_path())? {
        // Old destination records without an explicit scope establish storage
        // ownership only. Rebuilding an old index must prompt for fresh consent.
        Some(GrantFile::Destinations(records)) => records
            .into_iter()
            .filter(|record| record.get("data_scopes").is_some())
            .map(serde_json::from_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(json)?,
        Some(GrantFile::Workspace(grant)) if grant.root == root && grant.username == username => {
            grant.destinations
        }
        _ => Vec::new(),
    };
    Ok(grants
        .into_iter()
        .filter(|g| {
            g.root == root
                && g.username == username
                && g.version == 1
                && g.capability == "embedding"
                && g.scope == "workspace"
        })
        .collect())
}

/// Persists explicit workspace consent covering the specified `data_scopes`.
///
/// # Errors
/// Returns an error for invalid models, roots, an unknown username, or inaccessible consent.
pub fn grant_with_scopes(
    root: &Path,
    model: Option<&str>,
    endpoint: Option<&str>,
    data_scopes: &[AuthorizationDataScope],
) -> Result<String, EngineError> {
    let (root, layout, registered) = workspace_target(root, false)?;
    let manifest = inspect_workspace_manifest(&root, &layout)?.into_workspace(true)?;
    let config = crate::config::read()?;
    let model = model
        .map(str::to_owned)
        .or_else(|| {
            manifest
                .as_ref()
                .and_then(|m| m.index().descriptor())
                .map(crate::domain::IndexDescriptor::default_embedding_model)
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
    let mut scopes = if data_scopes.is_empty() {
        default_legacy_data_scopes()
    } else {
        data_scopes.to_vec()
    };
    if !scopes.contains(&AuthorizationDataScope::TextCode) {
        scopes.insert(0, AuthorizationDataScope::TextCode);
    }
    let grant = ScopedGrant {
        version: 1,
        root: root.clone(),
        username: authorization_username()?,
        capability: "embedding".into(),
        scope: "workspace".into(),
        model,
        endpoint,
        data_scopes: scopes,
    };
    persist_grant_at(
        &root,
        &layout,
        None,
        registered,
        GrantMode::Destination(grant),
    )?;
    status(&root)
}

/// Approves any remote embedding model and endpoint for the current user and workspace.
///
/// # Errors
/// Returns an error for invalid roots, an unknown username, or inaccessible consent.
pub fn grant(root: &Path) -> Result<String, EngineError> {
    let (root, layout, was_registered) = workspace_target(root, false)?;
    persist_grant_at(
        &root,
        &layout,
        None,
        was_registered,
        GrantMode::Workspace(None),
    )?;
    status(&root)
}

enum GrantMode {
    /// Workspace-wide text and image consent, with optional destination-bound document media.
    Workspace(Option<ScopedGrant>),
    Destination(ScopedGrant),
}

fn persist_grant_at(
    root: &Path,
    layout: &WorkspaceLayout,
    explicit_index_dir: Option<&Path>,
    was_registered: bool,
    mode: GrantMode,
) -> Result<(), EngineError> {
    let mut grant = Grant {
        destinations: Vec::new(),
        version: GRANT_VERSION,
        root: root.to_owned(),
        username: authorization_username()?,
        capability: "embedding".into(),
        scope: "workspace".into(),
    };
    if was_registered {
        if !directory_exists(layout.storage_dir())? {
            return Err(EngineError::resource_busy(
                "Workspace storage registration changed; retry authorization",
            ));
        }
    } else if layout.storage_dir() != root.join(".zvec-grep") {
        return Err(EngineError::resource_busy(
            "External storage must be registered before saving workspace authorization",
        ));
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
    // A grant in explicit storage must still belong to the disclosed workspace.
    let previous = authorization_owner(layout.authorization_path())?;
    if explicit_index_dir.is_some() && previous.is_some_and(|saved| saved != root) {
        return Err(EngineError::invalid_argument(
            "Index directory belongs to another workspace",
        ));
    }
    let mut records = scoped_grants_at(root, layout)?;
    let workspace = matches!(mode, GrantMode::Workspace(_));
    if let GrantMode::Destination(scoped) | GrantMode::Workspace(Some(scoped)) = mode {
        records.retain(|g| g.model != scoped.model || g.endpoint != scoped.endpoint);
        records.push(scoped);
        if !workspace && !workspace_authorized(root, layout)? {
            let bytes = serde_json::to_vec_pretty(&records).map_err(json)?;
            atomic_write(layout.authorization_path(), &bytes)?;
            return sync_directory(layout.storage_dir());
        }
    }
    grant.destinations = records;
    let bytes = serde_json::to_vec_pretty(&grant).map_err(json)?;
    atomic_write(layout.authorization_path(), &bytes)?;
    sync_directory(layout.storage_dir())
}

/// Destination-scoped records establish storage ownership only. They never grant
/// workspace-wide access, even when the request matches the old destination.
#[derive(Deserialize)]
#[serde(untagged)]
enum GrantFile {
    // Match arrays first so serde cannot decode a list as a positional Grant.
    Destinations(Vec<serde_json::Value>),
    Workspace(Grant),
}

impl GrantFile {
    fn root(&self) -> Option<&Path> {
        match self {
            Self::Workspace(grant) => Some(&grant.root),
            Self::Destinations(records) => records.first()?["root"].as_str().map(Path::new),
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::Workspace(grant) => {
                grant.version == GRANT_VERSION
                    && grant.root.is_absolute()
                    && !grant.username.trim().is_empty()
                    && grant.capability == "embedding"
                    && grant.scope == "workspace"
            }
            Self::Destinations(records) => records.iter().all(|record| {
                record["version"] == 1
                    && record["capability"] == "embedding"
                    && record["scope"] == "workspace"
                    && record["root"].as_str().is_some_and(|root| {
                        Path::new(root).is_absolute() && Some(Path::new(root)) == self.root()
                    })
                    && record["username"].is_string()
                    && record["model"].is_string()
                    && record["endpoint"].is_string()
            }),
        }
    }
}

fn read_grant(path: &Path) -> Result<Option<GrantFile>, EngineError> {
    if !file_exists(path)? {
        return Ok(None);
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io(e)),
    };
    let saved: GrantFile = serde_json::from_slice(&bytes).map_err(|error| {
        EngineError::invalid_argument(format!(
            "Invalid workspace authorization format in {}: {error}; run `zg --auth revoke`, then authorize again with `zg --auth grant`",
            path.display()
        ))
    })?;
    if !saved.valid() {
        return Err(EngineError::permission_denied(format!(
            "Invalid workspace authorization in {}; run `zg --auth revoke`, then authorize again with `zg --auth grant`",
            path.display()
        )));
    }
    Ok(Some(saved))
}

pub(crate) fn authorization_owner(path: &Path) -> Result<Option<PathBuf>, EngineError> {
    Ok(read_grant(path)?
        .as_ref()
        .and_then(GrantFile::root)
        .map(Path::to_owned))
}

fn workspace_authorized(root: &Path, layout: &WorkspaceLayout) -> Result<bool, EngineError> {
    let _ = file_exists(layout.authorization_lock_path())?;
    Ok(matches!(
        read_grant(layout.authorization_path())?,
        Some(GrantFile::Workspace(grant))
            if grant.root == root && current_username().as_deref() == Some(grant.username.as_str())
    ))
}

/// Reports consent matching the current environment without creating any state.
///
/// # Errors
/// Returns an error if existing consent cannot be read or validated.
pub fn status_snapshot(root: &Path) -> Result<AuthorizationStatus, EngineError> {
    let (root, layout, _) = workspace_target(root, true)?;
    let grants = scoped_grants_at(&root, &layout)?
        .into_iter()
        .map(|grant| {
            let endpoint_host = reqwest::Url::parse(&grant.endpoint)
                .map_or_else(|_| grant.endpoint.clone(), |url| format_endpoint_host(&url));
            AuthorizationGrantStatus {
                model: grant.model,
                endpoint: grant.endpoint,
                endpoint_host,
                data_scopes: grant.data_scopes,
            }
        })
        .collect();
    Ok(AuthorizationStatus {
        grants,
        granted: workspace_authorized(&root, &layout)?,
        path: layout.authorization_path().to_path_buf(),
        root,
    })
}

/// Reports consent matching the current environment without creating any state.
///
/// # Errors
/// Returns an error if existing consent cannot be read or validated.
pub fn status(root: &Path) -> Result<String, EngineError> {
    let status = status_snapshot(root)?;
    if !status.granted && !status.grants.is_empty() {
        let destinations = status
            .grants
            .iter()
            .map(|grant| {
                let scopes = grant
                    .data_scopes
                    .iter()
                    .map(|s| match s {
                        AuthorizationDataScope::TextCode => "text_code",
                        AuthorizationDataScope::DocumentMedia => "document_media",
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "Model: {}\nEndpoint: {}\nData Scopes: {scopes}",
                    grant.model, grant.endpoint
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Ok(format!(
            "Remote Embedding: authorized\nRoot: {}\n{destinations}",
            status.root.display()
        ));
    }
    if !status.granted {
        return Ok(format!(
            "Remote Embedding: not authorized\nRoot: {}",
            status.root.display()
        ));
    }
    Ok(format!(
        "Remote Embedding: authorized\nRoot: {}\nScope: workspace\nAll remote embedding models and endpoints, including text and images",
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
        Ok(bytes) => match serde_json::from_slice::<GrantFile>(&bytes) {
            Ok(GrantFile::Workspace(_)) => Some(1),
            Ok(GrantFile::Destinations(records)) => Some(records.len()),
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

fn approved_destination_for_scopes(
    root: &Path,
    model: &str,
    endpoint: &str,
    targets: &[IndexAuthorization],
    required_scopes: &[AuthorizationDataScope],
) -> bool {
    targets.iter().any(|target| {
        target.root == root
            && target.model == model
            && target.endpoint == endpoint
            && scopes_cover(&target.data_scopes, required_scopes)
    })
}

/// Runtime hard gate checked immediately before any remote embedding batch uploads
/// `Content::Image` or `Content::MediaRef` payloads (v2.2 §7.3 / S02 / T24).
#[derive(Clone, Debug)]
pub(crate) struct RemoteMediaAuthGate {
    root: PathBuf,
    model: String,
    endpoint: String,
    allow_remote_media: bool,
    authorized_remote: Vec<IndexAuthorization>,
}

impl RemoteMediaAuthGate {
    #[must_use]
    pub(crate) fn new(
        root: PathBuf,
        model: String,
        endpoint: String,
        allow_remote_media: bool,
        authorized_remote: Vec<IndexAuthorization>,
    ) -> Self {
        Self {
            root,
            model,
            endpoint,
            allow_remote_media,
            authorized_remote,
        }
    }

    /// Enforce `AuthorizationDataScope::DocumentMedia` before transmitting any image bytes.
    /// Legacy `allow_remote` (text-only) is NEVER accepted here; `TextCode` is enforced independently.
    pub(crate) fn require_document_media(&self) -> Result<(), EngineError> {
        require_with_targets_and_scopes(
            &self.root,
            &self.model,
            &self.endpoint,
            false,
            self.allow_remote_media,
            &self.authorized_remote,
            &[AuthorizationDataScope::DocumentMedia],
        )
    }
}

pub(crate) fn require_with_targets_and_scopes(
    root: &Path,
    model: &str,
    endpoint: &str,
    allow_remote_text: bool,
    allow_remote_media: bool,
    targets: &[IndexAuthorization],
    required_scopes: &[AuthorizationDataScope],
) -> Result<(), EngineError> {
    let root = fs::canonicalize(root).map_err(io)?;
    let grants = read_grants(&root)?;
    let check = ScopeAuthCheck {
        root: &root,
        model,
        endpoint,
        allow_remote_text,
        allow_remote_media,
        targets,
    };
    if all_scopes_authorized(&check, &grants, required_scopes) {
        return Ok(());
    }
    let missing_text = required_scopes.contains(&AuthorizationDataScope::TextCode)
        && !all_scopes_authorized(&check, &grants, &[AuthorizationDataScope::TextCode]);
    let missing_media = required_scopes.contains(&AuthorizationDataScope::DocumentMedia)
        && !all_scopes_authorized(&check, &grants, &[AuthorizationDataScope::DocumentMedia]);
    let media_hint = if missing_media {
        " (including document_media data scope for embedded images and formulas)"
    } else {
        ""
    };
    let remediation = match (missing_text, missing_media) {
        (true, true) => format!(
            "Run zg --auth grant \"{}\" --capability embedding --scope workspace --allow-media --embedding {model} --endpoint \"{endpoint}\", or pass --allow-remote --allow-remote-media for this command only.",
            root.display()
        ),
        (false, true) => format!(
            "Run zg --auth grant \"{}\" --capability embedding --scope workspace --allow-media --embedding {model} --endpoint \"{endpoint}\", or pass --allow-remote-media for this command only.",
            root.display()
        ),
        _ => format!(
            "Run zg --auth grant \"{}\" --capability embedding --scope workspace --embedding {model} --endpoint \"{endpoint}\", or pass --allow-remote for this command only.",
            root.display()
        ),
    };
    Err(EngineError::permission_denied(format!(
        "Remote embedding authorization{media_hint} required for {model} at {endpoint}. {remediation}",
    )))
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
    // A first external build can use only its operation's approval until publication.
    let layout = crate::workspace::location::candidate(&root, index_dir)?;
    if workspace_authorized(&root, &layout)?
        || (!images
            && scoped_grants_at(&root, &layout)?.iter().any(|g| {
                g.model == model
                    && g.endpoint == endpoint
                    && g.data_scopes.contains(&AuthorizationDataScope::TextCode)
            }))
    {
        return Ok(());
    }
    if index_dir.is_some() && !crate::workspace::location::is_registered(&root)? {
        return Err(EngineError::permission_denied(format!(
            "Remote embedding authorization required for {model} at {endpoint}. Pass --allow-remote for this command only, or approve remote embedding interactively."
        )));
    }
    Err(EngineError::permission_denied(format!(
        "Remote embedding authorization required for {model} at {endpoint}. Run zg --auth grant \"{}\" --capability embedding --scope workspace, or pass --allow-remote for this command only.",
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

            let layout = WorkspaceLayout::new(&root).expect("workspace layout");
            assert!(!workspace_authorized(&root, &layout).expect("read missing grant"));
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
                status_snapshot(&root)
                    .expect_err("reject reading alias")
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
                grant(&root)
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
        grant(&root).expect("parent grant");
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
                assert!(!status.granted);
            } else {
                fs::create_dir(layout.storage_dir()).expect("child storage");
                fs::write(layout.authorization_path(), b"[]")
                    .expect("child authorization boundary");
            }
            grant(&child).expect("child grant");
            if !orphaned_index {
                fs::remove_file(layout.authorization_lock_path())
                    .expect("copied grants lack a lock");
            }
            let status = status_snapshot(&nested).expect("child status");
            assert_eq!(status.root, child);
            assert!(status.granted);
            assert_eq!(revoke_all(&nested).expect("revoke child"), Some(1));
            assert_eq!(revoke_all(&nested).expect("repeat revoke"), Some(0));
            let status = status_snapshot(&nested).expect("revoked child status");
            assert_eq!(status.root, child);
            assert!(!status.granted);
            assert!(layout.authorization_lock_path().is_file());
            assert_eq!(layout.index_dir().exists(), orphaned_index);
            assert!(status_snapshot(&root).expect("parent status").granted);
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
            assert!(grant(&root).is_err());
            assert_eq!(fs::read(&path).expect("preserved consent"), bytes);
            revoke(&root).expect("explicitly revoke incompatible consent");
            assert!(!path.exists());
            grant(&root).expect("grant after revoke");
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
        grant(&root).expect("explicit authorization before rebuild");
        assert!(status_snapshot(&root).expect("verified grant").granted);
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
        for field in ["version", "capability", "scope", "array"] {
            grant(&root).expect("valid authorization");
            let mut record: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).expect("grant")).expect("grant record");
            match field {
                "version" => record[field] = 1.into(),
                "array" => {
                    record = serde_json::json!([
                        GRANT_VERSION,
                        root,
                        record["username"],
                        "embedding",
                        "workspace"
                    ]);
                }
                _ => record[field] = "unknown".into(),
            }
            let bytes = serde_json::to_vec(&record).expect("invalid authorization fixture");
            fs::write(&path, &bytes).expect("invalid authorization");
            let error = status_snapshot(&root).expect_err("reject invalid authorization");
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
        require_with_targets(
            directory.path(),
            &target.model,
            &target.endpoint,
            false,
            &targets,
            None,
            true,
        )
        .expect_err("one-time approval to send text excludes images");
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
        let error = query_authorization(&request).expect_err("pure FTS cannot refresh");
        assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
        request.refresh = Some(RefreshPolicy::Off);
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
        use crate::domain::{IndexDescriptor, IndexState};
        let model = "qwen/text-embedding-v4";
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
                        model.into(),
                        crate::domain::model::ModelConfig {
                            endpoint: Some(endpoint.into()),
                            ..Default::default()
                        },
                    )]),
                    std::collections::BTreeMap::new(),
                    get_embedding_model_catalog_entry(model)
                        .expect("catalog model")
                        .embedding_info(),
                    false,
                    crate::domain::ImageIndexing::Auto,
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
        grant(&original).expect("original consent");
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

        grant(&moved).expect("explicitly approve new location");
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
    fn image_indexing_errors_precede_remote_consent() {
        use crate::api::index::options::ImageIndexing;

        let directory = tempfile::tempdir().expect("workspace");
        fs::write(directory.path().join("note.md"), "note").expect("source");
        let mut options = IndexOptions {
            root: Some(directory.path().into()),
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Auto,
            }),
            image_indexing: Some(ImageIndexing::Enabled),
            ..IndexOptions::default()
        };
        let error = index_authorization(&options).expect_err("missing image model");
        assert!(error.message().contains("--embedding image="));
        options.image_indexing = Some(ImageIndexing::Disabled);
        options.image_embedding = Some("local/embeddinggemma-2".into());
        let error = index_authorization(&options).expect_err("conflicting image options");
        assert!(error.message().contains("--image=auto"));
        assert!(!directory.path().join(".zvec-grep").exists());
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
        options.device = Some(Device::Cpu);
        let error = index_authorization(&options).expect_err("device on a remote model");
        assert!(error.message().contains("device requires a local model"));
        let model = options.embedding.as_mut().expect("model");
        model.reference = "local/potion-code-16m-v2".into();
        model.endpoint = None;
        let error = index_authorization(&options).expect_err("endpoint on a local model");
        assert!(error.message().contains("endpoint requires a remote model"));
        assert!(!directory.path().join(".zvec-grep").exists());
        options.endpoint = None;
        assert!(index_authorization(&options).expect("local").is_none());
    }

    #[test]
    fn disclosure_includes_endpoint_but_workspace_grant_covers_other_destinations() {
        let Some(root) = isolated_authorization_root(
            "authorization::tests::disclosure_includes_endpoint_but_workspace_grant_covers_other_destinations",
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
            assert!(status.granted);
            require_with_targets(
                &root,
                "qwen/qwen3-vl-embedding",
                "https://vision.test/embeddings",
                false,
                &[],
                None,
                true,
            )
            .expect("workspace grant covers a different model, endpoint and images");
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

    #[test]
    #[allow(clippy::too_many_lines)]
    fn t24_legacy_text_grant_and_onetime_text_grant_require_document_media_consent_for_multimodal()
    {
        let dir = tempfile::tempdir().expect("ws");
        let root = fs::canonicalize(dir.path()).expect("canon");
        let layout = WorkspaceLayout::new(&root).expect("layout");
        ensure_directory(layout.storage_dir()).expect("dir");
        let username = authorization_username().expect("user");
        let endpoint = "https://example.test/multimodal";
        let model = "qwen/qwen3-vl-embedding";

        // 1. Text-only workspace using multimodal model does NOT prematurely demand DocumentMedia (S02).
        fs::write(root.join("readme.txt"), "plain text only").expect("txt");
        assert_eq!(
            required_data_scopes_for_workspace(&root, model),
            vec![AuthorizationDataScope::TextCode]
        );

        // 2. Adding a `.docx` containing a referenced embedded image triggers DocumentMedia requirement in preflight.
        {
            use std::io::Write as _;
            let mut buf = Vec::new();
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("[Content_Types].xml", opts).expect("ct");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#).expect("w");
            z.start_file("_rels/.rels", opts).expect("rels");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#).expect("w");
            z.start_file("word/_rels/document.xml.rels", opts)
                .expect("doc rels");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/fig.png"/></Relationships>"#).expect("w");
            z.start_file("word/document.xml", opts).expect("doc");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body><w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="Fig"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg1"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#).expect("w");
            z.start_file("word/media/fig.png", opts).expect("media");
            z.write_all(b"\x89PNG\r\n\x1a\n").expect("png");
            z.finish().expect("finish");
            fs::write(root.join("spec.docx"), &buf).expect("docx");
        }
        let required = required_data_scopes_for_workspace(&root, model);
        assert!(required.contains(&AuthorizationDataScope::DocumentMedia));

        // 3. Write a legacy v1 authorization.json WITHOUT `data_scopes` (must deserialize as [TextCode] only!).
        let legacy_json = serde_json::json!([{
            "version": 1,
            "root": root,
            "username": username,
            "capability": "embedding",
            "scope": "workspace",
            "model": model,
            "endpoint": endpoint,
        }]);
        fs::write(
            layout.authorization_path(),
            serde_json::to_vec_pretty(&legacy_json).expect("json"),
        )
        .expect("write legacy");

        let legacy: Vec<ScopedGrant> = serde_json::from_value(legacy_json).expect("decode");
        assert!(read_grants(&root).expect("read").is_empty());
        assert_eq!(
            legacy[0].data_scopes,
            vec![AuthorizationDataScope::TextCode]
        );

        // Neither text nor document media can be uploaded until consent is renewed.
        require_with_targets_and_scopes(
            &root,
            model,
            endpoint,
            false,
            false,
            &[],
            &[AuthorizationDataScope::TextCode],
        )
        .expect_err("legacy grants require fresh consent");
        let err =
            require_with_targets_and_scopes(&root, model, endpoint, false, false, &[], &required)
                .expect_err("legacy text grant must not cover document_media");
        assert_eq!(err.code(), EngineError::PERMISSION_DENIED);
        assert!(err.message().contains("document_media"));

        // 4. Legacy boolean `--allow-remote` (`allow_remote_text = true`) MUST NOT authorize DocumentMedia (S02)!
        let err =
            require_with_targets_and_scopes(&root, model, endpoint, true, false, &[], &required)
                .expect_err("legacy --allow-remote must NOT bypass document_media");
        assert_eq!(err.code(), EngineError::PERMISSION_DENIED);
        assert!(err.message().contains("document_media"));

        // Preflight with `allow_remote: true` MUST STILL return a media authorization target!
        let preflight = index_authorizations(&IndexOptions {
            root: Some(root.clone()),
            embedding: Some(EmbeddingModelSpec {
                reference: model.to_owned(),
                revision: None,
                cache_dir: None,
                endpoint: Some(endpoint.to_owned()),
                device: Device::Auto,
            }),
            allow_remote: true,
            ..IndexOptions::default()
        })
        .expect("preflight");
        assert_eq!(preflight.len(), 1);
        assert!(
            preflight[0]
                .data_scopes
                .contains(&AuthorizationDataScope::DocumentMedia)
        );

        // 5. Default `grant()` grants TextCode only and MUST NOT authorize DocumentMedia (S02)!
        grant_with_scopes(
            &root,
            Some(model),
            Some(endpoint),
            &default_legacy_data_scopes(),
        )
        .expect("default grant");
        assert!(
            require_with_targets_and_scopes(&root, model, endpoint, false, false, &[], &required)
                .is_err()
        );

        // 6. One-time target with only TextCode also MUST NOT authorize DocumentMedia (C4)!
        let text_only_target = IndexAuthorization {
            images: false,
            index_dir: None,
            root: root.clone(),
            workspace_roots: vec![root.clone()],
            model: model.to_owned(),
            endpoint: endpoint.to_owned(),
            endpoint_host: "example.test".to_owned(),
            data_scopes: vec![AuthorizationDataScope::TextCode],
        };
        assert!(
            require_with_targets_and_scopes(
                &root,
                model,
                endpoint,
                false,
                false,
                &[text_only_target],
                &required
            )
            .is_err()
        );

        // 7. Explicit one-time `allow_remote_media` or scoped `media_target` passes, and `grant_with_scopes` persists!
        require_with_targets_and_scopes(&root, model, endpoint, false, true, &[], &required)
            .expect("explicit allow_remote_media passes");
        let media_target = IndexAuthorization {
            images: false,
            index_dir: None,
            root: root.clone(),
            workspace_roots: vec![root.clone()],
            model: model.to_owned(),
            endpoint: endpoint.to_owned(),
            endpoint_host: "example.test".to_owned(),
            data_scopes: required.clone(),
        };
        require_with_targets_and_scopes(
            &root,
            model,
            endpoint,
            false,
            false,
            std::slice::from_ref(&media_target),
            &required,
        )
        .expect("one-time media target passes");
        grant_with_scopes(&root, Some(model), Some(endpoint), &required)
            .expect("persist explicit media grant");
        require_with_targets_and_scopes(&root, model, endpoint, false, false, &[], &required)
            .expect("persistent media grant passes");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn s02_r2_one_time_text_and_media_scopes_are_strictly_independent_and_pure_text_docx_preflight()
    {
        use std::io::Write as _;

        let Some(root) = isolated_authorization_root(
            "authorization::tests::s02_r2_one_time_text_and_media_scopes_are_strictly_independent_and_pure_text_docx_preflight",
        ) else {
            return;
        };
        let model = "qwen/qwen3-vl-embedding";
        let endpoint = "https://example.test/multimodal";

        // 1. Empty grant store: test ALL FOUR `(allow_remote_text, allow_remote_media)` combinations!
        //    `--allow-remote-media` alone MUST NOT authorize `TextCode` (S02-R2).
        for (allow_text, allow_media) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let text_res = require_with_targets_and_scopes(
                &root,
                model,
                endpoint,
                allow_text,
                allow_media,
                &[],
                &[AuthorizationDataScope::TextCode],
            );
            assert_eq!(
                text_res.is_ok(),
                allow_text,
                "TextCode with allow_text={allow_text}, allow_media={allow_media}"
            );
            let media_res = require_with_targets_and_scopes(
                &root,
                model,
                endpoint,
                allow_text,
                allow_media,
                &[],
                &[AuthorizationDataScope::DocumentMedia],
            );
            assert_eq!(
                media_res.is_ok(),
                allow_media,
                "DocumentMedia with allow_text={allow_text}, allow_media={allow_media}"
            );
            let both_res = require_with_targets_and_scopes(
                &root,
                model,
                endpoint,
                allow_text,
                allow_media,
                &[],
                &[
                    AuthorizationDataScope::TextCode,
                    AuthorizationDataScope::DocumentMedia,
                ],
            );
            assert_eq!(
                both_res.is_ok(),
                allow_text && allow_media,
                "Both scopes with allow_text={allow_text}, allow_media={allow_media}"
            );
        }

        // 2. Pure-text `.docx` workspace (including prose containing "GeoMath" and an unreferenced
        //    `word/media/unused.png`): preflight demands ONLY `TextCode`, never prematurely `DocumentMedia`!
        let make_docx = |with_referenced_media: bool, with_unreferenced_media: bool| -> Vec<u8> {
            let mut buf = Vec::new();
            let mut z = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("[Content_Types].xml", opts).expect("ct");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#).expect("w");
            z.start_file("_rels/.rels", opts).expect("rels");
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#).expect("w");
            if with_referenced_media {
                z.start_file("word/_rels/document.xml.rels", opts)
                    .expect("doc rels");
                z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/fig1.png"/></Relationships>"#).expect("w");
            }
            z.start_file("word/document.xml", opts).expect("doc");
            if with_referenced_media {
                z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body><w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="Fig1"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg1"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#).expect("w");
                z.start_file("word/media/fig1.png", opts).expect("media");
                z.write_all(b"\x89PNG\r\n\x1a\n").expect("w");
            } else {
                z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Pure text GeoMath mention only</w:t></w:r></w:p></w:body></w:document>"#).expect("w");
            }
            if with_unreferenced_media {
                z.start_file("word/media/unused.png", opts).expect("unused");
                z.write_all(b"\x89PNG\r\n\x1a\n").expect("w");
            }
            z.finish().expect("finish");
            buf
        };
        fs::write(root.join("text_only.docx"), make_docx(false, true)).expect("write text docx");
        assert_eq!(
            workspace_media_preflight(&root),
            WorkspaceMediaPreflight::Absent,
            "S02-R3: GeoMath prose + unreferenced word/media/unused.png must be Absent"
        );
        assert_eq!(
            required_data_scopes_for_workspace(&root, model),
            vec![AuthorizationDataScope::TextCode],
            "pure-text .docx must NOT trigger premature DocumentMedia preflight"
        );
        // With `--allow-remote-media` ONLY (no `--allow-remote`), preflight STILL requires TextCode!
        let preflight_media_only = index_authorizations(&IndexOptions {
            root: Some(root.clone()),
            embedding: Some(EmbeddingModelSpec {
                reference: model.to_owned(),
                revision: None,
                cache_dir: None,
                endpoint: Some(endpoint.to_owned()),
                device: Device::Auto,
            }),
            allow_remote: false,
            allow_remote_media: true,
            ..IndexOptions::default()
        })
        .expect("preflight");
        assert_eq!(
            preflight_media_only.len(),
            1,
            "allow_remote_media alone must NOT satisfy TextCode preflight"
        );
        assert_eq!(
            preflight_media_only[0].data_scopes,
            vec![AuthorizationDataScope::TextCode]
        );

        // 3. Adding a referenced embedded-image `.docx` now demands `[TextCode, DocumentMedia]`.
        fs::write(root.join("with_fig.docx"), make_docx(true, false)).expect("write media docx");
        assert_eq!(
            workspace_media_preflight(&root),
            WorkspaceMediaPreflight::Present
        );
        assert_eq!(
            required_data_scopes_for_workspace(&root, model),
            vec![
                AuthorizationDataScope::TextCode,
                AuthorizationDataScope::DocumentMedia,
            ]
        );
    }

    #[test]
    fn t25_pure_fts_offline_defaults_to_refresh_off_and_rejects_explicit_refresh() {
        use crate::api::context::{
            ContextOptions,
            options::{ContextRoute, ContextRouteMode, RefreshPolicy},
        };

        // Pure FTS with default omitted `auto_update: true` -> forced RefreshPolicy::Off!
        let pure_fts = ContextOptions {
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Fts,
                query: "rollback".to_owned(),
            }],
            ..ContextOptions::default()
        };
        assert_eq!(
            pure_fts
                .effective_refresh_policy(false, RefreshPolicy::Wait)
                .expect("offline wait default"),
            RefreshPolicy::Off
        );
        assert_eq!(
            pure_fts
                .effective_refresh_policy(false, RefreshPolicy::Background)
                .expect("offline bg default"),
            RefreshPolicy::Off
        );

        // Pure FTS with explicit `refresh: Wait | Background` -> INVALID_ARGUMENT EVEN WITH `allow_remote: true` (S01)!
        for refresh in [RefreshPolicy::Wait, RefreshPolicy::Background] {
            for allow_remote in [false, true] {
                let conflict = ContextOptions {
                    routes: vec![ContextRoute {
                        mode: ContextRouteMode::Fts,
                        query: "rollback".to_owned(),
                    }],
                    refresh: Some(refresh),
                    allow_remote,
                    ..ContextOptions::default()
                };
                assert_eq!(
                    conflict
                        .effective_refresh_policy(false, RefreshPolicy::Wait)
                        .expect_err("conflict")
                        .code(),
                    EngineError::INVALID_ARGUMENT
                );
                assert_eq!(
                    conflict
                        .effective_refresh_policy(false, RefreshPolicy::Background)
                        .expect_err("conflict bg")
                        .code(),
                    EngineError::INVALID_ARGUMENT
                );
            }
        }

        // Pure FTS with explicit `auto_update_explicit: true, auto_update: true` -> INVALID_ARGUMENT!
        let conflict_auto = ContextOptions {
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Fts,
                query: "rollback".to_owned(),
            }],
            auto_update: true,
            auto_update_explicit: true,
            allow_remote: true,
            ..ContextOptions::default()
        };
        assert_eq!(
            conflict_auto
                .effective_refresh_policy(false, RefreshPolicy::Background)
                .expect_err("conflict")
                .code(),
            EngineError::INVALID_ARGUMENT
        );

        // Vector query with default `auto_update: true` -> RefreshPolicy::Wait as before!
        let hybrid = ContextOptions {
            query: Some("rollback".to_owned()),
            ..ContextOptions::default()
        };
        assert_eq!(
            hybrid
                .effective_refresh_policy(true, RefreshPolicy::Wait)
                .expect("hybrid"),
            RefreshPolicy::Wait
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
        let err = persist_grant_at(
            &first,
            &layout,
            Some(storage.as_path()),
            true,
            GrantMode::Workspace(None),
        )
        .expect_err("stale explicit grant after drop must fail");
        assert_eq!(err.code(), EngineError::RESOURCE_BUSY);
        assert!(!storage.join("authorization.json").exists());

        // P2-2: A stale registered grant must never recreate a removed external directory.
        let missing = first.parent().expect("parent").join("removed-storage");
        let missing_layout = WorkspaceLayout::at(missing.clone()).expect("missing layout");
        let err = persist_grant_at(
            &first,
            &missing_layout,
            None,
            true,
            GrantMode::Workspace(None),
        )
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
        grant(&second).expect("grant second");
        let err = revoke_all_at(&first, &layout, true)
            .expect_err("stale revoke for previous owner must fail");
        assert_eq!(err.code(), EngineError::RESOURCE_BUSY);
        assert!(status_snapshot(&second).expect("second status").granted);
        engine.close();
    }
}
