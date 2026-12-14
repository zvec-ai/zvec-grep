//! Workspace-signed unforgeable `MediaHandle` tokens (v2.2 §6.3, T15, T26).
//!
//! Each handle binds:
//! - Canonical workspace root hash (forbids cross-workspace replay),
//! - `storage_generation` (invalidated on full rebuild),
//! - `file_id` + `file_revision_hash` (content hash + derivation fingerprint; invalidated on edit/re-index),
//! - `occurrence_id` + `blob_sha256`.
//!
//! Tokens are authenticated with HMAC-SHA256 using a workspace-local 32-byte random secret
//! stored at `.zvec-grep/media.key` (mode `0600` on Unix). Clients can NEVER assemble arbitrary
//! blob hashes or filesystem paths to read blobs.

use std::{fs, path::Path};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    EngineError, EngineResult,
    domain::{FileRecord, WorkspaceLayout},
    utils::{atomic_write, ensure_directory, reject_symlink, sha256_hex},
};

const HANDLE_PREFIX: &str = "zgmv1";
const HANDLE_DOMAIN_SEP: &[u8] = b"zg-media-handle-v1\0";
const KEY_LEN: usize = 32;

/// Verified payload carried inside a signed `MediaHandle`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MediaHandlePayload {
    pub workspace_hash: String,
    pub storage_generation: String,
    pub file_id: u32,
    pub file_revision: String,
    pub occurrence_id: String,
    pub blob_sha256: String,
}

/// Compute a stable workspace root hash from a canonicalized root path.
#[must_use]
pub(crate) fn workspace_root_hash(canonical_root: &Path) -> String {
    let digest = sha256_hex(canonical_root.as_os_str().as_encoded_bytes());
    digest[..16].to_owned()
}

/// Compute a file revision tag combining file content hash and derivation fingerprint.
#[must_use]
pub(crate) fn file_revision_tag(file: &FileRecord) -> String {
    let content = file.snapshot().content_hash.as_deref().unwrap_or("");
    let deriv = file.derivation_fingerprint().unwrap_or("");
    let combined = format!("{content}|{deriv}");
    sha256_hex(combined.as_bytes())[..24].to_owned()
}

/// Load the workspace media signing key if present (strictly read-only).
pub(crate) fn load_media_key(layout: &WorkspaceLayout) -> EngineResult<Option<[u8; KEY_LEN]>> {
    let path = layout.media_key_path();
    reject_symlink(path)?;
    match fs::read(path) {
        Ok(bytes) => {
            if bytes.len() != KEY_LEN {
                return Err(EngineError::storage_failure(format!(
                    "corrupted media signing key at {}",
                    path.display()
                )));
            }
            let mut key = [0u8; KEY_LEN];
            key.copy_from_slice(&bytes);
            Ok(Some(key))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(EngineError::from_io(
            format!("read media signing key {}", path.display()),
            &err,
        )),
    }
}

/// Load or initialize the workspace-local 32-byte media signing key (called during indexing
/// or when signing search handles inside an initialized workspace).
pub(crate) fn load_or_create_media_key(layout: &WorkspaceLayout) -> EngineResult<[u8; KEY_LEN]> {
    if let Some(existing) = load_media_key(layout)? {
        return Ok(existing);
    }
    ensure_directory(layout.storage_dir())?;
    let mut key = [0u8; KEY_LEN];
    getrandom::fill(&mut key)
        .map_err(|err| EngineError::internal(format!("generate media signing key: {err}")))?;
    let path = layout.media_key_path();
    atomic_write(path, &key)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

/// Sign `payload` into an unforgeable `zgmv1.<payload_b64>.<mac_b64>` handle string.
pub(crate) fn sign_media_handle(
    key: &[u8; KEY_LEN],
    payload: &MediaHandlePayload,
) -> EngineResult<String> {
    let json = serde_json::to_vec(payload)
        .map_err(|err| EngineError::internal(format!("serialize media handle: {err}")))?;
    let mac = hmac_sha256(key, &json);
    Ok(format!(
        "{HANDLE_PREFIX}.{}.{}",
        URL_SAFE_NO_PAD.encode(&json),
        URL_SAFE_NO_PAD.encode(mac)
    ))
}

/// Verify token syntax, HMAC signature, and workspace binding; returns `None` on ANY tampering
/// or cross-workspace mismatch.
#[must_use]
pub(crate) fn verify_media_handle(
    key: &[u8; KEY_LEN],
    expected_workspace_hash: &str,
    token: &str,
) -> Option<MediaHandlePayload> {
    let mut parts = token.split('.');
    let prefix = parts.next()?;
    let payload_b64 = parts.next()?;
    let mac_b64 = parts.next()?;
    if prefix != HANDLE_PREFIX || parts.next().is_some() {
        return None;
    }
    let json = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let provided_mac = URL_SAFE_NO_PAD.decode(mac_b64).ok()?;
    if provided_mac.len() != 32 {
        return None;
    }
    let expected_mac = hmac_sha256(key, &json);
    if !constant_time_eq(&expected_mac, &provided_mac) {
        return None;
    }
    let payload: MediaHandlePayload = serde_json::from_slice(&json).ok()?;
    if payload.workspace_hash != expected_workspace_hash {
        return None;
    }
    if !super::blobs::is_valid_sha256_hex(&payload.blob_sha256) {
        return None;
    }
    Some(payload)
}

/// Standard RFC 2104 HMAC-SHA256 over `HANDLE_DOMAIN_SEP || data`.
fn hmac_sha256(key: &[u8; KEY_LEN], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for (i, &b) in key.iter().enumerate() {
        ipad[i] ^= b;
        opad[i] ^= b;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(HANDLE_DOMAIN_SEP);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let out = outer.finalize();
    let mut result = [0u8; 32];
    result.copy_from_slice(&out);
    result
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_handle_verifies_valid_token_and_rejects_forgery_or_cross_workspace() {
        let dir_a = tempfile::tempdir().expect("ws a");
        let dir_b = tempfile::tempdir().expect("ws b");
        let layout_a = WorkspaceLayout::new(dir_a.path()).expect("layout a");
        let layout_b = WorkspaceLayout::new(dir_b.path()).expect("layout b");
        let key_a = load_or_create_media_key(&layout_a).expect("key a");
        let key_b = load_or_create_media_key(&layout_b).expect("key b");
        let ws_hash_a = workspace_root_hash(dir_a.path());
        let ws_hash_b = workspace_root_hash(dir_b.path());

        let payload = MediaHandlePayload {
            workspace_hash: ws_hash_a.clone(),
            storage_generation: "gen-1".to_owned(),
            file_id: 42,
            file_revision: "rev-abc".to_owned(),
            occurrence_id: "doc_occ:0".to_owned(),
            blob_sha256: sha256_hex(b"hello"),
        };
        let token = sign_media_handle(&key_a, &payload).expect("sign");

        // Valid verification in workspace A.
        assert_eq!(
            verify_media_handle(&key_a, &ws_hash_a, &token),
            Some(payload)
        );
        // Cross-workspace rejected even if same key or different key.
        assert_eq!(verify_media_handle(&key_b, &ws_hash_b, &token), None);
        assert_eq!(verify_media_handle(&key_a, &ws_hash_b, &token), None);
        // Tampered token rejected.
        let mut tampered = token.clone();
        tampered.push('x');
        assert_eq!(verify_media_handle(&key_a, &ws_hash_a, &tampered), None);
        // Raw hash rejected.
        assert_eq!(
            verify_media_handle(&key_a, &ws_hash_a, &sha256_hex(b"hello")),
            None
        );
    }
}
