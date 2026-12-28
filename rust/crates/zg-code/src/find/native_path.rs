// Keep ordinary JSON paths as strings. Serde's platform-tagged OsString encoding
// preserves non-Unicode paths across daemon replies until the text renderer runs.
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Serializes a path as a JSON string, or natively when it is not UTF-8.
///
/// # Errors
/// Returns the serializer error.
pub fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    match path.to_str() {
        Some(text) => text.serialize(serializer),
        None => path.as_os_str().serialize(serializer),
    }
}

/// Deserializes a path from a JSON string or platform-tagged native value.
///
/// # Errors
/// Returns the deserializer error.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum EncodedPath {
        Text(String),
        Native(OsString),
    }
    Ok(match EncodedPath::deserialize(deserializer)? {
        EncodedPath::Text(text) => text.into(),
        EncodedPath::Native(native) => native.into(),
    })
}
