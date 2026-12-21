//! Presentation shared by index and authorization management commands.

use std::{
    io::{self, Write},
    path::Path,
};

use zg_engine::{
    api::index::{IndexResult, options::ScanRules},
    api::info::DropResult,
    authorization::AuthorizationStatus,
};

use crate::{
    ColorMode, OutputOptions, output_path,
    status::scan_filters,
    theme::{
        StatusTheme, clean, columns, display_path, format_count, storage_path, unicode_supported,
        write_status_field,
    },
};

/// Writes a completed index reply without terminal styling.
///
/// # Errors
/// Returns the underlying writer error.
pub fn write_index_result(writer: impl Write, root: &Path, result: &IndexResult) -> io::Result<()> {
    write_index_with_options(writer, root, result, None, OutputOptions::default(), false)
}

/// Writes a compact terminal summary, retaining detailed fields in logs and debug output.
/// Pass the saved scan rules to describe the effective indexing scope.
///
/// # Errors
/// Returns the underlying writer error.
pub fn write_index_with_options(
    mut writer: impl Write,
    root: &Path,
    result: &IndexResult,
    scan: Option<&ScanRules>,
    options: OutputOptions,
    terminal: bool,
) -> io::Result<()> {
    let theme = StatusTheme::new(options.color, terminal);
    if terminal && !options.debug {
        return write_compact_index(&mut writer, root, result, scan, theme, columns());
    }
    writeln!(writer, "{}", StatusTheme::accent("Workspace index"))?;
    let failed = format!("{} failed", result.files_failed);
    index_field(
        &mut writer,
        theme,
        "files",
        &format!(
            "{} scanned, {} added, {} modified, {} retried, {} unchanged, {} deleted, {}",
            result.files_scanned,
            theme.success(&result.files_added.to_string()),
            theme.warning(&result.files_modified.to_string()),
            theme.warning(&result.files_pending.to_string()),
            theme.muted(&result.files_unchanged.to_string()),
            theme.muted(&result.files_deleted.to_string()),
            if result.files_failed > 0 {
                theme.danger(&failed)
            } else {
                theme.success(&failed)
            },
        ),
    )?;
    index_field(
        &mut writer,
        theme,
        "entities",
        &result.entities_created.to_string(),
    )?;
    let duration_ms = result.duration_micros / 1_000;
    index_field(
        &mut writer,
        theme,
        "duration",
        &format!(
            "{} {}",
            format_duration(duration_ms),
            theme.muted(&format!("({duration_ms}ms)")),
        ),
    )?;
    let filters = scan.map(scan_filters).unwrap_or_default();
    let roots = if filters.is_empty() {
        output_path(root).display().to_string()
    } else {
        format!("{} ({filters})", output_path(root).display())
    };
    index_field(&mut writer, theme, "roots", &theme.path(&roots))?;
    for file in &result.failed_files {
        index_field(
            &mut writer,
            theme,
            "failed",
            &format!(
                "{}: {}",
                theme.path(&output_path(&file.path).display().to_string()),
                theme.danger(&file.reason),
            ),
        )?;
    }
    for warning in &result.warnings {
        index_field(
            &mut writer,
            theme,
            "warning",
            &theme.warning(&clean(warning)),
        )?;
    }
    if result.files_scanned == 0 {
        index_field(
            &mut writer,
            theme,
            "tip",
            &theme.warning(
                "No indexable files were found. Run `zg --help file-types` to review supported file types and indexing rules.",
            ),
        )?;
    }
    Ok(())
}

