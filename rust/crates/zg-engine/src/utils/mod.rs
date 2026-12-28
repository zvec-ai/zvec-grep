//! Shared utilities.
//!
//! Text, encoding, hash and base64-byte helpers live in [`zg_code::utils`];
//! filesystem helpers live in [`zg_store::utils`]. This module re-exports
//! both and adds the image helpers owned by the full engine.

pub use zg_code::utils::base64_bytes;
pub(crate) mod image;

// Encoding.
pub(crate) use zg_code::utils::DecodeFailure;
pub(crate) use zg_code::utils::decode_index_text;
pub(crate) use zg_code::utils::decode_text;

// Filesystem.
pub(crate) use zg_store::utils::atomic_write;
pub(crate) use zg_store::utils::current_username;
pub(crate) use zg_store::utils::directory_exists;
pub(crate) use zg_store::utils::ensure_directory;
pub(crate) use zg_store::utils::file_exists;
pub(crate) use zg_store::utils::reject_symlink;
pub(crate) use zg_store::utils::resolve_directory;
pub(crate) use zg_store::utils::sync_directory;

// Hashes.
pub(crate) use zg_code::utils::sha256_hex;
#[cfg(test)]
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
