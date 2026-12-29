//! Indexed CLI presentation. Preview selection never changes retrieval.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
};

use unicode_width::UnicodeWidthStr;

use zg_engine::api::context::{
    ContextResult,
    options::{CollectionKind, FileCategory},
    result::{
        ContentRange, ContextCoverage, ContextItem, ContextItemKind, ContextItemStatus,
        EmptyReason, EntityMetadata, IndexResultGroup, WordPageCompleteness,
    },
};

use super::ContextTarget;
use crate::{
    OutputOptions, PreviewMode,
    highlight::QueryHighlighter,
    output_path,
    preview::{
        minimal_preview_spans, minimal_source_line_with_span, source_preview, split_lines,
        truncate_utf16 as truncate,
    },
    theme::StatusTheme,
};

use super::{
    compact::CompactRenderOverrides,
    media_plan::{MediaDeliveryPlan, MediaMarkers},
};

pub(super) fn write(
    writer: &mut impl Write,
    result: &ContextResult,
    options: OutputOptions,
    target: ContextTarget,
    explicit_media_plan: Option<&MediaDeliveryPlan>,
    overrides: Option<&CompactRenderOverrides>,
) -> io::Result<()> {
    let terminal = target.terminal();
    let theme = StatusTheme::new(options.color, terminal);
    // CLI and MCP share short media references. Only MCP exposes signed handles.
    let default_plan = explicit_media_plan
        .is_none()
        .then(|| MediaDeliveryPlan::for_text_output(result));
    let media_plan = explicit_media_plan.or(default_plan.as_ref());
    if options.preview == PreviewMode::Detail {
        return write_detail(writer, result, options, theme, target, media_plan);
    }
    let heading_theme = terminal.then_some(theme);
    if result.group_results.is_empty() {
        if result.items.is_empty()
            && result.diagnostics.empty_reason == Some(EmptyReason::NoSearchableFiles)
        {
            return writeln!(writer, "No searchable files.");
        }
        let groups = result
            .diagnostics
            .index
            .as_ref()
            .map_or(&[][..], |index| index.result_groups.as_slice());
        return write_rank_groups(
            writer,
            &result.items,
            groups,
            heading_theme,
            |writer, items, offset| {
                write_items(
                    writer,
                    items,
                    &result.query,
                    options,
                    theme,
                    target,
                    0,
                    offset,
                    media_plan,
                    overrides,
                )
            },
        );
    }
    let groups = result
        .group_results
        .iter()
        .enumerate()
        .filter(|(_, group)| !group.items.is_empty())
        .collect::<Vec<_>>();
    if groups.is_empty() {
        return writeln!(writer, "No matches.");
    }
    for (position, (index, group)) in groups.into_iter().enumerate() {
        if position > 0 {
            writeln!(writer)?;
        }
        if result.group_results.len() > 1 {
            writeln!(
                writer,
                "{}\n",
                query_divider(
                    &group.query,
                    index,
                    result.group_results.len(),
                    theme,
                    crate::theme::columns(),
                )
            )?;
        }
        write_rank_groups(
            writer,
            &group.items,
            &group.result_groups,
            heading_theme,
            |writer, items, offset| {
                write_items(
                    writer,
                    items,
                    &group.query,
                    options,
                    theme,
                    target,
                    index,
                    offset,
                    media_plan,
                    overrides,
                )
            },
        )?;
    }
    Ok(())
}

