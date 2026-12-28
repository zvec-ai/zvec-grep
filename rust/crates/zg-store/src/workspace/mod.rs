//! Workspace metadata, persisted state, and process coordination shared with
//! zg-lite. Storage discovery, registration, and the discovery walk stay with
//! the full engine.

pub mod credentials;
pub mod domain;
pub mod index;
pub mod lock;
pub mod manifest;

// Compatibility version of persisted index metadata and storage. Every manifest
// declares it, including uninitialized and disabled workspaces without an index.
// Incompatible formats require an explicit rebuild instead of an implicit upgrade.
// Version 3 adds PDF provenance, including raw rectangles and page dimensions,
// to canonical entity source ranges.
pub const CURRENT_INDEX_VERSION: u32 = 3;
