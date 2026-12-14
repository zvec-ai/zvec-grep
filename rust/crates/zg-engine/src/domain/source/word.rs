//! Physical and logical Word (`.docx`) locations, lossless page provenance,
//! and decoupled media occurrence descriptors.
//!
//! Enforces v2.2 §4.2–§4.3 & §5.1–§5.2 contracts:
//! - Only verifiable layout results enter formal page numbers (`lastRenderedPageBreak`
//!   never becomes a formal page number).
//! - Exact verified hits, coarse evidence pages, and partial/unavailable states are
//!   modeled losslessly without collapsing mixed evidence.
//! - Empty/whitespace/zero-width selections yield [`WordLocateOutcome::NoTextEvidence`]
//!   instead of borrowing adjacent block pages.

use std::collections::BTreeSet;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::{EngineError, EngineResult};

/// Reason a Word document or specific span/media item has no verified formal page number.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WordPageUnavailableReason {
    LayoutEngineUnavailable,
    LayoutFailed,
    LayoutTimeout,
    LocalAlignmentFailed,
    FloatingUnlocated,
    DocumentGuardRejected,
    NoTextEvidence,
    PaginationDisabled,
}

impl WordPageUnavailableReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LayoutEngineUnavailable => "layout_engine_unavailable",
            Self::LayoutFailed => "layout_failed",
            Self::LayoutTimeout => "layout_timeout",
            Self::LocalAlignmentFailed => "local_alignment_failed",
            Self::FloatingUnlocated => "floating_unlocated",
            Self::DocumentGuardRejected => "document_guard_rejected",
            Self::NoTextEvidence => "no_text_evidence",
            Self::PaginationDisabled => "pagination_disabled",
        }
    }
}

/// Method by which a verified Word page location was established.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WordPageLocatorMethod {
    DirectLayout,
    InlineBracket,
}

/// Completeness of page localization over a selected span or merged evidence set.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WordPageCompleteness {
    Complete,
    Incomplete,
    Unavailable,
}

/// Document-level pagination outcome recorded during extraction.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum WordDocumentPaginationStatus {
    Verified {
        page_count: u32,
        backend: String,
    },
    Unavailable {
        reason: WordPageUnavailableReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

/// Local page localization attached to one atomic [`WordSourcePart`] or [`MediaOccurrence`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LocalPageLocation {
    VerifiedSpan {
        pages: Vec<u32>,
        method: WordPageLocatorMethod,
    },
    CoarseEvidenceOnly {
        pages: Vec<u32>,
        reason: WordPageUnavailableReason,
    },
    Unavailable {
        reason: WordPageUnavailableReason,
    },
}

impl LocalPageLocation {
    pub(crate) fn validate(&self) -> EngineResult<()> {
        match self {
            Self::VerifiedSpan { pages, .. } | Self::CoarseEvidenceOnly { pages, .. } => {
                validate_page_list(pages)
            }
            Self::Unavailable { .. } => Ok(()),
        }
    }

    #[must_use]
    pub fn to_aggregate(&self) -> PageLocateAggregate {
        PageLocateAggregate::from_locations(std::iter::once(self))
    }
}

/// Lossless aggregation of page localization across one or more spans or evidence routes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PageLocateAggregate {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_pages: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coarse_evidence_pages: Vec<u32>,
    pub completeness: WordPageCompleteness,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_reasons: Vec<WordPageUnavailableReason>,
}

