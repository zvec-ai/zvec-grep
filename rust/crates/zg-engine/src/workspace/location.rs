//! Resolve workspace storage and persist explicit choices in the user configuration.

use super::lock::LockWait;
use crate::{
    EngineError, EngineResult,
    api::index::IndexOptions,
    domain::WorkspaceLayout,
    utils::{reject_symlink, resolve_directory},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

/// Snapshot storage exclusions once per scan, including aliases under its source root.
#[derive(Debug)]
pub(crate) struct StorageExclusions(HashSet<PathBuf>);

impl StorageExclusions {
    pub(crate) fn new(root: &Path) -> EngineResult<Self> {
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut paths = HashSet::new();
        let default = root.join(".zvec-grep");
        paths.insert(default.canonicalize().unwrap_or_else(|_| default.clone()));
        paths.insert(default);
        if let Some(entries) = crate::config::read()?["workspaceStorage"].as_object() {
            for value in entries.values().filter_map(Value::as_str) {
                let storage = PathBuf::from(value);
                if let Ok(relative) = storage.strip_prefix(&canonical_root) {
                    paths.insert(root.join(relative));
                }
                paths.insert(storage);
            }
        }
        Ok(Self(paths))
    }

    pub(crate) fn insert(&mut self, root: &Path, storage: &Path) {
        self.0.insert(storage.to_path_buf());
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        if let Ok(relative) = storage.strip_prefix(canonical_root) {
            self.0.insert(root.join(relative));
        }
        if let Ok(canonical) = storage.canonicalize() {
            self.0.insert(canonical);
        }
    }

    pub(crate) fn contains(&self, path: &Path, follow: bool) -> bool {
        path.ancestors().any(|ancestor| self.0.contains(ancestor))
            || (follow
                && path.canonicalize().is_ok_and(|canonical| {
                    canonical
                        .ancestors()
                        .any(|ancestor| self.0.contains(ancestor))
                }))
    }
}

/// Directory-only exclusions for custom storage under the search directory.
/// # Errors
/// Returns an error if the workspace configuration cannot be read.
pub fn storage_exclusion_globs(root: &Path) -> EngineResult<Vec<String>> {
    let config = crate::config::read()?;
    let Some(entries) = config["workspaceStorage"].as_object() else {
        return Ok(Vec::new());
    };
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let mut globs = Vec::new();
    for storage in entries.values().filter_map(Value::as_str) {
        let Ok(relative) = Path::new(storage).strip_prefix(&canonical) else {
            continue;
        };
        if !relative.as_os_str().is_empty() {
            let path = relative
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            globs.push(format!("!/{}/", globset::escape(&path)));
        }
    }
    Ok(globs)
}

/// Returns the currently configured storage directory without creating it.
/// # Errors
/// Returns configuration errors or an unavailable registered directory.
pub fn resolve(root: &Path) -> EngineResult<PathBuf> {
    storage_dir(root)
}

fn configured(config: &Value, root: &Path) -> Option<PathBuf> {
    config["workspaceStorage"]
        .get(root.to_str()?)
        .and_then(Value::as_str)
        .map(PathBuf::from)
}

/// Returns whether the canonical workspace root has an explicit storage mapping.
/// # Errors
/// Returns configuration read or validation errors.
pub fn is_registered(root: &Path) -> EngineResult<bool> {
    Ok(configured(&crate::config::read()?, root).is_some())
}

pub(crate) fn is_registered_at(root: &Path, storage: &Path, config: &Value) -> bool {
    configured(config, root).as_deref() == Some(storage)
}

pub(crate) fn storage_dir(root: &Path) -> EngineResult<PathBuf> {
    storage_dir_from_config(root, &crate::config::read()?)
}

pub(crate) fn storage_dir_in_config(root: &Path, config: &Value) -> EngineResult<(PathBuf, bool)> {
    let registered = configured(config, root).is_some();
    Ok((storage_dir_from_config(root, config)?, registered))
}

/// Resolve storage during ancestor discovery without letting centralized storage under
/// `~/.zvec-grep/...` break discovery for unrelated unindexed directories under `$HOME`.
pub(crate) fn discover_storage_in_config(
    root: &Path,
    config: &Value,
) -> EngineResult<Option<(PathBuf, bool)>> {
    if configured(config, root).is_some() {
        return Ok(Some((storage_dir_from_config(root, config)?, true)));
    }
    let default = root.join(".zvec-grep");
    if is_global_config_dir(&default) && has_centralized_storage_under(&default, config) {
        let layout = WorkspaceLayout::at(default.clone())?;
        if !layout.has_index_data()? {
            return Ok(None);
        }
    }
    check_registered_overlap(root, &default, config)?;
    Ok(Some((default, false)))
}

pub(crate) fn unindexed_layout(root: &Path) -> EngineResult<WorkspaceLayout> {
    unindexed_layout_in_config(root, &crate::config::read()?)
}

/// Returns whether `root` is the user home directory without an active workspace while
/// centralized storage entries exist under `~/.zvec-grep/...`.
/// # Errors
/// Returns configuration read or validation errors.
pub fn is_unindexed_global_home(root: &Path) -> EngineResult<bool> {
    let config = crate::config::read()?;
    if configured(&config, root).is_some() {
        return Ok(false);
    }
    let default = root.join(".zvec-grep");
    if !is_global_config_dir(&default) || !has_centralized_storage_under(&default, &config) {
        return Ok(false);
    }
    Ok(!WorkspaceLayout::at(default)?.has_index_data()?)
}

pub(crate) fn unindexed_layout_in_config(
    root: &Path,
    config: &Value,
) -> EngineResult<WorkspaceLayout> {
    let default = root.join(".zvec-grep");
    if is_global_config_dir(&default) && has_centralized_storage_under(&default, config) {
        WorkspaceLayout::at(default)
    } else {
        WorkspaceLayout::at(storage_dir_from_config(root, config)?)
    }
}

fn has_centralized_storage_under(global_dir: &Path, config: &Value) -> bool {
    let canonical_global = global_dir.canonicalize().ok();
    config["workspaceStorage"]
        .as_object()
        .is_some_and(|entries| {
            entries.values().filter_map(Value::as_str).any(|path| {
                let storage = Path::new(path);
                (storage != global_dir && storage.starts_with(global_dir))
                    || canonical_global
                        .as_deref()
                        .is_some_and(|global| storage != global && storage.starts_with(global))
            })
        })
}

pub(crate) fn is_global_config_dir(path: &Path) -> bool {
    let Some(global_dir) = crate::config::global_config_path()
        .ok()
        .and_then(|config| config.parent().map(Path::to_path_buf))
    else {
        return false;
    };
    if global_dir == path {
        return true;
    }
    let canonical_global = global_dir.canonicalize().ok().or_else(|| {
        let parent = global_dir.parent()?.canonicalize().ok()?;
        Some(parent.join(global_dir.file_name()?))
    });
    if canonical_global.as_deref() == Some(path) {
        return true;
    }
    canonical_global.is_some() && path.canonicalize().ok() == canonical_global
}

fn storage_dir_from_config(root: &Path, config: &Value) -> EngineResult<PathBuf> {
    if let Some(path) = configured(config, root) {
        check_registered_overlap(root, &path, config)?;
        reject_symlink(&path)?;
        if !path.is_dir() {
            return Err(EngineError::not_found(format!(
                "Registered index directory '{}' is unavailable for '{}'; no fallback to workspace storage",
                path.display(),
                root.display()
            )));
        }
        let default = root.join(".zvec-grep");
        if path != default && has_published_index(&default)? {
            return Err(location_conflict(&default, &path));
        }
        return Ok(path);
    }
    let path = root.join(".zvec-grep");
    check_registered_overlap(root, &path, config)?;
    Ok(path)
}

/// Recheck a resolved location after acquiring its storage lock.
pub(crate) fn ensure_current(root: &Path, layout: &WorkspaceLayout) -> EngineResult<()> {
    let current = storage_dir(root)?;
    if normalize_target(root, &current)? != normalize_target(root, layout.storage_dir())? {
        return Err(EngineError::resource_busy(
            "Workspace storage location changed; retry the operation",
        ));
    }
    Ok(())
}

/// Dropping an already removed external directory still needs to clear its mapping.
pub(crate) fn drop_layout(root: &Path) -> EngineResult<(WorkspaceLayout, bool)> {
    let config = crate::config::read()?;
    let registered = configured(&config, root);
    let storage = registered
        .clone()
        .unwrap_or_else(|| root.join(".zvec-grep"));
    check_registered_overlap(root, &storage, &config)?;
    Ok((WorkspaceLayout::at(storage)?, registered.is_some()))
}

/// Resolve an exact registered root even after its source directory has disappeared.
/// # Errors
/// Returns path or configuration errors; missing unregistered roots remain invalid.
pub fn resolve_drop_root(requested: Option<&Path>) -> EngineResult<PathBuf> {
    let error = match resolve_directory(requested) {
        Ok(root) => return Ok(root),
        Err(error) if error.code() == EngineError::NOT_FOUND => error,
        Err(error) => return Err(error),
    };
    let mut parent = std::path::absolute(requested.unwrap_or_else(|| Path::new(".")))
        .map_err(|error| EngineError::from_io("resolve drop root", &error))?;
    let mut tail = Vec::new();
    // Canonicalize the surviving ancestor to preserve native path aliases and prefixes.
    let mut root = loop {
        match resolve_directory(Some(&parent)) {
            Ok(root) => break root,
            Err(cause) if cause.code() == EngineError::NOT_FOUND => {}
            Err(cause) => return Err(cause),
        }
        let Some(name) = parent.file_name() else {
            return Err(error);
        };
        tail.push(name.to_os_string());
        if !parent.pop() {
            return Err(error);
        }
    };
    for name in tail.into_iter().rev() {
        root.push(name);
    }
    if is_registered(&root)? {
        Ok(root)
    } else {
        Err(error)
    }
}

/// Revalidate that the locked drop target still matches the current storage registration.
pub(crate) fn verify_drop_target(root: &Path, layout: &WorkspaceLayout) -> EngineResult<()> {
    let config = crate::config::read()?;
    let current = configured(&config, root).unwrap_or_else(|| root.join(".zvec-grep"));
    if current != layout.storage_dir() {
        return Err(EngineError::resource_busy(
            "Workspace storage registration changed; retry",
        ));
    }
    check_registered_overlap(root, &current, &config)
}

pub(crate) enum MissingStorageUnregister {
    Removed,
    StorageReappeared,
}

/// Remove an external workspace registration under the configuration lock after data cleanup.
pub(crate) async fn unregister_storage(
    root: &Path,
    layout: &WorkspaceLayout,
    wait: &LockWait<'_>,
) -> EngineResult<bool> {
    crate::config::with_workspace_storage(
        wait,
        |config| {
            let previous = configured(config, root);
            let current = previous.clone().unwrap_or_else(|| root.join(".zvec-grep"));
            if current != layout.storage_dir() {
                return Err(EngineError::resource_busy(
                    "Workspace storage registration changed; retry",
                ));
            }
            check_registered_overlap(root, &current, config)?;
            if let Some(entries) = config
                .get_mut("workspaceStorage")
                .and_then(Value::as_object_mut)
                && let Some(key) = root.to_str()
            {
                entries.remove(key);
            }
            Ok(previous.is_some())
        },
        || Ok(()),
    )
    .await
}

/// Remove a missing external workspace registration under the configuration lock.
/// If the storage directory reappears while still registered to `root`, retain the mapping
/// so the caller can acquire the storage-local write lock before deleting data.
pub(crate) async fn unregister_missing_storage(
    root: &Path,
    layout: &WorkspaceLayout,
    wait: &LockWait<'_>,
) -> EngineResult<MissingStorageUnregister> {
    crate::config::with_workspace_storage(
        wait,
        |config| {
            let previous = configured(config, root);
            let current = previous.clone().unwrap_or_else(|| root.join(".zvec-grep"));
            if current != layout.storage_dir() {
                return Err(EngineError::resource_busy(
                    "Workspace storage registration changed; retry",
                ));
            }
            check_registered_overlap(root, &current, config)?;
            if crate::utils::directory_exists(layout.storage_dir())? {
                return Ok(MissingStorageUnregister::StorageReappeared);
            }
            if let Some(entries) = config
                .get_mut("workspaceStorage")
                .and_then(Value::as_object_mut)
                && let Some(key) = root.to_str()
            {
                entries.remove(key);
            }
            Ok(MissingStorageUnregister::Removed)
        },
        || Ok(()),
    )
    .await
}

fn normalize_target(root: &Path, requested: &Path) -> EngineResult<PathBuf> {
    if !requested.is_absolute() {
        return Err(EngineError::invalid_argument(
            "indexDir must be an absolute directory",
        ));
    }
    reject_symlink(requested)?;
    let mut parent = requested.to_path_buf();
    let mut tail = Vec::new();
    while !parent.exists() {
        let name = parent
            .file_name()
            .ok_or_else(|| EngineError::invalid_argument("Invalid index directory"))?;
        tail.push(name.to_os_string());
        if !parent.pop() {
            return Err(EngineError::invalid_argument(
                "Index directory has no existing parent",
            ));
        }
    }
    let mut target = resolve_directory(Some(&parent))?;
    for part in tail.into_iter().rev() {
        target.push(part);
    }
    if root.starts_with(&target) {
        return Err(EngineError::invalid_argument(
            "Index directory cannot be the workspace root or its ancestor",
        ));
    }
    Ok(target)
}

pub(crate) fn candidate(root: &Path, explicit: Option<&Path>) -> EngineResult<WorkspaceLayout> {
    candidate_from_config(root, explicit, &crate::config::read()?)
}

pub(crate) fn candidate_with_registration(
    root: &Path,
    explicit: Option<&Path>,
) -> EngineResult<(WorkspaceLayout, bool)> {
    let config = crate::config::read()?;
    let layout = candidate_from_config(root, explicit, &config)?;
    let registered = is_registered_at(root, layout.storage_dir(), &config);
    Ok((layout, registered))
}

fn candidate_from_config(
    root: &Path,
    explicit: Option<&Path>,
    config: &Value,
) -> EngineResult<WorkspaceLayout> {
    match explicit {
        Some(path) => {
            let target = normalize_target(root, path)?;
            let previous = configured(config, root);
            let current = previous.clone().unwrap_or_else(|| root.join(".zvec-grep"));
            if current == target {
                // Explicit requests must also reject unavailable or overlapping registrations.
                storage_dir_from_config(root, config)?;
            } else {
                check_relocation(root, previous.as_deref())?;
                validate_target(root, &target, config)?;
            }
            WorkspaceLayout::at(target)
        }
        None => WorkspaceLayout::at(storage_dir_from_config(root, config)?),
    }
}

fn check_relocation(root: &Path, registered: Option<&Path>) -> EngineResult<()> {
    if let Some(old) = registered {
        if !old.is_dir() {
            return Err(EngineError::not_found(format!(
                "Registered index directory '{}' is unavailable; drop the existing index before changing its storage directory",
                old.display()
            ))
            .with_help(format!(
                "Run `zg --index \"{}\" --drop` to clear the old registration, then retry.",
                root.display()
            )));
        }
        return Err(EngineError::invalid_argument(
            "Drop the existing index before changing its storage directory",
        ));
    }
    let default = root.join(".zvec-grep");
    // An unregistered default path may be absent or a cloud-sync placeholder file.
    if default.is_dir() && has_published_index(&default)? {
        return Err(EngineError::invalid_argument(
            "Drop the existing index before changing its storage directory",
        ));
    }
    Ok(())
}

fn check_registered_overlap(root: &Path, target: &Path, config: &Value) -> EngineResult<()> {
    if let Some(entries) = config["workspaceStorage"].as_object() {
        for (owner, path) in entries {
            let other = Path::new(path.as_str().expect("validated storage mapping"));
            if Path::new(owner) != root && (other.starts_with(target) || target.starts_with(other))
            {
                return Err(EngineError::invalid_argument(format!(
                    "Index directory overlaps storage registered for '{owner}'"
                ))
                .with_help(format!(
                    "Run `zg --index \"{owner}\" --drop` to remove the old registration and its index data."
                )));
            }
        }
    }
    Ok(())
}

fn validate_target(root: &Path, target: &Path, config: &Value) -> EngineResult<()> {
    check_registered_overlap(root, target, config)?;
    check_default_overlap(target)?;
    if !target.exists() {
        return Ok(());
    }
    let layout = WorkspaceLayout::at(target.to_path_buf())?;
    if layout.has_manifest()? {
        let data = fs::read(layout.manifest_path())
            .map_err(|e| EngineError::from_io("read target manifest", &e))?;
        let manifest: Value = serde_json::from_slice(&data)
            .map_err(|_| EngineError::invalid_argument("Invalid target workspace manifest"))?;
        if manifest["sourceRoot"]["recordedPath"].as_str() != root.to_str() {
            return Err(EngineError::invalid_argument(
                "Index directory belongs to another workspace",
            ));
        }
    } else if let Some(owner) = super::index::pending_source_root(&layout)? {
        if owner != root {
            return Err(EngineError::invalid_argument(
                "Index directory belongs to another workspace",
            ));
        }
    } else if reusable_storage(root, target)? {
        return Ok(());
    } else if fs::read_dir(target)
        .map_err(|e| EngineError::from_io("read index directory", &e))?
        .next()
        .is_some()
        && configured(config, root).as_deref() != Some(target)
    {
        return Err(EngineError::invalid_argument(
            "Index directory must be empty or belong to this workspace",
        ));
    }
    Ok(())
}

fn check_default_overlap(target: &Path) -> EngineResult<()> {
    // Default storage has no registration entry but still owns every directory below it.
    for ancestor in target.ancestors().skip(1) {
        if ancestor
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(".zvec-grep"))
        {
            let is_global = is_global_config_dir(ancestor);
            // Reserve mutable index paths even before a concurrent default build publishes.
            let first = target
                .strip_prefix(ancestor)
                .ok()
                .and_then(|relative| relative.components().next())
                .and_then(|part| part.as_os_str().to_str());
            let reserved = first.is_some_and(|name| {
                let lower = name.to_ascii_lowercase();
                if is_global {
                    matches!(
                        lower.as_str(),
                        "index" | "temp" | "locks" | "daemon" | "models"
                    )
                } else {
                    matches!(lower.as_str(), "index" | "temp" | "locks")
                }
            });
            if reserved || has_published_index(ancestor)? {
                return Err(EngineError::invalid_argument(
                    "Index directory overlaps default workspace storage",
                ));
            }
        }
    }
    Ok(())
}

