//! Resolve workspace storage and persist explicit choices in the user configuration.

use super::lock::{LockGuard, LockMode, try_acquire_file_lock};
use crate::{
    EngineError, EngineResult,
    api::index::IndexOptions,
    domain::WorkspaceLayout,
    utils::{reject_symlink, resolve_directory, sha256_hex},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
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

/// Keeps a workspace's storage choice fixed while an operation is queued or active.
#[derive(Clone, Debug)]
pub struct LocationLease(Arc<LeaseInner>);

#[derive(Debug)]
struct LeaseInner {
    root: PathBuf,
    storage: PathBuf,
    _lock: LockGuard,
}

impl PartialEq for LocationLease {
    fn eq(&self, other: &Self) -> bool {
        self.0.root == other.0.root && self.0.storage == other.0.storage
    }
}
impl Eq for LocationLease {}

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
    let config = crate::config::read()?;
    if let Some(path) = configured(&config, root) {
        check_registered_overlap(root, &path, &config)?;
        reject_symlink(&path)?;
        if !path.is_dir() {
            return Err(EngineError::not_found(format!(
                "Registered index directory '{}' is unavailable for '{}'; no fallback to workspace storage",
                path.display(),
                root.display()
            )));
        }
        return Ok(path);
    }
    let path = root.join(".zvec-grep");
    check_registered_overlap(root, &path, &config)?;
    Ok(path)
}

fn root_lock(root: &Path, mode: LockMode) -> EngineResult<LockGuard> {
    let key = sha256_hex(root.to_string_lossy().as_bytes());
    let path = crate::config::global_config_path()?
        .with_file_name("locks")
        .join("workspace-locations")
        .join(key);
    try_acquire_file_lock(&path, mode, "workspace.location")
}

pub(crate) fn acquire(root: &Path, layout: &WorkspaceLayout) -> EngineResult<LocationLease> {
    let root = resolve_directory(Some(root))?;
    let guard = root_lock(&root, LockMode::Shared)?;
    let storage = normalize_target(&root, layout.storage_dir())?;
    if storage_dir(&root)? != storage {
        return Err(EngineError::resource_busy(
            "Workspace storage location changed; retry the operation",
        ));
    }
    Ok(LocationLease(Arc::new(LeaseInner {
        root,
        storage,
        _lock: guard,
    })))
}

/// Dropping an already removed external directory still needs to clear its mapping.
pub(crate) fn drop_layout(root: &Path) -> EngineResult<WorkspaceLayout> {
    let config = crate::config::read()?;
    let storage = configured(&config, root).unwrap_or_else(|| root.join(".zvec-grep"));
    check_registered_overlap(root, &storage, &config)?;
    WorkspaceLayout::at(storage)
}

pub(crate) fn acquire_for_drop(
    root: &Path,
    layout: &WorkspaceLayout,
) -> EngineResult<LocationLease> {
    let guard = root_lock(root, LockMode::Exclusive)?;
    if drop_layout(root)?.storage_dir() != layout.storage_dir() {
        return Err(EngineError::resource_busy(
            "Workspace storage location changed; retry the operation",
        ));
    }
    Ok(LocationLease(Arc::new(LeaseInner {
        root: root.to_path_buf(),
        storage: layout.storage_dir().to_path_buf(),
        _lock: guard,
    })))
}

