//! Persistent index tables and their coordinated lifecycle.
mod directories;
mod entities;
mod files;
mod fragments;
mod fts_validation;
pub(crate) mod graph;
mod path;
pub(crate) mod read_session;
mod record;
mod store;
pub(crate) mod types;
mod zvec;

pub(crate) use store::{
    ExtractedTextStore, IndexStore, IndexedSourceFile, ReadView, ResolutionSnapshot,
};
pub(crate) use zvec::validate_fts;

#[cfg(test)]
pub(crate) use store::IndexedSourceEntity;
