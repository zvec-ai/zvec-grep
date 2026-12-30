//! Facade: cross-file resolution lives in the `zg-store` crate, shared with
//! zg-lite. The bindings tests stay here because they depend on the engine's
//! resolution test support module.

pub(crate) use zg_store::resolver::needs_resolution_sweep_with_files_digest;
pub(crate) use zg_store::resolver::resolve_pending;

#[cfg(test)]
pub(crate) use zg_store::resolver::import_names_a_missing_module;

#[cfg(test)]
pub(crate) use zg_store::resolver::needs_resolution_sweep;

#[cfg(test)]
mod bindings {
    // Restore the names the moved resolver used to provide via `use super::*`.
    pub(super) use crate::storage::IndexStore;
    pub(super) use crate::storage::graph::StoredPendingRef;
    pub(super) use zg_code::domain::resolution::ResolutionSnapshot;
    pub(super) use zg_store::resolver::RuleCaches;
    pub(super) use zg_store::resolver::bindings::*;
    mod tests;
}
