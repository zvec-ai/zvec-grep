//! Shared workspace exclusions for pattern search and file discovery.

use std::{
    collections::HashSet,
    ffi::OsStr,
    fs, io,
    path::{Component, Path, PathBuf},
};

use ripgrep::ignore;
use serde_json::{Map, Value, json};

pub const HARD_IGNORED_DIRECTORIES: [&str; 2] = [".git", ".zvec-grep"];

/// Compile ordered path overrides with ripgrep's glob semantics.
///
/// # Errors
/// Returns an error if an override cannot be compiled.
pub fn compile_globs<'a>(
    root: &Path,
    rules: impl IntoIterator<Item = (&'a str, bool)>,
) -> Result<ignore::overrides::Override, ignore::Error> {
    let mut builder = ignore::overrides::OverrideBuilder::new(root);
    for (pattern, case_insensitive) in rules {
        builder.case_insensitive(case_insensitive)?.add(pattern)?;
    }
    builder.build()
}

/// Keep configuration I/O errors distinct from invalid user input in the engine.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("{0}")]
    Invalid(&'static str),
}

/// Resolves the shared configuration independently of the daemon home.
#[must_use]
pub fn global_config_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let vars = ["USERPROFILE", "HOME"];
    #[cfg(not(windows))]
    let vars = ["HOME", "USERPROFILE"];
    vars.into_iter()
        .filter_map(std::env::var_os)
        .find(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".zvec-grep/config.json"))
}

/// Read the unvalidated settings. A missing configuration has no storage mappings.
///
/// # Errors
/// Returns errors for unreadable files or malformed JSON.
pub fn read_config(path: &Path) -> Result<Value, ConfigError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|_| ConfigError::Invalid("Invalid global config JSON")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(json!({"version": 1})),
        Err(error) => Err(error.into()),
    }
}

/// Check the format before either caller interprets configuration sections.
///
/// # Errors
/// Returns an error for unsupported configuration formats.
pub fn config_fields(value: &Value) -> Result<&Map<String, Value>, ConfigError> {
    value
        .as_object()
        .filter(|fields| fields.get("version").and_then(Value::as_f64) == Some(1.0))
        .ok_or(ConfigError::Invalid("Unsupported global config version"))
}

/// Read just the workspace-to-storage mapping. Other sections belong to the full engine.
///
/// # Errors
/// Returns an error if either side of a mapping is not an absolute path.
pub fn workspace_storage(
    fields: &Map<String, Value>,
) -> Result<Option<&Map<String, Value>>, ConfigError> {
    const INVALID: ConfigError =
        ConfigError::Invalid("Invalid global config field: workspaceStorage");
    let Some(section) = fields.get("workspaceStorage") else {
        return Ok(None);
    };
    let entries = section.as_object().ok_or(INVALID)?;
    for (root, storage) in entries {
        if !Path::new(root).is_absolute()
            || !storage
                .as_str()
                .is_some_and(|path| Path::new(path).is_absolute())
        {
            return Err(INVALID);
        }
    }
    Ok((!entries.is_empty()).then_some(entries))
}

/// Structured queries also limit explicit files, which the rg walker skips
/// when checking the size of discovered files.
///
/// # Errors
/// Returns the metadata error if an explicit file cannot be inspected.
pub fn within_size_limit(
    entry: &ignore::DirEntry,
    limit: Option<u64>,
) -> Result<bool, ignore::Error> {
    match limit {
        Some(0) => Ok(false),
        Some(max) if entry.depth() == 0 => Ok(entry.metadata()?.len() <= max),
        _ => Ok(true),
    }
}

/// Snapshot storage exclusions once per scan, including aliases under its source root.
#[derive(Debug)]
pub struct StorageExclusions(HashSet<PathBuf>);

impl StorageExclusions {
    /// Load exclusions without requiring a model, index or daemon configuration.
    ///
    /// # Errors
    /// Returns global configuration read errors or invalid storage settings.
    pub fn load(root: &Path) -> anyhow::Result<Self> {
        let Some(path) = global_config_path() else {
            return Ok(Self::new(root, None));
        };
        let config = read_config(&path)?;
        Ok(Self::new(root, workspace_storage(config_fields(&config)?)?))
    }

    /// Build exclusions from storage mappings already validated by the caller.
    #[must_use]
    pub fn new(root: &Path, mappings: Option<&Map<String, Value>>) -> Self {
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut paths = HashSet::new();
        let default = root.join(".zvec-grep");
        paths.insert(default.canonicalize().unwrap_or_else(|_| default.clone()));
        paths.insert(default);
        if let Some(entries) = mappings {
            for value in entries.values().filter_map(Value::as_str) {
                let storage = PathBuf::from(value);
                if let Ok(relative) = storage.strip_prefix(&canonical_root) {
                    paths.insert(root.join(relative));
                }
                paths.insert(storage);
            }
        }
        Self(paths)
    }

    /// Exclude a new storage location before its mapping is published.
    pub fn insert(&mut self, root: &Path, storage: &Path) {
        self.0.insert(storage.to_path_buf());
        let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        if let Ok(relative) = storage.strip_prefix(canonical_root) {
            self.0.insert(root.join(relative));
        }
        if let Ok(canonical) = storage.canonicalize() {
            self.0.insert(canonical);
        }
    }

