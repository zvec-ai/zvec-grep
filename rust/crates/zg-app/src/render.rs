mod compact;
mod context;
mod media_plan;
mod word;
pub use compact::{
    CompactRenderOverrides, format_page_numbers_compact, format_unavailable_reasons,
    format_word_header_bracket, format_word_pages, format_word_section,
    has_actionable_page_unavailable_reasons,
};
pub use media_plan::{MediaDeliveryPlan, MediaDeliveryStatus, PlannedMediaEntry};
pub(crate) use word::write_fields as write_word_fields;

mod definitions;
mod relationships;

pub use definitions::write_definitions;
pub use relationships::write_relationships;

#[cfg(test)]
use crate::highlight::QueryHighlighter;
#[cfg(test)]
use compact::write_item_preview;
#[cfg(test)]
use zg_engine::api::context::result::{
    CodeMetadata, ContextItemStatus, EntityMetadata, MarkdownMetadata,
};

use std::{
    io::{self, Write},
    path::Path,
};

use zg_engine::api::context::{
    ContextResult,
    result::{ContentRange, ContextItem},
};
use zg_engine::api::info::DropResult;

use crate::{
    WorkspaceStatus,
    highlight::highlight_ranges,
    output_path,
    theme::{StatusTheme, clean},
};
use zg_engine::api::symbols::SymbolDefinition;

fn definition(symbol: &SymbolDefinition, theme: StatusTheme) -> String {
    definition_at(symbol, symbol.start_line, theme)
}

fn definition_at(
    symbol: &SymbolDefinition,
    lines: impl std::fmt::Display,
    theme: StatusTheme,
) -> String {
    let location = format!("{}:{lines}", output_path(&symbol.file_path).display());
    format!("{}  {}", clean(&symbol.name), theme.path(&clean(&location)))
}

/// Builds a human-readable summary when dropping an index cleans up a
/// registered external mapping with a missing source or missing storage.
#[must_use]
pub fn drop_cleanup_notice(root: &Path, result: &DropResult) -> Option<String> {
    if !result.removed_mapping {
        return None;
    }
    let resolved_root = output_path(result.root.as_deref().unwrap_or(root));
    let storage = result.storage_dir.as_deref().map(output_path);
    if result.missing_source {
        return Some(match storage {
            Some(storage) => format!(
                "Source directory '{}' does not exist. Removed its index path mapping. {} '{}'.",
                resolved_root.display(),
                if result.removed_data {
                    "Removed index data at"
                } else {
                    "No index data found at"
                },
                storage.display(),
            ),
            None => format!(
                "Source directory '{}' does not exist. Removed its index path mapping.",
                resolved_root.display(),
            ),
        });
    }
    if !result.removed_data {
        return Some(match storage {
            Some(storage) => format!(
                "Removed index path mapping for '{}'. No index data found at '{}'.",
                resolved_root.display(),
                storage.display(),
            ),
            None => format!(
                "Removed index path mapping for '{}'. No index data found.",
                resolved_root.display(),
            ),
        });
    }
    None
}

fn write_rg_context_result(
    mut writer: impl Write,
    result: &ContextResult,
    color: bool,
    target: ContextTarget,
) -> io::Result<()> {
    if result.items.is_empty() {
        writeln!(writer, "No matches.")?;
        return Ok(());
    }
    // Git matches already exclude LF. Keep every other byte,
    // including whitespace in the match or the final line of a context window.
    let revision = result
        .diagnostics
        .rg
        .as_ref()
        .is_some_and(|rg| rg.revision.is_some());
    let mut previous_path: Option<&Path> = None;
    for item in &result.items {
        if previous_path != Some(item.relative_path.as_path()) {
            if previous_path.is_some() {
                writeln!(writer)?;
            }
            writeln!(writer, "{}", rg_path_heading(&item.relative_path, revision))?;
            previous_path = Some(item.relative_path.as_path());
        }
        if matches!(item.range, ContentRange::Pdf { .. }) {
            write_pdf_rg_preview(&mut writer, item, color)?;
            continue;
        }
        if matches!(item.range, ContentRange::Word { .. }) {
            write_word_rg_preview(&mut writer, item, color, target)?;
            continue;
        }
        let content = if revision {
            item.content.as_str()
        } else {
            item.content.trim_end()
        };
        let content = if color {
            highlight_ranges(content, lexical_content_ranges(item))
        } else {
            content.into()
        };
        if let Some(first) = item.content_range.start_line() {
            writeln!(writer, "  {first}: {content}")?;
        } else {
            writeln!(writer, "  {content}")?;
        }
    }
    Ok(())
}

/// Escape invalid bytes in revision headings so different Git names remain distinct.
#[must_use]
pub fn rg_path_heading(path: &Path, revision: bool) -> String {
    let path = output_path(path);
    if !revision {
        return path.display().to_string();
    }
    // Reserve the opening quote for escaped paths, even when a real
    // filename happens to look exactly like an escaped heading.
    match path.to_str() {
        Some(text) if !text.starts_with('"') => text.to_owned(),
        _ => format!("\"{}\"", path.as_os_str().as_encoded_bytes().escape_ascii()),
    }
}

/// Writes one PDF lexical entity's fields and selected context windows.
///
/// # Errors
/// Returns the underlying writer error.
pub(crate) fn write_pdf_rg_preview(
    writer: &mut impl Write,
    item: &ContextItem,
    color: bool,
) -> io::Result<()> {
    let ContentRange::Pdf { pages, .. } = item.excerpt_range.as_ref().unwrap_or(&item.range) else {
        return Ok(());
    };
    writeln!(
        writer,
        "  pages: {}",
        pages
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    )?;
    if item.status == zg_engine::api::context::result::ContextItemStatus::PossiblyStale {
        writeln!(writer, "  status: possibly_stale")?;
    }
    for (index, (window, content)) in item.visible_content().enumerate() {
        let start = window.start;
        let end = window.end;
        if index > 0 {
            writeln!(writer, "    …")?;
        }
        let content = content.trim_end();
        let content = if color {
            highlight_ranges(
                content,
                lexical_content_ranges(item).filter_map(|(a, b)| {
                    let a = a.max(start);
                    let b = b.min(end);
                    (a < b).then_some((a.saturating_sub(start), b.saturating_sub(start)))
                }),
            )
        } else {
            content.into()
        };
        for line in content.lines() {
            writeln!(writer, "    {line}")?;
        }
    }
    Ok(())
}

/// Writes one Word (`.docx`) lexical entity's section, pages, and selected context windows (T06 / T17).
///
/// # Errors
/// Returns the underlying writer error.
pub(crate) fn write_word_rg_preview(
    writer: &mut impl Write,
    item: &ContextItem,
    color: bool,
    target: ContextTarget,
) -> io::Result<()> {
    let active_range = item.excerpt_range.as_ref().unwrap_or(&item.range);
    match target {
        ContextTarget::Cli { .. } => {
            write_word_fields(writer, item, active_range, StatusTheme { color })?;
        }
        ContextTarget::Mcp => writeln!(
            writer,
            "  {}",
            compact::format_word_header_bracket(item, active_range)
        )?,
    }
    if item.status == zg_engine::api::context::result::ContextItemStatus::PossiblyStale {
        writeln!(writer, "  status: possibly_stale")?;
    }
    let show_window_pages = item.content_windows.len() > 1;
    for (index, (window_range, window, content)) in item.visible_content_windows().enumerate() {
        let start = window.start;
        let end = window.end;
        if index > 0 {
            writeln!(writer, "    …")?;
        }
        if show_window_pages
            && let ContentRange::Word {
                verified_pages,
                coarse_evidence_pages,
                completeness,
                unavailable_reasons,
                ..
            } = window_range
            && (!verified_pages.is_empty() || !coarse_evidence_pages.is_empty())
        {
            writeln!(
                writer,
                "    [pages: {}]",
                compact::format_word_pages(
                    verified_pages,
                    coarse_evidence_pages,
                    *completeness,
                    unavailable_reasons
                )
            )?;
        }
        let content = content.trim_end();
        let content = if color {
            highlight_ranges(
                content,
                lexical_content_ranges(item).filter_map(|(a, b)| {
                    let a = a.max(start);
                    let b = b.min(end);
                    (a < b).then_some((a.saturating_sub(start), b.saturating_sub(start)))
                }),
            )
        } else {
            content.into()
        };
        for line in content.lines() {
            writeln!(writer, "    {line}")?;
        }
    }
    Ok(())
}

