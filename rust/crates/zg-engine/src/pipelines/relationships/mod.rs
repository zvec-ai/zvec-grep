//! Query call relationships through canonical entities and the persisted graph.

pub(crate) use zg_store::query::relationships::pipeline;
pub(crate) mod service;

#[cfg(test)]
mod tests;