/// Called after storage cleanup while holding the exclusive workspace location lease.
pub(crate) fn unregister(root: &Path, layout: &WorkspaceLayout) -> EngineResult<bool> {
    if !is_registered(root)? {
        return Ok(false);
    }
    crate::config::update_workspace_storage(|config| {
        if configured(config, root).as_deref() != Some(layout.storage_dir()) {
            return Err(EngineError::resource_busy(
                "Workspace storage registration changed; retry",
            ));
        }
        if let Some(entries) = config["workspaceStorage"].as_object_mut()
            && let Some(key) = root.to_str()
        {
            entries.remove(key);
        }
        Ok(())
    })?;
    Ok(true)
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
    match explicit {
        Some(path) => {
            let target = normalize_target(root, path)?;
            let config = crate::config::read()?;
            let previous = configured(&config, root);
            let current = previous.clone().unwrap_or_else(|| root.join(".zvec-grep"));
            if current != target {
                check_relocation(root, previous.as_deref())?;
                validate_target(root, &target, &config)?;
            }
            WorkspaceLayout::at(target)
        }
        None => WorkspaceLayout::new(root),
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
    if WorkspaceLayout::at(old.to_path_buf())?.has_index_data()? {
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
    // Default storage has no registration entry but still owns every directory below it.
    for ancestor in target.ancestors().skip(1) {
        if ancestor
            .file_name()
            .is_some_and(|name| name == ".zvec-grep")
            && WorkspaceLayout::at(ancestor.to_path_buf())?.has_index_data()?
        {
            return Err(EngineError::invalid_argument(
                "Index directory overlaps existing default workspace storage",
            ));
        }
    }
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

fn empty_lock(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() == 0)
}

// Serialize against default indexing even before another root has published a manifest.
fn lock_default_owners(root: &Path, target: &Path) -> EngineResult<Vec<LockGuard>> {
    let mut locks = Vec::new();
    for directory in target.ancestors() {
        if directory
            .file_name()
            .is_some_and(|name| name == ".zvec-grep")
            && let Some(owner) = directory.parent()
            && owner != root
        {
            locks.push(root_lock(owner, LockMode::Exclusive)?);
        }
    }
    Ok(locks)
}

/// Registers an explicit location and pins it before queueing or executing indexing.
/// Repeated calls on a prepared request do not rewrite configuration.
/// # Errors
/// Returns invalid paths, conflicting locations, unavailable storage, or I/O errors.
pub fn prepare_index(options: &mut IndexOptions) -> EngineResult<()> {
    let root = resolve_directory(options.root.as_deref())?;
    options.root = Some(root.clone());
    if options
        .expected_index_dir
        .as_ref()
        .is_some_and(|expected| storage_dir(&root).as_ref().ok() != Some(expected))
    {
        return Err(EngineError::resource_busy(
            "Background task storage location changed; reactivate the workspace",
        ));
    }
    if let Some(lease) = &options.location_lease {
        if lease.0.root != root || storage_dir(&root)? != lease.0.storage {
            return Err(EngineError::resource_busy(
                "Prepared workspace location changed",
            ));
        }
        return Ok(());
    }
    if options.index_dir.is_some() {
        crate::pipelines::indexing::service::validate_location_options(options)?;
    }
    let requested_storage = options
        .index_dir
        .as_deref()
        .map(|path| normalize_target(&root, path))
        .transpose()?;
    if let Some(target) = requested_storage.clone() {
        let config = crate::config::read()?;
        let previous = configured(&config, &root);
        if previous.as_ref() != Some(&target) && target != root.join(".zvec-grep") {
            // Validate before taking ownership or creating storage, including remote consent.
            validate_target(&root, &target, &config)?;
        }
        if !crate::authorization::index_authorizations(options)?.is_empty() {
            return Err(EngineError::permission_denied(
                "Remote embedding authorization is required before registering storage",
            ));
        }
        let effective = previous.clone().unwrap_or_else(|| root.join(".zvec-grep"));
        if effective != target {
            let _exclusive = root_lock(&root, LockMode::Exclusive)?;
            let _default_owners = lock_default_owners(&root, &target)?;
            // Compare again inside the config lock so concurrent registrations cannot overwrite each other.
            crate::config::update_workspace_storage(|config| {
                if configured(config, &root) != previous {
                    return Err(EngineError::resource_busy(
                        "Workspace storage registration changed; retry",
                    ));
                }
                check_relocation(&root, previous.as_deref())?;
                validate_target(&root, &target, config)?;
                fs::create_dir_all(&target)
                    .map_err(|e| EngineError::from_io("create index directory", &e))?;
                let key = root
                    .to_str()
                    .ok_or_else(|| EngineError::invalid_argument("Workspace path must be UTF-8"))?;
                let value = target.to_str().ok_or_else(|| {
                    EngineError::invalid_argument("Index directory must be UTF-8")
                })?;
                if !config["workspaceStorage"].is_object() {
                    config["workspaceStorage"] = json!({});
                }
                if target == root.join(".zvec-grep") {
                    if let Some(entries) = config["workspaceStorage"].as_object_mut() {
                        entries.remove(key);
                    }
                } else {
                    config["workspaceStorage"][key] = json!(value);
                }
                Ok(())
            })?;
        }
    }
    pin_index_location(options, &root, requested_storage.as_deref())
}

fn pin_index_location(
    options: &mut IndexOptions,
    root: &Path,
    requested: Option<&Path>,
) -> EngineResult<()> {
    let layout = WorkspaceLayout::new(root)?;
    let lease = acquire(root, &layout)?;
    // Registration may have changed after the exclusive lock was released.
    // Preserve both the caller's explicit choice and a background task's original location.
    if requested
        .into_iter()
        .chain(options.expected_index_dir.as_deref())
        .any(|expected| expected != lease.0.storage)
    {
        return Err(EngineError::resource_busy(
            "Workspace storage location changed before admission; retry the operation",
        ));
    }
    options.location_lease = Some(lease);
    options.expected_index_dir = Some(layout.storage_dir().to_path_buf());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_leases_and_pending_consent_are_isolated() {
        const CHILD: &str = "ZG_TEST_STORAGE_LOCATION_HOME";
        let Some(home) = std::env::var_os(CHILD) else {
            let home = tempfile::tempdir().expect("home");
            let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args(["--exact", "workspace::location::tests::registration_leases_and_pending_consent_are_isolated", "--nocapture"])
                .env(CHILD, home.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .output().expect("isolated process");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };
        let home = PathBuf::from(home);
        let root = home.join("source");
        fs::create_dir(&root).expect("source");
        let root = resolve_directory(Some(&root)).expect("canonical source");
        let first = home.join("first");
        let second = home.join("second");
        let mut options = IndexOptions {
            root: Some(root.clone()),
            index_dir: Some(first.clone()),
            ..IndexOptions::default()
        };
        prepare_index(&mut options).expect("register");
        let first = storage_dir(&root).expect("first");
        let mut replacement = IndexOptions {
            root: Some(root.clone()),
            index_dir: Some(second),
            ..IndexOptions::default()
        };
        assert_eq!(
            prepare_index(&mut replacement)
                .expect_err("active lease")
                .code(),
            EngineError::RESOURCE_BUSY
        );
        assert_eq!(storage_dir(&root).expect("unchanged"), first);
        drop(options);
        prepare_index(&mut replacement).expect("register after lease expires");
        let mut stale = IndexOptions {
            root: Some(root.clone()),
            expected_index_dir: Some(first.clone()),
            ..IndexOptions::default()
        };
        assert_eq!(
            prepare_index(&mut stale).expect_err("stale watcher").code(),
            EngineError::RESOURCE_BUSY
        );
        // Simulate another registration winning between publication and shared-lease admission.
        let mut raced = IndexOptions::default();
        assert_eq!(
            pin_index_location(&mut raced, &root, Some(&first))
                .expect_err("explicit target changed during admission")
                .code(),
            EngineError::RESOURCE_BUSY
        );
        assert_eq!(
            pin_index_location(&mut stale, &root, None)
                .expect_err("background target changed during admission")
                .code(),
            EngineError::RESOURCE_BUSY
        );
        assert!(raced.location_lease.is_none());
        drop(replacement);
        check_pending_consent(&home);
    }

    fn check_pending_consent(home: &Path) {
        let consent_root = home.join("remote-source");
        fs::create_dir(&consent_root).expect("remote source");
        let storage = home.join("cache/remote/storage");
        let mut options = IndexOptions {
            root: Some(consent_root.clone()),
            index_dir: Some(storage.clone()),
            embedding: Some(crate::api::index::options::EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                cache_dir: None,
                endpoint: Some("https://provider.test/embeddings".into()),
                device: crate::domain::model::Device::Auto,
            }),
            ..IndexOptions::default()
        };
        let consent = crate::authorization::index_authorization(&options)
            .expect("preflight")
            .expect("consent required");
        assert!(prepare_index(&mut options).is_err());
        assert!(!storage.exists());
        assert!(
            !is_registered(&resolve_directory(Some(&consent_root)).expect("root"))
                .expect("mapping")
        );
        crate::authorization::grant_index(&consent).expect("grant in candidate storage");
        assert!(storage.join("authorization.json").is_file());
        prepare_index(&mut options).expect("register consented location");
        assert!(
            crate::authorization::index_authorization(&options)
                .expect("saved grant")
                .is_none()
        );
        assert!(!consent_root.join(".zvec-grep").exists());
    }
}
