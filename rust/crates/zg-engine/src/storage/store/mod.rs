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
pub(crate) use zg_store::directories::Directories;
#[cfg(test)]
pub(crate) use zg_store::entities::Entities;

#[cfg(test)]
pub(crate) use zg_store::types::{
    IndexedFragment, StorageSearchFilter, StoredFileAttributes, WorkspaceIndexStorageOptions,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod tables_tests;

#[cfg(test)]
mod graph_tests;