/// Distances from incompatible embedding spaces have independent ranks.
fn write_rank_groups<W: Write>(
    writer: &mut W,
    items: &[ContextItem],
    groups: &[IndexResultGroup],
    heading_theme: Option<StatusTheme>,
    mut render: impl FnMut(&mut W, &[ContextItem], usize) -> io::Result<()>,
) -> io::Result<()> {
    if groups.iter().filter(|group| group.item_count > 0).count() <= 1 {
        return render(writer, items, 0);
    }
    for (index, group) in groups
        .iter()
        .filter(|group| group.item_count > 0)
        .enumerate()
    {
        let end = group.item_start.saturating_add(group.item_count);
        let slice = items.get(group.item_start..end).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "search result group exceeds the returned hits",
            )
        })?;
        if index > 0 || heading_theme.is_some() {
            writeln!(writer)?;
        }
        if let Some(theme) = heading_theme {
            let title = group
                .kinds
                .iter()
                .map(|kind| match kind {
                    CollectionKind::Text => "Text",
                    CollectionKind::Image => "Image",
                })
                .collect::<Vec<_>>()
                .join(" + ");
            writeln!(writer, "{}", theme.group_heading(&title))?;
        } else {
            let kinds = group
                .kinds
                .iter()
                .map(|kind| kind.as_str())
                .collect::<Vec<_>>()
                .join(" + ");
            writeln!(writer, "{kinds} results")?;
        }
        render(writer, slice, group.item_start)?;
    }
    Ok(())
}

fn query_divider(
    query: &str,
    index: usize,
    total: usize,
    theme: StatusTheme,
    columns: usize,
) -> String {
    // Keep the original query (including spaces), but never let it add output
    // lines or terminal control sequences. Long queries may wrap visually.
    let query = crate::theme::clean(query).replace(['\u{2028}', '\u{2029}'], " ");
    let label = format!("query {}/{total}:", index + 1);
    if !theme.color {
        return format!("-- {label} {query} --");
    }
    let rule = if crate::theme::unicode_supported() {
        "─"
    } else {
        "-"
    };
    let used = 3 + label.width() + 1 + query.width();
    let remaining = columns.saturating_sub(used);
    let tail = if remaining > 1 {
        format!(" {}", theme.muted(&rule.repeat(remaining - 1)))
    } else {
        String::new()
    };
    format!(
        "{} {} \x1b[1m{query}\x1b[0m{tail}",
        theme.muted(&rule.repeat(2)),
        theme.metadata_label(&label),
    )
}

impl ContextTarget {
    pub(super) fn image_path(self, item: &ContextItem) -> bool {
        matches!(self, Self::Cli { .. })
            && matches!(item.range, ContentRange::File)
            && FileCategory::Image.matches_path(&item.relative_path)
    }
}

fn header_range(item: &ContextItem, preview: PreviewMode) -> &ContentRange {
    if preview == PreviewMode::None
        && let Some(container) = &item.container
    {
        &container.range
    } else {
        &item.range
    }
}

pub(super) fn write_ranked_header(
    writer: &mut impl Write,
    item: &ContextItem,
    preview: PreviewMode,
    theme: StatusTheme,
    target: ContextTarget,
    score: &str,
) -> io::Result<()> {
    let location = item_location(item, preview, theme, target);
    let header = format!("#{}{score} {location}", item.rank);
    if theme.color && matches!(preview, PreviewMode::Short | PreviewMode::Full) {
        writeln!(writer, "\x1b[1;36m{header}\x1b[0m")?;
    } else {
        writeln!(writer, "{header}")?;
    }
    let range = header_range(item, preview);
    if matches!(target, ContextTarget::Cli { .. }) && matches!(range, ContentRange::Word { .. }) {
        super::write_word_fields(writer, item, range, theme)?;
    }
    Ok(())
}

fn item_location(
    item: &ContextItem,
    preview: PreviewMode,
    theme: StatusTheme,
    target: ContextTarget,
) -> String {
    let path = output_path(&item.relative_path).display();
    if target.image_path(item) {
        // Keep the visible filename usable even when the terminal ignores OSC 8.
        let label = crate::theme::clean(&path.to_string());
        if target.terminal()
            && theme.color
            && let Ok(url) = url::Url::from_file_path(output_path(&item.absolute_path))
        {
            return format!("\x1b]8;;{url}\x1b\\{label}\x1b]8;;\x1b\\");
        }
        return label;
    }

    if preview == PreviewMode::Detail {
        return path.to_string();
    }
    let range = header_range(item, preview);
    if matches!(range, ContentRange::Word { .. }) {
        if matches!(target, ContextTarget::Cli { .. }) {
            return path.to_string();
        }
        return format!(
            "{path} {}",
            super::compact::format_word_header_bracket(item, range)
        );
    }
    if matches!(range, ContentRange::Pdf { .. }) {
        return path.to_string();
    }
    if matches!(preview, PreviewMode::Short | PreviewMode::Full)
        && let (Some(first), Some(last)) = (range.start_line(), range.last_line())
    {
        return format!("{path}:{first}-{last}");
    }
    format!("{path}:{}", range_label(range))
}