fn write_compact_index(
    writer: &mut impl Write,
    root: &Path,
    result: &IndexResult,
    scan: Option<&ScanRules>,
    theme: StatusTheme,
    columns: usize,
) -> io::Result<()> {
    let unchanged = result.files_added == 0
        && result.files_modified == 0
        && result.files_pending == 0
        && result.files_deleted == 0;
    let unicode = unicode_supported();
    let (glyph, label) = if result.files_failed > 0 {
        (
            theme.danger(if unicode { "×" } else { "x" }),
            "Index incomplete",
        )
    } else if result.files_scanned == 0 {
        (theme.warning("!"), "No indexable files")
    } else {
        (
            theme.index_accent(if unicode { "◆" } else { "*" }),
            if unchanged {
                "Index up to date"
            } else {
                "Index ready"
            },
        )
    };
    let elapsed = format!("· {}", format_duration(result.duration_micros / 1_000));
    // Reserve CJK terminal widths for the diamond, middle dot, and bar blocks.
    // ASCII fallback glyphs and bar cells still occupy one column each.
    let glyph_width = if unicode { 2 } else { 1 };
    let elapsed_width = elapsed.chars().count() + 1;
    let bar_width = (columns.saturating_sub(glyph_width + 1 + 18 + 2 + 2 + elapsed_width)
        / glyph_width)
        .min(20);
    if result.files_failed == 0 && result.files_scanned > 0 && bar_width >= 8 {
        writeln!(
            writer,
            "{glyph} {label:<18}  {}  {}",
            crate::progress::gradient_bar(bar_width, bar_width, theme.color, unicode),
            theme.muted(&elapsed)
        )?;
    } else {
        writeln!(writer, "{glyph} {label} {}", theme.muted(&elapsed))?;
    }
    let mut counts = Vec::new();
    for (count, label) in [
        (result.files_added, "added"),
        (result.files_modified, "modified"),
        (result.files_pending, "retried"),
        (result.files_deleted, "deleted"),
        (result.files_failed, "failed"),
        (result.entities_created, "entities"),
    ] {
        if count > 0 {
            counts.push(format!("{} {label}", format_count(count)));
        }
    }
    if counts.is_empty() {
        counts.push(format!(
            "{} files checked",
            format_count(result.files_scanned)
        ));
    }
    writeln!(writer, "  {}", counts.join(" · "))?;
    writeln!(writer, "  {}", theme.muted(&clean(&display_path(root))))?;
    let filters = scan.map(scan_filters).unwrap_or_default();
    if !filters.is_empty() {
        writeln!(
            writer,
            "  {}",
            theme.muted(&format!("Scope: {}", clean(&filters)))
        )?;
    }
    for file in &result.failed_files {
        writeln!(
            writer,
            "  {}: {}",
            clean(&storage_path(&file.path, root)),
            clean(&file.reason)
        )?;
    }
    for warning in &result.warnings {
        writeln!(writer, "  {}", theme.warning(&clean(warning)))?;
    }
    if result.files_scanned == 0 {
        writeln!(writer, "  Run: zg --help file-types")?;
    }
    Ok(())
}

fn index_field(
    writer: &mut impl Write,
    theme: StatusTheme,
    label: &str,
    value: &str,
) -> io::Result<()> {
    writeln!(writer, "{}\t{value}", theme.label(label))
}

fn format_duration(milliseconds: u64) -> String {
    if milliseconds < 1_000 {
        return format!("{milliseconds}ms");
    }
    let seconds = milliseconds.saturating_add(500) / 1_000;
    if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {}s", seconds / 60, seconds % 60)
    }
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

/// Writes the result of an explicit index removal.
///
/// # Errors
/// Returns the underlying writer error.
pub fn write_index_drop_result(
    mut writer: impl Write,
    root: &Path,
    result: &DropResult,
) -> io::Result<()> {
    if let Some(notice) = drop_cleanup_notice(root, result) {
        return writeln!(writer, "{notice}");
    }
    writeln!(
        writer,
        "{} {}",
        if result.removed {
            "Dropped index for"
        } else {
            "No index found for"
        },
        output_path(root).display(),
    )
}

/// Writes a removal result using the shared terminal style.
/// # Errors
/// Returns an output error.
pub fn write_index_drop_with_options(
    mut writer: impl Write,
    root: &Path,
    result: &DropResult,
    color: ColorMode,
    terminal: bool,
) -> io::Result<()> {
    if !terminal {
        return write_index_drop_result(writer, root, result);
    }
    if result.removed_mapping && (result.missing_source || !result.removed_data) {
        let resolved_root = result.root.as_deref().unwrap_or(root);
        let title = if result.removed_data {
            "Index and mapping removed"
        } else {
            "Index mapping removed"
        };
        let mut details = vec![if result.missing_source {
            format!(
                "Source directory '{}' does not exist.",
                display_path(resolved_root)
            )
        } else {
            display_path(resolved_root)
        }];
        if let Some(storage) = result.storage_dir.as_deref() {
            details.push(format!(
                "{} '{}'.",
                if result.removed_data {
                    "Removed index data at"
                } else {
                    "No index data found at"
                },
                display_path(storage),
            ));
        }
        let refs = details.iter().map(String::as_str).collect::<Vec<_>>();
        return crate::write_message(
            &mut writer,
            crate::MessageKind::Success,
            title,
            &refs,
            color,
            terminal,
        );
    }
    crate::write_message(
        &mut writer,
        if result.removed {
            crate::MessageKind::Success
        } else {
            crate::MessageKind::Info
        },
        if result.removed {
            "Index removed"
        } else {
            "No index found"
        },
        &[&display_path(root)],
        color,
        terminal,
    )
}

