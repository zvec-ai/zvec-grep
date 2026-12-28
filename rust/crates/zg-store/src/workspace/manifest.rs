use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
};

use zg_code::{EngineError, domain::IndexState};

use crate::{
    utils::{atomic_write, directory_exists, ensure_directory, reject_symlink, sync_directory},
    workspace::domain::{ScanRules, SourceRoot, Workspace, WorkspaceLayout},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManifestFields {
    source_root: SourceRoot,
    scan: ScanRules,
    index_version: u32,
    storage_generation: Option<String>,
    created_time: u64,
    updated_time: u64,
    model_cache_dir: Option<PathBuf>,
    index: IndexState,
}

impl ManifestFields {
    /// Build a workspace from decoded manifest fields.
    ///
    /// # Errors
    /// Returns an error when the stored settings are invalid.
    pub fn into_workspace(
        mut self,
        source_root: &Path,
        layout: &WorkspaceLayout,
    ) -> Result<Workspace, EngineError> {
        self.source_root.set_current_path(source_root)?;
        Workspace::from_manifest(
            self.source_root,
            layout.clone(),
            self.scan,
            self.index_version,
            self.storage_generation,
            self.created_time,
            self.updated_time,
            self.model_cache_dir,
            self.index,
        )
    }
}

#[derive(Debug)]
pub enum ManifestState {
    Missing,
    Current(Box<Workspace>),
    RebuildRequired {
        source_root: PathBuf,
        actual_version: Option<u32>,
        reason: String,
    },
}

impl ManifestState {
    /// Convert the manifest state into a workspace, honoring rebuild intent.
    ///
    /// # Errors
    /// Returns an error when a rebuild is required but not requested.
    pub fn into_workspace(self, rebuild: bool) -> Result<Option<Workspace>, EngineError> {
        match self {
            Self::Missing => Ok(None),
            Self::Current(manifest) => Ok(Some(*manifest)),
            Self::RebuildRequired { .. } if rebuild => Ok(None),
            Self::RebuildRequired {
                source_root,
                reason,
                ..
            } => Err(rebuild_required(reason).with_workspace_root(&source_root)),
        }
    }
}

/// Reject manifest versions this build cannot read.
///
/// # Errors
/// Returns an error when the version is unsupported.
pub fn require_current_index_version(version: u32) -> Result<(), EngineError> {
    if let Some(reason) = version_mismatch(version) {
        return Err(rebuild_required(reason));
    }
    Ok(())
}

fn version_mismatch(version: u32) -> Option<String> {
    (version != super::CURRENT_INDEX_VERSION).then(|| {
        format!(
            "unsupported index version {version}; expected {}",
            super::CURRENT_INDEX_VERSION,
        )
    })
}

fn rebuild_required(reason: impl std::fmt::Display) -> EngineError {
    EngineError::index_incompatible(reason.to_string())
}

/// Read the manifest and classify its state.
///
/// # Errors
/// Returns an error when the manifest cannot be decoded or its layout is inconsistent.
pub fn inspect_workspace_manifest(
    source_root: &Path,
    layout: &WorkspaceLayout,
) -> Result<ManifestState, EngineError> {
    let Some(bytes) = read_manifest_bytes(layout)? else {
        if directory_exists(layout.index_dir())? && !layout.has_build_record()? {
            return Ok(ManifestState::RebuildRequired {
                source_root: source_root.to_path_buf(),
                actual_version: None,
                reason: format!(
                    "workspace index '{}' has no manifest",
                    layout.index_dir().display(),
                ),
            });
        }
        return Ok(ManifestState::Missing);
    };
    let version = match read_index_version(&bytes) {
        Ok(version) => version,
        Err(error) => {
            return Ok(ManifestState::RebuildRequired {
                source_root: source_root.to_path_buf(),
                actual_version: None,
                reason: format!(
                    "invalid workspace manifest '{}': {error}",
                    layout.manifest_path().display()
                ),
            });
        }
    };
    if let Some(reason) = version_mismatch(version) {
        return Ok(ManifestState::RebuildRequired {
            source_root: source_root.to_path_buf(),
            actual_version: Some(version),
            reason: format!(
                "workspace manifest '{}': {reason}",
                layout.manifest_path().display()
            ),
        });
    }
    // Decode the original bytes so nested duplicate fields are rejected too.
    let fields: ManifestFields = match serde_json::from_slice(&bytes) {
        Ok(fields) => fields,
        Err(error) => {
            return Ok(ManifestState::RebuildRequired {
                source_root: source_root.to_path_buf(),
                actual_version: Some(version),
                reason: format!(
                    "invalid workspace manifest '{}': {error}",
                    layout.manifest_path().display()
                ),
            });
        }
    };
    let workspace = match fields.into_workspace(source_root, layout) {
        Ok(workspace) => workspace,
        Err(error) if error.code() != EngineError::INVALID_ARGUMENT => return Err(error),
        Err(error) => {
            return Ok(ManifestState::RebuildRequired {
                source_root: source_root.to_path_buf(),
                actual_version: Some(version),
                reason: format!(
                    "invalid workspace manifest '{}': {error}",
                    layout.manifest_path().display()
                ),
            });
        }
    };
    Ok(ManifestState::Current(Box::new(workspace)))
}

/// Decode the JSON object before interpreting the version-specific schema.
/// Reject duplicate top-level fields before accepting a version. A plain Value
/// would keep only the last occurrence, potentially hiding an incompatible version.
fn read_index_version(bytes: &[u8]) -> Result<u32, String> {
    struct ManifestObject;

    impl<'de> serde::de::Visitor<'de> for ManifestObject {
        type Value = serde_json::Map<String, serde_json::Value>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a workspace manifest object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut entries: A,
        ) -> Result<Self::Value, A::Error> {
            let mut object = serde_json::Map::new();
            while let Some((key, value)) = entries.next_entry::<String, serde_json::Value>()? {
                if object.contains_key(&key) {
                    return Err(serde::de::Error::custom(format!("duplicate field `{key}`")));
                }
                object.insert(key, value);
            }
            Ok(object)
        }
    }

    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let object = serde::Deserializer::deserialize_map(&mut decoder, ManifestObject)
        .map_err(|error| error.to_string())?;
    decoder.end().map_err(|error| error.to_string())?;
    let version = object
        .get("indexVersion")
        .ok_or("indexVersion is required")?
        .as_u64()
        .and_then(|value| u32::try_from(value).ok())
        .ok_or("indexVersion must be an unsigned 32-bit integer")?;
    Ok(version)
}

