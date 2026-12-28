//! Index write-path helpers shared by the engine pipeline and zg-lite.
//!
//! Entity binding, walk-time graph assembly, FTS body alignment, and the
//! storage write seam live here. Orchestration (scanning, embedding,
//! concurrency, progress) stays with the callers.

pub mod bind;
pub mod document;
pub mod fts;
pub mod graph_assembly;
pub mod scan;
pub mod storage;
