//! Shared pattern search over local files and immutable Git trees.

mod cli;
pub mod modified;
pub mod revision;
mod search;
pub mod selection;

pub use cli::run_pattern_cli;
pub use ripgrep::{
    BoundaryMode, CaseMode, SearchConfig, SearchOptions, WalkConfig, takes_separate_value,
};
pub use search::{PatternQuery, SearchHit, collect_files, pattern_search, search_source};
