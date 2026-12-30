//! Lossless identity keys and optional Unicode query projections are separate.

use std::path::Path;

use zg_code::{EngineError, EngineResult, domain::SourcePath};

/// # Errors
/// Returns storage access or encoding failures.
pub fn encode_path(path: &SourcePath) -> EngineResult<String> {
    serde_json::to_string(path).map_err(|error| {
        EngineError::storage_failure(format!("cannot encode identity path: {error}"))
    })
}

/// # Errors
/// Returns storage access or encoding failures.
pub fn decode_path(value: &str) -> EngineResult<SourcePath> {
    serde_json::from_str(value).map_err(|error| {
        EngineError::storage_failure(format!("cannot decode identity path: {error}"))
    })
}

/// Hex preserves the portable identity representation and needs no SQL escaping.
/// # Errors
/// Returns storage access or encoding failures.
pub fn path_key(path: &SourcePath) -> EngineResult<String> {
    Ok(hex::encode(encode_path(path)?.as_bytes()))
}

/// This projection accelerates path matching; it never establishes identity.
#[must_use]
pub fn query_path(path: &Path) -> Option<String> {
    let value = path.to_str()?;
    #[cfg(windows)]
    return Some(value.replace('\\', "/"));
    #[cfg(not(windows))]
    Some(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_keys_and_query_projections_use_portable_components() {
        let path = SourcePath::new(Path::new("images").join("中文 房间").join("living.jpg"))
            .expect("source path");
        let encoded = r#"{"components":["images","中文 房间","living.jpg"]}"#;
        assert_eq!(
            path_key(&path).expect("identity"),
            hex::encode(encoded.as_bytes())
        );
        assert_eq!(
            query_path(&path),
            Some("images/中文 房间/living.jpg".into())
        );
    }
}