impl PageLocateAggregate {
    /// Build a lossless aggregate from a non-empty sequence of [`LocalPageLocation`]s.
    #[must_use]
    pub fn from_locations<'a>(locations: impl IntoIterator<Item = &'a LocalPageLocation>) -> Self {
        let mut verified = BTreeSet::new();
        let mut coarse = BTreeSet::new();
        let mut unavailable_reasons = Vec::new();
        let mut any_unavailable = false;
        let mut count = 0usize;

        for loc in locations {
            count += 1;
            match loc {
                LocalPageLocation::VerifiedSpan { pages, .. } => {
                    verified.extend(pages.iter().copied());
                }
                LocalPageLocation::CoarseEvidenceOnly { pages, reason } => {
                    coarse.extend(pages.iter().copied());
                    push_unique_reason(&mut unavailable_reasons, *reason);
                }
                LocalPageLocation::Unavailable { reason } => {
                    any_unavailable = true;
                    push_unique_reason(&mut unavailable_reasons, *reason);
                }
            }
        }

        if count == 0 {
            return Self::unavailable(WordPageUnavailableReason::NoTextEvidence);
        }

        // Preserve `verified_pages` and `coarse_evidence_pages` as independent lossless dimensions
        // even when a page appears in both (v2.2 §4.3 / D02).
        let completeness = if !any_unavailable {
            WordPageCompleteness::Complete
        } else if !verified.is_empty() || !coarse.is_empty() {
            WordPageCompleteness::Incomplete
        } else {
            WordPageCompleteness::Unavailable
        };

        Self {
            verified_pages: verified.into_iter().collect(),
            coarse_evidence_pages: coarse.into_iter().collect(),
            completeness,
            unavailable_reasons,
        }
    }

    /// Construct an unavailable aggregate carrying a single reason.
    #[must_use]
    pub fn unavailable(reason: WordPageUnavailableReason) -> Self {
        Self {
            verified_pages: Vec::new(),
            coarse_evidence_pages: Vec::new(),
            completeness: WordPageCompleteness::Unavailable,
            unavailable_reasons: vec![reason],
        }
    }

    /// Downgrade all `verified_pages` into `coarse_evidence_pages` (used for Vector,
    /// visual, alt-text, and OMML-linearized hits that must never fabricate verbatim
    /// body-text hit pages per v2.2 §7.1 / T05).
    #[must_use]
    pub fn into_coarse_only(self) -> Self {
        let mut coarse: BTreeSet<u32> = self.coarse_evidence_pages.into_iter().collect();
        coarse.extend(self.verified_pages);
        Self {
            verified_pages: Vec::new(),
            coarse_evidence_pages: coarse.into_iter().collect(),
            completeness: self.completeness,
            unavailable_reasons: self.unavailable_reasons,
        }
    }

    /// Merge another lossless aggregate into `self`, keeping `verified_pages` and
    /// `coarse_evidence_pages` as independent lossless dimensions (D02).
    pub fn merge(&mut self, other: &Self) {
        let mut verified: BTreeSet<u32> = self.verified_pages.iter().copied().collect();
        verified.extend(other.verified_pages.iter().copied());

        let mut coarse: BTreeSet<u32> = self.coarse_evidence_pages.iter().copied().collect();
        coarse.extend(other.coarse_evidence_pages.iter().copied());

        for reason in &other.unavailable_reasons {
            push_unique_reason(&mut self.unavailable_reasons, *reason);
        }

        let any_missing = self.completeness != WordPageCompleteness::Complete
            || other.completeness != WordPageCompleteness::Complete;
        self.verified_pages = verified.into_iter().collect();
        self.coarse_evidence_pages = coarse.into_iter().collect();
        self.completeness = if !any_missing {
            WordPageCompleteness::Complete
        } else if !self.verified_pages.is_empty() || !self.coarse_evidence_pages.is_empty() {
            WordPageCompleteness::Incomplete
        } else {
            WordPageCompleteness::Unavailable
        };
    }

    /// Sorted union of all known pages (`verified_pages ∪ coarse_evidence_pages`).
    #[must_use]
    pub fn all_known_pages(&self) -> Vec<u32> {
        let mut all: BTreeSet<u32> = self.verified_pages.iter().copied().collect();
        all.extend(self.coarse_evidence_pages.iter().copied());
        all.into_iter().collect()
    }

    pub(crate) fn validate(&self) -> EngineResult<()> {
        if !self.verified_pages.is_empty() {
            validate_page_list(&self.verified_pages)?;
        }
        if !self.coarse_evidence_pages.is_empty() {
            validate_page_list(&self.coarse_evidence_pages)?;
        }
        if self.completeness == WordPageCompleteness::Unavailable
            && (!self.verified_pages.is_empty() || !self.coarse_evidence_pages.is_empty())
        {
            return Err(EngineError::invalid_argument(
                "unavailable Word page aggregate cannot carry known pages",
            ));
        }
        Ok(())
    }
}

