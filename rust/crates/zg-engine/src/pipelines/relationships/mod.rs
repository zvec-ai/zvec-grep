//! Query call relationships through canonical entities and the persisted graph.

mod pipeline;
pub(crate) mod service;
mod unindexed;

#[cfg(test)]
mod tests;