/// Writes verified workspace authorization, retaining the grouped layout in logs.
///
/// # Errors
/// Returns the underlying writer error.
pub fn write_authorization_status(
    mut writer: impl Write,
    status: &AuthorizationStatus,
    color: ColorMode,
    terminal: bool,
) -> io::Result<()> {
    let theme = StatusTheme::new(color, terminal);
    if terminal {
        crate::write_message(
            &mut writer,
            if status.grants.is_empty() {
                crate::MessageKind::Warning
            } else {
                crate::MessageKind::Success
            },
            if status.grants.is_empty() {
                "Remote embedding is not authorized"
            } else {
                "Remote embedding authorized"
            },
            &[&display_path(&status.root)],
            color,
            terminal,
        )?;
        if status.grants.is_empty() {
            writeln!(
                writer,
                "  Run: zg --auth grant --capability embedding --scope workspace"
            )?;
        } else {
            for grant in &status.grants {
                writeln!(
                    writer,
                    "  {}{} · {}",
                    if grant.images { "image=" } else { "" },
                    clean(&grant.model),
                    clean(&grant.endpoint_host)
                )?;
            }
            writeln!(
                writer,
                "  {}",
                theme.muted(&format!(
                    "Workspace scope · {}",
                    clean(&storage_path(&status.path, &status.root))
                ))
            )?;
        }
        return Ok(());
    }
    writeln!(
        writer,
        "{}",
        if status.grants.is_empty() {
            theme.warning("○ Remote Embedding is not authorized")
        } else {
            theme.success("✓ Remote Embedding is authorized")
        },
    )?;
    writeln!(writer, "  {}", theme.path(&display_path(&status.root)))?;
    writeln!(writer)?;
    if status.grants.is_empty() {
        writeln!(writer, "{}", StatusTheme::accent("Run"))?;
        return writeln!(
            writer,
            "  {}",
            theme.path("zg --auth grant --capability embedding --scope workspace"),
        );
    }
    writeln!(writer, "{}", StatusTheme::accent("Authorization"))?;
    for (index, grant) in status.grants.iter().enumerate() {
        if index > 0 {
            writeln!(writer)?;
        }
        write_status_field(&mut writer, theme, "Scope", &[theme.success("Workspace")])?;
        let target = if grant.images {
            format!("image={}", grant.model)
        } else {
            grant.model.clone()
        };
        write_status_field(&mut writer, theme, "Target", &[target])?;
        write_status_field(
            &mut writer,
            theme,
            "Endpoint",
            std::slice::from_ref(&grant.endpoint_host),
        )?;
    }
    writeln!(writer)?;
    writeln!(writer, "{}", StatusTheme::accent("Storage"))?;
    write_status_field(
        &mut writer,
        theme,
        "Grant",
        &[theme.path(&storage_path(&status.path, &status.root))],
    )
}

/// Writes the result of revoking workspace authorization.
///
/// # Errors
/// Returns the underlying writer error.
pub fn write_authorization_revoke_result(
    mut writer: impl Write,
    count: Option<usize>,
) -> io::Result<()> {
    match count {
        Some(0) => writeln!(writer, "No Remote Embedding Workspace grants found."),
        Some(count) => writeln!(
            writer,
            "Revoked {count} Remote Embedding Workspace grant(s)."
        ),
        None => writeln!(writer, "Removed Remote Embedding Workspace authorization."),
    }
}

