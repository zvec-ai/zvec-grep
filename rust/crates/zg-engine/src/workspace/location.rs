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

pub(crate) fn is_registered(root: &Path) -> EngineResult<bool> {
    Ok(configured(&crate::config::read()?, root).is_some())
}

pub(crate) fn storage_dir(root: &Path) -> EngineResult<PathBuf> {
    storage_dir_from_config(root, &crate::config::read()?)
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
pub(crate) fn drop_layout(root: &Path) -> EngineResult<WorkspaceLayout> {
    let config = crate::config::read()?;
    let storage = configured(&config, root).unwrap_or_else(|| root.join(".zvec-grep"));
    check_registered_overlap(root, &storage, &config)?;
    WorkspaceLayout::at(storage)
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

/// Clean up and unregister together, after acquiring the storage write lock when it exists.
pub(crate) async fn drop_storage<T>(
    root: &Path,
    layout: &WorkspaceLayout,
    wait: &LockWait<'_>,
    cleanup: impl FnOnce() -> EngineResult<T>,
) -> EngineResult<(T, bool)> {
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
            let result = cleanup()?;
            if let Some(entries) = config
                .get_mut("workspaceStorage")
                .and_then(Value::as_object_mut)
                && let Some(key) = root.to_str()
            {
                entries.remove(key);
            }
            Ok((result, previous.is_some()))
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
    let default = root.join(".zvec-grep");
    let old = registered.unwrap_or(&default);
    if !old.is_dir() {
        // An unregistered default path may be absent or a cloud-sync placeholder file.
        if registered.is_none() {
            return Ok(());
        }
        return Err(EngineError::not_found(format!(
            "Registered index directory '{}' is unavailable; restore it before changing storage",
            old.display()
        )));
    }
    if has_published_index(old)? {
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
            .is_some_and(|name| name == ".zvec-grep")
        {
            // Reserve mutable index paths even before a concurrent default build publishes.
            let reserved = target
                .strip_prefix(ancestor)
                .ok()
                .and_then(|relative| relative.components().next())
                .is_some_and(|part| {
                    matches!(part.as_os_str().to_str(), Some("index" | "temp" | "locks"))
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
    fs::read(path.join("authorization.json"))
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
        if !crate::authorization::index_authorizations(options)?.is_empty() {
            return Err(EngineError::permission_denied(
                "Remote embedding authorization is required before building external storage",
            ));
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
    wait: &LockWait<'_>,
    publish_index: impl FnOnce() -> EngineResult<()>,
) -> EngineResult<()> {
    crate::config::with_workspace_storage(wait, |config| {
        let target = layout.storage_dir();
        let previous = configured(config, root);
        check_registered_overlap(root, target, config)?;
        if let Some(old) = &previous
            && old != target
        {
            return Err(location_conflict(old, target));
        }
        let default = root.join(".zvec-grep");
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
            let key = root.to_str().ok_or_else(|| EngineError::invalid_argument("Workspace path must be UTF-8"))?;
            let value = target.to_str().ok_or_else(|| EngineError::invalid_argument("Index directory must be UTF-8"))?;
            if !config["workspaceStorage"].is_object() {
                config["workspaceStorage"] = json!({});
            }
            config["workspaceStorage"][key] = json!(value);
        }
        Ok(())
    }, publish_index).await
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
