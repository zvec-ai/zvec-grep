//! Read-only on-demand media retrieval (`ZvecGrep::read_media`, CLI `--media`,
//! and MCP `zvec_grep_read_media` per v2.2 §6.3, §7.2(3), T15, T16, T26).
//!
//! Strictly read-only, idempotent, and side-effect free:
//! - NEVER triggers index refresh,
//! - NEVER loads embedding models,
//! - NEVER initiates remote network calls,
//! - NEVER mutates workspace state.

use std::{fs, path::PathBuf};

use serde::{Deserialize, Serialize};
use zg_ooxml::media::render_preview_image;

use crate::{
    EngineError, EngineResult,
    domain::{FileId, LocalPageLocation, MediaKind, MediaLocation, Workspace},
    pipelines::{
        indexed_search::writer::WriterContexts,
        read_access::{ReadSource, acquire_read_source},
    },
    storage::{
        IndexStore,
        blobs::{BlobReadError, BlobStore, pin_blob},
        media_handle::{
            MediaHandlePayload, file_revision_tag, load_media_key, sign_media_handle,
            verify_media_handle, workspace_root_hash,
        },
        read_session::{ReadSessionCache, ReadSessionLease},
    },
    utils::resolve_directory,
    workspace::{find_nearest_workspace, lock::LockWait, manifest::read_workspace_manifest},
};

/// Default byte budget for controlled `preview` renditions (512 KiB).
pub const DEFAULT_PREVIEW_MAX_BYTES: usize = 512 * 1024;
/// Default maximum pixel edge length for `preview` renditions.
pub const DEFAULT_PREVIEW_MAX_DIMENSION: u32 = 1_280;
/// Default hard transport byte limit for `persisted` renditions (4 MiB).
pub const DEFAULT_PERSISTED_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Requested image rendition for [`ReadMediaOptions`].
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaRendition {
    /// Budget-controlled readable preview (default; rescales when blob exceeds budget).
    #[default]
    Preview,
    /// Original persisted normalized blob as stored in `.zvec-grep/index/media.sqlite`.
    Persisted,
}

/// Structured machine-readable failure codes for `read_media` (v2.2 §7.2(3)).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaReadErrorCode {
    Unauthorized,
    Expired,
    Missing,
    Corrupted,
    TooLarge,
}

impl MediaReadErrorCode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::Expired => "expired",
            Self::Missing => "missing",
            Self::Corrupted => "corrupted",
            Self::TooLarge => "too_large",
        }
    }
}

/// Request options for [`crate::ZvecGrep::read_media`].
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReadMediaOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    pub handle: String,
    #[serde(default)]
    pub rendition: MediaRendition,
    /// Optional byte budget override (applied to preview resizing or persisted hard limit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
    /// Optional pixel edge limit override for `preview` renditions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dimension: Option<u32>,
}

/// Successful read-only media payload + provenance returned by [`crate::ZvecGrep::read_media`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReadMediaResult {
    pub relative_path: PathBuf,
    pub occurrence_id: String,
    pub kind: MediaKind,
    pub blob_sha256: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub byte_size: usize,
    pub rendition: MediaRendition,
    pub resized: bool,
    #[serde(with = "crate::utils::base64_bytes")]
    pub bytes: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula_linear: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula_label: Option<String>,
    /// Owning section breadcrumb (`scope > heading`) hydrated from the same read snapshot (D16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_path: Option<String>,
    /// Nearby prose context hydrated from the owning entity via `context_span_refs` (D16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nearby_context: Option<String>,
    pub location: MediaLocation,
}

fn media_error(code: MediaReadErrorCode, message: impl Into<String>) -> EngineError {
    let msg = format!("[media:{}] {}", code.as_str(), message.into());
    match code {
        MediaReadErrorCode::Unauthorized => EngineError::permission_denied(msg),
        MediaReadErrorCode::Expired | MediaReadErrorCode::Missing => EngineError::not_found(msg),
        MediaReadErrorCode::Corrupted => EngineError::storage_failure(msg),
        MediaReadErrorCode::TooLarge => EngineError::invalid_argument(msg),
    }
}

/// Production strictly read-only media resolution & retrieval using full workspace read
/// admission (`acquire_read_source`) AND active-read blob pinning (S04 / T15 / T27).
///
/// Holds BOTH the workspace read lock / writer lease AND the `ReadSessionLease` + `BlobPinGuard`
/// across file/entity lookup AND `blob_store.read_blob`, preventing interleaved GC races.
pub(crate) async fn read_media_async(
    options: ReadMediaOptions,
    read_sessions: Option<ReadSessionCache>,
    writers: Option<&WriterContexts>,
) -> EngineResult<ReadMediaResult> {
    if options.handle.trim().is_empty() {
        return Err(media_error(
            MediaReadErrorCode::Unauthorized,
            "media handle must not be empty",
        ));
    }
    let requested_root = resolve_directory(options.root.as_deref())?;
    let Some((source_root, layout)) = find_nearest_workspace(&requested_root)? else {
        return Err(media_error(
            MediaReadErrorCode::Unauthorized,
            "no indexed workspace found for media handle",
        ));
    };
    let canonical_root = fs::canonicalize(&source_root).unwrap_or_else(|_| source_root.clone());
    let ws_hash = workspace_root_hash(&canonical_root);
    let Some(key) = load_media_key(&layout)? else {
        return Err(media_error(
            MediaReadErrorCode::Unauthorized,
            "workspace has no media signing key",
        ));
    };
    let Some(payload) = verify_media_handle(&key, &ws_hash, options.handle.trim()) else {
        return Err(media_error(
            MediaReadErrorCode::Unauthorized,
            "media handle signature or workspace binding is invalid",
        ));
    };

    let wait = LockWait::new(None, None)?;
    let source = acquire_read_source(&source_root, &layout, &wait, "read_media", writers, |_| {
        Ok(Some(()))
    })
    .await?;

    tokio::task::spawn_blocking(move || match source {
        ReadSource::Writer { lease, .. } => read_media_from_storage(
            &lease.session.workspace,
            &lease.session.storage,
            &options,
            &payload,
        ),
        ReadSource::Read(_lock) => {
            let Some(workspace) = read_workspace_manifest(&source_root, &layout)? else {
                return Err(media_error(
                    MediaReadErrorCode::Expired,
                    "workspace manifest is unavailable",
                ));
            };
            if !workspace.index_enabled() {
                return Err(media_error(
                    MediaReadErrorCode::Expired,
                    "workspace index is disabled",
                ));
            }
            let lease = ReadSessionLease::for_workspace(&workspace, read_sessions.as_ref())?;
            let result = read_media_from_storage(&workspace, lease.storage(), &options, &payload);
            let close_res = lease.close();
            let result = result?;
            close_res?;
            Ok(result)
        }
    })
    .await
    .map_err(|err| EngineError::internal(format!("read_media worker failed: {err}")))?
}