    #[must_use]
    pub fn contains(&self, path: &Path, follow: bool) -> bool {
        path.ancestors().any(|ancestor| self.0.contains(ancestor))
            || (follow
                && path.canonicalize().is_ok_and(|canonical| {
                    canonical
                        .ancestors()
                        .any(|ancestor| self.0.contains(ancestor))
                }))
    }
}

/// Resolves a search path whose descendants are matched against globs and ignore files.
///
/// The `ignore` crate strips the workspace root from candidates as a byte
/// prefix, so `<root>/./src/a.rs` would be matched as `./src/a.rs` and miss
/// `src/**`. Absolute paths are kept as given, as ripgrep keeps them. A
/// trailing `/` or `/.` is kept, so a file named as a directory still fails
/// to walk.
#[must_use]
pub fn resolve_match_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    // Only the relative input is normalized: the root must keep its exact
    // spelling (for example a `//` prefix) to match the override root.
    let relative: PathBuf = path
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect();
    // `.`, `./` and `./.` name the root itself, which needs no trailing marker.
    if relative.as_os_str().is_empty() {
        return root.to_path_buf();
    }
    let mut resolved = root.join(relative);
    if !path
        .components()
        .any(|component| matches!(component, Component::Normal(_)))
    {
        return resolved;
    }
    let bytes = path.as_os_str().as_encoded_bytes();
    let separator_at = |index: usize| {
        bytes
            .get(index)
            .is_some_and(|&byte| std::path::is_separator(byte.into()))
    };
    let last = bytes.len() - 1;
    let marker = if separator_at(last) {
        std::path::MAIN_SEPARATOR_STR
    } else if bytes[last] == b'.' && last > 0 && separator_at(last - 1) {
        if cfg!(windows) { "\\." } else { "/." }
    } else {
        ""
    };
    resolved.as_mut_os_string().push(marker);
    resolved
}

/// Structured searches always skip Git metadata and workspace storage.
pub fn workspace_filter(
    root: &Path,
    inputs: &[PathBuf],
    storage: StorageExclusions,
) -> impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static {
    filter_entries(root, inputs, storage, &HARD_IGNORED_DIRECTORIES)
}

/// The walker bypasses its filter for explicit roots. Prune children of
/// excluded directory arguments while keeping explicitly named files.
pub(crate) fn filter_entries(
    root: &Path,
    inputs: &[PathBuf],
    storage: StorageExclusions,
    excluded: &'static [&str],
) -> impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static {
    // A parent path or symlink can change the spelling of a storage path,
    // but directory traversal still yields its actual final component.
    let storage_names = storage
        .0
        .iter()
        .filter_map(|path| path.file_name())
        .map(OsStr::to_os_string)
        .collect::<HashSet<_>>();
    let ignored = move |name: &OsStr| excluded.iter().any(|dir| name == *dir);
    let internal = move |path: &Path| {
        path.components()
            .any(|c| matches!(c, Component::Normal(name) if ignored(name)))
            || storage.contains(path, false)
    };
    let mut blocked = HashSet::new();
    let root = root.to_path_buf();
    let roots = inputs
        .iter()
        .map(|path| root.join(path))
        .chain(inputs.is_empty().then(|| root.clone()));
    for input in roots {
        if internal(&input)
            || (input.is_dir() && input.canonicalize().is_ok_and(|real| internal(&real)))
        {
            blocked.insert(input);
        }
    }
    move |entry: &ignore::DirEntry| {
        if entry.depth() == 0 || entry.is_stdin() {
            return true;
        }
        let path = entry.path();
        if entry.depth() == 1
            && !blocked.is_empty()
            && path
                .parent()
                .is_some_and(|parent| blocked.contains(&root.join(parent)))
        {
            return false;
        }
        // The parent already passed the filter. No allocation or metadata
        // lookup is needed for an ordinary file.
        if !entry.path_is_symlink() && entry.file_type().is_some_and(|kind| kind.is_file()) {
            return !ignored(entry.file_name());
        }
        let full = root.join(path);
        let may_alias_storage =
            entry.path_is_symlink() || storage_names.contains(entry.file_name());
        !(internal(&full)
            || (may_alias_storage && full.canonicalize().is_ok_and(|real| internal(&real))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lite_only_uses_storage_from_the_shared_config() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let external = root.join("cache");
        let file = root.join("config.json");
        assert_eq!(read_config(&file)?, json!({"version": 1}));
        fs::write(
            &file,
            serde_json::to_vec(&json!({
                "version": 1,
                "models": "ignored",
                "workspaceStorage": { (root.to_string_lossy()): external }
            }))?,
        )?;
        let config = read_config(&file)?;
        let exclusions = StorageExclusions::new(root, workspace_storage(config_fields(&config)?)?);
        assert!(exclusions.contains(&external.join("index"), false));
        assert!(exclusions.contains(&root.join(".zvec-grep/index"), false));
        assert!(!exclusions.contains(&root.join("cache.rs"), false));
        Ok(())
    }

    #[test]
    fn rejects_malformed_storage_without_accepting_relative_paths() {
        let root = std::env::temp_dir();
        for mapping in [
            json!(null),
            json!({"relative": root}),
            json!({(root.to_string_lossy()): "relative"}),
        ] {
            let config = json!({"version": 1, "workspaceStorage": mapping});
            assert!(workspace_storage(config_fields(&config).expect("version")).is_err());
        }
    }
}