/// Outcome of locating a byte span inside a [`WordSourceMap`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WordLocateOutcome {
    /// Span was empty, zero-width, or contained only unmapped whitespace separators.
    NoTextEvidence,
    /// Span overlapped one or more mapped Word source parts.
    Located(PageLocateAggregate),
}

impl WordLocateOutcome {
    /// Convert into a [`PageLocateAggregate`], mapping `NoTextEvidence` cleanly without
    /// fabricating adjacent block pages.
    #[must_use]
    pub fn into_aggregate(self) -> PageLocateAggregate {
        match self {
            Self::NoTextEvidence => {
                PageLocateAggregate::unavailable(WordPageUnavailableReason::NoTextEvidence)
            }
            Self::Located(agg) => agg,
        }
    }
}

/// Semantic origin of a text span inside a Word entity (prevents title/caption/alt/formula
/// text from masquerading as verbatim body text hits per v2.2 §7.1).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WordFieldOrigin {
    #[default]
    Body,
    Heading,
    TableCell,
    Caption,
    Footnote,
    Endnote,
    TextBox,
    FormulaLinear,
    AltText,
    /// Synthetic framing emitted during table serialization (`| `, ` | `, ` |`);
    /// never counts as verbatim document text (D04).
    SyntheticSeparator,
}

impl WordFieldOrigin {
    /// True only when exact substring matches in this field count as verbatim document text hits.
    #[must_use]
    pub const fn allows_verbatim_matched_pages(self) -> bool {
        matches!(
            self,
            Self::Body
                | Self::Heading
                | Self::TableCell
                | Self::Caption
                | Self::Footnote
                | Self::Endnote
                | Self::TextBox
        )
    }
}

/// A half-open UTF-8 interval inside an entity's canonical Word text mapped to its
/// source block ID, semantic origin, and local page localization.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WordSourcePart {
    pub range: Range<usize>,
    pub block_id: u32,
    pub origin: WordFieldOrigin,
    pub location: LocalPageLocation,
}

/// Physical/logical selection stored on `Range::Word(Arc<WordRange>)`.
///
/// Includes `unit_ordinal` so distinct entities remain uniquely addressable by `EntityId`
/// even when pagination is `Unavailable`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WordRange {
    pub unit_ordinal: u32,
    pub pages: PageLocateAggregate,
}

impl WordRange {
    pub(crate) fn validate(&self) -> EngineResult<()> {
        self.pages.validate()
    }
}

/// Provenance map stored once alongside a Word text entity.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WordSourceMap {
    /// Byte offset of this entity inside the transient assembled document text.
    pub document_start: usize,
    pub text_len: usize,
    pub document_pagination: WordDocumentPaginationStatus,
    pub parts: Vec<WordSourcePart>,
}

impl WordSourceMap {
    /// Resolve an entity-local UTF-8 byte span into a lossless [`WordLocateOutcome`].
    ///
    /// Proper sub-spans of a multi-page atomic `VerifiedSpan` are conservatively downgraded to
    /// `CoarseEvidenceOnly` (D02). Call [`Self::locate_in_text`] whenever entity text is available
    /// so intra-paragraph whitespace selections also yield `NoTextEvidence`.
    pub(crate) fn locate(&self, range: Range<usize>) -> EngineResult<WordLocateOutcome> {
        self.locate_internal(None, range, false)
    }

    /// Resolve an entity-local UTF-8 byte span with entity text for whitespace-only detection (D02).
    pub(crate) fn locate_in_text(
        &self,
        text: &str,
        range: Range<usize>,
    ) -> EngineResult<WordLocateOutcome> {
        self.locate_internal(Some(text), range, false)
    }

    /// Resolve a set of entity-local UTF-8 spans without filling gaps between windows.
    #[cfg(test)]
    pub(crate) fn locate_many(
        &self,
        spans: impl IntoIterator<Item = Range<usize>>,
    ) -> EngineResult<WordLocateOutcome> {
        let mut combined: Option<PageLocateAggregate> = None;
        for span in spans {
            if let WordLocateOutcome::Located(agg) = self.locate(span)? {
                match combined.as_mut() {
                    Some(existing) => existing.merge(&agg),
                    None => combined = Some(agg),
                }
            }
        }
        Ok(combined.map_or(WordLocateOutcome::NoTextEvidence, WordLocateOutcome::Located))
    }

