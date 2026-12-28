//! Options and results for the public [`crate::ZvecGrep`] operations.

pub mod context;
pub mod definitions;
pub mod files;
pub mod index;
pub mod info;
pub(crate) use zg_code::find::native_path;
pub mod paths;
pub mod pattern;
pub mod relationships;
pub mod symbols;