#[allow(clippy::too_many_arguments)]
fn write_items(
    writer: &mut impl Write,
    items: &[ContextItem],
    query: &str,
    options: OutputOptions,
    theme: StatusTheme,
    target: ContextTarget,
    group_idx: usize,
    offset: usize,
    media_plan: Option<&MediaDeliveryPlan>,
    overrides: Option<&CompactRenderOverrides>,
) -> io::Result<()> {
    if matches!(options.preview, PreviewMode::Short | PreviewMode::Full) {
        return super::compact::write_items(
            writer, items, query, options, theme, target, group_idx, offset, media_plan, overrides,
        );
    }
    if items.is_empty() {
        return writeln!(writer, "No matches.");
    }
    let highlighter = QueryHighlighter::new(query, theme.color);
    let mut previous_path_only = false;
    for (position, (item_idx, item)) in sorted_indexed(items).into_iter().enumerate() {
        let path_only = target.image_path(item);
        if position > 0 && !(path_only && previous_path_only) {
            writeln!(writer)?;
        }
        previous_path_only = path_only;
        let score = if options.trace {
            item.score.map_or(String::new(), |value| {
                format!(" {}{}", theme.metadata_label("score="), score(value))
            })
        } else {
            String::new()
        };
        write_ranked_header(writer, item, options.preview, theme, target, &score)?;
        write_item_status(writer, item, options, theme)?;
        if !path_only {
            write_item_preview(
                writer,
                item,
                options,
                &highlighter,
                theme,
                group_idx,
                offset + item_idx,
                media_plan,
            )?;
        }
        if options.trace
            && let Some(trace) = trace(item)
        {
            writeln!(writer, "{} {trace}", theme.metadata_label("trace:"))?;
        }
    }
    Ok(())
}

