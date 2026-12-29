//! Facade: collection persistence lives in the `zg-store` crate, shared with
//! zg-lite. Graph edges live in `zg-graph` (see `storage::graph`), while the
//! coordinated read sessions and consent preflight stay in this crate.

pub(crate) mod graph;
pub(crate) mod read_session;
mod store;

pub(crate) use store::{IndexStore, IndexedSourceFile, InspectPublished, ReadView};
pub(crate) use zg_store::store::files_watermark_digest;

#[cfg(test)]
pub(crate) use store::IndexedSourceEntity;

// Collection modules re-exported from `zg-store` so paths such as
// `crate::storage::types` keep resolving for in-crate callers.
#[cfg(test)]
pub(crate) use zg_store::path;
pub(crate) use zg_store::types;
#[cfg(test)]
pub(crate) use zg_store::zvec;
pub(crate) use zg_store::zvec::validate_fts;