/// Writes a revocation result using the shared terminal style.
/// # Errors
/// Returns an output error.
pub fn write_authorization_revoke_with_options(
    writer: impl Write,
    count: Option<usize>,
    color: ColorMode,
    terminal: bool,
) -> io::Result<()> {
    if !terminal {
        return write_authorization_revoke_result(writer, count);
    }
    let label = match count {
        Some(0) => "No remote embedding grants found".to_owned(),
        Some(count) => format!("Remote embedding authorization revoked · {count} grants"),
        None => "Remote embedding authorization removed".to_owned(),
    };
    crate::write_message(
        writer,
        if count == Some(0) {
            crate::MessageKind::Info
        } else {
            crate::MessageKind::Success
        },
        &label,
        &[],
        color,
        terminal,
    )
}

/// Writes a configuration acknowledgement without exposing credentials.
/// # Errors
/// Returns an output error.
pub fn write_config_result(
    mut writer: impl Write,
    kind: &str,
    reference: &str,
    path: &Path,
    color: ColorMode,
    terminal: bool,
) -> io::Result<()> {
    if !terminal {
        writeln!(writer, "{kind} config: {reference}")?;
        return writeln!(writer, "Global config: {}", path.display());
    }
    crate::write_message(
        writer,
        crate::MessageKind::Success,
        &format!("{kind} configured"),
        &[reference, &display_path(path)],
        color,
        terminal,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthChar;
    use zg_engine::authorization::AuthorizationGrantStatus;

    #[test]
    fn drop_terminal_output_renders_structured_cleanup_and_strips_controls() {
        let result = DropResult {
            removed: true,
            removed_data: false,
            removed_mapping: true,
            missing_source: true,
            root: Some(std::path::PathBuf::from("/work/\x1b[2Japp")),
            storage_dir: Some(std::path::PathBuf::from("/cache/app-index")),
        };
        let mut bytes = Vec::new();
        write_index_drop_with_options(
            &mut bytes,
            Path::new("/work/app"),
            &result,
            ColorMode::Never,
            true,
        )
        .expect("terminal drop output");
        let text = String::from_utf8(bytes).expect("UTF-8");
        assert!(text.contains("Index mapping removed"), "{text}");
        assert!(text.contains("No index data found at"), "{text}");
        assert!(
            !text.contains('\x1b'),
            "must strip terminal controls: {text:?}"
        );
    }

    #[test]
    fn pdf_warnings_are_visible_in_terminal_and_pipe_output() {
        let warning = "empty.pdf: no searchable native text; OCR is not enabled";
        let result = IndexResult {
            files_scanned: 1,
            warnings: vec![warning.into()],
            ..IndexResult::default()
        };
        for terminal in [false, true] {
            let mut output = Vec::new();
            write_index_with_options(
                &mut output,
                Path::new("/workspace"),
                &result,
                None,
                OutputOptions::default(),
                terminal,
            )
            .expect("output");
            assert!(String::from_utf8(output).expect("UTF-8").contains(warning));
        }
    }

    #[test]
    fn index_result_distinguishes_failed_files_from_retried_work() {
        use zg_engine::api::info::result::FailedFile;
        let root = std::env::temp_dir().join("workspace");
        for failed in [0, 1] {
            let result = IndexResult {
                files_scanned: 2,
                // This counts retry candidates processed by the build, not remaining work.
                files_pending: 1,
                files_failed: failed,
                failed_files: if failed > 0 {
                    vec![FailedFile {
                        path: "broken.txt".into(),
                        reason: "prepare: invalid text encoding".into(),
                    }]
                } else {
                    Vec::new()
                },
                ..IndexResult::default()
            };
            let mut output = Vec::new();
            write_index_result(&mut output, &root, &result).expect("index output");
            let output = String::from_utf8(output).expect("UTF-8");
            assert!(output.starts_with("Workspace index\nfiles\t"));
            assert!(!output.contains("Workspace index: ready"));
            assert!(output.contains("1 retried"));
            assert!(output.contains(&format!("{failed} failed")));
            if failed > 0 {
                assert!(output.contains("failed\tbroken.txt: prepare: invalid text encoding"));
            }
        }
    }

    #[test]
    fn index_summary_uses_node_fields_and_reports_retries_and_duration() {
        let result = IndexResult {
            files_scanned: 9,
            files_added: 2,
            files_modified: 1,
            files_pending: 1,
            files_unchanged: 4,
            files_deleted: 3,
            files_failed: 1,
            entities_created: 24,
            duration_micros: 61_500_000,
            ..IndexResult::default()
        };
        let mut bytes = Vec::new();
        write_index_result(&mut bytes, Path::new("/workspace"), &result).expect("render output");
        assert_eq!(
            String::from_utf8(bytes).expect("render output"),
            "Workspace index\nfiles\t9 scanned, 2 added, 1 modified, 1 retried, 4 unchanged, 3 deleted, 1 failed\nentities\t24\nduration\t1m 2s (61500ms)\nroots\t/workspace\n",
        );
    }

    #[test]
    fn index_and_drop_summaries_format_windows_paths() {
        let root = Path::new(r"\\?\D:\workspace\repo");
        let expected = if cfg!(windows) {
            r"D:\workspace\repo"
        } else {
            r"\\?\D:\workspace\repo"
        };
        let mut bytes = Vec::new();
        write_index_result(&mut bytes, root, &IndexResult::default()).expect("index output");
        assert!(
            String::from_utf8(bytes)
                .expect("UTF-8")
                .contains(&format!("roots\t{expected}\n"))
        );
        let mut bytes = Vec::new();
        write_index_drop_result(&mut bytes, root, &true.into()).expect("drop output");
        assert_eq!(
            String::from_utf8(bytes).expect("UTF-8"),
            format!("Dropped index for {expected}\n")
        );
    }

    #[test]
    fn index_colors_distinguish_failures_and_respect_explicit_color_mode() {
        let result = IndexResult {
            files_scanned: 1,
            files_failed: 1,
            ..IndexResult::default()
        };
        for (color, terminal, styled) in [
            (ColorMode::Always, false, true),
            (ColorMode::Never, true, false),
            (ColorMode::Auto, false, false),
        ] {
            let mut bytes = Vec::new();
            write_index_with_options(
                &mut bytes,
                Path::new("/workspace"),
                &result,
                None,
                OutputOptions {
                    color,
                    ..OutputOptions::default()
                },
                terminal,
            )
            .expect("render output");
            let output = String::from_utf8(bytes).expect("render output");
            assert_eq!(output.contains("\x1b[31m1 failed\x1b[0m"), styled);
            assert_eq!(output.contains("\x1b["), styled);
        }
    }

    #[test]
    fn index_summary_displays_saved_scan_rules() {
        let scan = zg_engine::api::index::options::ScanRulesUpdate {
            globs: Some(vec![
                "*.rs".into(),
                zg_engine::api::index::options::GlobRule {
                    pattern: "!vendor/**".into(),
                    case_insensitive: true,
                },
            ]),
            include_hidden: Some(true),
            use_default_ignores: Some(false),
            ignore_files: Some(vec!["custom.ignore".into()]),
            max_depth: Some(Some(2)),
            max_file_size_bytes: Some(Some(4096)),
            follow_symlinks: Some(true),
            nested_git: Some(false),
            ..Default::default()
        }
        .apply(&ScanRules::default())
        .expect("saved scan rules");
        let mut bytes = Vec::new();
        write_index_with_options(
            &mut bytes,
            Path::new("/workspace"),
            &IndexResult::default(),
            Some(&scan),
            OutputOptions::default(),
            false,
        )
        .expect("summary");
        let output = String::from_utf8(bytes).expect("UTF-8");
        assert!(output.contains("\nroots\t/workspace (glob=*.rs iglob=!vendor/** hidden no-ignore ignore-file=custom.ignore max-depth=2 max-filesize=4096 follow nested-git=false)\n"));
    }

    #[test]
    fn empty_index_has_the_node_file_type_tip() {
        let mut bytes = Vec::new();
        write_index_result(&mut bytes, Path::new("/workspace"), &IndexResult::default())
            .expect("render output");
        let output = String::from_utf8(bytes).expect("render output");
        assert!(output.contains("duration\t0ms (0ms)"));
        assert!(output.contains("tip\tNo indexable files were found. Run `zg --help file-types`"));
    }

    #[test]
    fn authorization_groups_verified_destinations_and_relative_storage() {
        let status = AuthorizationStatus {
            root: "/workspace".into(),
            path: "/workspace/.zvec-grep/authorization.json".into(),
            grants: vec![AuthorizationGrantStatus {
                images: false,
                model: "qwen/text-embedding-v4".into(),
                endpoint: "https://provider.test:8443/v1/embeddings".into(),
                endpoint_host: "provider.test:8443".into(),
            }],
        };
        let mut bytes = Vec::new();
        write_authorization_status(&mut bytes, &status, ColorMode::Never, true)
            .expect("render output");
        let output = String::from_utf8(bytes).expect("render output");
        assert!(output.contains("Remote embedding authorized\n  /workspace\n"));
        assert!(output.contains("Workspace"));
        assert!(output.contains("qwen/text-embedding-v4"));
        assert!(output.contains("provider.test:8443"));
        assert!(!output.contains("https://"));
        assert!(output.contains("Workspace scope · .zvec-grep/authorization.json"));
        assert!(output.contains(".zvec-grep/authorization.json"));
        assert!(!output.contains("\x1b["));
    }

    #[test]
    fn missing_authorization_shows_grant_command() {
        let status = AuthorizationStatus {
            root: "/workspace".into(),
            path: "/workspace/.zvec-grep/authorization.json".into(),
            grants: Vec::new(),
        };
        let mut bytes = Vec::new();
        write_authorization_status(&mut bytes, &status, ColorMode::Never, false)
            .expect("render output");
        assert_eq!(
            String::from_utf8(bytes).expect("render output"),
            "○ Remote Embedding is not authorized\n  /workspace\n\nRun\n  zg --auth grant --capability embedding --scope workspace\n",
        );
    }

    #[test]
    fn compact_summary_has_one_heading_and_preserves_partial_failure_details() {
        let mut result = IndexResult {
            files_scanned: 4946,
            files_added: 4946,
            entities_created: 155_654,
            duration_micros: 87_000_000,
            ..IndexResult::default()
        };
        let render = |result: &IndexResult, width| {
            let mut bytes = Vec::new();
            write_compact_index(
                &mut bytes,
                Path::new("/repo"),
                result,
                None,
                StatusTheme { color: false },
                width,
            )
            .expect("summary");
            String::from_utf8(bytes).expect("text")
        };
        let text = render(&result, 80);
        let marker = if unicode_supported() { "◆" } else { "*" };
        assert!(text.starts_with(&format!("{marker} Index ready")));
        assert_eq!(text.matches("Index ready").count(), 1);
        assert_eq!(text.lines().count(), 3);
        assert!(text.contains("· 1m 27s\n  4,946 added · 155,654 entities\n  /repo\n"));
        for columns in [30, 39, 40, 59, 79, 119] {
            let output = render(&result, columns);
            let heading = output.lines().next().expect("heading");
            for cjk in [false, true] {
                let width: usize = heading
                    .chars()
                    .map(|value| {
                        if cjk {
                            value.width_cjk().unwrap_or(0)
                        } else {
                            value.width().unwrap_or(0)
                        }
                    })
                    .sum();
                assert!(width <= columns, "{columns} columns, CJK={cjk}: {heading}");
            }
        }
        assert!(
            render(&result, 30)
                .lines()
                .next()
                .expect("narrow heading")
                .len()
                < text.lines().next().expect("heading").len()
        );
        result.files_failed = 1;
        result
            .failed_files
            .push(zg_engine::api::info::result::FailedFile {
                path: "/repo/broken.txt".into(),
                reason: "invalid text\x1b[2J".into(),
            });
        let text = render(&result, 80);
        assert!(text.contains("Index incomplete"));
        assert!(text.contains("1 failed"));
        assert!(text.contains("broken.txt: invalid text [2J"));
        assert!(!text.contains("Index ready"));
        assert!(!text.contains('\x1b'));
        let empty = render(&IndexResult::default(), 80);
        assert!(empty.contains("No indexable files"));
        assert!(empty.contains("Run: zg --help file-types"));
        result.files_failed = 0;
        result.files_added = 0;
        result.failed_files.clear();
        assert!(render(&result, 80).starts_with(&format!("{marker} Index up to date")));
    }
}
