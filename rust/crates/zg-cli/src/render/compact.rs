//! The original compact per-hit layout used within each query group.

use std::{
    collections::BTreeMap,
    io::{self, Write},
};

use zg_engine::api::context::result::{
    ContentRange, ContextItem, ContextItemStatus, EntityMetadata, WordPageCompleteness,
    WordPageUnavailableReason,
};

use crate::{
    OutputOptions, PreviewMode, highlight::QueryHighlighter, output_path,
    preview::compact_preview, theme::StatusTheme,
};

use super::media_plan::{
    MediaDeliveryPlan, MediaDeliveryStatus, PlannedMediaEntry, write_media_line,
};

/// Optional per-item structured truncation overrides applied BEFORE `preview_pages` projection
/// and media-line rendering so budgeted MCP/CLI outputs never emit stale `preview_pages` or
/// split media handles mid-token (S07 / S08).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CompactRenderOverrides {
    /// Per-item `(group_idx, item_idx)` cap on visible UTF-8 source bytes in compact preview.
    pub item_max_source_bytes: BTreeMap<(usize, usize), usize>,
    /// Per-item `(group_idx, item_idx)` cap on complete media lines rendered.
    pub item_max_media: BTreeMap<(usize, usize), usize>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write_items(
    writer: &mut impl Write,
    items: &[ContextItem],
    query: &str,
    options: OutputOptions,
    theme: StatusTheme,
    group_idx: usize,
    media_plan: Option<&MediaDeliveryPlan>,
    overrides: Option<&CompactRenderOverrides>,
) -> io::Result<()> {
    if items.is_empty() {
        return writeln!(writer, "No matches.");
    }
    let highlighter = QueryHighlighter::new(query, theme.color);
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            writeln!(writer)?;
        }
        let suffix = if matches!(item.range, ContentRange::Pdf { .. } | ContentRange::Word { .. }) {
            String::new()
        } else {
            format!(":{}", range_label(&item.range))
        };
        let header = format!(
            "#{} {}{}",
            item.rank,
            output_path(&item.relative_path).display(),
            suffix
        );
        if theme.color {
            writeln!(writer, "\x1b[1;36m{header}\x1b[0m")?;
        } else {
            writeln!(writer, "{header}")?;
        }
        write_item_preview_with_plan(
            writer,
            item,
            options,
            &highlighter,
            theme,
            group_idx,
            index,
            media_plan,
            overrides,
        )?;
        if options.trace {
            if let Some(score) = item.score {
                writeln!(writer, "{} {score:.4}", theme.metadata_label("score:"))?;
            }
            if let Some(trace) = &item.trace {
                writeln!(
                    writer,
                    "{} {}",
                    theme.metadata_label("trace:"),
                    serde_json::to_string(trace).map_err(io::Error::other)?
                )?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn write_item_preview(
    writer: &mut impl Write,
    item: &ContextItem,
    options: OutputOptions,
    highlighter: &QueryHighlighter,
    theme: StatusTheme,
) -> io::Result<()> {
    write_item_preview_with_plan(writer, item, options, highlighter, theme, 0, 0, None, None)
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(super) fn write_item_preview_with_plan(
    writer: &mut impl Write,
    item: &ContextItem,
    options: OutputOptions,
    highlighter: &QueryHighlighter,
    theme: StatusTheme,
    group_idx: usize,
    item_idx: usize,
    media_plan: Option<&MediaDeliveryPlan>,
    overrides: Option<&CompactRenderOverrides>,
) -> io::Result<()> {
    if options.workspace_status != crate::WorkspaceStatus::Hidden
        && item.status == ContextItemStatus::PossiblyStale
    {
        writeln!(writer, "{} possibly_stale", theme.metadata_label("status:"))?;
    }
    let short = options.preview == PreviewMode::Short;
    let first = item.content_range.start_line();
    let mut preview = compact_preview(item, short);
    if let Some(max_source_bytes) = overrides
        .and_then(|o| o.item_max_source_bytes.get(&(group_idx, item_idx)))
        .copied()
    {
        preview = preview.truncate_to_source_bytes(item, max_source_bytes);
    }
    let preview_truncated =
        preview.truncated_before || preview.truncated_after || preview.truncated_between_windows;
    match &item.range {
        ContentRange::Pdf { pages, .. } => {
            writeln!(
                writer,
                "{} {}",
                theme.metadata_label("pages:"),
                pages
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            )?;
        }
        ContentRange::Word {
            verified_pages,
            coarse_evidence_pages,
            completeness,
            unavailable_reasons,
            ..
        } => {
            writeln!(
                writer,
                "{} {}",
                theme.metadata_label("pages:"),
                format_word_pages(
                    verified_pages,
                    coarse_evidence_pages,
                    *completeness,
                    unavailable_reasons
                )
            )?;
            if preview_truncated
                && let Some(agg) = item.locate_preview_pages(&preview.visible_byte_spans)
            {
                writeln!(
                    writer,
                    "{} {}",
                    theme.metadata_label("preview_pages:"),
                    format_word_pages(
                        &agg.verified_pages,
                        &agg.coarse_evidence_pages,
                        agg.completeness,
                        &agg.unavailable_reasons,
                    )
                )?;
            }
        }
        _ => {}
    }
    if let Some(ContentRange::Word {
        verified_pages,
        coarse_evidence_pages,
        completeness,
        unavailable_reasons,
        ..
    }) = item.excerpt_range.as_ref()
    {
        if !verified_pages.is_empty() {
            writeln!(
                writer,
                "{} {}",
                theme.metadata_label("matched_pages:"),
                verified_pages
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            )?;
        }
        if !coarse_evidence_pages.is_empty() {
            writeln!(
                writer,
                "{} {}",
                theme.metadata_label("evidence_pages:"),
                coarse_evidence_pages
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            )?;
        }
        if *completeness != WordPageCompleteness::Complete && !unavailable_reasons.is_empty() {
            writeln!(
                writer,
                "{} {}",
                theme.metadata_label("page_note:"),
                format_unavailable_reasons(unavailable_reasons)
            )?;
        }
    }
    match &item.metadata {
        Some(EntityMetadata::Code(code)) => {
            if let Some(name) = &code.symbol_name {
                write!(writer, "{} ", theme.metadata_label("symbol:"))?;
                if let Some(kind) = code.symbol_type {
                    let kind = serde_json::to_value(kind).map_err(io::Error::other)?;
                    write!(writer, "[{}] ", kind.as_str().unwrap_or_default())?;
                }
                write!(writer, "{name}")?;
                if let Some(scope) = &code.scope {
                    write!(writer, " {} {scope}", theme.metadata_label("scope:"))?;
                }
                writeln!(writer)?;
            }
        }
        Some(EntityMetadata::Markdown(markdown))
            if !matches!(item.range, ContentRange::Pdf { .. }) =>
        {
            if let Some(heading) = &markdown.heading {
                writeln!(writer, "{} {heading}", theme.metadata_label("heading:"))?;
            }
            if let Some(level) = markdown.level {
                writeln!(writer, "{} {level}", theme.metadata_label("heading_level:"))?;
            }
            if let Some(scope) = &markdown.scope {
                writeln!(writer, "{} {scope}", theme.metadata_label("scope:"))?;
            }
        }
        Some(EntityMetadata::Word(word)) => {
            if let Some(section) = format_word_section(word.scope.as_deref(), word.heading.as_deref()) {
                writeln!(writer, "{} {section}", theme.metadata_label("section:"))?;
            }
        }
        Some(EntityMetadata::Markdown(_)) | None => {}
    }
    if item.embedding_truncated {
        writeln!(
            writer,
            "{} embedding_input_truncated",
            theme.metadata_label("note:")
        )?;
    }
    if short && preview.from > 0 && first.is_none() {
        writeln!(writer, "  …")?;
    }
    let mut prev_window: Option<usize> = None;
    for ((offset, bounded), meta) in preview.lines.iter().zip(preview.line_meta.iter()) {
        if prev_window.is_some_and(|w| w != meta.window_index) {
            writeln!(writer, "  …")?;
        }
        prev_window = Some(meta.window_index);
        let line = highlighter.highlight(&bounded.text);
        if let Some(first) = first {
            writeln!(writer, "  {}: {line}", first + offset)?;
        } else {
            writeln!(writer, "  {line}")?;
        }
    }
    if preview.lines_truncated_after {
        writeln!(writer, "  …")?;
    }
    let media_limit = overrides
        .and_then(|o| o.item_max_media.get(&(group_idx, item_idx)))
        .copied()
        .unwrap_or(item.media.len())
        .min(item.media.len());
    for (media_idx, media) in item.media.iter().enumerate().take(media_limit) {
        let fallback_entry = PlannedMediaEntry {
            index: Some(media_idx + 1),
            status: MediaDeliveryStatus::AvailableByHandle {
                index: media_idx + 1,
            },
        };
        let entry = media_plan
            .and_then(|plan| plan.get(group_idx, item_idx, media_idx))
            .unwrap_or(&fallback_entry);
        write_media_line(writer, media, entry, "", theme)?;
    }
    if item.media.len() > media_limit {
        let omitted = item.media.len() - media_limit;
        let noun = if omitted == 1 { "entry" } else { "entries" };
        writeln!(
            writer,
            "  [... {omitted} media {noun} omitted to fit serialized response budget]"
        )?;
    }
    Ok(())
}

#[must_use]
pub fn format_word_section(scope: Option<&str>, heading: Option<&str>) -> Option<String> {
    match (scope, heading) {
        (Some(s), Some(h)) => Some(format!("{} → {h}", s.replace("::", " → "))),
        (None, Some(h)) => Some(h.to_owned()),
        (Some(s), None) => Some(s.replace("::", " → ")),
        (None, None) => None,
    }
}

#[must_use]
pub fn format_word_pages(
    verified_pages: &[u32],
    coarse_evidence_pages: &[u32],
    completeness: WordPageCompleteness,
    unavailable_reasons: &[WordPageUnavailableReason],
) -> String {
    let join = |pages: &[u32]| {
        pages
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    if !verified_pages.is_empty() && coarse_evidence_pages.is_empty() {
        if completeness == WordPageCompleteness::Complete {
            return join(verified_pages);
        }
        return format!(
            "{} (incomplete: {})",
            join(verified_pages),
            format_unavailable_reasons(unavailable_reasons)
        );
    }
    if !verified_pages.is_empty() && !coarse_evidence_pages.is_empty() {
        return format!(
            "{} (evidence: {}; {})",
            join(verified_pages),
            join(coarse_evidence_pages),
            if completeness == WordPageCompleteness::Complete {
                "complete".to_owned()
            } else {
                format!(
                    "incomplete: {}",
                    format_unavailable_reasons(unavailable_reasons)
                )
            }
        );
    }
    if !coarse_evidence_pages.is_empty() {
        return format!(
            "evidence:{}",
            join(coarse_evidence_pages)
        );
    }
    format!(
        "unavailable ({})",
        format_unavailable_reasons(unavailable_reasons)
    )
}

#[must_use]
pub fn format_unavailable_reasons(reasons: &[WordPageUnavailableReason]) -> String {
    if reasons.is_empty() {
        return "unknown".to_owned();
    }
    reasons
        .iter()
        .map(|r| r.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

fn range_label(range: &ContentRange) -> String {
    if let ContentRange::Pdf { pages, .. } = range {
        return format!(
            "pages:{}",
            pages
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",")
        );
    }
    if let ContentRange::Word {
        verified_pages,
        coarse_evidence_pages,
        completeness,
        unavailable_reasons,
        ..
    } = range
    {
        return format!(
            "pages:{}",
            format_word_pages(
                verified_pages,
                coarse_evidence_pages,
                *completeness,
                unavailable_reasons
            )
        );
    }
    if let (Some(first), Some(last)) = (range.start_line(), range.last_line()) {
        return format!("{first}-{last}");
    }
    if let ContentRange::Byte {
        start_offset,
        end_offset,
    } = range
    {
        return format!("bytes:{start_offset}-{end_offset}");
    }
    "file".to_owned()
}