    /// Locate a lexical/FTS match span while respecting semantic [`WordFieldOrigin`]:
    /// - `SyntheticSeparator` produces `NoTextEvidence` (D04).
    /// - `FormulaLinear` / `AltText` downgrade to coarse evidence pages (v2.2 §7.1).
    /// - Proper sub-spans of multi-page atomic `VerifiedSpan` downgrade to `CoarseEvidenceOnly` (D02).
    #[cfg(test)]
    pub(crate) fn locate_for_match(&self, range: Range<usize>) -> EngineResult<WordLocateOutcome> {
        self.locate_internal(None, range, true)
    }

    /// Text-aware variant of [`Self::locate_for_match`] catching intra-paragraph whitespace selections (D02).
    pub(crate) fn locate_for_match_in_text(
        &self,
        text: &str,
        range: Range<usize>,
    ) -> EngineResult<WordLocateOutcome> {
        self.locate_internal(Some(text), range, true)
    }

    fn locate_internal(
        &self,
        text: Option<&str>,
        range: Range<usize>,
        for_match: bool,
    ) -> EngineResult<WordLocateOutcome> {
        if range.start > range.end || range.end > self.text_len {
            return Err(EngineError::invalid_argument(
                "invalid Word source selection",
            ));
        }
        if range.start == range.end {
            return Ok(WordLocateOutcome::NoTextEvidence);
        }
        if let Some(full_text) = text {
            if full_text.len() != self.text_len
                || !full_text.is_char_boundary(range.start)
                || !full_text.is_char_boundary(range.end)
            {
                return Err(EngineError::invalid_argument(
                    "invalid Word source text selection",
                ));
            }
            if full_text[range.clone()].trim().is_empty() {
                return Ok(WordLocateOutcome::NoTextEvidence);
            }
        }
        let mut combined: Option<PageLocateAggregate> = None;
        for part in &self.parts {
            if part.range.start >= range.end || range.start >= part.range.end {
                continue;
            }
            // Skip synthetic table framing separators so they neither fabricate matched pages nor
            // pollute unavailability reasons of neighboring real cells (D04).
            if part.origin == WordFieldOrigin::SyntheticSeparator {
                continue;
            }
            if let Some(full_text) = text {
                let ov_start = range.start.max(part.range.start);
                let ov_end = range.end.min(part.range.end);
                if ov_start >= ov_end || full_text[ov_start..ov_end].trim().is_empty() {
                    continue;
                }
            }
            let covers_full_part = range.start <= part.range.start && range.end >= part.range.end;
            let effective_loc = match &part.location {
                // Proper sub-span hitting an atomic multi-page VerifiedSpan cannot prove which
                // single page the sub-span landed on -> downgrade to CoarseEvidenceOnly (D02)!
                LocalPageLocation::VerifiedSpan { pages, .. }
                    if pages.len() > 1 && !covers_full_part =>
                {
                    LocalPageLocation::CoarseEvidenceOnly {
                        pages: pages.clone(),
                        reason: WordPageUnavailableReason::LocalAlignmentFailed,
                    }
                }
                other => other.clone(),
            };
            let agg = if for_match && !part.origin.allows_verbatim_matched_pages() {
                effective_loc.to_aggregate().into_coarse_only()
            } else {
                effective_loc.to_aggregate()
            };
            match combined.as_mut() {
                Some(existing) => existing.merge(&agg),
                None => combined = Some(agg),
            }
        }
        Ok(combined.map_or(WordLocateOutcome::NoTextEvidence, WordLocateOutcome::Located))
    }

