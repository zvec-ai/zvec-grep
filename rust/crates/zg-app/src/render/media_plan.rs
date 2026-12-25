//! Unified response-level media attachment planner shared by CLI and MCP presentation (S08 / T16 / T17 / T26).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    io::{self, Write},
};

use zg_engine::api::context::{
    ContextResult,
    result::{ContextItem, ContextMediaItem, MediaKind, MediaRenderStatus},
};

use crate::{
    preview::BoundedLine,
    theme::{StatusTheme, clean},
};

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
    /// Deduplicated against an earlier media reference `M{target_index}` (same `blob_sha256`) in this response.
    Deduplicated { target_index: usize },
    /// Available on demand via signed `handle` when inline image blocks are not rendered.
    AvailableByHandle { index: usize },
    /// Omitted from inline delivery with an explicit reason.
    Omitted { reason: String },
}

/// One planned media occurrence entry in a response-level [`MediaDeliveryPlan`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannedMediaEntry {
    /// Response-wide media reference M1..MN, independent of inline attachment order.
    pub index: Option<usize>,
    pub status: MediaDeliveryStatus,
}

/// Response-level media delivery plan ensuring unified M1..MN numbering, cross-hit blob
/// deduplication, and consistent inline/omitted wording across CLI and MCP (S08).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MediaDeliveryPlan {
    entries: BTreeMap<(usize, usize, usize), PlannedMediaEntry>,
    repeated_handles: BTreeSet<(usize, usize, usize)>,
    root: std::path::PathBuf,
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

    /// Build the shared plan for CLI references, exports and MCP responses:
    /// assigns unified global M1..MN across all hits/groups and deduplicates by `blob_sha256`.
    #[must_use]
    pub fn for_text_output(result: &ContextResult) -> Self {
        let mut plan = Self {
            root: result.root.clone(),
            ..Self::default()
        };
        let mut seen_handles = HashSet::new();
        let mut seen_blobs: HashMap<&str, usize> = HashMap::new();
        let mut next_index = 1usize;

        for (group_idx, item_idx, media_idx, _, media) in Self::iter_result_media(result) {
            let entry = if let MediaRenderStatus::Failed { reason } = &media.render_status {
                PlannedMediaEntry {
                    index: None,
                    status: MediaDeliveryStatus::Omitted {
                        reason: format!("render failed: {reason}"),
                    },
                }
            } else if let MediaRenderStatus::Skipped { reason } = &media.render_status {
                PlannedMediaEntry {
                    index: None,
                    status: MediaDeliveryStatus::Omitted {
                        reason: format!("render skipped: {reason}"),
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
                    seen_blobs.insert(sha, index);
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
            if entry.index.is_some()
                && let Some(handle) = media.handle.as_deref()
                && !seen_handles.insert(handle)
            {
                plan.repeated_handles
                    .insert((group_idx, item_idx, media_idx));
            }
            plan.insert(group_idx, item_idx, media_idx, entry);
        }

        plan
    }

    /// Update the delivery state without changing the reference printed at the source anchor.
    pub fn set_status(&mut self, key: (usize, usize, usize), status: MediaDeliveryStatus) {
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.status = status;
        }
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
            let key = (group_idx, item_idx, media_idx);
            if let Some(delivery) = self.entries.get(&key) {
                let with_handle = !self.repeated_handles.contains(&key);
                write_media_line(
                    writer,
                    entry,
                    delivery,
                    indent,
                    theme,
                    with_handle,
                    &self.root,
                )?;
            }
        }
        Ok(())
    }
}

/// Only decorate the final visible text. Source offsets, highlights and page
/// evidence are all computed against the original entity.
#[derive(Default)]
pub(super) struct MediaMarkers {
    anchored: BTreeMap<usize, String>,
    pub related: String,
}

