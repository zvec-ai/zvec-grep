//! The original compact per-hit layout used within each query group.

use std::io::{self, Write};

use zg_engine::api::context::result::{
    ContentRange, ContextItem, ContextItemStatus, EntityMetadata, WordPageCompleteness,
    WordPageUnavailableReason,
};

use crate::{
    OutputOptions, PreviewMode, highlight::QueryHighlighter, output_path,
    preview::short_source_line, theme::StatusTheme,
};

pub(super) fn write_items(
    writer: &mut impl Write,
    items: &[ContextItem],
    query: &str,
    options: OutputOptions,
    theme: StatusTheme,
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
        write_item_preview(writer, item, options, &highlighter, theme)?;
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

#[allow(clippy::too_many_lines)]
pub(super) fn write_item_preview(
    writer: &mut impl Write,
    item: &ContextItem,
    options: OutputOptions,
    highlighter: &QueryHighlighter,
    theme: StatusTheme,
) -> io::Result<()> {
    if options.workspace_status != crate::WorkspaceStatus::Hidden
        && item.status == ContextItemStatus::PossiblyStale
    {
        writeln!(writer, "{} possibly_stale", theme.metadata_label("status:"))?;
    }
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
    let short = options.preview == PreviewMode::Short;
    let max_lines = if short { 10 } else { usize::MAX };
    let first = item.content_range.start_line();
    let lines: Vec<_> = item.content.lines().collect();
    let anchor = crate::preview::pdf_excerpt_position(item)
        .map_or_else(
            || {
                item.excerpt_range
                    .as_ref()
                    .unwrap_or(&item.range)
                    .start_line()
                    .zip(first)
                    .map_or(0, |(matched, first)| matched.saturating_sub(first))
            },
            |(line, _)| line,
        )
        .min(lines.len().saturating_sub(1));
    let from = if short {
        let matched_lines = crate::preview::pdf_excerpt_lines(item)
            .map(|range| range.len())
            .or_else(|| {
                item.excerpt_range
                    .as_ref()
                    .and_then(ContentRange::line_count)
            })
            .unwrap_or(1);
        // Surrounding context must not displace fragment lines within the limit.
        let before = 3.min(max_lines.saturating_sub(matched_lines));
        anchor.saturating_sub(before)
    } else {
        0
    };
    if short && from > 0 && first.is_none() {
        writeln!(writer, "  …")?;
    }
    for (offset, line) in lines.iter().enumerate().skip(from).take(max_lines) {
        let line = if short {
            short_source_line(item, offset, line)
        } else {
            (*line).to_owned()
        };
        let line = highlighter.highlight(&line);
        if let Some(first) = first {
            writeln!(writer, "  {}: {line}", first + offset)?;
        } else {
            writeln!(writer, "  {line}")?;
        }
    }
    if short && lines.len() > from + max_lines {
        writeln!(writer, "  …")?;
    }
    for (idx, media) in item.media.iter().enumerate() {
        let kind = match media.kind {
            zg_engine::api::context::result::WordMediaKind::Image => "image",
            zg_engine::api::context::result::WordMediaKind::Formula => "formula",
        };
        let desc = media
            .caption
            .as_deref()
            .or(media.formula_label.as_deref())
            .or(media.alt_text.as_deref())
            .or(media.formula_linear.as_deref())
            .unwrap_or("");
        let handle_hint = media
            .handle
            .as_deref()
            .map_or_else(String::new, |h| format!(" handle={h}"));
        writeln!(
            writer,
            "{} #{} [{kind}] {}{}{handle_hint} (media payload omitted; use --media or zvec_grep_read_media)",
            theme.metadata_label("media:"),
            idx + 1,
            media.occurrence_id,
            if desc.is_empty() {
                String::new()
            } else {
                format!(" {desc}")
            },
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
