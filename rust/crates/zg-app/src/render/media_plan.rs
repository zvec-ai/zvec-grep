//! Unified response-level media attachment planner shared by CLI and MCP presentation (S08 / T16 / T17 / T26).

use std::{
    collections::{BTreeMap, HashMap},
    io::{self, Write},
};

use zg_engine::api::context::{
    ContextResult,
    result::{ContextItem, ContextMediaItem, MediaRenderStatus, WordMediaKind},
};

use crate::theme::StatusTheme;

use super::compact::{format_word_pages, has_actionable_page_unavailable_reasons};

/// Planned delivery disposition for a single media occurrence in a search response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MediaDeliveryStatus {
    /// Attached inline in the same response (e.g. MCP `ContentBlock::Image`) as global `#index` (1-based).
    Attached {
        index: usize,
        width: u32,
        height: u32,
        byte_size: u64,
        resized: bool,
    },
    /// Deduplicated against an earlier image `#target_index` (same `blob_sha256`) in this response.
    Deduplicated { target_index: usize },
    /// Available on demand via signed `handle` when inline image blocks are not rendered.
    AvailableByHandle { index: usize },
    /// Omitted from inline delivery with an explicit reason.
    Omitted { reason: String },
}

/// One planned media occurrence entry in a response-level [`MediaDeliveryPlan`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannedMediaEntry {
    /// Global 1-based `#N` identifier across the full response when assigned.
    pub index: Option<usize>,
    pub status: MediaDeliveryStatus,
}

/// Response-level media delivery plan ensuring unified `#1..#N` numbering, cross-hit blob
/// deduplication, and consistent inline/omitted wording across CLI and MCP (S08).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MediaDeliveryPlan {
    entries: BTreeMap<(usize, usize, usize), PlannedMediaEntry>,
}

impl MediaDeliveryPlan {
    /// Create an empty plan to be populated before formatting.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the planned disposition for `(group_idx, item_idx, media_idx)`.
    pub fn insert(
        &mut self,
        group_idx: usize,
        item_idx: usize,
        media_idx: usize,
        entry: PlannedMediaEntry,
    ) {
        self.entries.insert((group_idx, item_idx, media_idx), entry);
    }

    /// Look up the planned disposition for `(group_idx, item_idx, media_idx)`.
    #[must_use]
    pub fn get(
        &self,
        group_idx: usize,
        item_idx: usize,
        media_idx: usize,
    ) -> Option<&PlannedMediaEntry> {
        self.entries.get(&(group_idx, item_idx, media_idx))
    }

    /// Iterate all media occurrences across a [`ContextResult`] in canonical display order:
    /// `(group_idx, item_idx, media_idx, item, media)`.
    ///
    /// When `result.group_results` is empty, `group_idx` is `0` and items come from `result.items`.
    #[must_use]
    pub fn iter_result_media(
        result: &ContextResult,
    ) -> Vec<(usize, usize, usize, &ContextItem, &ContextMediaItem)> {
        let mut out = Vec::new();
        if result.group_results.is_empty() {
            for (item_idx, item) in result.items.iter().enumerate() {
                for (media_idx, media) in item.media.iter().enumerate() {
                    out.push((0, item_idx, media_idx, item, media));
                }
            }
        } else {
            for (group_idx, group) in result.group_results.iter().enumerate() {
                for (item_idx, item) in group.items.iter().enumerate() {
                    for (media_idx, media) in item.media.iter().enumerate() {
                        out.push((group_idx, item_idx, media_idx, item, media));
                    }
                }
            }
        }
        out
    }

    /// Build a text-mode plan for MCP handles or explicit CLI media export:
    /// assigns unified global `#1..#N` across all hits/groups and deduplicates by `blob_sha256`.
    #[must_use]
    pub fn for_text_output(result: &ContextResult) -> Self {
        let mut plan = Self::new();
        let mut seen_blobs: HashMap<String, usize> = HashMap::new();
        let mut next_index = 1usize;

        for (group_idx, item_idx, media_idx, _, media) in Self::iter_result_media(result) {
            let entry = if let MediaRenderStatus::Failed { reason } = &media.render_status {
                PlannedMediaEntry {
                    index: None,
                    status: MediaDeliveryStatus::Omitted {
                        reason: format!("render failed: {reason}"),
                    },
                }
            } else if media.handle.is_none() {
                PlannedMediaEntry {
                    index: None,
                    status: MediaDeliveryStatus::Omitted {
                        reason: "media handle unavailable".to_owned(),
                    },
                }
            } else if let Some(sha) = media.blob_sha256.as_deref() {
                if let Some(&target_index) = seen_blobs.get(sha) {
                    PlannedMediaEntry {
                        index: Some(target_index),
                        status: MediaDeliveryStatus::Deduplicated { target_index },
                    }
                } else {
                    let index = next_index;
                    next_index += 1;
                    seen_blobs.insert(sha.to_owned(), index);
                    PlannedMediaEntry {
                        index: Some(index),
                        status: MediaDeliveryStatus::AvailableByHandle { index },
                    }
                }
            } else {
                let index = next_index;
                next_index += 1;
                PlannedMediaEntry {
                    index: Some(index),
                    status: MediaDeliveryStatus::AvailableByHandle { index },
                }
            };
            plan.insert(group_idx, item_idx, media_idx, entry);
        }

        plan
    }

