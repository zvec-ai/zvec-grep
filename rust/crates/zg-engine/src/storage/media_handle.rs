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

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    EngineError, EngineResult,
    domain::{FileRecord, WorkspaceLayout},
    utils::{ensure_directory, reject_symlink, sha256_hex},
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

/// Load or exclusively initialize the workspace-local 32-byte media signing key (S05).
///
/// Called ONLY during index publication when media blobs/occurrences are written.
/// Uses exclusive creation (`create_new` temp file with `0o600` + `sync_all` + `hard_link`)
/// so concurrent writers NEVER overwrite an existing key and ALWAYS converge on the exact
/// same 32-byte secret without exposing a partial/empty key file.
pub(crate) fn load_or_create_media_key(layout: &WorkspaceLayout) -> EngineResult<[u8; KEY_LEN]> {
    if let Some(existing) = load_media_key(layout)? {
        return Ok(existing);
    }
    ensure_directory(layout.storage_dir())?;
    let mut key = [0u8; KEY_LEN];
    getrandom::fill(&mut key)
        .map_err(|err| EngineError::internal(format!("generate media signing key: {err}")))?;
    let path = layout.media_key_path();
    let tmp_name = format!(".media.key.tmp.{}", uuid::Uuid::new_v4());
    let tmp_path = layout.storage_dir().join(tmp_name);

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }
    let write_res = (|| -> std::io::Result<()> {
        let mut f = open_opts.open(&tmp_path)?;
        f.write_all(&key)?;
        f.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(EngineError::from_io(
            format!("prepare media signing key {}", path.display()),
            &err,
        ));
    }

    // Atomically link into place ONLY if `path` does not yet exist!
    match fs::hard_link(&tmp_path, path) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            Ok(key)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp_path);
            load_media_key(layout)?.ok_or_else(|| {
                EngineError::storage_failure(format!(
                    "media signing key {} vanished during concurrent initialization",
                    path.display()
                ))
            })
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            Err(EngineError::from_io(
                format!("publish media signing key {}", path.display()),
                &err,
            ))
        }
    }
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

    #[test]
    fn s05_concurrent_media_key_init_returns_identical_key() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().expect("ws");
        let layout = Arc::new(WorkspaceLayout::new(dir.path()).expect("layout"));
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let l = Arc::clone(&layout);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                load_or_create_media_key(&l).expect("init key")
            }));
        }
        let keys: Vec<[u8; KEY_LEN]> = handles
            .into_iter()
            .map(|h| h.join().expect("thread"))
            .collect();
        for k in &keys[1..] {
            assert_eq!(
                k, &keys[0],
                "S05: concurrent media key initializers MUST converge on the exact same secret"
            );
        }
    }
}
