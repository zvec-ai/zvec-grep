//! Persistent index tables and their coordinated lifecycle.
pub(crate) mod blobs;
mod directories;
mod entities;
mod files;
mod fragments;
mod fts_validation;
pub(crate) mod graph;
pub(crate) mod media_handle;
mod path;
pub(crate) mod read_session;
mod record;
mod store;
pub(crate) mod types;
mod zvec;

pub(crate) use store::{IndexStore, IndexedSourceFile, ReadView, files_watermark_digest};
pub(crate) use zvec::validate_fts;

#[cfg(test)]
pub(crate) use store::IndexedSourceEntity;
