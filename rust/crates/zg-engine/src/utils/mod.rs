//! Shared utilities.
//!
//! Text, encoding, hash and base64-byte helpers live in [`zg_code::utils`];
//! this module re-exports them and adds the filesystem and image helpers owned
//! by the full engine.

pub use zg_code::utils::base64_bytes;
mod filesystem;
pub(crate) mod image;

// Encoding.
pub(crate) use zg_code::utils::DecodeFailure;
pub(crate) use zg_code::utils::decode_index_text;
pub(crate) use zg_code::utils::decode_text;

// Filesystem.
pub(crate) use filesystem::atomic_write;
pub(crate) use filesystem::directory_exists;
pub(crate) use filesystem::ensure_directory;
pub(crate) use filesystem::file_exists;
pub(crate) use filesystem::reject_symlink;
pub(crate) use filesystem::resolve_directory;
pub(crate) use filesystem::sync_directory;

// Hashes.
pub(crate) use zg_code::utils::sha256_hex;
pub(crate) use zg_code::utils::sha256_hex_parts;

// Text.
pub(crate) use zg_code::utils::byte_offset_at_utf16_ceil;
pub(crate) use zg_code::utils::collapse_whitespace;
pub(crate) use zg_code::utils::line_byte_offsets;
pub(crate) use zg_code::utils::map_text_range;
pub(crate) use zg_code::utils::replace_nul_with_space;
pub(crate) use zg_code::utils::slice_text;
pub(crate) use zg_code::utils::take_utf16;
pub(crate) use zg_code::utils::text_range_from_offsets;
pub(crate) use zg_code::utils::utf16_len;

pub(crate) fn current_username() -> Option<String> {
    let names = if cfg!(windows) {
        ["USERNAME", "USER"]
    } else {
        ["USER", "USERNAME"]
    };
    names.into_iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    })
}
