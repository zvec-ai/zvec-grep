//! Filesystem helpers shared by the engine and zg-lite.

mod filesystem;

use zg_code::EngineError;

pub use filesystem::atomic_write;
pub use filesystem::current_username;
pub use filesystem::directory_exists;
pub use filesystem::ensure_directory;
pub use filesystem::file_exists;
pub use filesystem::reject_symlink;
pub use filesystem::resolve_directory;
pub use filesystem::sync_directory;

/// A consistency failure in stored rows; both backends share the wording.
#[must_use]
pub fn corrupt(message: impl std::fmt::Display) -> EngineError {
    EngineError::storage_failure(message.to_string())
}