fn lexical_content_ranges(item: &ContextItem) -> impl Iterator<Item = (usize, usize)> + '_ {
    item.match_ranges.iter().filter_map(|range| {
        let content_start = item.content_range.start_byte_offset()?;
        Some((
            range.start_byte_offset()?.checked_sub(content_start)?,
            range.end_byte_offset()?.checked_sub(content_start)?,
        ))
    })
}

/// Writes Node-compatible indexed-search status to the caller's diagnostic stream.
/// # Errors
/// Returns the underlying writer error.
pub fn write_context_status(writer: impl Write, result: &ContextResult) -> io::Result<()> {
    write_context_status_with_options(writer, result, crate::OutputOptions::default(), false)
}

fn write_plain_stale_status(mut writer: impl Write, result: &ContextResult) -> io::Result<()> {
    writeln!(writer, "status: possibly_stale")?;
    let Some(state) = result
        .indexing
        .as_ref()
        .map(|indexing| indexing.state.as_str())
        .or(result.background_refresh.as_deref())
    else {
        return Ok(());
    };
    writeln!(writer, "results: served_from_current_index")?;
    write!(
        writer,
        "background_refresh: {}",
        if state == "off" { "idle" } else { state }
    )?;
    if let Some((completed, total)) = result
        .indexing
        .as_ref()
        .and_then(|indexing| indexing.completed.zip(indexing.total))
    {
        write!(writer, " ({completed}/{total})")?;
    }
    writeln!(writer)?;
    Ok(())
}

pub(crate) fn write_unindexed_warning(
    writer: &mut impl Write,
    result: &ContextResult,
) -> io::Result<()> {
    for warning in rg_warnings(result) {
        writeln!(writer, "Warning: {warning}")?;
    }
    Ok(())
}

/// Search warnings shared by terminal and MCP presentation.
pub fn rg_warnings(result: &ContextResult) -> impl Iterator<Item = String> + '_ {
    result.diagnostics.rg.iter().flat_map(|rg| {
        let unavailable = (!rg.unindexed_files.is_empty()).then(|| format!(
            "searching {} files as raw content because no usable extraction index is available; run `zg --index` in their workspace to search extracted text.",
            rg.unindexed_files.len()
        ));
        let skipped = rg.skipped_non_utf8_paths.map(|count| {
            let noun = if count.get() == 1 { "path" } else { "paths" };
            format!("skipped {count} Git {noun} because this platform cannot represent non-UTF-8 names.")
        });
        unavailable
            .into_iter()
            .chain(rg.index_warnings.iter().cloned())
            .chain(skipped)
    })
}

/// Writes stable status lines for explicit workspace checks and redirected output.
/// Automatic status reports use a concise warning in interactive terminals.
///
/// # Errors
/// Returns the underlying writer error.
pub fn write_context_status_with_options(
    mut writer: impl Write,
    result: &ContextResult,
    options: crate::OutputOptions,
    terminal: bool,
) -> io::Result<()> {
    use zg_engine::api::context::result::ContextSource;
    if result.source != ContextSource::Index {
        return write_unindexed_warning(&mut writer, result);
    }
    match options.workspace_status {
        WorkspaceStatus::Hidden => return Ok(()),
        WorkspaceStatus::Check => {
            return if result.freshness.as_deref() == Some("fresh") {
                writeln!(writer, "status: fresh")
            } else {
                write_plain_stale_status(writer, result)
            };
        }
        WorkspaceStatus::Automatic => {}
    }
    let has_drift =
        result.freshness.as_deref() == Some("possibly_stale") || result.has_stale_items();
    if !has_drift && result.indexing.is_none() {
        return Ok(());
    }
    if !terminal {
        return write_plain_stale_status(writer, result);
    }
    let theme = StatusTheme::new(options.color, terminal);
    writeln!(
        writer,
        "{} Index may be out of date",
        theme.warning("Warning:")
    )?;
    writeln!(writer, "  Results use the current index")?;
    if let Some(state) = result
        .indexing
        .as_ref()
        .map(|indexing| indexing.state.as_str())
        .or(result.background_refresh.as_deref())
    {
        let state = if state == "off" { "idle" } else { state };
        write!(writer, "  Refresh: {state}")?;
        if let Some((completed, total)) = result
            .indexing
            .as_ref()
            .and_then(|indexing| indexing.completed.zip(indexing.total))
        {
            write!(writer, " · {completed}/{total} files")?;
        }
        writeln!(writer)?;
    }
    Ok(())
}

/// Writes context using the selected preview presentation.
/// # Errors
/// Returns the underlying writer error.
pub fn write_context_with_options(
    writer: impl Write,
    result: &ContextResult,
    options: crate::OutputOptions,
    terminal: bool,
) -> io::Result<()> {
    write_context(writer, result, options, ContextTarget::Cli { terminal })
}

/// Writes indexed content with file ranges and image summaries for MCP clients.
///
/// # Errors
/// Returns the underlying writer error.
pub fn write_mcp_context(
    writer: impl Write,
    result: &ContextResult,
    preview: crate::PreviewMode,
) -> io::Result<()> {
    let options = crate::OutputOptions {
        preview,
        color: crate::ColorMode::Never,
        ..Default::default()
    };
    write_context(writer, result, options, ContextTarget::Mcp)
}

/// Writes context using an explicit response-level [`MediaDeliveryPlan`] (S08 / T16 / T17).
/// # Errors
/// Returns the underlying writer error.
pub fn write_context_with_options_and_media_plan(
    writer: impl Write,
    result: &ContextResult,
    options: crate::OutputOptions,
    terminal: bool,
    media_plan: &MediaDeliveryPlan,
) -> io::Result<()> {
    write_context_with_options_media_plan_and_overrides(
        writer,
        result,
        options,
        terminal,
        Some(media_plan),
        None,
    )
}

/// Writes context using an optional response-level [`MediaDeliveryPlan`] and per-item
/// [`CompactRenderOverrides`] applied structurally before `preview_pages` calculation (S07 / S08).
/// # Errors
/// Returns the underlying writer error.
pub fn write_context_with_options_media_plan_and_overrides(
    mut writer: impl Write,
    result: &ContextResult,
    options: crate::OutputOptions,
    terminal: bool,
    media_plan: Option<&MediaDeliveryPlan>,
    overrides: Option<&CompactRenderOverrides>,
) -> io::Result<()> {
    use zg_engine::api::context::result::ContextSource;
    let theme = StatusTheme::new(options.color, terminal);
    if result.source == ContextSource::Rg {
        return write_rg_context_result(
            writer,
            result,
            theme.color,
            ContextTarget::Cli { terminal },
        );
    }
    context::write(
        &mut writer,
        result,
        options,
        ContextTarget::Cli { terminal },
        media_plan,
        overrides,
    )
}

/// Writes MCP context with the selected media and preview limits.
///
/// # Errors
/// Returns any error from the output writer.
pub fn write_mcp_context_with_media(
    mut writer: impl Write,
    result: &ContextResult,
    options: crate::OutputOptions,
    media_plan: Option<&MediaDeliveryPlan>,
    overrides: Option<&CompactRenderOverrides>,
) -> io::Result<()> {
    context::write(
        &mut writer,
        result,
        options,
        ContextTarget::Mcp,
        media_plan,
        overrides,
    )
}

#[derive(Clone, Copy)]
pub(crate) enum ContextTarget {
    Cli { terminal: bool },
    Mcp,
}