fn reusable_storage(root: &Path, target: &Path) -> EngineResult<bool> {
    let entries =
        fs::read_dir(target).map_err(|e| EngineError::from_io("read index directory", &e))?;
    for entry in entries {
        let entry = entry.map_err(|e| EngineError::from_io("read storage entry", &e))?;
        let path = entry.path();
        match entry.file_name().to_str() {
            Some("authorization.json") => {
                if !crate::utils::file_exists(&path)? {
                    return Ok(false);
                }
                let value: Value = serde_json::from_slice(
                    &fs::read(&path)
                        .map_err(|e| EngineError::from_io("read pending authorization", &e))?,
                )
                .map_err(|_| EngineError::invalid_argument("Invalid pending authorization"))?;
                if !value.as_array().is_some_and(|grants| {
                    grants
                        .iter()
                        .all(|grant| grant["root"].as_str() == root.to_str())
                }) {
                    return Ok(false);
                }
            }
            Some("authorization.lock") if empty_lock(&path) => {}
            Some("locks") if entry.file_type().is_ok_and(|kind| kind.is_dir()) => {
                // Drop retains lock files so existing file handles keep referring to the same locks.
                let locks = fs::read_dir(path)
                    .map_err(|e| EngineError::from_io("read storage locks", &e))?;
                for lock in locks {
                    let lock = lock.map_err(|e| EngineError::from_io("read storage lock", &e))?;
                    if !matches!(
                        lock.file_name().to_str(),
                        Some("home" | "read-cache" | "write-intent")
                    ) || !empty_lock(&lock.path())
                    {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Recognize storage before registration, including another concurrent build inside the source.
pub(crate) fn is_storage_directory(path: &Path) -> bool {
    if empty_lock(&path.join("locks/home")) && empty_lock(&path.join("locks/write-intent")) {
        return true;
    }
    if !empty_lock(&path.join("authorization.lock")) {
        return false;
    }
    let auth_path = path.join("authorization.json");
    if !fs::symlink_metadata(&auth_path).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    fs::read(auth_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|value| {
            value.as_array().is_some_and(|grants| {
                !grants.is_empty()
                    && grants.iter().all(|grant| {
                        grant["version"] == 1
                            && grant["capability"] == "embedding"
                            && grant["scope"] == "workspace"
                            && grant["root"]
                                .as_str()
                                .is_some_and(|root| Path::new(root).is_absolute())
                    })
            })
        })
}

fn empty_lock(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() == 0)
}

/// Resolve and remember a request's target without publishing a registration.
/// # Errors
/// Returns invalid paths, conflicting locations, unavailable storage, or I/O errors.
pub fn prepare_index(options: &mut IndexOptions) -> EngineResult<()> {
    prepare_index_from_config(options, &crate::config::read()?)
}

fn prepare_index_from_config(options: &mut IndexOptions, config: &Value) -> EngineResult<()> {
    let root = resolve_directory(options.root.as_deref())?;
    options.root = Some(root.clone());
    let layout = candidate_from_config(&root, options.index_dir.as_deref(), config)?;
    let was_registered = configured(config, &root).as_deref() == Some(layout.storage_dir());
    if options
        .expected_index_dir
        .as_ref()
        .is_some_and(|expected| expected != layout.storage_dir())
    {
        return Err(EngineError::resource_busy(
            "Background task storage location changed; reactivate the workspace",
        ));
    }
    if options.index_dir.is_some() {
        crate::pipelines::indexing::service::validate_location_options(options)?;
        if let Some(target) = crate::authorization::index_authorizations(options)?
            .into_iter()
            .next()
        {
            let help = if was_registered {
                format!(
                    "Run `zg --auth grant \"{}\" --capability embedding --scope workspace --embedding {} --endpoint \"{}\"`, or pass --allow-remote for this operation.",
                    target.root.display(),
                    target.model,
                    target.endpoint,
                )
            } else {
                "Pass --allow-remote for this operation or approve remote embedding interactively."
                    .to_owned()
            };
            return Err(EngineError::permission_denied(
                "Remote embedding authorization is required before building external storage",
            )
            .with_help(help));
        }
    }
    // An already registered target must not become a fresh registration after a queued drop.
    if was_registered {
        options.index_dir = None;
        ensure_current(&root, &layout)?;
    }
    options.expected_index_dir = Some(layout.storage_dir().to_path_buf());
    Ok(())
}

/// Staging and retained lock files do not claim a completed default index.
fn has_published_index(storage: &Path) -> EngineResult<bool> {
    if !storage.is_dir() {
        return Ok(false);
    }
    let layout = WorkspaceLayout::at(storage.to_path_buf())?;
    Ok(layout.has_manifest()? || crate::utils::directory_exists(layout.index_dir())?)
}

/// Arbitrate completed builds while holding the same lock used for configuration updates.
pub(crate) async fn publish(
    root: &Path,
    layout: &WorkspaceLayout,
    options: &IndexOptions,
    existing_default: bool,
    wait: &LockWait<'_>,
    publish_index: impl FnOnce() -> EngineResult<()>,
) -> EngineResult<()> {
    let target = layout.storage_dir();
    let default = root.join(".zvec-grep");
    if target == default && existing_default {
        // An existing default index already prevents external registration, so
        // refreshes and rebuilds do not need to acquire the global config lock.
        let config = crate::config::read()?;
        check_registered_overlap(root, target, &config)?;
        if let Some(old) = configured(&config, root)
            && old != target
        {
            return Err(location_conflict(&old, target));
        }
        check_default_overlap(target)?;
        return publish_index();
    }
    crate::config::with_workspace_storage(
        wait,
        |config| {
            let previous = configured(config, root);
            check_registered_overlap(root, target, config)?;
            if let Some(old) = &previous
                && old != target
            {
                return Err(location_conflict(old, target));
            }
            if target != default {
                if has_published_index(&default)? {
                    return Err(location_conflict(&default, target));
                }
                if previous.is_none() && options.index_dir.is_none() {
                    return Err(EngineError::resource_busy(
                        "Workspace storage registration was removed; stale work cannot register it again",
                    ));
                }
            }
            // Recheck default owners at publication too; their builds may have finished concurrently.
            check_default_overlap(target)?;
            if target != default && previous.as_deref() != Some(target) {
                let key = root
                    .to_str()
                    .ok_or_else(|| EngineError::invalid_argument("Workspace path must be UTF-8"))?;
                let value = target
                    .to_str()
                    .ok_or_else(|| EngineError::invalid_argument("Index directory must be UTF-8"))?;
                if !config["workspaceStorage"].is_object() {
                    config["workspaceStorage"] = json!({});
                }
                config["workspaceStorage"][key] = json!(value);
            }
            Ok(())
        },
        publish_index,
    )
    .await
}

fn location_conflict(current: &Path, requested: &Path) -> EngineError {
    EngineError::invalid_argument(format!(
        "Workspace already has an index at '{}'; cannot publish '{}'. Drop the existing index before changing its storage directory",
        current.display(),
        requested.display(),
    ))
}

#[cfg(test)]
mod tests;
