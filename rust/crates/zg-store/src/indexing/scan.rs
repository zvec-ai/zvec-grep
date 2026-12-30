//! Default index-scan exclusions shared by the engine pipeline and zg-lite.
//!
//! The exclusion patterns and discovered ignore-file names are one source of
//! truth for every index writer; callers that watch the filesystem keep their
//! own control-path bookkeeping.

use std::path::Path;

use ripgrep::ignore::gitignore::{Gitignore, GitignoreBuilder};

use zg_code::{EngineError, EngineResult};

/// Ignore-file names discovered while walking a workspace.
pub const IGNORE_NAMES: [&str; 3] = [".gitignore", ".ignore", ".rgignore"];

/// Directories excluded from every index scan unless explicitly whitelisted.
pub const DEFAULT_IGNORED_DIRECTORY_NAMES: [&str; 36] = [
    "node_modules",
    "vendor",
    "thirdparty",
    "third_party",
    "external",
    "deps",
    "dist",
    "build",
    "out",
    "target",
    "coverage",
    "generated",
    "__pycache__",
    "venv",
    ".venv",
    "env",
    ".tox",
    ".eggs",
    "Pods",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".vite",
    ".parcel-cache",
    ".cache",
    ".gradle",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "tmp",
    "temp",
    "logs",
    "locale",
    "locales",
    "translations",
];

/// File patterns excluded from every index scan unless explicitly whitelisted.
pub const DEFAULT_IGNORED_FILE_PATTERNS: [&str; 19] = [
    "*.lock",
    "*.lockb",
    "*-lock.json",
    "*-lock.yaml",
    "npm-shrinkwrap.json",
    "go.sum",
    "*.resolved",
    "*.po",
    "*.pot",
    "*.map",
    "*.min.*",
    "*.bundle.*",
    "*.generated.*",
    "*.gen.*",
    "*.designer.*",
    "*.pb.*",
    "*_pb2.*",
    "*.g.*",
    "*.gif",
];

/// Image patterns excluded unless image indexing is enabled.
pub const IMAGE_PATTERNS: [&str; 4] = ["*.jpeg", "*.jpg", "*.png", "*.webp"];

/// Build the built-in exclusion rules applied by index scans.
///
/// # Errors
/// Returns an invalid-argument error for invalid built-in patterns.
pub fn default_ignores(root: &Path, images: bool) -> EngineResult<Gitignore> {
    let mut builder = GitignoreBuilder::new(root);
    for name in DEFAULT_IGNORED_DIRECTORY_NAMES {
        builder
            .add_line(None, &format!("{name}/"))
            .map_err(|error| invalid_default(&error))?;
    }
    let image_exclusions = if images { &[][..] } else { &IMAGE_PATTERNS[..] };
    for pattern in DEFAULT_IGNORED_FILE_PATTERNS.iter().chain(image_exclusions) {
        builder
            .add_line(None, pattern)
            .map_err(|error| invalid_default(&error))?;
    }
    builder.build().map_err(|error| invalid_default(&error))
}

fn invalid_default(error: &ripgrep::ignore::Error) -> EngineError {
    EngineError::invalid_argument(format!("invalid default ignore pattern: {error}"))
}
