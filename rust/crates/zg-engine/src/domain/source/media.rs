//! Format-neutral persisted media descriptors and derivation completeness types (D27 / v2.2 §8).
//!
//! Shared across Word (`.docx`) today and `PowerPoint` (`.pptx`) / Excel (`.xlsx`) in future phases:
//! - [`MediaKind`]: embedded image vs offline-rendered display math formula.
//! - [`MediaRenderStatus`]: normalization/render health of one occurrence.
//! - [`MediaOccurrence`]: file-level occurrence metadata decoupled from content-addressed blobs.
//! - [`MediaEntityRef`]: zero-inline-byte entity reference used inside `Content::MediaRef`.
//! - [`FileDerivedStatus`]: monotonic file-level derivation completeness status (`S06`).

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::{EngineError, EngineResult};

use super::word::LocalPageLocation;

/// Format-neutral location discriminator for persisted and returned media occurrences (D27).
///
/// Decouples shared media metadata and read APIs from Word-specific pagination types so future
/// Office formats (`PowerPoint` slides, Excel sheet ranges) extend this enum without breaking
/// the common media layer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "format", rename_all = "snake_case")]
pub enum MediaLocation {
    Word(LocalPageLocation),
    Unavailable { reason: String },
}

impl MediaLocation {
    #[must_use]
    pub const fn as_word(&self) -> Option<&LocalPageLocation> {
        match self {
            Self::Word(loc) => Some(loc),
            Self::Unavailable { .. } => None,
        }
    }

    #[must_use]
    pub fn to_word_aggregate(&self) -> Option<super::word::PageLocateAggregate> {
        self.as_word().map(LocalPageLocation::to_aggregate)
    }
}

impl From<LocalPageLocation> for MediaLocation {
    fn from(value: LocalPageLocation) -> Self {
        Self::Word(value)
    }
}

/// Kind of embedded visual media extracted from a rich document (Word, `PowerPoint`, Excel).
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Formula,
}

/// Rendering / normalization status of a [`MediaOccurrence`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum MediaRenderStatus {
    Ready,
    Skipped { reason: String },
    Failed { reason: String },
}

/// Embedding / retrieval-projection status of a [`MediaOccurrence`], kept strictly distinct from
/// [`MediaRenderStatus`] so a valid persisted blob whose visual embedding degraded to a text proxy
/// or was omitted remains `render_status: Ready` and readable on demand (D18).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum MediaProjectionStatus {
    /// Visual or text-proxy projection was indexed normally.
    Indexed,
    /// Visual embedding failed; fell back to same-model text-proxy indexing while preserving the
    /// valid rendered blob.
    DegradedToTextProxy { reason: String },
    /// Embedding failed with no usable fallback projection; omitted from search index while
    /// retaining file-level occurrence metadata and any valid blob.
    Omitted { reason: String },
}

/// Persisted file-level descriptor of one concrete image or formula occurrence in a document.
///
/// Decoupled from content-addressed blob storage so identical embedded resources deduplicate
/// on disk while each occurrence retains its own caption, section, and location metadata.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MediaOccurrence {
    pub occurrence_id: String,
    pub kind: MediaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_size: Option<u64>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_entity_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_span_refs: Vec<Range<usize>>,
    pub location: MediaLocation,
    pub render_status: MediaRenderStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection_status: Option<MediaProjectionStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_part: Option<String>,
}

/// Lightweight persisted reference stored inside `Content::MediaRef` (zero inline bytes!).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MediaEntityRef {
    pub occurrence_id: String,
    pub kind: MediaKind,
    pub blob_sha256: String,
    pub mime: String,
    pub width: u32,
    pub height: u32,
    pub byte_size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_text: Option<String>,
}

impl MediaEntityRef {
    pub(crate) fn validate(&self) -> EngineResult<()> {
        if self.occurrence_id.is_empty()
            || self.blob_sha256.len() != 64
            || !self
                .blob_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || self.mime.is_empty()
            || self.width == 0
            || self.height == 0
            || self.byte_size == 0
        {
            return Err(EngineError::invalid_argument(
                "invalid media entity reference",
            ));
        }
        Ok(())
    }

    pub(crate) fn fingerprint(&self) -> [u8; 32] {
        crate::utils::sha256_parts([
            b"media_ref",
            self.occurrence_id.as_bytes(),
            self.blob_sha256.as_bytes(),
            self.mime.as_bytes(),
        ])
    }
}

/// Derivation completeness status recorded on a persisted file record (v2.2 §6.2).
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileDerivedStatus {
    Complete,
    TransientDegraded,
    PermanentPartial,
}

impl FileDerivedStatus {
    /// Monotonically merge two derivation statuses so retryable `TransientDegraded` failures
    /// (e.g. layout timeout) are NEVER overwritten by non-retryable `PermanentPartial` (S06).
    #[must_use]
    pub const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::TransientDegraded, _) | (_, Self::TransientDegraded) => Self::TransientDegraded,
            (Self::PermanentPartial, _) | (_, Self::PermanentPartial) => Self::PermanentPartial,
            (Self::Complete, Self::Complete) => Self::Complete,
        }
    }
}