    pub(super) fn write_lines(
        &self,
        writer: &mut impl Write,
        media: &[ContextMediaItem],
        (group_idx, item_idx): (usize, usize),
        indent: &str,
        theme: StatusTheme,
    ) -> io::Result<()> {
        for (media_idx, entry) in media.iter().enumerate() {
            let index = media_idx + 1;
            let fallback = PlannedMediaEntry {
                index: Some(index),
                status: MediaDeliveryStatus::AvailableByHandle { index },
            };
            let delivery = self
                .get(group_idx, item_idx, media_idx)
                .unwrap_or(&fallback);
            write_media_line(writer, entry, delivery, indent, theme)?;
        }
        Ok(())
    }
}

fn write_media_line(
    writer: &mut impl Write,
    media: &ContextMediaItem,
    entry: &PlannedMediaEntry,
    indent: &str,
    theme: StatusTheme,
) -> io::Result<()> {
    let kind = match media.kind {
        WordMediaKind::Image => "image",
        WordMediaKind::Formula => "formula",
    };
    let desc = media
        .caption
        .as_deref()
        .or(media.formula_label.as_deref())
        .or(media.alt_text.as_deref())
        .or(media.formula_linear.as_deref())
        .unwrap_or("");
    let desc_part = if desc.is_empty() {
        String::new()
    } else {
        format!(" {desc}")
    };
    let pages: Option<String> = match &media.location {
        zg_engine::api::context::result::MediaLocation::Word(loc) => {
            let agg = loc.to_aggregate();
            if !agg.verified_pages.is_empty()
                || !agg.coarse_evidence_pages.is_empty()
                || has_actionable_page_unavailable_reasons(&agg.unavailable_reasons)
            {
                Some(format_word_pages(
                    &agg.verified_pages,
                    &agg.coarse_evidence_pages,
                    agg.completeness,
                    &agg.unavailable_reasons,
                ))
            } else {
                None
            }
        }
        zg_engine::api::context::result::MediaLocation::Unavailable { reason } => {
            Some(format!("unavailable ({reason})"))
        }
    };
    let pages_inline = pages
        .as_deref()
        .map_or_else(String::new, |p| format!(", pages: {p}"));
    let pages_paren = pages
        .as_deref()
        .map_or_else(String::new, |p| format!(" (pages: {p})"));
    let handle_tail = media
        .handle
        .as_deref()
        .map_or_else(String::new, |h| format!(" handle={h}"));

    match &entry.status {
        MediaDeliveryStatus::Attached {
            index,
            width,
            height,
            byte_size,
            resized,
        } => writeln!(
            writer,
            "{indent}{} #{index} [{kind}] {}{desc_part} ({width}x{height}, {byte_size} bytes, resized: {resized}{pages_inline}) (attached){handle_tail}",
            theme.metadata_label("media:"),
            media.occurrence_id,
        ),
        MediaDeliveryStatus::Deduplicated { target_index } => writeln!(
            writer,
            "{indent}{} #{target_index} [{kind}] {}{desc_part}{pages_paren} (deduplicated -> #{target_index}){handle_tail}",
            theme.metadata_label("media:"),
            media.occurrence_id,
        ),
        MediaDeliveryStatus::AvailableByHandle { index } => writeln!(
            writer,
            "{indent}{} #{index} [{kind}] {}{desc_part}{pages_paren} (use --export-media, --media, or zvec_grep_read_media){handle_tail}",
            theme.metadata_label("media:"),
            media.occurrence_id,
        ),
        MediaDeliveryStatus::Omitted { reason } => writeln!(
            writer,
            "{indent}{} [{kind}] {}{desc_part}{pages_paren} (omitted: {reason}){handle_tail}",
            theme.metadata_label("media:"),
            media.occurrence_id,
        ),
    }
}