impl MediaMarkers {
    pub fn new(
        media: &[ContextMediaItem],
        plan: Option<&MediaDeliveryPlan>,
        (group, item): (usize, usize),
    ) -> Self {
        let mut markers = Self::default();
        let Some(plan) = plan else { return markers };
        for (i, occurrence) in media.iter().enumerate() {
            let Some(index) = plan.get(group, item, i).and_then(|entry| entry.index) else {
                continue;
            };
            let kind = media_kind(occurrence.kind);
            let target = match occurrence.anchor_byte_offset {
                Some(offset) => markers.anchored.entry(offset).or_default(),
                None => &mut markers.related,
            };
            if !target.is_empty() {
                target.push(' ');
            }
            let _ = write!(target, "[{kind}:M{index}]");
        }
        markers
    }

    pub fn decorate(&self, line: &mut BoundedLine, start: usize) {
        if self.anchored.is_empty() {
            return;
        }
        let first = start + line.visible_in_line.start;
        let last = start + line.visible_in_line.end;
        let prefix = if line.truncated_before {
            "...".len()
        } else {
            0
        };
        let mut out = String::new();
        let mut cursor = 0;
        for (&offset, marker) in self.anchored.range(first..=last) {
            if (offset == last && line.truncated_after)
                || (offset == first && line.truncated_before)
            {
                continue;
            }
            let at = prefix + (offset - first);
            if !line.text.is_char_boundary(at) {
                continue;
            }
            out.push_str(&line.text[cursor..at]);
            out.push_str(marker);
            cursor = at;
        }
        if !out.is_empty() {
            out.push_str(&line.text[cursor..]);
            line.text = out;
        }
    }
}

fn media_kind(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image",
        MediaKind::Formula => "formula",
    }
}

fn write_media_line(
    writer: &mut impl Write,
    media: &ContextMediaItem,
    entry: &PlannedMediaEntry,
    indent: &str,
    theme: StatusTheme,
    with_handle: bool,
    root: &std::path::Path,
) -> io::Result<()> {
    let kind = media_kind(media.kind);
    let desc = media
        .caption
        .as_deref()
        .or(media.formula_label.as_deref())
        .or(media.alt_text.as_deref())
        .or(media.title.as_deref())
        .or(media.formula_linear.as_deref())
        .unwrap_or("");
    let desc_part = if desc.is_empty() {
        String::new()
    } else {
        format!(
            " {}",
            clean(desc).split_whitespace().collect::<Vec<_>>().join(" ")
        )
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
    let label = entry
        .index
        .map_or_else(|| "unavailable".into(), |i| format!("M{i}"));
    write!(
        writer,
        "{indent}{} {label} [{kind}] {}{desc_part}",
        theme.metadata_label("media:"),
        media.occurrence_id
    )?;
    if let Some(mime) = &media.mime {
        write!(writer, " {mime}")?;
    }
    if let (Some(w), Some(h)) = (media.width, media.height) {
        write!(writer, " {w}x{h}")?;
    }
    if let Some(size) = media.byte_size {
        write!(writer, " {size} bytes")?;
    }
    if let Some(pages) = pages {
        write!(writer, " (pages: {pages})")?;
    }
    match &entry.status {
        MediaDeliveryStatus::Attached {
            index,
            width,
            height,
            byte_size,
            resized,
        } => {
            write!(
                writer,
                " (attached #{index}, {width}x{height}, {byte_size} bytes, resized={resized})"
            )?;
        }
        MediaDeliveryStatus::Deduplicated { target_index } => {
            write!(writer, " (deduplicated -> M{target_index})")?;
        }
        MediaDeliveryStatus::AvailableByHandle { .. } => {}
        MediaDeliveryStatus::Omitted { reason } => write!(writer, " (omitted: {})", clean(reason))?,
    }
    if with_handle
        && entry.index.is_some()
        && let Some(handle) = &media.handle
    {
        if let Some(owner) = media
            .workspace_root
            .as_deref()
            .filter(|owner| *owner != root)
        {
            write!(writer, " root={}", clean(&owner.display().to_string()))?;
        }
        write!(writer, " handle={handle}")?;
    }
    writeln!(writer)
}
