// Keep ordinary JSON paths as strings. Serde's platform-tagged OsString encoding
// preserves non-Unicode paths across daemon replies until the text renderer runs.
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

pub(super) fn serialize<S: Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    match path.to_str() {
        Some(text) => text.serialize(serializer),
        None => path.as_os_str().serialize(serializer),
    }
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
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
