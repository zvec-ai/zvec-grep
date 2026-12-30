//! Text, encoding, hash and byte utilities shared across crates.

mod encoding;
mod hash;
mod text;

// Base64 bytes.
pub mod base64_bytes;

// Encoding.
pub use encoding::DecodeFailure;
pub use encoding::decode_index_text;
pub use encoding::decode_text;

// Hashes.
pub use hash::sha256_hex;
pub use hash::sha256_hex_parts;
pub use hash::sha256_parts;

// Text.
pub use text::byte_offset_at_utf16_ceil;
pub use text::byte_offset_at_utf16_floor;
pub use text::collapse_whitespace;
pub use text::line_byte_offsets;
pub use text::map_text_range;
pub use text::replace_nul_with_space;
pub use text::slice_text;
pub use text::take_utf16;
pub use text::text_range_from_offsets;
pub use text::utf16_len;