    pub(crate) fn validate(&self, text: &str) -> EngineResult<()> {
        if self.text_len != text.len()
            || self.document_start.checked_add(self.text_len).is_none()
            || self.parts.is_empty()
        {
            return Err(EngineError::invalid_argument(
                "invalid Word text source map",
            ));
        }
        let mut previous_end = 0;
        for part in &self.parts {
            let range = &part.range;
            if range.start < previous_end
                || range.start >= range.end
                || range.end > text.len()
                || !text.is_char_boundary(range.start)
                || !text.is_char_boundary(range.end)
            {
                return Err(EngineError::invalid_argument("invalid Word source part"));
            }
            part.location.validate()?;
            if !text[previous_end..range.start].trim().is_empty() {
                return Err(EngineError::invalid_argument(
                    "Word text is missing provenance",
                ));
            }
            previous_end = range.end;
        }
        if !text[previous_end..].trim().is_empty() {
            return Err(EngineError::invalid_argument(
                "Word text is missing provenance",
            ));
        }
        Ok(())
    }
}

/// Kind of embedded visual media extracted from a Word document.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WordMediaKind {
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

/// Persisted file-level descriptor of one concrete image or formula occurrence in a document.
///
/// Decoupled from content-addressed blob storage so identical embedded resources deduplicate
/// on disk while each occurrence retains its own caption, section, and page localization.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MediaOccurrence {
    pub occurrence_id: String,
    pub kind: WordMediaKind,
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
    pub location: LocalPageLocation,
    pub render_status: MediaRenderStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_part: Option<String>,
}

/// Lightweight persisted reference stored inside `Content::MediaRef` (zero inline bytes!).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MediaEntityRef {
    pub occurrence_id: String,
    pub kind: WordMediaKind,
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

fn validate_page_list(pages: &[u32]) -> EngineResult<()> {
    if pages.is_empty() {
        return Err(EngineError::invalid_argument(
            "Word page list must be non-empty",
        ));
    }
    let mut prev = 0u32;
    for &p in pages {
        if p == 0 || p <= prev {
            return Err(EngineError::invalid_argument(
                "Word pages must be strictly increasing one-based numbers",
            ));
        }
        prev = p;
    }
    Ok(())
}

