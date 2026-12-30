//! Shared source-code domain types, extraction, and symbol lookup.
//!
//! This crate is the code-analysis core shared by the full engine
//! (`zg-engine`) and the standalone binary (`zg-lite`). It has no model
//! runtime, storage, or async runtime dependencies.

mod error;

pub mod domain;
pub mod extraction;
pub mod find;
pub mod utils;

pub use error::{EngineError, EngineResult, ErrorReport, ErrorSite};