/// Synchronous read-only media resolution & retrieval (for tests & direct sync helpers),
/// acquiring workspace read lock + holding `ReadSessionLease` and `BlobPinGuard` across blob read (S04).
#[cfg(test)]
pub(crate) fn read_media_sync(
    options: &ReadMediaOptions,
    read_sessions: Option<&ReadSessionCache>,
) -> EngineResult<ReadMediaResult> {
    if options.handle.trim().is_empty() {
        return Err(media_error(
            MediaReadErrorCode::Unauthorized,
            "media handle must not be empty",
        ));
    }
    let requested_root = resolve_directory(options.root.as_deref())?;
    let Some((source_root, layout)) = find_nearest_workspace(&requested_root)? else {
        return Err(media_error(
            MediaReadErrorCode::Unauthorized,
            "no indexed workspace found for media handle",
        ));
    };
    let canonical_root = fs::canonicalize(&source_root).unwrap_or_else(|_| source_root.clone());
    let ws_hash = workspace_root_hash(&canonical_root);
    let Some(key) = load_media_key(&layout)? else {
        return Err(media_error(
            MediaReadErrorCode::Unauthorized,
            "workspace has no media signing key",
        ));
    };
    let Some(payload) = verify_media_handle(&key, &ws_hash, options.handle.trim()) else {
        return Err(media_error(
            MediaReadErrorCode::Unauthorized,
            "media handle signature or workspace binding is invalid",
        ));
    };
    let _lock =
        crate::workspace::lock::try_acquire_workspace_read(&source_root, &layout, "read_media")?
            .ok_or_else(|| EngineError::resource_busy("workspace is locked by another writer"))?;
    let Some(workspace) = read_workspace_manifest(&source_root, &layout)? else {
        return Err(media_error(
            MediaReadErrorCode::Expired,
            "workspace manifest is unavailable",
        ));
    };
    if !workspace.index_enabled() {
        return Err(media_error(
            MediaReadErrorCode::Expired,
            "workspace index is disabled",
        ));
    }
    let lease = ReadSessionLease::for_workspace(&workspace, read_sessions)?;
    let result = read_media_from_storage(&workspace, lease.storage(), options, &payload);
    let close_res = lease.close();
    let result = result?;
    close_res?;
    Ok(result)
}

