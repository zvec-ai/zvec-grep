//! Facade: the `IndexStore` lifecycle lives in the `zg-store` crate, shared
//! with zg-lite. In-crate tests and the workspace-coupled consent preflight
//! stay here because they depend on full-engine modules.
//!
//! The test-only re-exports below restore the names the moved implementation
//! used to provide through `use super::*`.

mod preflight;

pub(crate) use preflight::InspectPublished;
pub(crate) use zg_store::store::{IndexStore, IndexedSourceFile, ReadView};

#[cfg(test)]
pub(crate) use zg_store::store::{
    IndexedSourceEntity, SchemaRecord, acquire_storage_lock, flush, graph_error,
    invalidation_entity_ids, optimize_collections, read_json, replace_file, validate_batch,
};

#[cfg(test)]
pub(crate) use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    path::{Path, PathBuf},
};

#[cfg(test)]
pub(crate) use zg_code::{
    EngineError, EngineResult,
    domain::{
        CollectionKind, ContentIndex, Entity, FileId, FileIndexStatus, FileRecord, IndexLayout,
    },
};

#[cfg(test)]
pub(crate) use crate::domain::WorkspaceLayout;

#[cfg(test)]
pub(crate) use zg_code::domain::model::EmbeddingModelInfo;

#[cfg(test)]
pub(crate) use zg_store::utils::directory_exists;

#[cfg(test)]
pub(crate) use zg_code::domain::FileGraphResult;

#[cfg(test)]
pub(crate) use zg_store::fragments;

#[cfg(test)]
pub(crate) use zg_store::directories::{Directories, DirectoriesTable};
#[cfg(test)]
pub(crate) use zg_store::entities::{Entities, EntitiesTable};
#[cfg(test)]
pub(crate) use zg_store::files::{Files, FilesTable};
#[cfg(test)]
pub(crate) use zg_store::fragments::{Fragments, FragmentsTable};

// Downcast helpers for in-crate tests that inspect concrete zvec tables
// behind the backend-neutral store state.
#[cfg(test)]
pub(crate) fn zvec_directories(table: &dyn DirectoriesTable) -> &Directories {
    table
        .as_any()
        .downcast_ref()
        .expect("zvec directories table")
}

#[cfg(test)]
pub(crate) fn zvec_entities(table: &dyn EntitiesTable) -> &Entities {
    table.as_any().downcast_ref().expect("zvec entities table")
}

#[cfg(test)]
pub(crate) fn zvec_files(table: &dyn FilesTable) -> &Files {
    table.as_any().downcast_ref().expect("zvec files table")
}

#[cfg(test)]
pub(crate) fn zvec_fragments(table: &dyn FragmentsTable) -> &Fragments {
    table.as_any().downcast_ref().expect("zvec fragments table")
}

#[cfg(test)]
pub(crate) use zg_store::types::{
    IndexedFragment, StorageBackend, StorageSearchFilter, StoredFileAttributes,
    WorkspaceIndexStorageOptions,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sqlite_tests;

#[cfg(test)]
mod tables_tests;

#[cfg(test)]
mod graph_tests;