fn read_manifest_bytes(layout: &WorkspaceLayout) -> Result<Option<Vec<u8>>, EngineError> {
    let path = layout.manifest_path();
    if !layout.has_manifest()? {
        return Ok(None);
    }
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(manifest_io("read", path, &error)),
    }
}

/// Read the published workspace, if any.
///
/// # Errors
/// Returns an error when a rebuild is required or the manifest is invalid.
pub fn read_workspace_manifest(
    source_root: &Path,
    layout: &WorkspaceLayout,
) -> Result<Option<Workspace>, EngineError> {
    inspect_workspace_manifest(source_root, layout)?.into_workspace(false)
}

/// File enumeration needs scan settings, not a compatible index or its schema.
/// Decode the original bytes to retain `ScanRules` validation and duplicate checks.
///
/// # Errors
/// Returns an error when the manifest cannot be read or its scan settings are invalid.
pub fn read_workspace_scan(layout: &WorkspaceLayout) -> Result<Option<ScanRules>, EngineError> {
    #[derive(Deserialize)]
    struct ScanFields {
        scan: ScanRules,
    }

    read_manifest_bytes(layout)?
        .map(|bytes| {
            serde_json::from_slice::<ScanFields>(&bytes)
                .map(|fields| fields.scan)
                .map_err(|error| {
                    invalid_manifest(format!(
                        "scan settings in '{}': {error}",
                        layout.manifest_path().display()
                    ))
                })
        })
        .transpose()
}

/// Persist the workspace manifest atomically.
///
/// # Errors
/// Returns an error on encoding, version, or write failures.
pub fn write_workspace_manifest(path: &Path, manifest: &Workspace) -> Result<(), EngineError> {
    require_current_index_version(manifest.index_version())
        .map_err(|error| error.with_workspace_root(manifest.source_root()))?;
    let parent_dir = manifest_home(path)?;
    ensure_directory(parent_dir)?;
    let mut bytes = serde_json::to_vec_pretty(manifest).map_err(|error| {
        EngineError::internal(format!("failed to encode workspace manifest: {error}"))
    })?;
    bytes.push(b'\n');
    atomic_write(path, &bytes)?;
    if parent_dir.file_name().is_some() {
        sync_directory(parent_dir.parent().unwrap_or(parent_dir))?;
    }
    Ok(())
}

/// Remove the published manifest.
///
/// # Errors
/// Returns an error when the manifest or its directory cannot be written.
pub fn delete_workspace_manifest(layout: &WorkspaceLayout) -> Result<(), EngineError> {
    let path = layout.manifest_path();
    reject_symlink(path)?;
    match fs::remove_file(path) {
        Ok(()) => sync_directory(layout.storage_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(manifest_io("delete", path, &error)),
    }
}

fn manifest_home(path: &Path) -> Result<&Path, EngineError> {
    path.parent()
        .ok_or_else(|| invalid_manifest("manifest path must have a parent directory"))
}

#[track_caller]
fn invalid_manifest(message: impl Into<String>) -> EngineError {
    EngineError::storage_failure(format!("invalid workspace manifest: {}", message.into()))
}

#[track_caller]
fn manifest_io(operation: &str, path: &Path, error: &std::io::Error) -> EngineError {
    EngineError::from_io(
        format!(
            "failed to {operation} workspace manifest {}",
            path.display()
        ),
        error,
    )
}