#[allow(clippy::too_many_lines)]
fn read_media_from_storage(
    workspace: &Workspace,
    storage: &IndexStore,
    options: &ReadMediaOptions,
    payload: &MediaHandlePayload,
) -> EngineResult<ReadMediaResult> {
    let current_gen = workspace.storage_generation().unwrap_or("");
    if current_gen != payload.storage_generation {
        return Err(media_error(
            MediaReadErrorCode::Expired,
            "media handle expired because workspace index generation changed; re-run search to obtain a fresh handle",
        ));
    }

    let blob_store = BlobStore::new(workspace.layout().index_dir());
    // S04: Pin the target blob SHA-256 BEFORE opening the read snapshot and keep the pin alive
    // through `blob_store.read_blob` so concurrent deferred GC can NEVER sweep it out from under us!
    let blob_pin = pin_blob(blob_store.db_path(), &payload.blob_sha256);

    let file_id = FileId::new(payload.file_id);
    let snapshot_data = storage.read_snapshot(|view| {
        let Some(file) = view.fetch_files(&[file_id])?.remove(&file_id) else {
            return Ok(None);
        };
        let occ = file.media_occurrences().iter().find(|o| {
            o.occurrence_id == payload.occurrence_id
                && o.blob_sha256.as_deref() == Some(payload.blob_sha256.as_str())
        });
        let (section_path, nearby_context) = if let Some(occ) = occ
            && let Some(section_eid) = occ.section_entity_id.as_deref()
        {
            let eid = crate::domain::EntityId::from_string(section_eid.to_owned());
            if let Some(section_entity) = view.fetch_entities(&[eid])?.into_values().next() {
                hydrate_occurrence_context(&section_entity, occ)
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        Ok(Some((file, section_path, nearby_context)))
    })?;

    let Some((file, section_path, nearby_context)) = snapshot_data else {
        return Err(media_error(
            MediaReadErrorCode::Expired,
            "media handle expired because its source document was removed from the index",
        ));
    };
    if !file.index_status().is_indexed() {
        return Err(media_error(
            MediaReadErrorCode::Expired,
            "media handle expired because its source document is no longer indexed",
        ));
    }
    if file_revision_tag(&file) != payload.file_revision {
        return Err(media_error(
            MediaReadErrorCode::Expired,
            "media handle expired because the source document or index derivation was updated",
        ));
    }
    let Some(occ) = file.media_occurrences().iter().find(|o| {
        o.occurrence_id == payload.occurrence_id
            && o.blob_sha256.as_deref() == Some(payload.blob_sha256.as_str())
    }) else {
        return Err(media_error(
            MediaReadErrorCode::Expired,
            "media handle expired because the referenced occurrence no longer exists in this document revision",
        ));
    };

    #[cfg(test)]
    tests::fire_post_pin_barrier(blob_store.db_path());

    let persisted_bytes = match blob_store.read_blob(&payload.blob_sha256) {
        Ok(bytes) => bytes,
        Err(BlobReadError::Missing) => {
            return Err(media_error(
                MediaReadErrorCode::Missing,
                format!(
                    "media blob {} is missing from index storage",
                    payload.blob_sha256
                ),
            ));
        }
        Err(BlobReadError::Corrupted { .. }) => {
            return Err(media_error(
                MediaReadErrorCode::Corrupted,
                format!(
                    "media blob {} failed SHA-256 integrity verification",
                    payload.blob_sha256
                ),
            ));
        }
        Err(BlobReadError::InvalidHash | BlobReadError::Io(_)) => {
            return Err(media_error(
                MediaReadErrorCode::Corrupted,
                "media blob could not be read",
            ));
        }
    };
    drop(blob_pin);

    let (bytes, mime, width, height, resized) = match options.rendition {
        MediaRendition::Persisted => {
            let max_bytes = options.max_bytes.unwrap_or(DEFAULT_PERSISTED_MAX_BYTES);
            if persisted_bytes.len() > max_bytes {
                return Err(media_error(
                    MediaReadErrorCode::TooLarge,
                    format!(
                        "persisted media size ({} bytes) exceeds transport limit ({max_bytes} bytes); retry with rendition=\"preview\"",
                        persisted_bytes.len()
                    ),
                ));
            }
            (
                persisted_bytes,
                occ.mime.clone().unwrap_or_else(|| "image/png".to_owned()),
                occ.width.unwrap_or(0),
                occ.height.unwrap_or(0),
                false,
            )
        }
        MediaRendition::Preview => {
            let max_bytes = options.max_bytes.unwrap_or(DEFAULT_PREVIEW_MAX_BYTES);
            let max_dim = options
                .max_dimension
                .unwrap_or(DEFAULT_PREVIEW_MAX_DIMENSION);
            let orig_w = occ.width.unwrap_or(0);
            let orig_h = occ.height.unwrap_or(0);
            if persisted_bytes.len() <= max_bytes
                && orig_w > 0
                && orig_h > 0
                && orig_w <= max_dim
                && orig_h <= max_dim
            {
                (
                    persisted_bytes,
                    occ.mime.clone().unwrap_or_else(|| "image/png".to_owned()),
                    orig_w,
                    orig_h,
                    false,
                )
            } else {
                let (p_bytes, p_width, p_height, p_resized) =
                    render_preview_image(&persisted_bytes, max_bytes, max_dim).map_err(|err| {
                        media_error(
                            MediaReadErrorCode::Corrupted,
                            format!("failed to render media preview: {err:?}"),
                        )
                    })?;
                if p_bytes.len() > max_bytes {
                    return Err(media_error(
                        MediaReadErrorCode::TooLarge,
                        format!(
                            "rendered preview ({} bytes) still exceeds budget ({max_bytes} bytes)",
                            p_bytes.len()
                        ),
                    ));
                }
                (
                    p_bytes,
                    "image/png".to_owned(),
                    p_width,
                    p_height,
                    p_resized,
                )
            }
        }
    };

    Ok(ReadMediaResult {
        relative_path: file.relative_path().to_path_buf(),
        occurrence_id: occ.occurrence_id.clone(),
        kind: occ.kind,
        blob_sha256: payload.blob_sha256.clone(),
        mime,
        width,
        height,
        byte_size: bytes.len(),
        rendition: options.rendition,
        resized,
        bytes,
        alt_text: occ.alt_text.clone(),
        title: occ.title.clone(),
        caption: occ.caption.clone(),
        formula_linear: occ.formula_linear.clone(),
        formula_label: occ.formula_label.clone(),
        section_path,
        nearby_context,
        location: occ.location.clone(),
    })
}

/// Hydrate owning section breadcrumb and focused nearby prose from the same snapshot (D16).
fn hydrate_occurrence_context<I>(
    entity: &crate::domain::Entity<I>,
    occ: &crate::domain::MediaOccurrence,
) -> (Option<String>, Option<String>) {
    let section_path = match entity.metadata() {
        Some(crate::domain::EntityMetadata::Word(w)) => w.section_path(),
        _ => None,
    };
    let nearby_context = match entity.content() {
        crate::domain::Content::Text(text) | crate::domain::Content::Code(text) => {
            let mut excerpts = Vec::new();
            for span in &occ.context_span_refs {
                if span.start < span.end
                    && span.end <= text.len()
                    && text.is_char_boundary(span.start)
                    && text.is_char_boundary(span.end)
                {
                    let slice = text[span.clone()].trim();
                    if !slice.is_empty() {
                        excerpts.push(slice.to_owned());
                    }
                }
            }
            if excerpts.is_empty() {
                None
            } else {
                let joined = excerpts.join("\n...\n");
                let capped = crate::utils::take_utf16(&joined, 600).trim().to_owned();
                (!capped.is_empty()).then_some(capped)
            }
        }
        _ => None,
    };
    (section_path, nearby_context)
}

/// Hoisted, strictly read-only workspace media handle signer (S05).
///
/// Constructed ONCE per search response via [`Self::from_workspace_read_only`].
/// NEVER creates `.zvec-grep/media.key` or writes to the workspace during queries!
pub(crate) struct MediaHandleSigner {
    key: [u8; 32],
    workspace_root: PathBuf,
    workspace_hash: String,
    storage_generation: String,
}

impl MediaHandleSigner {
    /// Load an already-published signing key strictly read-only; returns `None` if the
    /// workspace has no signing key yet (NEVER initializes or mutates workspace state!).
    #[must_use]
    pub(crate) fn from_workspace_read_only(workspace: Option<&Workspace>) -> Option<Self> {
        let ws = workspace?;
        let generation = ws.storage_generation()?.to_owned();
        let key = load_media_key(ws.layout()).ok().flatten()?;
        let canonical =
            fs::canonicalize(ws.source_root()).unwrap_or_else(|_| ws.source_root().to_path_buf());
        Some(Self {
            key,
            workspace_hash: workspace_root_hash(&canonical),
            workspace_root: canonical,
            storage_generation: generation,
        })
    }

    #[must_use]
    pub(crate) fn workspace_root(&self) -> &std::path::Path {
        &self.workspace_root
    }

    fn sign(
        &self,
        file_id: u32,
        file_revision: &str,
        occ_id: &str,
        sha: Option<&str>,
    ) -> Option<String> {
        let sha = sha?;
        let payload = MediaHandlePayload {
            workspace_hash: self.workspace_hash.clone(),
            storage_generation: self.storage_generation.clone(),
            file_id,
            file_revision: file_revision.to_owned(),
            occurrence_id: occ_id.to_owned(),
            blob_sha256: sha.to_owned(),
        };
        sign_media_handle(&self.key, &payload).ok()
    }
}

/// Build [`crate::api::context::result::ContextMediaItem`]s for an entity using a pre-loaded
/// read-only [`MediaHandleSigner`] (S05).
///
/// Short-circuits immediately with ZERO filesystem I/O for entities without media.
/// When `focus_spans` (entity-local byte ranges of matched/excerpted text) are provided,
/// attached media are ordered by proximity to the matched evidence (D16).
#[allow(clippy::too_many_lines)]
pub(crate) fn context_media_for_entity<I>(
    signer: Option<&MediaHandleSigner>,
    file: &crate::domain::FileRecord,
    entity: &crate::domain::Entity<I>,
    focus_spans: &[std::ops::Range<usize>],
) -> Vec<crate::api::context::result::ContextMediaItem> {
    use crate::api::context::result::ContextMediaItem;
    use crate::domain::{Content, EntityMetadata, MediaRenderStatus, Range};

    let has_attached = matches!(
        entity.metadata(),
        Some(EntityMetadata::Word(w)) if !w.attached_media.is_empty()
    );
    let is_media_ref = matches!(entity.content(), Content::MediaRef(_));
    if !has_attached && !is_media_ref {
        return Vec::new();
    }

    let file_rev = signer.map(|_| file_revision_tag(file));
    let file_id = file.id().get();
    let sign = |occ_id: &str, sha: Option<&str>| -> Option<String> {
        let s = signer?;
        let rev = file_rev.as_deref()?;
        s.sign(file_id, rev, occ_id, sha)
    };

    let mut items = Vec::new();
    if let Some(EntityMetadata::Word(word)) = entity.metadata() {
        let mut ordered: Vec<(usize, &crate::domain::WordAttachedMedia)> =
            word.attached_media.iter().enumerate().collect();
        if !focus_spans.is_empty() && ordered.len() > 1 {
            ordered.sort_by_key(|(orig_idx, m)| {
                (
                    anchor_distance_to_focus(m.anchor_byte_offset, focus_spans),
                    *orig_idx,
                )
            });
        }
        for (_, m) in ordered {
            let file_occ = file
                .media_occurrences()
                .iter()
                .find(|o| o.occurrence_id == m.occurrence_id);
            let handle = sign(&m.occurrence_id, m.blob_sha256.as_deref());
            let workspace_root = handle
                .as_ref()
                .and_then(|_| signer.map(|s| s.workspace_root().to_path_buf()));
            items.push(ContextMediaItem {
                anchor_byte_offset: m.anchor_byte_offset,
                occurrence_id: m.occurrence_id.clone(),
                kind: m.kind,
                handle,
                workspace_root,
                blob_sha256: m.blob_sha256.clone(),
                mime: m.mime.clone(),
                width: m.width,
                height: m.height,
                byte_size: m.byte_size,
                alt_text: m.alt_text.clone(),
                title: m.title.clone(),
                caption: m.caption.clone(),
                formula_linear: m.formula_linear.clone(),
                formula_label: m.formula_label.clone(),
                location: MediaLocation::Word(m.location.clone()),
                render_status: file_occ
                    .map_or_else(|| m.render_status.clone(), |o| o.render_status.clone()),
                projection_status: file_occ
                    .and_then(|o| o.projection_status.clone())
                    .or_else(|| m.projection_status.clone()),
            });
        }
    }
    if let Content::MediaRef(media_ref) = entity.content()
        && !items
            .iter()
            .any(|item| item.occurrence_id == media_ref.occurrence_id)
    {
        let occ = file
            .media_occurrences()
            .iter()
            .find(|o| o.occurrence_id == media_ref.occurrence_id);
        let location = occ.map_or_else(
            || {
                if let Range::Word(wr) = entity.source_range()
                    && !wr.pages.coarse_evidence_pages.is_empty()
                {
                    MediaLocation::Word(LocalPageLocation::CoarseEvidenceOnly {
                        pages: wr.pages.coarse_evidence_pages.clone(),
                        reason: crate::domain::WordPageUnavailableReason::LocalAlignmentFailed,
                    })
                } else {
                    MediaLocation::Unavailable {
                        reason: "location_unavailable".to_owned(),
                    }
                }
            },
            |o| o.location.clone(),
        );
        let handle = sign(&media_ref.occurrence_id, Some(&media_ref.blob_sha256));
        let workspace_root = handle
            .as_ref()
            .and_then(|_| signer.map(|s| s.workspace_root().to_path_buf()));
        items.push(ContextMediaItem {
            anchor_byte_offset: None,
            occurrence_id: media_ref.occurrence_id.clone(),
            kind: media_ref.kind,
            handle,
            workspace_root,
            blob_sha256: Some(media_ref.blob_sha256.clone()),
            mime: Some(media_ref.mime.clone()),
            width: Some(media_ref.width),
            height: Some(media_ref.height),
            byte_size: Some(media_ref.byte_size),
            alt_text: occ.and_then(|o| o.alt_text.clone()),
            title: occ.and_then(|o| o.title.clone()),
            caption: occ.and_then(|o| o.caption.clone()),
            formula_linear: occ.and_then(|o| o.formula_linear.clone()),
            formula_label: occ.and_then(|o| o.formula_label.clone()),
            location,
            render_status: occ.map_or(MediaRenderStatus::Ready, |o| o.render_status.clone()),
            projection_status: occ.and_then(|o| o.projection_status.clone()),
        });
    }
    items
}

fn anchor_distance_to_focus(
    anchor: Option<usize>,
    focus_spans: &[std::ops::Range<usize>],
) -> usize {
    let Some(off) = anchor else {
        return usize::MAX;
    };
    focus_spans
        .iter()
        .map(|span| {
            if off < span.start {
                span.start - off
            } else {
                off.saturating_sub(span.end)
            }
        })
        .min()
        .unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        domain::{
            ContentKind, FileIndexStatus, FileRecord, FileSnapshot, FtsConfig, IndexDescriptor,
            IndexState, MediaOccurrence, MediaRenderStatus, ScanRules, SourcePath,
            WordPageUnavailableReason, Workspace, WorkspaceLayout,
            model::{EmbeddingMetric, EmbeddingModelInfo, ModelInfo},
        },
        storage::{
            IndexStore,
            media_handle::{MediaHandlePayload, load_or_create_media_key, sign_media_handle},
            types::WorkspaceIndexStorageOptions,
        },
        utils::sha256_hex,
        workspace::{CURRENT_INDEX_VERSION, manifest::write_workspace_manifest},
    };

    fn large_png(width: u32, height: u32) -> Vec<u8> {
        let mut img = image::RgbaImage::new(width, height);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgba([
                u8::try_from((x * 13 + y * 7) % 256).unwrap_or(0),
                u8::try_from((x * 5 + y * 19) % 256).unwrap_or(0),
                u8::try_from((x * 23 + y * 3) % 256).unwrap_or(0),
                255,
            ]);
        }
        let mut cur = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cur, image::ImageFormat::Png)
            .expect("encode png");
        cur.into_inner()
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn t15_t26_read_media_validates_revision_corruption_and_preview_vs_persisted_budgets() {
        let dir = tempfile::tempdir().expect("ws");
        let root = fs::canonicalize(dir.path()).expect("canon");
        let layout = WorkspaceLayout::new(&root).expect("layout");
        fs::create_dir_all(layout.index_dir()).expect("index dir");

        let schema = EmbeddingModelInfo::new(
            ModelInfo::new("fixture", "media-test", [ContentKind::Text], 8).expect("model"),
            2,
            EmbeddingMetric::Cosine,
            None,
            None,
        )
        .expect("schema");
        let fts = FtsConfig::default();
        let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            graph_enabled: false,
            storage_path: layout.index_dir().into(),
            indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
            fts: fts.clone(),
        })
        .expect("store");

        let png = large_png(400, 400);
        let sha = sha256_hex(&png);
        let blob_store = BlobStore::new(layout.index_dir());
        blob_store.write_blob(&sha, &png).expect("write blob");

        let file_id = store
            .resolve_file_ids(&[PathBuf::from("spec.docx")])
            .expect("fid")[0];
        let mut file = FileRecord::new(
            file_id,
            SourcePath::new("spec.docx").expect("path"),
            FileSnapshot {
                size_bytes: 100,
                modified_epoch_ms: Some(1),
                content_hash: Some(sha256_hex(b"rev1")),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 0,
            },
        )
        .expect("file");
        file.set_media_occurrences(vec![MediaOccurrence {
            occurrence_id: "doc_occ:0".to_owned(),
            kind: MediaKind::Image,
            blob_sha256: Some(sha.clone()),
            mime: Some("image/png".to_owned()),
            width: Some(400),
            height: Some(400),
            byte_size: Some(png.len() as u64),
            alt_text: Some("Arch diagram".to_owned()),
            title: None,
            caption: Some("Figure 1".to_owned()),
            formula_linear: None,
            formula_label: None,
            section_entity_id: None,
            context_span_refs: Vec::new(),
            location: MediaLocation::Word(LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::PaginationDisabled,
            }),
            render_status: MediaRenderStatus::Ready,
            projection_status: None,
            source_part: None,
        }]);
        store.replace_file(&file, &[], &[]).expect("commit rev1");
        store.close().expect("close");

        let gen_id = uuid::Uuid::new_v4().to_string();
        let ws = Workspace::new(
            &root,
            layout.clone(),
            ScanRules::default(),
            CURRENT_INDEX_VERSION,
            Some(gen_id.clone()),
            1,
            1,
            None,
            IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    fts.clone(),
                    BTreeMap::new(),
                    BTreeMap::new(),
                    schema.clone(),
                    false,
                    crate::domain::ImageIndexing::Auto,
                )
                .expect("desc"),
            )),
        )
        .expect("ws");
        write_workspace_manifest(layout.manifest_path(), &ws).expect("manifest");

        let key = load_or_create_media_key(&layout).expect("key");
        let handle = sign_media_handle(
            &key,
            &MediaHandlePayload {
                workspace_hash: workspace_root_hash(&root),
                storage_generation: gen_id,
                file_id: file_id.get(),
                file_revision: file_revision_tag(&file),
                occurrence_id: "doc_occ:0".to_owned(),
                blob_sha256: sha.clone(),
            },
        )
        .expect("sign");

        // T26: persisted over tight transport limit -> [media:too_large] advising preview!
        let err_too_large = read_media_sync(
            &ReadMediaOptions {
                root: Some(root.clone()),
                handle: handle.clone(),
                rendition: MediaRendition::Persisted,
                max_bytes: Some(1024),
                max_dimension: None,
            },
            None,
        )
        .expect_err("too large");
        assert!(err_too_large.message().contains("[media:too_large]"));

        // T26: preview rendition downscales cleanly within budget & marks resized=true!
        let preview = read_media_sync(
            &ReadMediaOptions {
                root: Some(root.clone()),
                handle: handle.clone(),
                rendition: MediaRendition::Preview,
                max_bytes: Some(64 * 1024),
                max_dimension: Some(128),
            },
            None,
        )
        .expect("preview");
        assert!(preview.resized);
        assert!(preview.width <= 128 && preview.height <= 128);
        assert_eq!(preview.caption.as_deref(), Some("Figure 1"));

        // Forged handle rejected as [media:unauthorized]
        let forged = read_media_sync(
            &ReadMediaOptions {
                root: Some(root.clone()),
                handle: sha.clone(),
                rendition: MediaRendition::Preview,
                max_bytes: None,
                max_dimension: None,
            },
            None,
        )
        .expect_err("forged");
        assert!(forged.message().contains("[media:unauthorized]"));

        // T15: after incremental revision update, old handle MUST return [media:expired]!
        let store2 = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            graph_enabled: false,
            storage_path: layout.index_dir().into(),
            indexes: vec![crate::domain::ContentIndex::text(schema)],
            fts,
        })
        .expect("store2");
        let mut file_rev2 = FileRecord::new(
            file_id,
            SourcePath::new("spec.docx").expect("path"),
            FileSnapshot {
                size_bytes: 120,
                modified_epoch_ms: Some(2),
                content_hash: Some(sha256_hex(b"rev2")),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 2,
                entity_count: 0,
            },
        )
        .expect("file2");
        file_rev2.set_media_occurrences(file.media_occurrences().to_vec());
        store2
            .replace_file(&file_rev2, &[], &[])
            .expect("commit rev2");
        store2.close().expect("close2");

        let expired = read_media_sync(
            &ReadMediaOptions {
                root: Some(root),
                handle,
                rendition: MediaRendition::Preview,
                max_bytes: None,
                max_dimension: None,
            },
            None,
        )
        .expect_err("expired");
        assert!(expired.message().contains("[media:expired]"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn d16_hit_proximate_media_ordering_and_same_snapshot_context_hydration() {
        use crate::domain::{
            Content, Entity, EntityFragment, EntityId, EntityMetadata, FragmentId, Range,
            WordAttachedMedia, WordDocumentPaginationStatus, WordFieldOrigin, WordMetadata,
            WordRange, WordSourceMap, WordSourcePart, WordUnitKind,
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canon");
        let layout = WorkspaceLayout::new(&root).expect("layout");
        fs::create_dir_all(layout.storage_dir()).expect("storage dir");
        let schema = EmbeddingModelInfo::new(
            ModelInfo::new("test", "m", [ContentKind::Text], 8).expect("model"),
            2,
            EmbeddingMetric::Cosine,
            Some(512),
            None,
        )
        .expect("schema");
        let fts = FtsConfig::default();
        let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            graph_enabled: false,
            storage_path: layout.index_dir().into(),
            indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
            fts: fts.clone(),
        })
        .expect("store");

        let png = large_png(64, 64);
        let sha = sha256_hex(&png);
        BlobStore::new(layout.index_dir())
            .write_blob(&sha, &png)
            .expect("write blob");

        let file_id = store
            .resolve_file_ids(&[PathBuf::from("chapter.docx")])
            .expect("fid")[0];
        let section_text = "Early unrelated diagram prose.\n\n".repeat(4)
            + "Critical rollback derivation immediately before target formula.";
        let target_off = section_text.find("Critical rollback").expect("target");
        let map = WordSourceMap {
            document_start: 0,
            text_len: section_text.len(),
            document_pagination: WordDocumentPaginationStatus::Unavailable {
                reason: WordPageUnavailableReason::PaginationDisabled,
                detail: None,
            },
            parts: vec![WordSourcePart {
                range: 0..section_text.len(),
                block_id: 1,
                origin: WordFieldOrigin::Body,
                location: LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::PaginationDisabled,
                },
            }],
        };
        let range = Range::Word(std::sync::Arc::new(WordRange {
            unit_ordinal: 0,
            pages: map
                .locate(0..section_text.len())
                .expect("loc")
                .into_aggregate(),
        }));
        let content = Content::Text(section_text.clone());
        let entity_id = EntityId::new(file_id, &content, &range).expect("eid");
        let frag = EntityFragment::simple(FragmentId::new(&entity_id, 0), Range::Full);

        // Attach 5 early unrelated images + 1 formula anchored right at `target_off`!
        let mut attached = Vec::new();
        for i in 0..5usize {
            attached.push(WordAttachedMedia {
                occurrence_id: format!("early_img:{i}"),
                kind: MediaKind::Image,
                blob_sha256: Some(sha.clone()),
                mime: Some("image/png".to_owned()),
                width: Some(64),
                height: Some(64),
                byte_size: Some(png.len() as u64),
                alt_text: None,
                title: None,
                caption: Some(format!("Early Fig {i}")),
                formula_linear: None,
                formula_label: None,
                location: LocalPageLocation::Unavailable {
                    reason: WordPageUnavailableReason::PaginationDisabled,
                },
                render_status: MediaRenderStatus::Ready,
                projection_status: None,
                anchor_byte_offset: Some(i * 10),
            });
        }
        attached.push(WordAttachedMedia {
            occurrence_id: "target_formula".to_owned(),
            kind: MediaKind::Formula,
            blob_sha256: Some(sha.clone()),
            mime: Some("image/png".to_owned()),
            width: Some(64),
            height: Some(64),
            byte_size: Some(png.len() as u64),
            alt_text: None,
            title: None,
            caption: None,
            formula_linear: Some("R = 1 - p".to_owned()),
            formula_label: Some("(9)".to_owned()),
            location: LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::PaginationDisabled,
            },
            render_status: MediaRenderStatus::Ready,
            projection_status: None,
            anchor_byte_offset: Some(target_off + 20),
        });
        let entity = Entity::new(
            entity_id.clone(),
            file_id,
            range,
            content,
            Some(EntityMetadata::Word(WordMetadata {
                heading: Some("Rollback Math".to_owned()),
                level: Some(2),
                scope: Some("Deployment".to_owned()),
                unit_kind: WordUnitKind::Section,
                attached_media: attached,
                ..WordMetadata::default()
            })),
            vec![frag.clone()],
        )
        .expect("ent")
        .with_source_map(Some(std::sync::Arc::new(map)))
        .expect("map");

        let mut file = FileRecord::new(
            file_id,
            SourcePath::new("chapter.docx").expect("path"),
            FileSnapshot {
                size_bytes: 200,
                modified_epoch_ms: Some(1),
                content_hash: Some(sha256_hex(b"chap")),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 1,
            },
        )
        .expect("file");
        file.set_media_occurrences(vec![MediaOccurrence {
            occurrence_id: "target_formula".to_owned(),
            kind: MediaKind::Formula,
            blob_sha256: Some(sha.clone()),
            mime: Some("image/png".to_owned()),
            width: Some(64),
            height: Some(64),
            byte_size: Some(png.len() as u64),
            alt_text: None,
            title: None,
            caption: None,
            formula_linear: Some("R = 1 - p".to_owned()),
            formula_label: Some("(9)".to_owned()),
            section_entity_id: Some(entity_id.as_str().to_owned()),
            context_span_refs: std::iter::once(target_off..section_text.len()).collect(),
            location: MediaLocation::Word(LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::PaginationDisabled,
            }),
            render_status: MediaRenderStatus::Ready,
            projection_status: None,
            source_part: None,
        }]);
        let indexed_frag = crate::storage::types::IndexedFragment {
            model: "test/m".to_owned(),
            entity_id: entity_id.clone(),
            fragment_id: frag.id,
            fts_text: section_text.clone(),
            vector: vec![1.0, 0.0],
        };
        store
            .replace_file(&file, std::slice::from_ref(&entity), &[indexed_frag])
            .expect("commit");
        store.close().expect("close");

        let gen_id = uuid::Uuid::new_v4().to_string();
        let ws = Workspace::new(
            &root,
            layout.clone(),
            ScanRules::default(),
            CURRENT_INDEX_VERSION,
            Some(gen_id.clone()),
            1,
            1,
            None,
            IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    fts,
                    BTreeMap::new(),
                    BTreeMap::new(),
                    schema,
                    false,
                    crate::domain::ImageIndexing::Auto,
                )
                .expect("desc"),
            )),
        )
        .expect("ws");
        write_workspace_manifest(layout.manifest_path(), &ws).expect("manifest");
        let key = load_or_create_media_key(&layout).expect("key");

        // 1. D16 hit-proximate ordering: hitting `target_off` puts `target_formula` FIRST (#1),
        //    ahead of all 5 earlier unrelated images!
        let signer = MediaHandleSigner::from_workspace_read_only(Some(&ws));
        let ordered = context_media_for_entity(
            signer.as_ref(),
            &file,
            &entity,
            std::slice::from_ref(&(target_off..section_text.len())),
        );
        assert_eq!(ordered[0].occurrence_id, "target_formula");
        assert_eq!(ordered[0].anchor_byte_offset, Some(target_off + 20));

        // 2. D16 reverse hydration: reading `target_formula` hydrates `section_path` AND `nearby_context`
        //    from the same read snapshot!
        let handle = sign_media_handle(
            &key,
            &MediaHandlePayload {
                workspace_hash: workspace_root_hash(&root),
                storage_generation: gen_id,
                file_id: file_id.get(),
                file_revision: file_revision_tag(&file),
                occurrence_id: "target_formula".to_owned(),
                blob_sha256: sha,
            },
        )
        .expect("sign");
        let media = read_media_sync(
            &ReadMediaOptions {
                root: Some(root),
                handle,
                rendition: MediaRendition::Preview,
                max_bytes: None,
                max_dimension: None,
            },
            None,
        )
        .expect("read media");
        assert_eq!(
            media.section_path.as_deref(),
            Some("Deployment > Rollback Math")
        );
        assert!(
            media
                .nearby_context
                .as_deref()
                .is_some_and(|c| c.contains("Critical rollback derivation"))
        );
    }

    #[test]
    fn s05_query_path_never_creates_media_signing_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canon");
        let layout = WorkspaceLayout::new(&root).expect("layout");
        let schema = EmbeddingModelInfo::new(
            ModelInfo::new("test", "m", [ContentKind::Text], 8).expect("model"),
            2,
            EmbeddingMetric::Cosine,
            Some(512),
            None,
        )
        .expect("schema");
        let ws = Workspace::new(
            &root,
            layout.clone(),
            ScanRules::default(),
            CURRENT_INDEX_VERSION,
            Some(uuid::Uuid::new_v4().to_string()),
            1,
            1,
            None,
            IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    FtsConfig::default(),
                    BTreeMap::new(),
                    BTreeMap::new(),
                    schema,
                    false,
                    crate::domain::ImageIndexing::Auto,
                )
                .expect("desc"),
            )),
        )
        .expect("ws");
        assert!(!layout.media_key_path().exists());
        assert!(MediaHandleSigner::from_workspace_read_only(Some(&ws)).is_none());
        assert!(
            !layout.media_key_path().exists(),
            "S05: strictly read-only query path MUST NEVER create .zvec-grep/media.key"
        );
    }

    /// Timeout-bounded, panic-safe synchronization gate between the production `read_media_async`
    /// pin hook and the test driver (S04 P2: prevents hangs if either side fails or panics early).
    struct PostPinGate {
        state: std::sync::Mutex<PostPinGateState>,
        cvar: std::sync::Condvar,
    }

    #[derive(Default)]
    struct PostPinGateState {
        entered: bool,
        released: bool,
    }

    impl PostPinGate {
        fn new() -> Self {
            Self {
                state: std::sync::Mutex::new(PostPinGateState::default()),
                cvar: std::sync::Condvar::new(),
            }
        }

        fn reader_enter_and_wait(&self, timeout: std::time::Duration) {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.entered = true;
            self.cvar.notify_all();
            let deadline = std::time::Instant::now() + timeout;
            while !st.released {
                let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now())
                else {
                    break;
                };
                if remaining.is_zero() {
                    break;
                }
                let (guard, res) = self
                    .cvar
                    .wait_timeout(st, remaining)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st = guard;
                if res.timed_out() {
                    break;
                }
            }
        }

        fn wait_for_reader_entered(&self, timeout: std::time::Duration) -> bool {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let deadline = std::time::Instant::now() + timeout;
            while !st.entered {
                let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now())
                else {
                    return false;
                };
                if remaining.is_zero() {
                    return false;
                }
                let (guard, res) = self
                    .cvar
                    .wait_timeout(st, remaining)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st = guard;
                if res.timed_out() {
                    return st.entered;
                }
            }
            true
        }

        fn release(&self) {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.released = true;
            self.cvar.notify_all();
        }
    }

    struct PostPinGateGuard {
        db_path: PathBuf,
        gate: std::sync::Arc<PostPinGate>,
    }

    impl Drop for PostPinGateGuard {
        fn drop(&mut self) {
            self.gate.release();
            if let Some(map_lock) = POST_PIN_BARRIERS.get() {
                let mut map = map_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                map.remove(&self.db_path);
            }
        }
    }

    type PostPinBarrierMap = std::collections::HashMap<PathBuf, std::sync::Arc<PostPinGate>>;

    static POST_PIN_BARRIERS: std::sync::OnceLock<std::sync::Mutex<PostPinBarrierMap>> =
        std::sync::OnceLock::new();

    pub(super) fn fire_post_pin_barrier(db_path: &std::path::Path) {
        let gate = {
            let map = POST_PIN_BARRIERS
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.get(db_path).cloned()
        };
        if let Some(gate) = gate {
            gate.reader_enter_and_wait(std::time::Duration::from_secs(10));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[allow(clippy::too_many_lines)]
    async fn s04_real_read_media_async_pin_survives_interleaved_replace_and_production_gc() {
        use std::sync::Arc;
        use std::time::Duration;

        use crate::pipelines::indexed_search::writer::{WriterContexts, WriterSession};
        use crate::storage::blobs::run_workspace_blob_gc;
        use crate::workspace::lock::{LockMode, acquire_workspace_lock};

        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canon");
        let layout = WorkspaceLayout::new(&root).expect("layout");
        fs::create_dir_all(layout.storage_dir()).expect("storage");
        let schema = EmbeddingModelInfo::new(
            ModelInfo::new("test", "m", [ContentKind::Text], 8).expect("model"),
            2,
            EmbeddingMetric::Cosine,
            Some(512),
            None,
        )
        .expect("schema");
        let fts = FtsConfig::default();
        let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
            graph_enabled: false,
            storage_path: layout.index_dir().into(),
            indexes: vec![crate::domain::ContentIndex::text(schema.clone())],
            fts: fts.clone(),
        })
        .expect("store");

        let png_old = large_png(64, 64);
        let sha_old = sha256_hex(&png_old);
        let png_new = large_png(80, 80);
        let sha_new = sha256_hex(&png_new);
        let blob_store = BlobStore::new(layout.index_dir());
        blob_store
            .write_blob(&sha_old, &png_old)
            .expect("write old");
        blob_store
            .write_blob(&sha_new, &png_new)
            .expect("write new");

        let file_id = store
            .resolve_file_ids(&[PathBuf::from("spec.docx")])
            .expect("id")[0];
        let mut file_rev1 = FileRecord::new(
            file_id,
            SourcePath::new("spec.docx").expect("path"),
            FileSnapshot {
                size_bytes: 100,
                modified_epoch_ms: Some(1),
                content_hash: Some(sha256_hex(b"rev1")),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 0,
            },
        )
        .expect("file1");
        file_rev1.set_media_occurrences(vec![MediaOccurrence {
            occurrence_id: "occ:0".to_owned(),
            kind: MediaKind::Image,
            blob_sha256: Some(sha_old.clone()),
            mime: Some("image/png".to_owned()),
            width: Some(64),
            height: Some(64),
            byte_size: Some(png_old.len() as u64),
            alt_text: Some("Old diagram".to_owned()),
            title: None,
            caption: None,
            formula_linear: None,
            formula_label: None,
            section_entity_id: None,
            context_span_refs: Vec::new(),
            location: MediaLocation::Word(LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::PaginationDisabled,
            }),
            render_status: MediaRenderStatus::Ready,
            projection_status: None,
            source_part: None,
        }]);
        store
            .replace_file(&file_rev1, &[], &[])
            .expect("commit rev1");

        let gen_id = uuid::Uuid::new_v4().to_string();
        let ws = Workspace::new(
            &root,
            layout.clone(),
            ScanRules::default(),
            CURRENT_INDEX_VERSION,
            Some(gen_id.clone()),
            1,
            1,
            None,
            IndexState::Enabled(Box::new(
                IndexDescriptor::new(
                    fts,
                    BTreeMap::new(),
                    BTreeMap::new(),
                    schema,
                    false,
                    crate::domain::ImageIndexing::Auto,
                )
                .expect("desc"),
            )),
        )
        .expect("ws");
        write_workspace_manifest(layout.manifest_path(), &ws).expect("manifest");
        let key = load_or_create_media_key(&layout).expect("key");
        let old_handle = sign_media_handle(
            &key,
            &MediaHandlePayload {
                workspace_hash: workspace_root_hash(&root),
                storage_generation: gen_id,
                file_id: file_id.get(),
                file_revision: file_revision_tag(&file_rev1),
                occurrence_id: "occ:0".to_owned(),
                blob_sha256: sha_old.clone(),
            },
        )
        .expect("sign");

        // Register a live borrowable WriterSession (exact production concurrent index+read model!).
        let writer_lock = Arc::new(
            acquire_workspace_lock(&layout, LockMode::Exclusive, "s04.writer").expect("lock"),
        );
        let writers = WriterContexts::default();
        let registration =
            writers.register(WriterSession::new(store, Vec::new(), ws, writer_lock), true);

        // Register real timeout-bounded gate inside production `read_media_from_storage()` right
        // after acquiring `pin_blob()` + validating snapshot revision, BEFORE `blob_store.read_blob()`.
        // Drop guard guarantees release & cleanup even if any assertion panics mid-test (S04 P2).
        let gate = Arc::new(PostPinGate::new());
        let db_path = blob_store.db_path().to_path_buf();
        POST_PIN_BARRIERS
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(db_path.clone(), Arc::clone(&gate));
        let gate_guard = PostPinGateGuard {
            db_path,
            gate: Arc::clone(&gate),
        };

        let opts_old = ReadMediaOptions {
            root: Some(root.clone()),
            handle: old_handle.clone(),
            rendition: MediaRendition::Persisted,
            max_bytes: None,
            max_dimension: None,
        };
        let reader_writers = writers.clone();
        let reader_opts = opts_old.clone();
        let reader_task = tokio::spawn(async move {
            read_media_async(reader_opts, None, Some(&reader_writers)).await
        });

        // Wait (with bounded timeout) until production `read_media_async()` has acquired its production `pin_blob()`!
        let wait_gate = Arc::clone(&gate);
        let entered = tokio::task::spawn_blocking(move || {
            wait_gate.wait_for_reader_entered(Duration::from_secs(5))
        })
        .await
        .expect("wait entered");
        assert!(
            entered,
            "S04: timed out waiting for production read_media_async() to enter post-pin gate"
        );

        // Interleave a REAL file replacement on the active writer store (rev2 drops `sha_old`,
        // references `sha_new`) followed by REAL production `run_workspace_blob_gc`!
        let mut file_rev2 = FileRecord::new(
            file_id,
            SourcePath::new("spec.docx").expect("path"),
            FileSnapshot {
                size_bytes: 120,
                modified_epoch_ms: Some(2),
                content_hash: Some(sha256_hex(b"rev2")),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 2,
                entity_count: 0,
            },
        )
        .expect("file2");
        file_rev2.set_media_occurrences(vec![MediaOccurrence {
            occurrence_id: "occ:0".to_owned(),
            kind: MediaKind::Image,
            blob_sha256: Some(sha_new.clone()),
            mime: Some("image/png".to_owned()),
            width: Some(80),
            height: Some(80),
            byte_size: Some(png_new.len() as u64),
            alt_text: Some("New diagram".to_owned()),
            title: None,
            caption: None,
            formula_linear: None,
            formula_label: None,
            section_entity_id: None,
            context_span_refs: Vec::new(),
            location: MediaLocation::Word(LocalPageLocation::Unavailable {
                reason: WordPageUnavailableReason::PaginationDisabled,
            }),
            render_status: MediaRenderStatus::Ready,
            projection_status: None,
            source_part: None,
        }]);
        registration
            .session
            .storage
            .replace_file(&file_rev2, &[], &[])
            .expect("commit rev2");
        let published_rev2 = registration
            .session
            .storage
            .list_files()
            .expect("list rev2");
        assert!(
            published_rev2.iter().all(|f| {
                f.media_occurrences()
                    .iter()
                    .all(|o| o.blob_sha256.as_deref() != Some(sha_old.as_str()))
            }),
            "rev2 must drop sha_old from committed published files"
        );

        // Run production deferred GC while `read_media_async()` is paused mid-read!
        let gc_during_read = run_workspace_blob_gc(&layout, layout.index_dir(), &published_rev2)
            .expect("gc during read");
        assert_eq!(
            gc_during_read.removed, 0,
            "S04: production GC MUST NOT sweep blob pinned by active read_media_async()"
        );
        assert_eq!(
            blob_store.read_blob(&sha_old).expect("pinned blob"),
            png_old,
            "S04: pinned old blob must survive on disk during active read_media_async()"
        );

        // Resume production `read_media_async()` and remove barrier hook via Drop guard before fresh read.
        drop(gate_guard);
        let read_res = tokio::time::timeout(Duration::from_secs(5), reader_task)
            .await
            .expect("reader task finishes promptly")
            .expect("join reader")
            .expect("S04: in-flight read_media_async() MUST succeed on pinned old snapshot");
        assert_eq!(read_res.bytes, png_old);

        // After in-flight reader finishes and drops its production pin, production GC MUST sweep `sha_old`!
        let gc_after_read = run_workspace_blob_gc(&layout, layout.index_dir(), &published_rev2)
            .expect("gc after read");
        assert_eq!(
            gc_after_read.removed, 1,
            "S04: once read_media_async() completes and drops pin, production GC MUST sweep orphan blob"
        );
        assert_eq!(blob_store.read_blob(&sha_old), Err(BlobReadError::Missing));
        assert_eq!(blob_store.read_blob(&sha_new).expect("new blob"), png_new);

        // Fresh read with old handle MUST now fail with `[media:expired]`!
        let expired = read_media_async(opts_old, None, Some(&writers))
            .await
            .expect_err("S04: fresh read with old handle after rev2 must return expired");
        assert!(
            expired.message().contains("[media:expired]"),
            "expected [media:expired], got: {}",
            expired.message()
        );
        drop(registration);
    }
}
