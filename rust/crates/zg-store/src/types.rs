//! Data exchanged with index storage operations.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use zg_code::{
    EngineResult,
    domain::{
        CollectionKind, ContentIndex, DirectoryId, EntityFragment, EntityId, FileId, FileRecord,
        FragmentId, IndexedEntity, SourcePath, SymbolType,
    },
};

/// Resolves a directory path to its stored identity while a search filter is
/// translated into the active backend's query dialect. Backends that cannot
/// answer a path filter treat an unresolved directory as a non-match.
pub type DirectoryResolver<'a> = &'a dyn Fn(&SourcePath) -> EngineResult<Option<DirectoryId>>;

/// The engine that persists the four index tables. The graph keeps its own
/// SQLite database under either backend; this selects only the files,
/// directories, entities, and fragments tables.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageBackend {
    /// Native zvec collections, one directory per table.
    #[default]
    Zvec,
    /// One bundled-SQLite database holding all four tables.
    Sqlite,
}

impl StorageBackend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Zvec => "zvec",
            Self::Sqlite => "sqlite",
        }
    }
}

/// Opening options. With `graph_enabled: false`, neither mode opens SQLite;
/// canonical reads/writes remain available and graph operations report Unsupported.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkspaceIndexStorageOptions {
    ReadOnly {
        storage_path: PathBuf,
        graph_enabled: bool,
    },
    ReadWrite {
        storage_path: PathBuf,
        graph_enabled: bool,
        /// The backend a fresh store uses; an existing store keeps the backend
        /// its schema recorded and rejects a different one.
        backend: StorageBackend,
        indexes: Vec<ContentIndex>,
        fts: zg_code::domain::FtsConfig,
    },
}

impl WorkspaceIndexStorageOptions {
    /// The backend this open requests, discovered from the stored schema when
    /// reading. Readers open whichever backend the index on disk selected.
    #[must_use]
    pub fn backend(&self) -> Option<StorageBackend> {
        match self {
            Self::ReadOnly { .. } => None,
            Self::ReadWrite { backend, .. } => Some(*backend),
        }
    }

    #[must_use]
    pub fn storage_path(&self) -> &Path {
        match self {
            Self::ReadOnly { storage_path, .. } | Self::ReadWrite { storage_path, .. } => {
                storage_path
            }
        }
    }

    #[must_use]
    pub const fn graph_enabled(&self) -> bool {
        match self {
            Self::ReadOnly { graph_enabled, .. } | Self::ReadWrite { graph_enabled, .. } => {
                *graph_enabled
            }
        }
    }

    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        matches!(self, Self::ReadOnly { .. })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredEntity {
    pub entity: IndexedEntity,
    pub file: FileRecord,
}

/// Canonical definition metadata for resolution, without source bodies or fragments.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolutionCandidate {
    pub entity_id: EntityId,
    pub file: FileRecord,
    pub metadata: zg_code::domain::CodeMetadata,
}

/// File attributes needed by query filters, without content hashes or index status.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredFileAttributes {
    pub id: FileId,
    pub relative_path: PathBuf,
    pub modified_epoch_ms: Option<u64>,
}

impl From<&FileRecord> for StoredFileAttributes {
    fn from(file: &FileRecord) -> Self {
        Self {
            id: file.id(),
            relative_path: file.relative_path().to_path_buf(),
            modified_epoch_ms: file.snapshot().modified_epoch_ms,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct IndexedFragment {
    pub entity_id: EntityId,
    pub fragment_id: FragmentId,
    /// Unique configured embedding model reference (provider/name).
    pub model: String,
    pub vector: Vec<f32>,
    pub fts_text: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StorageSearchFilter {
    pub path: Option<StoragePathFilter>,
    pub file_ids: Option<Vec<FileId>>,
    pub entity_ids: Option<Vec<EntityId>>,
    pub symbol_names: Option<Vec<String>>,
    pub symbol_types: Option<Vec<SymbolType>>,
}

/// Boolean predicates over metadata projected into each retrieval collection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoragePathFilter {
    All,
    None,
    Directory(SourcePath),
    FileNameExact(String),
    FileNamePrefix(String),
    FileNameSuffix(String),
    And(Vec<Self>),
    Or(Vec<Self>),
    Not(Box<Self>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageSearchPath {
    Fts,
    Vector,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StorageSearchHit {
    pub collection: CollectionKind,
    pub document_id: String,
    pub entity_id: EntityId,
    pub file_id: FileId,
    pub path: StorageSearchPath,
    pub score: f64,
}

#[derive(Default)]
pub struct StoredSearchData {
    pub entities: HashMap<EntityId, StoredEntity>,
    pub fragments: HashMap<String, EntityFragment>,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::WorkspaceIndexStorageOptions;

    #[test]
    fn storage_options_keep_mode_and_path_together() {
        let path = PathBuf::from("workspace-index");
        let options = WorkspaceIndexStorageOptions::ReadOnly {
            graph_enabled: true,
            storage_path: path.clone(),
        };

        assert!(options.is_read_only());
        assert_eq!(options.storage_path(), path);
    }
}
