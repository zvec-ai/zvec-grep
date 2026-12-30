//! Compact JSON representation for encoded binary content.

use std::fmt;

use base64::{Engine as _, display::Base64Display, engine::general_purpose::STANDARD};
use serde::{
    Deserializer, Serializer,
    de::{Error, Visitor},
};

/// Serializes bytes as a standard-alphabet base64 JSON string.
///
/// # Errors
/// Returns the serializer error.
pub fn serialize<S: Serializer>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&Base64Display::new(data, &STANDARD))
}

/// Deserializes bytes from a base64 JSON string of any length.
///
/// # Errors
/// Returns the deserializer error for invalid base64 input.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    deserialize_bounded(deserializer, u64::MAX)
}

/// Deserializes bytes from a base64 JSON string within `max_bytes`.
///
/// # Errors
/// Returns the deserializer error for invalid input or an oversized value.
pub fn deserialize_bounded<'de, D: Deserializer<'de>>(
    deserializer: D,
    max_bytes: u64,
) -> Result<Vec<u8>, D::Error> {
    struct BytesVisitor(u64);

    impl Visitor<'_> for BytesVisitor {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a base64-encoded byte string")
        }

        fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
            if (value.len() as u64) > self.0.div_ceil(3).saturating_mul(4) {
                return Err(E::custom("base64 content exceeds the image size limit"));
            }
            let bytes = STANDARD.decode(value).map_err(E::custom)?;
            if bytes.len() as u64 > self.0 {
                return Err(E::custom("base64 content exceeds the image size limit"));
            }
            Ok(bytes)
        }
    }

    deserializer.deserialize_str(BytesVisitor(max_bytes))
}