impl ContextTarget {
    fn terminal(self) -> bool {
        matches!(self, Self::Cli { terminal: true })
    }
}

fn write_context(
    mut writer: impl Write,
    result: &ContextResult,
    options: crate::OutputOptions,
    target: ContextTarget,
) -> io::Result<()> {
    use zg_engine::api::context::result::ContextSource;
    let theme = StatusTheme::new(options.color, target.terminal());
    if result.source == ContextSource::Rg {
        return write_rg_context_result(writer, result, theme.color, target);
    }
    context::write(&mut writer, result, options, target, None, None)
}

#[cfg(test)]
mod output_tests {
    use super::*;
    use crate::{OutputOptions, PreviewMode};
    use zg_engine::api::context::result::{
        ContextContentRole, ContextCoverage, ContextDiagnostics, ContextItemKind, ContextSource,
        MatchedBy,
    };

    #[cfg(unix)]
    #[test]
    fn revision_headings_distinguish_escaped_bytes_from_literal_names() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let raw = Path::new(OsStr::from_bytes(b"file-\xff"));
        let escaped = rg_path_heading(raw, true);
        assert_eq!(escaped, "\"file-\\xff\"");
        let literal = Path::new(&escaped);
        assert_ne!(rg_path_heading(literal, true), escaped);
        assert_eq!(rg_path_heading(literal, false), escaped);
    }

    fn indexed_item() -> ContextItem {
        ContextItem {
            kind: ContextItemKind::IndexedEntity,
            rank: 1,
            absolute_path: std::env::temp_dir().join("sample.rs"),
            relative_path: "sample.rs".into(),
            range: ContentRange::Text {
                start_line: 1,
                end_line: 20,
                start_byte_offset: 0,
                end_byte_offset: 130,
                start_byte_column: 0,
                end_byte_column: 6,
            },
            content_range: ContentRange::Text {
                start_line: 1,
                end_line: 20,
                start_byte_offset: 0,
                end_byte_offset: 130,
                start_byte_column: 0,
                end_byte_column: 6,
            },
            excerpt_range: None,
            match_ranges: Vec::new(),
            outline: None,
            content: (1..=20)
                .map(|n| format!("line{n}"))
                .collect::<Vec<_>>()
                .join("\n"),
            content_windows: Vec::new(),
            pdf_boxes: Vec::new(),
            media: Vec::new(),
            source_page_spans: Vec::new(),
            embedding_truncated: false,
            retrieval_evidence: Vec::new(),
            content_role: Some(ContextContentRole::Source),
            status: ContextItemStatus::Fresh,
            score: Some(0.75),
            matched_by: MatchedBy::Fts,
            metadata: None,
            entity_id: None,
            container: None,
            trace: None,
            query_groups: vec![],
            selection_reason: None,
            coverage_group: None,
        }
    }

    fn indexed_result() -> ContextResult {
        ContextResult {
            query: "needle".into(),
            freshness: None,
            background_refresh: None,
            indexing: None,
            root: std::env::temp_dir(),
            source: ContextSource::Index,
            coverage: ContextCoverage::RankedSample,
            workspace_index: None,
            group_results: vec![],
            stage_traces: vec![],
            diagnostics: ContextDiagnostics::default(),
            items: vec![indexed_item()],
        }
    }

    #[test]
    fn pdf_preview_uses_physical_pages_and_keeps_full_entity_available() {
        let mut result = indexed_result();
        let item = &mut result.items[0];
        item.relative_path = "manual.pdf".into();
        item.absolute_path = std::env::temp_dir().join("manual.pdf");
        item.range = ContentRange::Pdf {
            pages: vec![2, 4],
            start_byte_offset: 100,
            end_byte_offset: 100 + item.content.len(),
        };
        item.content_range = item.range.clone();
        item.pdf_boxes = [
            (2, 1, 612.0, 792.0, [-0.125, 20.25, 640.875, 15.125]),
            (4, 1, 595.0, 842.0, [10.0, 20.0, 500.0, 40.0]),
            (2, 2, 612.0, 792.0, [320.0, 30.0, 220.0, 12.0]),
        ]
        .into_iter()
        .map(
            |(page, block, page_width, page_height, [x, y, width, height])| {
                zg_engine::api::context::result::PdfBox {
                    page,
                    block,
                    page_width,
                    page_height,
                    bbox: zg_engine::api::context::result::PdfRect {
                        x,
                        y,
                        width,
                        height,
                    },
                }
            },
        )
        .collect();
        item.excerpt_range = Some(ContentRange::Pdf {
            pages: vec![4],
            start_byte_offset: 100 + item.content.find("line15").expect("anchor"),
            end_byte_offset: 100 + item.content.len(),
        });
        item.metadata = Some(EntityMetadata::Markdown(MarkdownMetadata {
            heading: Some("Generated title".into()),
            level: Some(1),
            scope: None,
        }));
        for preview in [
            PreviewMode::None,
            PreviewMode::Short,
            PreviewMode::Full,
            PreviewMode::Detail,
        ] {
            let mut output = Vec::new();
            write_context_with_options(
                &mut output,
                &result,
                OutputOptions {
                    preview,
                    color: crate::ColorMode::Never,
                    ..OutputOptions::default()
                },
                false,
            )
            .expect("render");
            let output = String::from_utf8(output).expect("UTF-8");
            assert!(output.contains("manual.pdf"));
            assert!(!output.contains("manual.pdf:pages:"));
            if preview == PreviewMode::Detail {
                assert!(output.contains(concat!(
                    "  Boxes:\n",
                    "    Page 2: width: 612  height: 792\n",
                    "      x: -0.125  y: 20.25  width: 640.875  height: 15.125\n",
                    "      x: 320  y: 30  width: 220  height: 12\n",
                    "    Page 4: width: 595  height: 842\n",
                    "      x: 10  y: 20  width: 500  height: 40\n",
                )));
                assert_eq!(output.matches("    Page 2:").count(), 1);
                assert!(!output.contains("block:"));
                assert!(!output.contains("top-left"));
                assert!(output.contains("Pages: 2,4\n"));
                assert!(output.contains("Kind: text/native\n"));
                assert!(output.contains("  Source:\n"));
                assert!(!output.contains("Source: pdf_text"));
                assert!(!output.contains("Content:"));
                assert!(!output.contains("Range:"));
            } else {
                assert!(!output.contains("Boxes:"));
                assert!(!output.contains("box:"));
                assert!(output.contains("pages: 2,4"));
                assert!(!output.contains("kind: text/native\n"));
                assert!(!output.contains("source:"));
            }
            assert!(output.contains("line15"));
            assert!(!output.contains("heading:"));
            assert!(!output.contains("15: line15"));
            if matches!(preview, PreviewMode::Full | PreviewMode::Detail) {
                assert!(output.lines().any(|line| line.trim() == "line1"));
                assert!(output.contains("line20"));
            } else {
                assert!(!output.lines().any(|line| line.trim() == "line1"));
            }
        }
    }

    #[test]
    fn pdf_short_matches_markdown_context_around_evidence() {
        for newline in ["\n", "\r\n"] {
            let prefix = format!("# Heading{newline}outside before{newline}{newline}");
            let evidence_line = format!("{}needle{}", "前文😀 ".repeat(30), " text".repeat(45));
            let body = format!(
                "{evidence_line}{newline}{newline}caption{newline}{newline}last selected line{newline}"
            );
            let source = format!("{prefix}{body}outside after");
            let start = source.find("needle").expect("evidence start");
            let boundary = prefix.len() + body.len();
            // A partial last line and an exclusive line boundary include the same text.
            for end in [source.find("selected").expect("last line") + 3, boundary] {
                let mut pdf = indexed_item();
                pdf.content.clone_from(&source);
                pdf.range = ContentRange::Pdf {
                    pages: vec![2, 3],
                    start_byte_offset: 100,
                    end_byte_offset: 100 + source.len(),
                };
                pdf.content_range = pdf.range.clone();
                pdf.excerpt_range = Some(ContentRange::Pdf {
                    pages: vec![2, 3],
                    start_byte_offset: 100 + start,
                    end_byte_offset: 100 + end,
                });
                let mut markdown = indexed_item();
                markdown.content.clone_from(&source);
                markdown.content_range = ContentRange::Text {
                    start_line: 1,
                    end_line: 9,
                    start_byte_offset: 100,
                    end_byte_offset: 100 + source.len(),
                    start_byte_column: 0,
                    end_byte_column: "outside after".len(),
                };
                markdown.excerpt_range = Some(ContentRange::Text {
                    start_line: 4,
                    end_line: if end == boundary { 9 } else { 8 },
                    start_byte_offset: 100 + start,
                    end_byte_offset: 100 + end,
                    start_byte_column: start - prefix.len(),
                    end_byte_column: if end == boundary { 0 } else { 8 },
                });
                let render = |item: &ContextItem| {
                    let mut output = Vec::new();
                    write_item_preview(
                        &mut output,
                        item,
                        OutputOptions {
                            preview: PreviewMode::Short,
                            ..OutputOptions::default()
                        },
                        &QueryHighlighter::default(),
                        crate::theme::StatusTheme::new(crate::ColorMode::Never, false),
                    )
                    .expect("render short preview");
                    String::from_utf8(output)
                        .expect("UTF-8")
                        .lines()
                        .filter_map(|line| line.strip_prefix("  "))
                        .map(|line| {
                            if matches!(item.content_range, ContentRange::Text { .. }) {
                                line.split_once(": ").map_or(line, |(_, text)| text)
                            } else {
                                line
                            }
                            .to_owned()
                        })
                        .collect::<Vec<_>>()
                };
                let actual = render(&pdf);
                assert_eq!(actual, render(&markdown), "{newline:?}, end={end}");
                assert_eq!(actual.len(), 9);
                assert_eq!(actual[0], "# Heading");
                assert!(actual[3].contains("needle"));
                assert_eq!(actual[7], "last selected line");
                assert_eq!(actual[8], "outside after");
            }
        }
    }

    #[test]
    fn context_output_highlights_query_terms_in_source() {
        let mut result = indexed_result();
        result.query = "find ImportantSymbol".into();
        result.items[0].relative_path = "ImportantSymbol.rs".into();
        result.items[0].content = "İ 中文 ImportantSymbol here".into();
        result.items[0].metadata = Some(EntityMetadata::Code(CodeMetadata {
            symbol_type: Some(zg_engine::api::context::options::SymbolType::Function),
            symbol_name: Some("MetadataSymbol".into()),
            scope: Some("namespace".into()),
            signature: None,
            visibility: None,
            language: None,
            documentation: None,
            arity: None,
            is_exported: false,
            is_declaration: false,
            package: None,
            ..CodeMetadata::default()
        }));
        for source in [ContextSource::Index, ContextSource::Rg] {
            result.source = source;
            result.items[0].match_ranges = if source == ContextSource::Rg {
                let start = "İ 中文 ".len();
                let end = start + "ImportantSymbol".len();
                vec![ContentRange::Text {
                    start_line: 1,
                    end_line: 1,
                    start_byte_offset: start,
                    end_byte_offset: end,
                    start_byte_column: start,
                    end_byte_column: end,
                }]
            } else {
                Vec::new()
            };
            let original = result.clone();
            for preview in [
                PreviewMode::None,
                PreviewMode::Short,
                PreviewMode::Full,
                PreviewMode::Detail,
            ] {
                for (color, terminal, styled) in [
                    (crate::ColorMode::Always, false, true),
                    (crate::ColorMode::Never, true, false),
                    (crate::ColorMode::Auto, false, false),
                    (
                        crate::ColorMode::Auto,
                        true,
                        std::env::var_os("NO_COLOR").is_none(),
                    ),
                ] {
                    let mut output = Vec::new();
                    write_context_with_options(
                        &mut output,
                        &result,
                        OutputOptions {
                            preview,
                            color,
                            ..OutputOptions::default()
                        },
                        terminal,
                    )
                    .expect("context output");
                    let output = String::from_utf8(output).expect("UTF-8");
                    let expected = if styled {
                        "İ 中文 \x1b[1;33mImportantSymbol\x1b[0m here"
                    } else {
                        "İ 中文 ImportantSymbol here"
                    };
                    assert!(
                        output.contains(expected),
                        "{source:?} {color:?}: {output:?}"
                    );
                    assert_eq!(output.contains('\x1b'), styled);
                    assert!(output.contains("ImportantSymbol.rs"));
                    assert!(!output.contains("find ImportantSymbol"));
                    if source == ContextSource::Index {
                        let (label, value, scope) = if preview == PreviewMode::Detail {
                            ("Symbol:", "MetadataSymbol", "Scope:")
                        } else {
                            ("symbol:", "[function] MetadataSymbol", "scope:")
                        };
                        let expected = if styled {
                            format!("\x1b[35m{label}\x1b[0m {value}")
                        } else {
                            format!("{label} {value}")
                        };
                        assert!(output.contains(&expected), "{preview:?}: {output:?}");
                        let expected_scope = if styled {
                            format!("\x1b[35m{scope}\x1b[0m namespace")
                        } else {
                            format!("{scope} namespace")
                        };
                        assert!(output.contains(&expected_scope), "{output:?}");
                        assert!(!output.contains("\x1b[1;35m"), "{output:?}");
                    }
                    assert_eq!(result, original);
                }
            }
        }
    }

    #[test]
    fn context_highlighting_follows_visible_preview_without_coloring_metadata_values() {
        let mut result = indexed_result();
        result.query = "needle".into();
        result.items[0].content = format!("{}needle\nneedle", "x".repeat(160));
        result.items[0].metadata = Some(EntityMetadata::Markdown(MarkdownMetadata {
            heading: Some("needle".into()),
            level: Some(1),
            scope: None,
        }));
        for (preview, expected_matches) in [
            (PreviewMode::None, 0),
            (PreviewMode::Short, 1),
            (PreviewMode::Full, 2),
        ] {
            let mut output = Vec::new();
            write_context_with_options(
                &mut output,
                &result,
                OutputOptions {
                    preview,
                    color: crate::ColorMode::Always,
                    ..OutputOptions::default()
                },
                false,
            )
            .expect("context preview output");
            let output = String::from_utf8(output).expect("UTF-8");
            assert_eq!(
                output.matches("\x1b[1;33mneedle\x1b[0m").count(),
                expected_matches
            );
            assert!(output.contains("\x1b[35mheading:\x1b[0m needle\n"));
        }
    }

    #[test]
    fn context_formats_paths_without_rewriting_source_content() {
        let path = r"\\?\D:\workspace\sample.rs";
        let expected = if cfg!(windows) {
            r"D:\workspace\sample.rs"
        } else {
            path
        };
        let mut result = indexed_result();
        result.items[0].relative_path = path.into();
        result.items[0].content = path.into();
        let original = result.clone();
        for source in [ContextSource::Index, ContextSource::Rg] {
            result.source = source;
            let mut bytes = Vec::new();
            write_context_with_options(
                &mut bytes,
                &result,
                OutputOptions {
                    preview: PreviewMode::Full,
                    ..OutputOptions::default()
                },
                false,
            )
            .expect("context output");
            let text = String::from_utf8(bytes).expect("UTF-8");
            assert!(text.contains(expected));
            assert!(text.contains(&format!("1: {path}")));
        }
        result.source = original.source;
        assert_eq!(result, original);
    }

    #[test]
    fn preview_numbers_follow_content_range_instead_of_match_or_entity_range() {
        for trailing_newline in [false, true] {
            for whole_entity in [false, true] {
                let mut item = indexed_item();
                let source = format!(
                    "# Heading\nprefix needle{}",
                    if trailing_newline { "\n" } else { "" }
                );
                item.range = ContentRange::Text {
                    start_line: 1,
                    end_line: if trailing_newline { 3 } else { 2 },
                    start_byte_offset: 0,
                    end_byte_offset: source.len(),
                    start_byte_column: 0,
                    end_byte_column: if trailing_newline { 0 } else { 13 },
                };
                let mut excerpt = item.range.clone();
                if let ContentRange::Text {
                    start_line,
                    start_byte_offset,
                    start_byte_column,
                    ..
                } = &mut excerpt
                {
                    *start_line = 2;
                    *start_byte_offset = 17;
                    *start_byte_column = 7;
                }
                item.excerpt_range = Some(excerpt.clone());
                item.content_range = if whole_entity {
                    item.range.clone()
                } else {
                    excerpt
                };
                item.content = if whole_entity {
                    source
                } else {
                    source[17..].to_owned()
                };
                for preview in [PreviewMode::Short, PreviewMode::Full] {
                    let mut output = Vec::new();
                    write_item_preview(
                        &mut output,
                        &item,
                        OutputOptions {
                            preview,
                            ..OutputOptions::default()
                        },
                        &QueryHighlighter::default(),
                        crate::theme::StatusTheme::new(crate::ColorMode::Never, false),
                    )
                    .expect("source preview");
                    let expected = if whole_entity {
                        "  1: # Heading\n  2: prefix needle\n"
                    } else {
                        "  2: needle\n"
                    };
                    assert_eq!(String::from_utf8(output).expect("UTF-8"), expected);
                }
            }
        }
    }

    #[test]
    fn context_status_is_independent_of_results_and_reports_index_progress() {
        use zg_engine::api::context::result::ContextIndexingStatus;
        let mut result = indexed_result();
        result.freshness = Some("fresh".into());
        result.background_refresh = Some("idle".into());
        result.items.clear();
        let render = |result: &ContextResult| {
            let mut output = Vec::new();
            super::write_context_status(&mut output, result).expect("status");
            String::from_utf8(output).expect("UTF-8")
        };
        assert_eq!(render(&result), "");
        result.indexing = Some(ContextIndexingStatus {
            state: "idle".into(),
            completed: Some(2),
            total: Some(3),
        });
        assert_eq!(
            render(&result),
            "status: possibly_stale\nresults: served_from_current_index\nbackground_refresh: idle (2/3)\n"
        );
        for state in ["queued", "running", "failed", "cancelled", "succeeded"] {
            result.indexing = Some(ContextIndexingStatus {
                state: state.into(),
                completed: None,
                total: Some(3),
            });
            assert_eq!(
                render(&result),
                format!(
                    "status: possibly_stale\nresults: served_from_current_index\nbackground_refresh: {state}\n"
                )
            );
        }
        result.indexing = None;
        result.freshness = Some("served_from_current_index".into());
        assert_eq!(render(&result), "");
        result.freshness = Some("possibly_stale".into());
        result.background_refresh = None;
        assert_eq!(render(&result), "status: possibly_stale\n");
        result.source = ContextSource::Rg;
        assert_eq!(render(&result), "");
    }

    #[test]
    fn explicit_workspace_check_uses_the_same_status_text_in_terminals_and_pipes() {
        let mut result = indexed_result();
        let options = OutputOptions {
            workspace_status: crate::WorkspaceStatus::Check,
            ..OutputOptions::default()
        };
        for freshness in ["fresh", "possibly_stale"] {
            result.freshness = Some(freshness.into());
            for terminal in [true, false] {
                let mut status = Vec::new();
                super::write_context_status_with_options(&mut status, &result, options, terminal)
                    .expect("checked workspace status");
                assert_eq!(
                    String::from_utf8(status).expect("UTF-8"),
                    format!("status: {freshness}\n")
                );
            }
        }
    }

    #[test]
    fn terminal_freshness_keeps_refresh_counts_and_redirected_contract() {
        use zg_engine::api::context::result::ContextIndexingStatus;
        let mut result = indexed_result();
        result.freshness = Some("possibly_stale".into());
        result.indexing = Some(ContextIndexingStatus {
            state: "running".into(),
            completed: Some(2),
            total: Some(3),
        });
        let options = OutputOptions {
            color: crate::ColorMode::Never,
            ..OutputOptions::default()
        };
        let mut terminal = Vec::new();
        super::write_context_status_with_options(&mut terminal, &result, options, true)
            .expect("terminal status");
        assert_eq!(
            String::from_utf8(terminal).expect("UTF-8"),
            "Warning: Index may be out of date\n  Results use the current index\n  Refresh: running · 2/3 files\n"
        );
        let mut redirected = Vec::new();
        let mut original = Vec::new();
        super::write_context_status_with_options(&mut redirected, &result, options, false)
            .expect("redirected status");
        super::write_context_status(&mut original, &result).expect("original status");
        assert_eq!(redirected, original);
    }

    #[test]
    fn preview_modes_and_trace_preserve_indexed_result_information() {
        let mut result = indexed_result();
        let render = |preview, trace| {
            let mut buffer = Vec::new();
            write_context_with_options(
                &mut buffer,
                &result,
                OutputOptions {
                    trace,
                    preview,
                    ..OutputOptions::default()
                },
                false,
            )
            .expect("render");
            String::from_utf8(buffer).expect("UTF-8")
        };
        let minimal = render(PreviewMode::None, false);
        assert!(minimal.contains("#1 sample.rs:1-20"));
        assert!(minimal.contains("1\tline1"));
        assert!(!minimal.contains("2\tline2"));
        let short = render(PreviewMode::Short, false);
        assert!(short.contains("10: line10"));
        assert!(!short.contains("11: line11"));
        let full = render(PreviewMode::Full, true);
        assert!(full.contains("20: line20"));
        assert!(full.contains("score: 0.7500"));

        result.items[0].range = ContentRange::Text {
            start_line: 1,
            end_line: 21,
            start_byte_offset: 0,
            end_byte_offset: 131,
            start_byte_column: 0,
            end_byte_column: 0,
        };
        result.items[0].content.push('\n');
        result.items[0].content_range = result.items[0].range.clone();
        let mut buffer = Vec::new();
        write_context_with_options(&mut buffer, &result, OutputOptions::default(), false)
            .expect("render trailing newline");
        let rendered = String::from_utf8(buffer).expect("UTF-8");
        assert!(rendered.contains("sample.rs:1-20"));
        assert!(!rendered.contains("sample.rs:1-21"));
    }

    #[test]
    fn symbol_preview_preserves_names_with_optional_classification() {
        let mut item = indexed_item();
        for (symbol_type, expected) in [
            (None, "symbol: User scope: app"),
            (
                Some(zg_engine::api::context::options::SymbolType::Enum),
                "symbol: [enum] User scope: app",
            ),
        ] {
            item.metadata = Some(EntityMetadata::Code(CodeMetadata {
                symbol_type,
                symbol_name: Some("User".into()),
                scope: Some("app".into()),
                signature: None,
                visibility: None,
                language: None,
                documentation: None,
                arity: None,
                is_exported: false,
                is_declaration: false,
                package: None,
                ..CodeMetadata::default()
            }));
            let mut buffer = Vec::new();
            write_item_preview(
                &mut buffer,
                &item,
                OutputOptions::default(),
                &QueryHighlighter::default(),
                crate::theme::StatusTheme::new(crate::ColorMode::Never, false),
            )
            .expect("render symbol metadata");
            let rendered = String::from_utf8(buffer).expect("UTF-8");
            assert_eq!(rendered.lines().next(), Some(expected));
        }
    }
    #[test]
    #[allow(clippy::too_many_lines)]
    fn t06_t17_word_short_preview_marks_top_truncation_media_and_rg_windows() {
        use zg_engine::api::context::result::{
            ContextMediaItem, LocalPageLocation, MediaKind, MediaRenderStatus, WordMetadata,
            WordPageCompleteness, WordPageLocatorMethod, WordPageUnavailableReason, WordUnitKind,
        };

        // T17: Short preview where match is near the bottom (top truncated, bottom not truncated),
        // with long single line, embedding_truncated, and omitted media handle.
        let mut lines: Vec<String> = (1..=14)
            .map(|i| format!("Paragraph {i} body text."))
            .collect();
        lines[11] = format!("{}needle_target{}", "a".repeat(220), "z".repeat(220));
        let content = lines.join("\n");
        let needle_off = content.find("needle_target").expect("needle");

        let mut item = indexed_item();
        item.relative_path = "guide.docx".into();
        item.range = ContentRange::Word {
            verified_pages: vec![8, 9, 10],
            coarse_evidence_pages: Vec::new(),
            completeness: WordPageCompleteness::Complete,
            unavailable_reasons: Vec::new(),
            start_byte_offset: 0,
            end_byte_offset: content.len(),
        };
        item.content_range = item.range.clone();
        item.excerpt_range = Some(ContentRange::Word {
            verified_pages: vec![9],
            coarse_evidence_pages: vec![10],
            completeness: WordPageCompleteness::Incomplete,
            unavailable_reasons: vec![WordPageUnavailableReason::LocalAlignmentFailed],
            start_byte_offset: needle_off,
            end_byte_offset: needle_off + "needle_target".len(),
        });
        item.metadata = Some(EntityMetadata::Word(WordMetadata {
            unit_kind: WordUnitKind::Section,
            heading: Some("Rollback".into()),
            level: Some(3),
            scope: Some("Deployment::Canary".into()),
            ..WordMetadata::default()
        }));
        item.content = content;
        item.embedding_truncated = true;
        item.media = vec![ContextMediaItem {
            anchor_byte_offset: None,
            occurrence_id: "occ-formula-1".into(),
            kind: MediaKind::Formula,
            blob_sha256: Some("b".repeat(64)),
            mime: Some("image/png".into()),
            width: Some(240),
            height: Some(60),
            byte_size: Some(2048),
            alt_text: None,
            title: None,
            caption: Some("Eq (1)".into()),
            formula_linear: Some("x^2 + y^2 = r^2".into()),
            formula_label: Some("(1)".into()),
            render_status: MediaRenderStatus::Ready,
            projection_status: None,
            location: zg_engine::api::context::result::MediaLocation::Word(
                LocalPageLocation::VerifiedSpan {
                    pages: vec![9],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            ),
            handle: Some("zgmv1.signed.handle".into()),
            workspace_root: None,
        }];

        let mut buf = Vec::new();
        write_item_preview(
            &mut buf,
            &item,
            OutputOptions {
                preview: PreviewMode::Short,
                color: crate::ColorMode::Never,
                ..OutputOptions::default()
            },
            &QueryHighlighter::default(),
            crate::theme::StatusTheme::new(crate::ColorMode::Never, false),
        )
        .expect("render word short preview");
        let rendered = String::from_utf8(buf).expect("UTF-8");
        assert!(rendered.contains("matched_pages: 9"), "{rendered}");
        assert!(rendered.contains("evidence_pages: 10"), "{rendered}");
        assert!(
            rendered.contains("note: embedding_input_truncated"),
            "{rendered}"
        );
        assert!(
            rendered.contains("\n  …\n"),
            "top truncation marker missing: {rendered}"
        );
        assert!(
            rendered.contains("..."),
            "single-line truncation missing: {rendered}"
        );
        assert!(rendered.contains("needle_target"), "{rendered}");
        assert!(!rendered.contains("media:"), "{rendered}");
        assert!(!rendered.contains("zgmv1."), "{rendered}");

        let mut indexed_wrap = indexed_result();
        indexed_wrap.items = vec![item.clone()];
        let mut indexed_buf = Vec::new();
        write_context_with_options(
            &mut indexed_buf,
            &indexed_wrap,
            OutputOptions {
                preview: PreviewMode::Short,
                color: crate::ColorMode::Never,
                ..OutputOptions::default()
            },
            false,
        )
        .expect("render full word compact item");
        let indexed_rendered = String::from_utf8(indexed_buf).expect("UTF-8");
        assert!(
            indexed_rendered.contains(
                "  section: Deployment > Canary > Rollback\n  location: body page=8-10\n"
            ),
            "{indexed_rendered}"
        );

        // T06 + S07: Word `--rg` non-contiguous windows at page 2 and page 9 must omit gap text
        // and label each window's page range explicitly.
        let mut rg_res = indexed_result();
        rg_res.source = ContextSource::Rg;
        rg_res.coverage = ContextCoverage::RgExhaustive;
        let rg_content = "page two match\nSECRET_GAP_TEXT_OMITTED\npage nine match\n";
        let mut rg_item = indexed_item();
        rg_item.kind = ContextItemKind::LexicalMatch;
        rg_item.relative_path = "plan.docx".into();
        rg_item.content = rg_content.into();
        rg_item.metadata = item.metadata.clone();
        rg_item.range = ContentRange::Word {
            verified_pages: vec![2, 9],
            coarse_evidence_pages: Vec::new(),
            completeness: WordPageCompleteness::Complete,
            unavailable_reasons: Vec::new(),
            start_byte_offset: 0,
            end_byte_offset: rg_content.len(),
        };
        rg_item.content_range = rg_item.range.clone();
        rg_item.content_windows = vec![
            ContentRange::Word {
                verified_pages: vec![2],
                coarse_evidence_pages: Vec::new(),
                completeness: WordPageCompleteness::Complete,
                unavailable_reasons: Vec::new(),
                start_byte_offset: 0,
                end_byte_offset: 15,
            },
            ContentRange::Word {
                verified_pages: vec![9],
                coarse_evidence_pages: Vec::new(),
                completeness: WordPageCompleteness::Complete,
                unavailable_reasons: Vec::new(),
                start_byte_offset: 39,
                end_byte_offset: rg_content.len(),
            },
        ];
        rg_res.items = vec![rg_item];

        let mut rg_buf = Vec::new();
        write_context_with_options(
            &mut rg_buf,
            &rg_res,
            OutputOptions {
                preview: PreviewMode::Short,
                color: crate::ColorMode::Never,
                ..OutputOptions::default()
            },
            false,
        )
        .expect("render word rg");
        let rg_out = String::from_utf8(rg_buf).expect("UTF-8");
        assert!(
            rg_out
                .contains("  section: Deployment > Canary > Rollback\n  location: body page=2,9\n"),
            "{rg_out}"
        );
        assert!(
            rg_out.contains("[pages: 2]"),
            "window 1 page label missing: {rg_out}"
        );
        assert!(
            rg_out.contains("[pages: 9]"),
            "window 2 page label missing: {rg_out}"
        );
        assert!(rg_out.contains("page two match"), "{rg_out}");
        assert!(rg_out.contains("page nine match"), "{rg_out}");
        assert!(rg_out.contains("…"), "{rg_out}");
        assert!(
            !rg_out.contains("SECRET_GAP_TEXT_OMITTED"),
            "gap text leaked: {rg_out}"
        );
    }

    #[test]
    fn cli_word_fields_preserve_mcp_headers_and_the_short_body_budget() {
        use zg_engine::api::context::result::{WordMetadata, WordPageCompleteness};

        let mut item = indexed_item();
        item.relative_path = "20180728103258315055.docx".into();
        let body = (1..=10)
            .map(|n| format!("第{n}行"))
            .collect::<Vec<_>>()
            .join("\n");
        item.content = format!("2．读研准备：\n\n{body}");
        item.metadata = Some(EntityMetadata::Word(WordMetadata {
            scope: Some("二、专业培养要求、目标".into()),
            heading: Some("2．读研准备：".into()),
            body_para_range: Some((444, 461)),
            approx_page: Some(16),
            ..WordMetadata::default()
        }));
        item.range = ContentRange::Word {
            verified_pages: vec![],
            coarse_evidence_pages: vec![],
            completeness: WordPageCompleteness::Unavailable,
            unavailable_reasons: vec![],
            start_byte_offset: 0,
            end_byte_offset: item.content.len(),
        };
        item.content_range = item.range.clone();
        let mut result = indexed_result();
        result.items = vec![item];
        let fields = "  section: 二、专业培养要求、目标 > 2．读研准备：\n  location: body paragraphs=444-461 page_approx=16\n";
        for preview in [
            PreviewMode::None,
            PreviewMode::Short,
            PreviewMode::Full,
            PreviewMode::Detail,
        ] {
            let mut out = Vec::new();
            write_context_with_options(
                &mut out,
                &result,
                OutputOptions {
                    preview,
                    color: crate::ColorMode::Never,
                    ..OutputOptions::default()
                },
                false,
            )
            .expect("render CLI");
            let text = String::from_utf8(out).expect("UTF-8");
            assert!(text.contains(fields), "{preview:?}: {text}");
            assert!(!text.contains("p#444"), "{preview:?}: {text}");
            if preview == PreviewMode::Short {
                assert_eq!(
                    text,
                    format!(
                        "#1 20180728103258315055.docx\n{fields}  {}\n",
                        body.replace('\n', "\n  ")
                    )
                );
            } else if preview == PreviewMode::Full {
                assert!(text.contains("  2．读研准备：\n  \n  第1行"), "{text}");
            }
        }

        let mut out = Vec::new();
        write_mcp_context(&mut out, &result, PreviewMode::Short).expect("render MCP");
        let text = String::from_utf8(out).expect("UTF-8");
        assert!(text.starts_with("#1 20180728103258315055.docx [二、专业培养要求、目标 > 2．读研准备： | body p#444-461 | ~p.16]\n  2．读研准备：\n"), "{text}");
        assert!(text.ends_with("  第8行\n  …\n"), "{text}");
    }

    #[test]
    fn docx_entity_header_shows_structural_coordinates_and_omits_disabled_pagination() {
        use zg_engine::api::context::result::{
            WordLocationPart, WordMetadata, WordPageCompleteness, WordPageUnavailableReason,
        };

        let make_word_item = |rank: usize, metadata: WordMetadata, content: &str| {
            let mut item = indexed_item();
            item.rank = rank;
            item.relative_path = "docs/msa.docx".into();
            item.content = content.to_owned();
            item.range = ContentRange::Word {
                verified_pages: Vec::new(),
                coarse_evidence_pages: Vec::new(),
                completeness: WordPageCompleteness::Unavailable,
                unavailable_reasons: vec![WordPageUnavailableReason::PaginationDisabled],
                start_byte_offset: 0,
                end_byte_offset: content.len(),
            };
            item.content_range = item.range.clone();
            item.excerpt_range = Some(item.range.clone());
            item.metadata = Some(EntityMetadata::Word(metadata));
            item
        };

        let body_item = make_word_item(
            1,
            WordMetadata {
                heading: Some("3.2.1 赔偿上限".into()),
                scope: Some("3. 违约责任".into()),
                location_part: WordLocationPart::Body,
                body_para_range: Some((42, 45)),
                approx_page: Some(8),
                ..WordMetadata::default()
            },
            "违约赔偿总额不超过合同总价的 20%。",
        );
        let table_item = make_word_item(
            2,
            WordMetadata {
                heading: Some("3.2.1 赔偿上限".into()),
                scope: Some("3. 违约责任".into()),
                location_part: WordLocationPart::Table,
                body_table_index: Some(2),
                table_row_range: Some((1, 6)),
                ..WordMetadata::default()
            },
            "| 违约情形 | 赔偿比例 |",
        );
        let comment_item = make_word_item(
            3,
            WordMetadata {
                heading: Some("3.2.1 赔偿上限".into()),
                scope: Some("3. 违约责任".into()),
                location_part: WordLocationPart::Comment,
                author: Some("Legal".into()),
                ..WordMetadata::default()
            },
            "请确认间接损失豁免条款。",
        );
        let untitled = make_word_item(
            4,
            WordMetadata {
                body_para_range: Some((7, 7)),
                ..WordMetadata::default()
            },
            "没有标题的段落。",
        );

        let mut res = indexed_result();
        res.items = vec![body_item, table_item, comment_item, untitled];
        let mut out = Vec::new();
        write_context_with_options(&mut out, &res, OutputOptions::default(), false)
            .expect("render docx items");
        let rendered = String::from_utf8(out).expect("UTF-8");
        for (rank, location) in [
            (1, "body paragraphs=42-45 page_approx=8"),
            (2, "table index=2 rows=1-6"),
            (3, "comment author=\"Legal\""),
        ] {
            let expected = format!(
                "#{rank} docs/msa.docx\n  section: 3. 违约责任 > 3.2.1 赔偿上限\n  location: {location}\n"
            );
            assert!(rendered.contains(&expected), "{rendered}");
        }
        assert!(
            rendered
                .contains("#4 docs/msa.docx\n  location: body paragraphs=7\n  没有标题的段落。"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("pagination_disabled")
                && !rendered.contains("pages: unavailable")
                && !rendered.contains("preview_pages:")
                && !rendered.contains("page_note:"),
            "disabled pagination must stay completely silent: {rendered}"
        );
        assert!(
            !rendered.contains("docs/msa.docx:1"),
            "never emit derived line numbers for docx: {rendered}"
        );
    }

    #[allow(clippy::too_many_lines)]
    fn indexed_word_result_with_media() -> ContextResult {
        use zg_engine::api::context::result::{
            ContextMediaItem, ContextPageSpan, LocalPageLocation, MediaKind, MediaRenderStatus,
            WordMetadata, WordPageCompleteness, WordPageLocatorMethod,
        };

        // S07: Cross-page section (pages 8 and 9). Lines 0..14 live on page 8; lines 14..20 live
        // on page 9, and the excerpt sits at line 17 (page 9) so short preview (anchor-3 = line 14)
        // ONLY displays page 9 lines!
        let mut lines = Vec::new();
        for i in 0..14 {
            lines.push(format!("page eight preamble line {i}"));
        }
        let p8_end = lines.join("\n").len();
        for i in 14..20 {
            if i == 17 {
                lines.push("page nine rollback_anchor target".to_owned());
            } else {
                lines.push(format!("page nine body line {i}"));
            }
        }
        let content = lines.join("\n");
        let match_start = content.find("rollback_anchor").expect("match offset");
        let match_end = match_start + "rollback_anchor".len();

        let make_media = |occ: &str, sha: &str, handle: &str| ContextMediaItem {
            anchor_byte_offset: Some(match_start),
            occurrence_id: occ.to_owned(),
            kind: MediaKind::Image,
            handle: Some(handle.to_owned()),
            workspace_root: None,
            blob_sha256: Some(sha.to_owned()),
            mime: Some("image/png".to_owned()),
            width: Some(120),
            height: Some(80),
            byte_size: Some(4096),
            alt_text: Some(format!("Alt {occ}")),
            title: None,
            caption: Some(format!("Caption {occ}")),
            formula_linear: None,
            formula_label: None,
            location: zg_engine::api::context::result::MediaLocation::Word(
                LocalPageLocation::VerifiedSpan {
                    pages: vec![9],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            ),
            render_status: MediaRenderStatus::Ready,
            projection_status: None,
        };

        let mut item1 = indexed_item();
        item1.rank = 1;
        item1.relative_path = "runbook.docx".into();
        item1.content = content.clone();
        item1.range = ContentRange::Word {
            verified_pages: vec![8, 9],
            coarse_evidence_pages: Vec::new(),
            completeness: WordPageCompleteness::Complete,
            unavailable_reasons: Vec::new(),
            start_byte_offset: 0,
            end_byte_offset: content.len(),
        };
        item1.content_range = item1.range.clone();
        item1.excerpt_range = Some(ContentRange::Word {
            verified_pages: vec![9],
            coarse_evidence_pages: Vec::new(),
            completeness: WordPageCompleteness::Complete,
            unavailable_reasons: Vec::new(),
            start_byte_offset: match_start,
            end_byte_offset: match_end,
        });
        item1.source_page_spans = vec![
            ContextPageSpan {
                start_byte: 0,
                end_byte: p8_end,
                location: LocalPageLocation::VerifiedSpan {
                    pages: vec![8],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            },
            ContextPageSpan {
                start_byte: p8_end + 1,
                end_byte: content.len(),
                location: LocalPageLocation::VerifiedSpan {
                    pages: vec![9],
                    method: WordPageLocatorMethod::DirectLayout,
                },
            },
        ];
        item1.metadata = Some(EntityMetadata::Word(WordMetadata {
            heading: Some("Rollback".into()),
            level: Some(2),
            scope: Some("Deploy".into()),
            ..WordMetadata::default()
        }));
        item1.media = vec![make_media("occ-a", "sha-aaa", "zgmv1.handle.a")];

        // Hit 2 carries a distinct image B AND a duplicate of image A (same blob_sha256)!
        let mut item2 = item1.clone();
        item2.rank = 2;
        item2.relative_path = "appendix.docx".into();
        item2.media = vec![
            make_media("occ-b", "sha-bbb", "zgmv1.handle.b"),
            make_media("occ-a-dup", "sha-aaa", "zgmv1.handle.a2"),
        ];

        let mut res = indexed_result();
        res.items = vec![item1, item2];
        res
    }

    #[test]
    fn cli_previews_show_only_short_media_references_on_terminals_and_pipes() {
        let res = indexed_word_result_with_media();
        let mut text_only = res.clone();
        for item in &mut text_only.items {
            item.media.clear();
        }
        for preview in [
            PreviewMode::None,
            PreviewMode::Short,
            PreviewMode::Full,
            PreviewMode::Detail,
        ] {
            for terminal in [false, true] {
                let render = |result: &ContextResult| {
                    let mut out = Vec::new();
                    let options = OutputOptions {
                        preview,
                        ..OutputOptions::default()
                    };
                    write_context_with_options(&mut out, result, options, terminal)
                        .expect("render");
                    String::from_utf8(out).expect("utf8")
                };
                let rendered = render(&res);
                assert!(rendered.contains("page nine [image:M1]"), "{rendered}");
                assert!(
                    rendered.contains("page nine [image:M2] [image:M1]"),
                    "{rendered}"
                );
                assert_eq!(
                    rendered
                        .replace("[image:M2] [image:M1]", "")
                        .replace("[image:M1]", ""),
                    render(&text_only),
                    "{preview:?}, terminal={terminal}"
                );
            }
        }
    }

    #[test]
    fn word_markers_respect_utf8_crlf_truncation_and_unanchored_media() {
        use zg_engine::api::context::result::MediaKind;

        let mut result = indexed_word_result_with_media();
        result.items.remove(0);
        let item = &mut result.items[0];
        item.content = format!("标题\r\n流程图说明{}\r\n", "数据".repeat(150));
        item.excerpt_range = None;
        item.source_page_spans.clear();
        item.media[0].anchor_byte_offset = Some("标题\r\n流程".len());
        item.media[1].kind = MediaKind::Formula;
        item.media[1].anchor_byte_offset = Some(item.content.len() - 2);
        let mut sibling = item.media[0].clone();
        sibling.anchor_byte_offset = None;
        item.media.push(sibling);
        for preview in [PreviewMode::Short, PreviewMode::Full, PreviewMode::Detail] {
            let mut out = Vec::new();
            write_context_with_options(
                &mut out,
                &result,
                OutputOptions {
                    preview,
                    color: crate::ColorMode::Never,
                    ..OutputOptions::default()
                },
                false,
            )
            .expect("render");
            let rendered = String::from_utf8(out).expect("utf8");
            assert!(rendered.contains("流程[image:M1]图说明"), "{rendered}");
            assert_eq!(rendered.matches("[image:M1]").count(), 2, "{rendered}");
            assert_eq!(
                rendered.contains("数据[formula:M2]"),
                preview != PreviewMode::Short,
                "{rendered}"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn s07_short_preview_truncation_projects_exact_preview_pages_and_s08_unifies_media_indices() {
        let res = indexed_word_result_with_media();
        // 1. CLI short preview projects only page 9.
        let mut out = Vec::new();
        write_context_with_options(
            &mut out,
            &res,
            OutputOptions {
                preview: PreviewMode::Short,
                color: crate::ColorMode::Never,
                ..OutputOptions::default()
            },
            false,
        )
        .expect("render");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(
            rendered.contains(
                "#1 runbook.docx\n  section: Deploy > Rollback\n  location: body page=8-9\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains("preview_pages: 9\n"),
            "short preview showing only page 9 lines must project preview_pages: 9: {rendered}"
        );
        // MCP assigns global media numbers and deduplicates across hits.
        let mut out = Vec::new();
        write_mcp_context(&mut out, &res, PreviewMode::Short).expect("render MCP");
        let rendered = String::from_utf8(out).expect("utf8");
        assert!(rendered.contains("media: M1 [image] occ-a"), "{rendered}");
        assert!(rendered.contains("media: M2 [image] occ-b"), "{rendered}");
        assert!(
            rendered.contains("media: M1 [image] occ-a-dup")
                && rendered.contains("(deduplicated -> M1)"),
            "{rendered}"
        );
        // Must NOT reset numbering to M1 on hit 2's distinct image B!
        assert!(
            !rendered.contains("media: M1 [image] occ-b"),
            "distinct media on hit 2 must be M2, not M1: {rendered}"
        );

        // 2. Full preview (untruncated) does NOT emit redundant `preview_pages:`!
        let mut full_out = Vec::new();
        write_context_with_options(
            &mut full_out,
            &res,
            OutputOptions {
                preview: PreviewMode::Full,
                color: crate::ColorMode::Never,
                ..OutputOptions::default()
            },
            false,
        )
        .expect("render full");
        let full_rendered = String::from_utf8(full_out).expect("utf8");
        assert!(
            !full_rendered.contains("preview_pages:"),
            "untruncated full preview should not emit preview_pages: {full_rendered}"
        );

        // 3. Explicit MCP MediaDeliveryPlan: attached #1 & #2 never say `omitted`!
        let mut plan = MediaDeliveryPlan::new();
        plan.insert(
            0,
            0,
            0,
            PlannedMediaEntry {
                index: Some(1),
                status: MediaDeliveryStatus::Attached {
                    index: 1,
                    width: 120,
                    height: 80,
                    byte_size: 4096,
                    resized: false,
                },
            },
        );
        plan.insert(
            0,
            1,
            0,
            PlannedMediaEntry {
                index: Some(2),
                status: MediaDeliveryStatus::Attached {
                    index: 2,
                    width: 120,
                    height: 80,
                    byte_size: 4096,
                    resized: false,
                },
            },
        );
        plan.insert(
            0,
            1,
            1,
            PlannedMediaEntry {
                index: Some(1),
                status: MediaDeliveryStatus::Deduplicated { target_index: 1 },
            },
        );
        let mut mcp_out = Vec::new();
        write_mcp_context_with_media(
            &mut mcp_out,
            &res,
            OutputOptions {
                preview: PreviewMode::Short,
                color: crate::ColorMode::Never,
                ..OutputOptions::default()
            },
            Some(&plan),
            None,
        )
        .expect("render with plan");
        let mcp_rendered = String::from_utf8(mcp_out).expect("utf8");
        assert!(
            mcp_rendered.contains("media: M1 [image] occ-a")
                && mcp_rendered.contains("(attached #1,")
        );
        assert!(
            mcp_rendered.contains("media: M2 [image] occ-b")
                && mcp_rendered.contains("(attached #2,")
        );
        assert!(
            !mcp_rendered.contains("omitted"),
            "attached media must never emit contradictory omitted wording: {mcp_rendered}"
        );
    }
}
