//! Facade: the build publication state machine lives in the `zg-store` crate,
//! shared with zg-lite, and drives the shared `IndexStore`.

pub(crate) use zg_store::workspace::index::{
    cleanup_committed_build, commit_build, discard_build, drop_index_storage, needs_recovery,
    pending_source_root, prepare_build, recover_build, recover_build_for_rebuild,
};

#[cfg(test)]
pub(crate) use zg_store::workspace::index::publish_build;