pub(super) fn write_item_status(
    writer: &mut impl Write,
    item: &ContextItem,
    options: OutputOptions,
    theme: StatusTheme,
) -> io::Result<()> {
    if options.workspace_status != crate::WorkspaceStatus::Hidden
        && item.status == ContextItemStatus::PossiblyStale
    {
        writeln!(writer, "{} possibly_stale", theme.metadata_label("status:"))?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn write_item_preview(
    writer: &mut impl Write,
    item: &ContextItem,
    options: OutputOptions,
    highlighter: &QueryHighlighter,
    theme: StatusTheme,
    group_idx: usize,
    item_idx: usize,
    media_plan: Option<&MediaDeliveryPlan>,
) -> io::Result<()> {
    let outline = outline_lines(item, options.preview);
    let markers = MediaMarkers::new(&item.media, media_plan, (group_idx, item_idx));
    let source = source_lines(item, options.preview, highlighter, &markers);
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
        ContentRange::Word { .. } if options.preview == PreviewMode::None => {
            let (spans, truncated) = minimal_preview_spans(item);
            if truncated
                && let Some(agg) = item.locate_preview_pages(&spans)
                && (!agg.verified_pages.is_empty() || !agg.coarse_evidence_pages.is_empty())
            {
                writeln!(
                    writer,
                    "{} {}",
                    theme.metadata_label("preview_pages:"),
                    super::compact::format_word_pages(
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
    match &item.metadata {
        Some(EntityMetadata::Code(code)) => {
            if let Some(name) = &code.symbol_name
                && !outline
                    .iter()
                    .chain(&source)
                    .any(|line| line.contains(name))
            {
                let kind = code
                    .symbol_type
                    .map_or(String::new(), |kind| format!("[{}] ", enum_label(kind)));
                let scope = code.scope.as_ref().map_or(String::new(), |scope| {
                    format!(" {} {scope}", theme.metadata_label("scope:"))
                });
                writeln!(
                    writer,
                    "{} {kind}{name}{scope}",
                    theme.metadata_label("symbol:")
                )?;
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
        Some(EntityMetadata::Word(_) | EntityMetadata::Markdown(_)) | None => {}
    }
    if item.embedding_truncated {
        writeln!(
            writer,
            "{} embedding_input_truncated",
            theme.metadata_label("note:")
        )?;
    }
    if !outline.is_empty() {
        writeln!(writer, "{}", theme.metadata_label("outline:"))?;
        for line in outline {
            writeln!(writer, "{line}")?;
        }
    }
    if options.preview != PreviewMode::None
        && let Some(range) = matched_range(item)
    {
        writeln!(
            writer,
            "{} {}",
            theme.metadata_label("matched:"),
            range_label(range)
        )?;
    }
    if !source.is_empty() && options.preview != PreviewMode::None {
        writeln!(writer, "{}", theme.metadata_label("source:"))?;
    }
    for line in source {
        writeln!(writer, "{line}")?;
    }
    if !markers.related.is_empty() {
        writeln!(writer, "  {}", markers.related)?;
    }
    Ok(())
}

fn write_detail_header(
    writer: &mut impl Write,
    result: &ContextResult,
    theme: StatusTheme,
    items: &[&ContextItem],
) -> io::Result<()> {
    let context = if result.workspace_index.is_some() {
        "workspace index"
    } else {
        "index"
    };
    field(
        writer,
        theme,
        "Context",
        &format!("{} {context}", output_path(&result.root).display()),
    )?;
    let coverage = match result.coverage {
        ContextCoverage::RankedSample => "ranked_sample",
        ContextCoverage::RgExhaustive => "rg_exhaustive",
        ContextCoverage::RgTruncated => "rg_truncated",
    };
    field(writer, theme, "Coverage", coverage)?;
    field(
        writer,
        theme,
        "Files",
        &items
            .iter()
            .map(|item| &item.relative_path)
            .collect::<BTreeSet<_>>()
            .len()
            .to_string(),
    )?;
    Ok(())
}

fn write_detail(
    writer: &mut impl Write,
    result: &ContextResult,
    options: OutputOptions,
    theme: StatusTheme,
    target: ContextTarget,
    media_plan: Option<&MediaDeliveryPlan>,
) -> io::Result<()> {
    let heading_theme = target.terminal().then_some(theme);
    let grouped = !result.group_results.is_empty();
    let items: Vec<_> = if grouped {
        result
            .group_results
            .iter()
            .flat_map(|group| &group.items)
            .collect()
    } else {
        result.items.iter().collect()
    };
    let highlighter = QueryHighlighter::new(&result.query, theme.color);
    write_detail_header(writer, result, theme, &items)?;
    if items.is_empty() {
        let reason = if result.diagnostics.empty_reason == Some(EmptyReason::NoSearchableFiles) {
            "No searchable files"
        } else {
            "No matches"
        };
        field(writer, theme, "Reason", reason)?;
    } else if grouped {
        for (index, group) in result.group_results.iter().enumerate() {
            if group.items.is_empty() {
                continue;
            }
            if result.group_results.len() > 1 {
                writeln!(
                    writer,
                    "\n{}",
                    query_divider(
                        &group.query,
                        index,
                        result.group_results.len(),
                        theme,
                        crate::theme::columns(),
                    )
                )?;
            }
            let highlighter = QueryHighlighter::new(&group.query, theme.color);
            write_rank_groups(
                writer,
                &group.items,
                &group.result_groups,
                heading_theme,
                |writer, items, offset| {
                    write_detail_items(
                        writer,
                        items,
                        options,
                        theme,
                        &highlighter,
                        target,
                        index,
                        offset,
                        media_plan,
                    )
                },
            )?;
        }
    } else {
        let groups = result
            .diagnostics
            .index
            .as_ref()
            .map_or(&[][..], |index| index.result_groups.as_slice());
        write_rank_groups(
            writer,
            &result.items,
            groups,
            heading_theme,
            |writer, items, offset| {
                write_detail_items(
                    writer,
                    items,
                    options,
                    theme,
                    &highlighter,
                    target,
                    0,
                    offset,
                    media_plan,
                )
            },
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
#[allow(clippy::too_many_arguments)]
fn write_detail_items(
    writer: &mut impl Write,
    items: &[ContextItem],
    options: OutputOptions,
    theme: StatusTheme,
    highlighter: &QueryHighlighter,
    target: ContextTarget,
    group_idx: usize,
    offset: usize,
    media_plan: Option<&MediaDeliveryPlan>,
) -> io::Result<()> {
    let mut files: Vec<Vec<(usize, &ContextItem)>> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let item_idx = offset + index;
        if let Some(group) = files
            .iter_mut()
            .find(|group| group[0].1.relative_path == item.relative_path)
        {
            group.push((item_idx, item));
        } else {
            files.push(vec![(item_idx, item)]);
        }
    }
    files.sort_by_key(|group| {
        (
            group.iter().map(|(_, item)| item.rank).min().unwrap_or(0),
            &group[0].1.relative_path,
        )
    });
    for group in files {
        writeln!(writer)?;
        field(
            writer,
            theme,
            "File",
            &theme.path(&item_location(group[0].1, options.preview, theme, target)),
        )?;
        for (item_idx, item) in sorted_pairs(group) {
            let score = item.score.map_or(String::new(), |value| {
                format!(" {}{}", theme.metadata_label("score="), score(value))
            });
            writeln!(
                writer,
                "\n  {} {}{score}",
                StatusTheme::accent(&format!("#{}", item.rank)),
                summary(item, target)
            )?;
            let status = match item.status {
                ContextItemStatus::Fresh => "fresh",
                ContextItemStatus::PossiblyStale => "possibly_stale",
            };
            match &item.range {
                ContentRange::Pdf { pages, .. } => {
                    writeln!(
                        writer,
                        "  {} {}",
                        theme.metadata_label("Pages:"),
                        pages
                            .iter()
                            .map(u32::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    )?;
                    if options.workspace_status != crate::WorkspaceStatus::Hidden {
                        writeln!(writer, "  {} {status}", theme.metadata_label("Status:"))?;
                    }
                }
                ContentRange::Word {
                    verified_pages,
                    coarse_evidence_pages,
                    completeness,
                    unavailable_reasons,
                    ..
                } => {
                    match target {
                        ContextTarget::Cli { .. } => {
                            super::write_word_fields(writer, item, &item.range, theme)?;
                        }
                        ContextTarget::Mcp => writeln!(
                            writer,
                            "  {} {}",
                            theme.metadata_label("Location:"),
                            super::compact::format_word_header_bracket(item, &item.range)
                        )?,
                    }
                    // Keep mixed evidence and incomplete pagination visible in detailed output.
                    let extra_evidence = !verified_pages.is_empty()
                        && (!coarse_evidence_pages.is_empty()
                            || *completeness != WordPageCompleteness::Complete);
                    if extra_evidence
                        || (matches!(target, ContextTarget::Mcp)
                            && (!verified_pages.is_empty() || !coarse_evidence_pages.is_empty()))
                    {
                        writeln!(
                            writer,
                            "  {} {}",
                            theme.metadata_label("Pages:"),
                            super::compact::format_word_pages(
                                verified_pages,
                                coarse_evidence_pages,
                                *completeness,
                                unavailable_reasons
                            )
                        )?;
                    }
                    if options.workspace_status != crate::WorkspaceStatus::Hidden {
                        writeln!(writer, "  {} {status}", theme.metadata_label("Status:"))?;
                    }
                }
                _ => {
                    write!(
                        writer,
                        "  {} {}",
                        theme.metadata_label("Range:"),
                        range_label(&item.range)
                    )?;
                    if options.workspace_status != crate::WorkspaceStatus::Hidden {
                        write!(writer, "  {} {status}", theme.metadata_label("Status:"))?;
                    }
                    writeln!(writer)?;
                }
            }
            if let Some(range) = matched_range(item) {
                writeln!(
                    writer,
                    "  {} {}",
                    theme.metadata_label("Matched:"),
                    StatusTheme::accent(&range_label(range))
                )?;
            }
            for line in metadata_lines(item, theme, target) {
                writeln!(writer, "  {line}")?;
            }
            write_pdf_boxes(writer, item, theme)?;
            let markers = MediaMarkers::new(&item.media, media_plan, (group_idx, item_idx));
            for (label, lines) in [
                ("Outline", outline_lines(item, PreviewMode::Detail)),
                (
                    "Source",
                    source_lines(item, PreviewMode::Detail, highlighter, &markers),
                ),
            ] {
                if !lines.is_empty() {
                    writeln!(writer, "  {}", theme.metadata_label(&format!("{label}:")))?;
                    for line in lines {
                        writeln!(writer, "    {line}")?;
                    }
                }
            }
            if !markers.related.is_empty() {
                writeln!(writer, "    {}", markers.related)?;
            }
            if matches!(target, ContextTarget::Mcp)
                && let Some(plan) = media_plan
            {
                plan.write_lines(writer, &item.media, (group_idx, item_idx), "  ", theme)?;
            }
            if options.trace
                && let Some(trace) = trace(item)
            {
                writeln!(writer, "  {} {trace}", theme.metadata_label("Trace:"))?;
            }
        }
    }
    Ok(())
}

fn write_pdf_boxes(
    writer: &mut impl Write,
    item: &ContextItem,
    theme: StatusTheme,
) -> io::Result<()> {
    if !item.pdf_boxes.is_empty() {
        let mut pages = BTreeMap::new();
        for region in &item.pdf_boxes {
            pages
                .entry(region.page)
                .or_insert_with(Vec::new)
                .push(region);
        }
        writeln!(writer, "  {}", theme.metadata_label("Boxes:"))?;
        for (page, boxes) in pages {
            writeln!(
                writer,
                "    {} width: {}  height: {}",
                theme.metadata_label(&format!("Page {page}:")),
                boxes[0].page_width,
                boxes[0].page_height,
            )?;
            for region in boxes {
                let b = region.bbox;
                writeln!(
                    writer,
                    "      x: {}  y: {}  width: {}  height: {}",
                    b.x, b.y, b.width, b.height
                )?;
            }
        }
    }
    Ok(())
}

fn metadata_lines(item: &ContextItem, theme: StatusTheme, target: ContextTarget) -> Vec<String> {
    if matches!(item.range, ContentRange::Pdf { .. }) {
        return vec![format!("{} text/native", theme.metadata_label("Kind:"))];
    }
    let mut lines = Vec::new();
    match &item.metadata {
        Some(EntityMetadata::Code(code)) => {
            let kind = code.symbol_type.map_or_else(
                || "code".into(),
                |kind| format!("code/{}", enum_label(kind)),
            );
            lines.push(format!("{} {kind}", theme.metadata_label("Kind:")));
            if let Some(name) = &code.symbol_name {
                lines.push(format!("{} {name}", theme.metadata_label("Symbol:")));
            }
            if let Some(scope) = &code.scope {
                lines.push(format!("{} {scope}", theme.metadata_label("Scope:")));
            }
            if let Some(signature) = &code.signature {
                lines.push(format!(
                    "{} {}",
                    theme.metadata_label("Signature:"),
                    truncate(&one_line(signature), 120)
                ));
            }
        }
        Some(EntityMetadata::Markdown(markdown)) => {
            lines.push(format!("{} markdown", theme.metadata_label("Kind:")));
            if let Some(heading) = &markdown.heading {
                lines.push(format!("{} {heading}", theme.metadata_label("Heading:")));
            }
            if let Some(level) = markdown.level {
                lines.push(format!(
                    "{} {level}",
                    theme.metadata_label("Heading level:")
                ));
            }
            if let Some(scope) = &markdown.scope {
                lines.push(format!("{} {scope}", theme.metadata_label("Scope:")));
            }
        }
        Some(EntityMetadata::Word(word)) => {
            if matches!(target, ContextTarget::Mcp) {
                lines.push(format!("{} word", theme.metadata_label("Kind:")));
                if let Some(heading) = &word.heading {
                    lines.push(format!("{} {heading}", theme.metadata_label("Heading:")));
                }
            }
            if let Some(level) = word.level {
                lines.push(format!(
                    "{} {level}",
                    theme.metadata_label("Heading level:")
                ));
            }
            if matches!(target, ContextTarget::Mcp)
                && let Some(scope) = &word.scope
            {
                lines.push(format!("{} {scope}", theme.metadata_label("Scope:")));
            }
        }
        None => {}
    }
    lines
}

fn summary(item: &ContextItem, target: ContextTarget) -> String {
    match &item.metadata {
        Some(EntityMetadata::Code(code)) => {
            let kind = code.symbol_type.map_or_else(|| "code".into(), enum_label);
            code.symbol_name
                .as_ref()
                .map_or_else(|| kind.clone(), |name| format!("{kind} {name}"))
        }
        Some(EntityMetadata::Markdown(markdown)) => markdown
            .heading
            .as_ref()
            .map_or_else(|| "markdown".into(), |heading| format!("heading {heading}")),
        Some(EntityMetadata::Word(_)) if matches!(target, ContextTarget::Cli { .. }) => {
            "word".into()
        }
        Some(EntityMetadata::Word(word)) => word.location_label(),
        None => enum_label(item.kind),
    }
}

fn outline_lines(item: &ContextItem, preview: PreviewMode) -> Vec<String> {
    if preview == PreviewMode::None {
        return Vec::new();
    }
    let Some(outline) = item
        .outline
        .as_deref()
        .filter(|outline| !outline.is_empty())
    else {
        return Vec::new();
    };
    split_lines(outline).map(str::to_owned).collect()
}

fn source_lines(
    item: &ContextItem,
    preview: PreviewMode,
    highlighter: &QueryHighlighter,
    markers: &MediaMarkers,
) -> Vec<String> {
    let source = source_preview(item, (preview == PreviewMode::None).then_some(1));
    let first = item.content_range.start_line();
    let starts = std::iter::once(0)
        .chain(item.content.match_indices('\n').map(|(i, _)| i + 1))
        .skip(source.window.start);
    source
        .window
        .zip(starts)
        .map(|(offset, line_start)| {
            let prefix = first.map_or(String::new(), |first| (first + offset).to_string());
            let line = source.lines[offset];
            let mut bounded = if preview == PreviewMode::None {
                minimal_source_line_with_span(item, offset, line)
            } else {
                crate::preview::BoundedLine {
                    text: line.to_owned(),
                    visible_in_line: 0..line.len(),
                    truncated_before: false,
                    truncated_after: false,
                }
            };
            markers.decorate(&mut bounded, line_start);
            format!("{prefix}\t{}", highlighter.highlight(&bounded.text))
        })
        .collect()
}

fn matched_range(item: &ContextItem) -> Option<&ContentRange> {
    item.excerpt_range.as_ref().filter(|range| {
        item.kind != ContextItemKind::LexicalMatch && range_label(range) != range_label(&item.range)
    })
}

fn sorted_indexed(items: &[ContextItem]) -> Vec<(usize, &ContextItem)> {
    let mut pairs: Vec<_> = items.iter().enumerate().collect();
    pairs.sort_by_key(|(_, item)| (item.rank, item.range.start_line(), range_label(&item.range)));
    pairs
}

fn sorted_pairs(mut items: Vec<(usize, &ContextItem)>) -> Vec<(usize, &ContextItem)> {
    items.sort_by_key(|(_, item)| (item.rank, item.range.start_line(), range_label(&item.range)));
    items
}

fn field(writer: &mut impl Write, theme: StatusTheme, label: &str, value: &str) -> io::Result<()> {
    writeln!(
        writer,
        "{} {value}",
        theme.metadata_label(&format!("{label}:"))
    )
}
fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}
fn score(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.4}")
    }
}
fn enum_label(value: impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}
fn range_label(range: &ContentRange) -> String {
    match (range.start_line(), range.last_line()) {
        (Some(first), Some(last)) if first == last => first.to_string(),
        (Some(first), Some(last)) => format!("{first}-{last}"),
        _ => match range {
            ContentRange::Byte {
                start_offset,
                end_offset,
            } => format!("bytes:{start_offset}-{end_offset}"),
            ContentRange::Pdf { pages, .. } => format!(
                "pages:{}",
                pages
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            ContentRange::Word {
                verified_pages,
                coarse_evidence_pages,
                completeness,
                unavailable_reasons,
                ..
            } => format!(
                "pages:{}",
                super::compact::format_word_pages(
                    verified_pages,
                    coarse_evidence_pages,
                    *completeness,
                    unavailable_reasons
                )
            ),
            _ => "file".into(),
        },
    }
}

fn trace(item: &ContextItem) -> Option<String> {
    let trace = item.trace.as_ref()?;
    let mut queries: Vec<(&str, Vec<String>)> = Vec::new();
    for recall in &trace.recall {
        let query = if recall.query.trim().is_empty() {
            "(unknown query)"
        } else {
            recall.query.trim()
        };
        let path = enum_label(recall.path);
        let route = if recall.route_id.is_empty() || recall.route_id == path {
            path
        } else {
            format!("{}/{path}", recall.route_id)
        };
        let route = if recall.found {
            format!(
                "{route} #{}{}",
                recall
                    .rank
                    .map_or_else(|| "n/a".into(), |rank| rank.to_string()),
                if recall.forced { " forced" } else { "" }
            )
        } else {
            format!("{route} missing")
        };
        if let Some((_, routes)) = queries.iter_mut().find(|(name, _)| *name == query) {
            routes.push(route);
        } else {
            queries.push((query, vec![route]));
        }
    }
    let mut parts: Vec<_> = queries
        .into_iter()
        .map(|(query, routes)| {
            format!(
                "query {}: {}",
                serde_json::to_string(query).expect("string serialization"),
                routes.join(", ")
            )
        })
        .collect();
    parts.push(format!(
        "fused #{}{}",
        trace.fusion.rank,
        if trace.fusion.forced { " forced" } else { "" }
    ));
    if let Some(ranking) = &trace.ranking {
        parts.push(format!("reranked #{}", ranking.rank));
    }
    Some(parts.join("; "))
}

#[cfg(test)]
mod tests {
    use super::query_divider;
    use crate::theme::StatusTheme;
    use unicode_width::UnicodeWidthStr;

    fn without_sgr(value: &str) -> String {
        value
            .split("\x1b[")
            .enumerate()
            .map(|(index, part)| {
                if index == 0 {
                    part
                } else {
                    part.split_once('m').expect("SGR terminator").1
                }
            })
            .collect()
    }

    #[test]
    fn query_dividers_respect_display_width_at_terminal_boundaries() {
        let theme = StatusTheme { color: true };
        for terminal_columns in [20, 40, 80, 120] {
            // Production reserves the last column to avoid an automatic wrap.
            let available = terminal_columns - 1;
            let query_budget = available - "-- query 1/2: ".width();
            for seed in ["a", "中", "e\u{301}", "👩‍💻"] {
                for (query_width, expected_width) in [
                    (query_budget - 3, available),
                    (query_budget - 1, available - 1),
                    (query_budget, available),
                    (query_budget + 1, available + 1),
                ] {
                    let query = format!("{seed}{}", "x".repeat(query_width - seed.width()));
                    let heading = query_divider(&query, 0, 2, theme, available);
                    let plain = without_sgr(&heading);
                    assert_eq!(
                        plain.width(),
                        expected_width,
                        "{terminal_columns} columns, query {query:?}: {plain:?}"
                    );
                    assert!(plain.contains(&query), "query must remain complete");
                    assert!(!plain.contains(['\n', '\r']), "one logical line");
                    assert!(
                        heading.contains(&format!("\x1b[1m{query}\x1b[0m")),
                        "bold query must retain the terminal foreground: {heading:?}"
                    );
                }
            }
        }
    }
}