fn push_unique_reason(
    out: &mut Vec<WordPageUnavailableReason>,
    reason: WordPageUnavailableReason,
) {
    if !out.contains(&reason) {
        out.push(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_mixed_aggregation_preserves_verified_coarse_and_unavailable() {
        let map = WordSourceMap {
            document_start: 0,
            text_len: 11,
            document_pagination: WordDocumentPaginationStatus::Verified {
                page_count: 10,
                backend: "libreoffice-pdf".to_owned(),
            },
            parts: vec![
                WordSourcePart {
                    range: 0..3,
                    block_id: 1,
                    origin: WordFieldOrigin::Body,
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![8],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
                WordSourcePart {
                    range: 4..7,
                    block_id: 2,
                    origin: WordFieldOrigin::Body,
                    location: LocalPageLocation::CoarseEvidenceOnly {
                        pages: vec![9, 10],
                        reason: WordPageUnavailableReason::LocalAlignmentFailed,
                    },
                },
                WordSourcePart {
                    range: 8..11,
                    block_id: 3,
                    origin: WordFieldOrigin::Body,
                    location: LocalPageLocation::Unavailable {
                        reason: WordPageUnavailableReason::FloatingUnlocated,
                    },
                },
            ],
        };
        map.validate("aaa bbb ccc").expect("valid word source map");

        // T04 mixed case: exact [8] + coarse [9, 10] + unavailable => Incomplete!
        let outcome = map.locate(0..11).expect("locate all");
        assert_eq!(
            outcome,
            WordLocateOutcome::Located(PageLocateAggregate {
                verified_pages: vec![8],
                coarse_evidence_pages: vec![9, 10],
                completeness: WordPageCompleteness::Incomplete,
                unavailable_reasons: vec![
                    WordPageUnavailableReason::LocalAlignmentFailed,
                    WordPageUnavailableReason::FloatingUnlocated,
                ],
            })
        );

        // Pure whitespace gap or empty span => NoTextEvidence (never borrows adjacent page!).
        assert_eq!(
            map.locate(3..4).expect("whitespace gap"),
            WordLocateOutcome::NoTextEvidence
        );
        assert_eq!(
            map.locate(0..0).expect("empty span"),
            WordLocateOutcome::NoTextEvidence
        );

        // Vector/visual coarse downgrade clears verified_pages.
        let coarse = map
            .locate(0..3)
            .expect("locate part 1")
            .into_aggregate()
            .into_coarse_only();
        assert!(coarse.verified_pages.is_empty());
        assert_eq!(coarse.coarse_evidence_pages, vec![8]);
        assert_eq!(coarse.completeness, WordPageCompleteness::Complete);
    }

    #[test]
    fn non_verbatim_field_origin_never_produces_verified_matched_pages() {
        let map = WordSourceMap {
            document_start: 0,
            text_len: 7,
            document_pagination: WordDocumentPaginationStatus::Verified {
                page_count: 5,
                backend: "libreoffice-pdf".to_owned(),
            },
            parts: vec![WordSourcePart {
                range: 0..7,
                block_id: 1,
                origin: WordFieldOrigin::FormulaLinear,
                location: LocalPageLocation::VerifiedSpan {
                    pages: vec![4],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            }],
        };
        map.validate("a/b + c").expect("valid");
        let matched = map.locate_for_match(0..7).expect("locate match");
        assert_eq!(
            matched,
            WordLocateOutcome::Located(PageLocateAggregate {
                verified_pages: vec![],
                coarse_evidence_pages: vec![4],
                completeness: WordPageCompleteness::Complete,
                unavailable_reasons: vec![],
            })
        );
    }

    #[test]
    fn d02_proper_subspan_intra_para_whitespace_and_same_page_overlap_are_lossless() {
        let text = "word1   word2 tail";
        let map = WordSourceMap {
            document_start: 0,
            text_len: text.len(),
            document_pagination: WordDocumentPaginationStatus::Verified {
                page_count: 10,
                backend: "mock".to_owned(),
            },
            parts: vec![
                WordSourcePart {
                    range: 0..13, // "word1   word2" as atomic 2-page VerifiedSpan([8, 9])
                    block_id: 1,
                    origin: WordFieldOrigin::Body,
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![8, 9],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
                WordSourcePart {
                    range: 14..18, // "tail" on verified [8]
                    block_id: 2,
                    origin: WordFieldOrigin::Body,
                    location: LocalPageLocation::VerifiedSpan {
                        pages: vec![8],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                },
            ],
        };
        map.validate(text).expect("valid map");

        // 1. Intra-paragraph whitespace slice ("   " at 5..8) -> NoTextEvidence!
        assert_eq!(
            map.locate_in_text(text, 5..8).expect("whitespace"),
            WordLocateOutcome::NoTextEvidence
        );

        // 2. Proper sub-span ("word1" at 0..5) hitting multi-page VerifiedSpan([8, 9]) -> CoarseEvidenceOnly!
        assert_eq!(
            map.locate_in_text(text, 0..5).expect("subspan"),
            WordLocateOutcome::Located(PageLocateAggregate {
                verified_pages: vec![],
                coarse_evidence_pages: vec![8, 9],
                completeness: WordPageCompleteness::Complete,
                unavailable_reasons: vec![WordPageUnavailableReason::LocalAlignmentFailed],
            })
        );

        // 3. Full coverage of atomic part (0..13) preserves VerifiedSpan([8, 9]).
        assert_eq!(
            map.locate_in_text(text, 0..13).expect("full part"),
            WordLocateOutcome::Located(PageLocateAggregate {
                verified_pages: vec![8, 9],
                coarse_evidence_pages: vec![],
                completeness: WordPageCompleteness::Complete,
                unavailable_reasons: vec![],
            })
        );

        // 4. Merging verified [8] + coarse [8, 9] preserves page 8 in BOTH independent dimensions!
        let mut agg = map.locate_in_text(text, 14..18).expect("p8").into_aggregate();
        let coarse = map.locate_in_text(text, 0..5).expect("coarse").into_aggregate();
        agg.merge(&coarse);
        assert_eq!(agg.verified_pages, vec![8]);
        assert_eq!(agg.coarse_evidence_pages, vec![8, 9]);
    }
}
