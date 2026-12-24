pub(crate) mod compact;
mod context;
mod media_plan;
mod relationships;

pub use compact::{
    CompactRenderOverrides, format_page_numbers_compact, format_unavailable_reasons,
    format_word_header_bracket, format_word_pages, format_word_section,
    has_actionable_page_unavailable_reasons,
};
pub use media_plan::{MediaDeliveryPlan, MediaDeliveryStatus, PlannedMediaEntry};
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

use thiserror::Error;
use zg_engine::api::context::{
    ContextResult,
    result::{ContentRange, ContextItem},
};

use crate::{WorkspaceStatus, highlight::highlight_ranges, output_path, theme::StatusTheme};

/// Writes a warning with a trailing blank line, highlighting its label and commands.
/// # Errors
/// Returns the underlying writer error.
pub fn write_warning(
    mut writer: impl Write,
    warning: &str,
    color: crate::ColorMode,
    terminal: bool,
) -> io::Result<()> {
    let theme = crate::theme::StatusTheme::new(color, terminal);
    let message = if let Some(message) = warning.strip_prefix("Warning:") {
        write!(writer, "{}", theme.warning("Warning:"))?;
        message
    } else {
        warning
    };
    for (index, part) in message.split('`').enumerate() {
        if index % 2 == 1 {
            write!(writer, "{}", theme.path(&format!("`{part}`")))?;
        } else {
            write!(writer, "{part}")?;
        }
    }
    writeln!(writer, "\n")
}

/// Presents an incompatible index without exposing internal diagnostics by default.
/// # Errors
/// Returns the underlying writer error.
pub fn write_index_incompatible_error(
    mut writer: impl Write,
    report: &zg_engine::ErrorReport,
    options: crate::OutputOptions,
    terminal: bool,
) -> io::Result<()> {
    let theme = crate::theme::StatusTheme::new(options.color, terminal);
    writeln!(
        writer,
        "{}",
        theme.danger(&format!("Error: {}", report.message))
    )?;
    let command = if let Some(root) = report.workspace_root.as_deref() {
        let shell = if cfg!(windows) { " (PowerShell)" } else { "" };
        writeln!(
            writer,
            "\nRebuild the index for {} to continue{shell}:",
            theme.path(&crate::theme::display_path(root))
        )?;
        format!("zg --index --rebuild {}", quote_rebuild_root(root))
    } else {
        writeln!(
            writer,
            "\nRun the rebuild command with the index directory to continue:"
        )?;
        "zg --index --rebuild <index-directory>".to_owned()
    };
    writeln!(writer, "  {}", theme.path(&command))?;
    if options.debug {
        writeln!(
            writer,
            "\nDiagnostics:\n{}",
            crate::format_error_report(report)
        )?;
    }
    Ok(())
}

fn quote_rebuild_root(root: &Path) -> String {
    // Keep the actual absolute path: quoting a display-only `~` would prevent expansion.
    let path = output_path(root).display().to_string();
    if cfg!(windows) {
        format!("'{}'", path.replace('\'', "''"))
    } else if !path.is_empty()
        && path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/_-.".contains(&byte))
    {
        path
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

/// Writes only native file paths, separated by newlines or NUL bytes.
///
/// # Errors
/// Returns the underlying writer error.
pub fn write_file_paths(
    mut writer: impl Write,
    paths: &[std::path::PathBuf],
    null: bool,
) -> io::Result<()> {
    for path in paths {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            writer.write_all(path.as_os_str().as_bytes())?;
        }
        #[cfg(not(unix))]
        writer.write_all(path.to_string_lossy().as_bytes())?;
        writer.write_all(if null { b"\0" } else { b"\n" })?;
    }
    writer.flush()
}

/// Writes a context reply in the stable CLI text layout.
///
/// # Errors
///
/// Returns the underlying writer error.
pub fn write_context_result(writer: impl Write, result: &ContextResult) -> io::Result<()> {
    write_rg_context_result(writer, result, false, |value| value)
}

fn write_rg_context_result(
    mut writer: impl Write,
    result: &ContextResult,
    color: bool,
    heading: impl Fn(String) -> String,
) -> io::Result<()> {
    if result.items.is_empty() {
        writeln!(writer, "{}", heading("No matches.".into()))?;
        return Ok(());
    }
    let mut previous_path: Option<&Path> = None;
    for item in &result.items {
        if previous_path != Some(item.relative_path.as_path()) {
            if previous_path.is_some() {
                writeln!(writer)?;
            }
            writeln!(
                writer,
                "{}",
                heading(output_path(&item.relative_path).display().to_string())
            )?;
            previous_path = Some(item.relative_path.as_path());
        }
        if matches!(item.range, ContentRange::Pdf { .. }) {
            write_pdf_rg_preview(&mut writer, item, color)?;
            continue;
        }
        if matches!(item.range, ContentRange::Word { .. }) {
            write_word_rg_preview(&mut writer, item, color)?;
            continue;
        }
        let content = item.content.trim_end();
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

/// Writes one Word (`.docx`) lexical entity's section, pages, and selected context windows (T06 / T17).
///
/// # Errors
/// Returns the underlying writer error.
pub(crate) fn write_word_rg_preview(
    writer: &mut impl Write,
    item: &ContextItem,
    color: bool,
) -> io::Result<()> {
    let active_range = item.excerpt_range.as_ref().unwrap_or(&item.range);
    writeln!(
        writer,
        "  {}",
        compact::format_word_header_bracket(item, active_range)
    )?;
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

/// Search fallback diagnostics shared by terminal and MCP presentation.
pub fn rg_warnings(result: &ContextResult) -> impl Iterator<Item = String> + '_ {
    result.diagnostics.rg.iter().flat_map(|rg| {
        let unavailable = (!rg.unindexed_files.is_empty()).then(|| format!(
            "searching {} files as raw content because no usable extraction index is available; run `zg --index` in their workspace to search extracted text.",
            rg.unindexed_files.len()
        ));
        unavailable.into_iter().chain(rg.index_warnings.iter().cloned())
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
    mut writer: impl Write,
    result: &ContextResult,
    options: crate::OutputOptions,
    terminal: bool,
) -> io::Result<()> {
    use zg_engine::api::context::result::ContextSource;
    let theme = StatusTheme::new(options.color, terminal);
    if result.source == ContextSource::Rg {
        return write_rg_context_result(writer, result, theme.color, |value| value);
    }
    context::write(&mut writer, result, options, terminal, None, None)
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
        return write_rg_context_result(writer, result, theme.color, |value| value);
    }
    context::write(&mut writer, result, options, terminal, media_plan, overrides)
}

#[derive(Debug, Error)]
#[error("Unknown help topic: {0}")]
pub struct HelpTopicError(String);

/// Returns the stable CLI help text for a command or topic.
///
/// # Errors
///
/// Returns an error when `topic` is not part of the public help surface.
pub fn help_text(topic: Option<&str>) -> Result<String, HelpTopicError> {
    let text = match topic {
        None => return Ok(main_help()),
        Some("search") => SEARCH_HELP,
        Some("callers" | "callees") => RELATIONSHIP_HELP,
        Some("index") => INDEX_HELP,
        Some("status") => STATUS_HELP,
        Some("config") => CONFIG_HELP,
        Some("auth") => AUTH_HELP,
        Some("server") => SERVER_HELP,
        Some("install") => INSTALL_HELP,
        Some("uninstall") => UNINSTALL_HELP,
        Some("help") => HELP_HELP,
        Some("models") => MODELS_HELP,
        Some("file-types") => FILE_TYPES_HELP,
        Some("environment" | "env") => ENVIRONMENT_HELP,
        Some("version") => VERSION_HELP,
        Some(topic) => return Err(HelpTopicError(topic.to_owned())),
    };
    Ok(text.to_owned())
}

/// Prints the stable CLI help text.
///
/// # Errors
///
/// Returns an error when `topic` is not part of the public help surface or
/// stdout fails for a reason other than a closed pipe.
pub fn print_help(topic: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    writeln!(crate::stdout(), "{}", help_text(topic)?)?;
    Ok(())
}

fn main_help() -> String {
    format!(
        "zvec-grep {}\n\n{MAIN_HELP_BODY}",
        env!("CARGO_PKG_VERSION")
    )
}

const MAIN_HELP_BODY: &str = r#"Usage:
  zg <query> [options]
  zg --<management-command> [options]

Search:
  <query>        Search indexed context (no command prefix)
  --rg           Run managed ripgrep

Relationships:
  --callers      Show incoming call sites for a symbol
  --callees      Show outgoing call sites for a symbol

Management:
  --index        Build, rebuild, or drop the workspace index
  --status       Show workspace and index status
  --config       Configure provider credentials, embedding models, and FTS defaults
  --auth         Manage Workspace Remote Embedding authorization
  --server       Start, stop, inspect, or run the shared MCP server
  --install      Install agent integrations
  --uninstall    Remove agent integrations
  --help [topic] Show help for search, a management command, or a topic
  --version      Print the installed version

Bare words such as query, index, and help are literal search text.
Positional words are joined into one query; repeat --hybrid for separate queries.
Terminal, redirected, and piped output all default to --preview short.
Use --preview detail for detailed metadata, file grouping, and full previews.

Examples:
  zg "where authentication is validated"
  zg --fts "AuthService"
  zg --rg -F "AuthService" src
  zg --rg --files src -g '*.ts'
  zg --index --embedding local/potion-code-16m-v2
  zg --status
  zg --auth status
  zg --server on
  zg --config model set local/potion-code-16m-v2 --device metal
  zg --install

Environment:
  ZVEC_GREP_HOME        Runtime and daemon state directory; Workspace indexes stay under <root>/.zvec-grep
  ZVEC_GREP_MODE        Default client mode: direct, server, or auto
  ZVEC_GREP_EMBEDDING   Default model for new indexes and auth grant
  ZVEC_GREP_API_KEY     Embedding provider credential fallback
  ZVEC_GREP_SERVER_URL  MCP server URL used by CLI clients

Run zg --help models or zg --help file-types for supported indexing capabilities.
Run zg --help environment for all variables, scopes, aliases, and precedence.
Run zg --help search or zg --help <topic> for specific help.
Use zg -h/--help for this page and zg -v/--version for the version."#;

const RELATIONSHIP_HELP: &str = r"Usage:
  zg --callers <symbol> [root] [options]
  zg --callees <symbol> [root] [options]

Options:
  -g, --glob <GLOB>                Workspace-relative glob; prefix ! to exclude; repeatable
  --iglob <GLOB>                   Case-insensitive glob; repeatable
  --limit <N>                      Maximum call sites per matching symbol (default: 20, max: 50)
  --color <auto|always|never>       Control ANSI colors (default: auto)
  --mode <direct|server|auto>       Select the execution mode (default: auto)

Globs follow the same ordered rules as ordinary search and filter definitions
and suggestions, not call-site files.
Names may be scope-qualified, such as Class::method. Same-name definitions are
shown separately, with each related definition and its call-site location.
Call-site locations always refer to the caller file, including calls without
symbol metadata. Text line and byte-column numbers are one-based.
A truncation notice indicates additional visible call sites beyond the limit.
Unresolved references are excluded, so empty results do not prove that a relationship is absent.
Output is readable text, shared with MCP text content.
Requires graph indexing enabled with zg --index --graph; add --rebuild for an existing index.
A query does not refresh or build the index.";

const SEARCH_HELP: &str = r#"Usage:
  zg <query> [options]
  zg --hybrid <query> --fts <query> --vector <query> [--fuse]
  zg --rg [rg-options] <pattern> [path...]
  zg --rg --files [discovery-options] [path...]

Search routes:
  positional words                  File paths use current files and literal text; other words form one hybrid query
  --hybrid <query>                  Add an explicit hybrid query
  --fts <query>                     Add an exact/lexical query
  --vector <query>                  Add a semantic/vector query
  --fuse                            Fuse all query groups into one ranked list
  --rg                              Run exhaustive managed ripgrep

Positional arguments are joined with spaces, even if separately quoted:
  zg connection pool timeout                 One query: connection pool timeout
  zg "connection pool" "timeout"             The same query, with a warning
  zg "connection pool" "socket timeout"      One query, with a warning
  zg --hybrid "connection pool" --hybrid "socket timeout"
                                            Two explicit queries
The warning is written to stderr when multiple nonempty positional arguments
include one with internal whitespace. Shell quote characters are not available.
--hybrid, --fts, and --vector remain separate, repeatable queries.
Managed --rg keeps its pattern and path arguments separate.
An ordinary single path-shaped query such as auth.ts first matches current file
names without reading contents. If no name matches, current source is searched
literally. A complete miss returns No matches., including with a warm index.
Automatic path lookup prints a warning on stderr; use --hybrid to force
hybrid search. Explicit query routes, trace, refresh, workspace checks and symbol options bypass it.
With --files, every positional argument is an input file or directory; no pattern
is required. Use -g 'auth.ts' to select files by name.

Result options:
  --limit <n>                       Maximum results per group (default: 7)
  --preview <none|short|full|detail> Indexed output detail (default: short)
  --color <auto|always|never>       Color output (default: auto)
  --debug                           Print diagnostics to stderr
  --trace                           Include per-hit indexed search trace
  --refresh <background|wait|off>   Refresh policy (defaults: server=background, direct=off)
                                    In direct mode, background warns and falls back to off
  --check-workspace                 Report workspace freshness on stderr (default: off)
                                    Direct scans the workspace. Server uses watcher coverage and index health.
                                    With --refresh off, recent changes may still be buffered by the watcher.
                                    Auto uses the daemon when online and scans directly when offline.
  --mode <direct|server|auto>       Select indexed query transport (default: auto)

Preview modes: none keeps one source line; short uses compact bounded source;
full shows each complete indexed entity; detail adds metadata, outlines, and file grouping.
Full previews do not expand beyond the matched entity. TTY affects only color.
Multi-query results start each nonempty group with its original query and position.
Plain output uses -- query i/n: text --; colored output adds a dim separator rule.
Auto colors terminal output and leaves pipes plain; NO_COLOR disables auto color.
Use --color always to retain color in pipes, or --color never to disable it.

All preview modes preserve result order, ranks, and matched content.
A result appears in each matching group; only --fuse combines groups.

Embedding runtime:
  --api-key <key>                   Embedding provider API key
  --model-cache <path>              Local model cache directory
  --device <device>                 auto, cpu, metal, vulkan, cuda
  --allow-remote                    Allow Remote Embedding for this command only

Device and model-cache overrides apply to this query and its refresh only;
they do not change saved workspace settings.

File filters:
  -g, --glob <glob>                 Include paths; prefix with ! to exclude; repeatable
  --iglob <glob>                    Case-insensitive path glob; repeatable
  -t, --type <format>               Include an engine format, e.g. rust or markdown
  -T, --type-not <format>           Exclude an engine format; repeatable
  --category <category>             Include an engine category, e.g. code or document
  --category-not <category>         Exclude a file category; repeatable
  --modified-after <time>           Only files modified after a date or epoch milliseconds
  --modified-before <time>          Only files modified before a date or epoch milliseconds
  --symbol-type <type>              alias, class, enum, function, interface, module, value
  --prefer-symbol                   Prefer exact indexed symbols

Managed --rg uses the embedded Rust regex engine (--engine default).
Matching: -F, -i/-s/-S, -w/-x, -v, -U, --multiline-dotall, --crlf, -a.
Bounds: -A/-B/-C, -m/--max-count (per file), -j/--threads (0 = automatic).
Discovery: -u/-uu/-uuu, --no-ignore-*, --one-file-system, globs and types.
File listing: --files prints all selected paths without reading their contents;
-0/--null uses NUL separators. No index or daemon is needed in any client mode.
The list is sorted and has no headings or result limit. Recursive discovery
skips .git and .zvec-grep; explicit file inputs are still listed.
--limit is rejected with --files.
Exit status for --files: 0 = files found, 1 = no files, 2 = discovery error.
Patterns preserve whitespace; -e accepts empty patterns and leading "-".
Unicode BOM decoding is automatic. PCRE2, compressed search, explicit encoding,
and options that replace rg's output format are not supported.

Environment:
  ZVEC_GREP_MODE         Default client mode: direct, server, or auto
  ZVEC_GREP_API_KEY      Embedding provider credential fallback
  ZVEC_GREP_ENDPOINT     Remote Embedding endpoint fallback
  ZVEC_GREP_MODEL_CACHE  Local embedding model cache directory
  ZVEC_GREP_DEVICE       Local embedding device: auto, cpu, metal, vulkan, or cuda

See zg --help environment for precedence and Server-mode scope."#;

const INDEX_HELP: &str = r"Usage:
  zg --index [root] [options]
  zg --index [root] --rebuild [options]
  zg --index [root] --drop

Index options:
  --rebuild                         Rebuild the existing index
  --graph[=true|false]               Enable or disable graph indexing; omitted keeps saved setting
  --fts-lang <name>                  Expand an FTS language preset; explicit FTS fields override it
  --fts-tokenizer <name>             Native tokenizer name for this workspace
  --fts-filter <filters>             Ordered comma-separated native filters before auto detection
  --no-auto-code-filter              Skip automatic insertion of the code filter
  --fts-extra-params <json>           JSON object of analysis parameters; {} clears
  --drop                            Permanently remove the workspace index
  --debug                           Print skipped-file diagnostics to stderr
  --mode <direct|server|auto>       Select indexing transport
  --color <auto|always|never>       Color output (default: auto)

Graph indexing defaults to disabled for new indexes. Changing it on an existing
index requires --rebuild, for example: zg --index --rebuild --graph.

Dropping an index runs immediately without a confirmation prompt.

FTS settings apply to the whole workspace index. Without FTS options or global
FTS defaults, a new workspace uses standard + lowercase with no extra parameters.
Explicit fields override the selected preset and global defaults. Setting only
filters or extra parameters inherits the global tokenizer, which defaults to standard.
Rebuilds of compatible indexes start from the saved analysis.
Initial builds and rebuilds prepend code to the resolved filters in code-dominant
workspaces unless code is already present or --no-auto-code-filter is set.
Use --fts-filter '' --no-auto-code-filter to disable all filters. Refreshes reuse
the saved analysis.
Changing any saved setting requires --rebuild. Supplied filters and
extra parameters replace the complete list/object. Indexing and querying use the
same saved analysis; zg --status reports the effective configuration.

Language presets: zh uses jieba + lowercase; other built-in languages, including
en/de/fr/es/pt/ru, use standard + lowercase and the corresponding stemmer.
List effective presets with zg --config fts langs.
~/.zvec-grep/fts-languages.json can replace or add complete presets. CLI presets
are expanded before direct/server dispatch. Editing mappings does not change
saved analysis; use --rebuild --fts-lang <name> to apply an updated preset.

Embedding options:
  --embedding <model>               Single text embedding model for this workspace
  --api-key <key>                   Embedding provider API key
  --endpoint <url>                  Embedding provider endpoint
  --model-cache <path>              Local model cache directory
  --device <device>                 auto, cpu, metal, vulkan, cuda
  --embedding-concurrency <n>        Embedding execution budget (index only)
  --allow-remote                    Allow Remote Embedding for this command only

Explicit --device and --model-cache values are saved after successful indexing;
omitted options keep their saved values. Changes do not require --rebuild.
Precedence: CLI > Environment > Workspace > Global config > Backend default.

Index embedding concurrency:
  Applies only to index construction and updates, including automatic indexing
  and refresh; query-vector inference keeps its own defaults. The CLI option
  is accepted only with --index and is never saved in workspace settings.
  llama.cpp: C is concurrent contexts on CPU/Metal/CUDA, default 1.
    Direct pools use the operation's C. Server execution across all llama.cpp
    models/devices is capped by ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM (default 1).
    Client C limits its own operation and cannot enlarge Server capacity.
    ZVEC_GREP_LLAMA_THREADS_PER_CONTEXT fixes CPU threads per context in both
    Direct and Server mode. Default:
    max(1, floor(available logical CPUs / 2 / pool capacity)). GPU contexts
    use one CPU helper thread. Server capacity and thread settings require
    restart; client C changes neither. Batch packing is managed internally.
  Transformers/ORT: C controls CPU/CUDA session count in direct mode (default 1),
    capped by available hardware concurrency. Server pools use the startup
    ZVEC_GREP_EMBEDDING_CONCURRENCY value; client C only limits execution within
    the pool. Requests above capacity warn and are capped; omitted C uses capacity.
    ZVEC_GREP_ORT_THREAD_BUDGET configures one global CPU intra-op pool shared by
    all ORT models; defaults to half the available logical threads, rounded up.
    Client C never resizes Server pools or changes their thread configuration.
    Batch and prefetch limits are independent of the client's C.
    Values must be positive; requests above server pool capacity are capped.
  Bekko: CPU batch tasks; defaults to 1, capped at 8.
  Potion/model2vec: concurrent batch tasks; defaults to 2, with an independent
    CPU worker-pool capacity. No cap of 8 is applied.
  Remote: concurrent requests; adaptive scheduling may reduce the limit after
    failures or rate limits. No cap of 8 is applied.
  Precedence: CLI/API override, ZVEC_GREP_EMBEDDING_CONCURRENCY, legacy
    ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM for llama.cpp indexing, then defaults.
  Explicit CLI overrides work without restarting the Server. Environment
    changes require restarting the Server so it inherits the new value.

Scan rules:
  -g, --glob <glob>                 Include paths; prefix with ! to exclude; repeatable
  --iglob <glob>                    Case-insensitive path glob; repeatable
  -t, --type <format>               Include an engine format, e.g. rust or markdown; repeatable
  -T, --type-not <format>           Exclude an engine format; repeatable
  --hidden[=true|false]              Include hidden paths except .git and .zvec-grep
  --no-ignore[=true|false]           Do not apply default or .gitignore rules
  --nested-git[=true|false]          Scan nested Git repositories and submodules
  --ignore-file <path>              Add an explicit ignore file; repeatable
  --max-depth <n>                   Maximum directory depth
  --max-filesize <size>             Maximum bytes or K/M/G/T size
  -L, --follow[=true|false]          Follow symbolic links safely
  --reset-paths                     Clear inherited scanning settings

Type filters use the same file-name rules as indexed queries and intersect
with path globs. Scan rules are saved; omitted options keep their saved values.

Interactive remote indexing asks to allow once, allow for this workspace, or
cancel. Non-interactive indexing requires --allow-remote or a workspace grant.

Workspaces are identified by their root paths; different roots may share a directory name.

This version indexes text only with one embedding model per workspace.
For a new index, zg --index uses --embedding, then ZVEC_GREP_EMBEDDING, then
the configured default, then a workspace recommendation: local/potion-code-16m-v2
for code or local/bekko-256-int8 for text. Analysis uses index scan rules and
file sizes capped at 64 KiB per file. Data/configuration and ambiguous formats
do not affect the code/text ratio. Ties or insufficient evidence use Potion Code.
When --embedding is omitted, stderr explains the analysis and selected model.
Interactive searches prompt to select an embedding model before creating a
missing index and display the same workspace analysis. Local and remote models
have separate tabs; the configured preference and recommendation appear before
other downloaded local or configured remote models. Use arrows or Tab to switch,
Enter to confirm, and Esc to exit. Remote models require data authorization.
CLI searches wait for the complete index, including in --mode server.
Non-interactive searches never create an index; run zg --index first.
Model changes require --rebuild. Failed files are recorded; successful files
remain searchable after a rebuild. Rebuilding a compatible index keeps saved
settings unless you override them. After an index version mismatch, run
zg --index --rebuild with the options you want. It uses new-index defaults
for omitted settings.

Environment:
  ZVEC_GREP_MODE         Default client mode: direct, server, or auto
  ZVEC_GREP_EMBEDDING    Default model for new indexes and auth grant
  ZVEC_GREP_API_KEY      Embedding provider credential fallback
  ZVEC_GREP_ENDPOINT     Remote Embedding endpoint fallback
  ZVEC_GREP_MODEL_CACHE  Local embedding model cache directory
  ZVEC_GREP_DEVICE       Local embedding device: auto, cpu, metal, vulkan, or cuda

Index-only embedding concurrency:
  ZVEC_GREP_EMBEDDING_CONCURRENCY  Index/update execution concurrency override
  Applies to automatic indexing and refresh, never query-vector inference.
  Explicit CLI/API index settings take precedence. Invalid values warn and use
  automatic selection. Server mode reads the Server process environment;
  restart the Server after changing it. Overrides are not persisted.

See zg --help environment for precedence and Server-mode scope.";

const STATUS_HELP: &str = r"Usage:
  zg --status [root] [--mode <direct|server|auto>] [--check-ready]

Shows Coverage, Embedding, FTS, and Storage for the nearest workspace.
Coverage includes the file counts and any non-ready state; unavailable
statistics are shown as Unavailable with the current state.

--check-ready preserves the normal output and exits non-zero unless the
Workspace index is ready.

Output:
  --color <auto|always|never>       Color output (default: auto)";

const CONFIG_HELP: &str = r"Usage:
  zg --config provider set <provider> --api-key <key>
  zg --config model set <model> [--endpoint <url> | --device <device>] [--default]
  zg --config fts set [--fts-lang <name>] [--fts-tokenizer <name>] [--fts-filter <filters>] [--fts-extra-params <json>]
  zg --config fts langs

Provider options:
  --api-key <key>                   Default API key for the provider

Model options:
  --endpoint <url>                  Endpoint for a remote embedding model
  --device <device>                 Local device: auto, cpu, metal, vulkan, cuda
  --default                         Use this model for new indexes

Remote models support --endpoint; local models support --device. At least one
model option is required. --default may be used alone or with a runtime option.
Each workspace uses one model for text content. Existing indexes continue to
use their stored model.

FTS options:
  --fts-lang <name>                  Built-in language or user-defined preset; list with fts langs
  --fts-tokenizer <name>             Native tokenizer name for new workspaces
  --fts-filter <filters>             Ordered comma-separated native filter names; empty clears
  --fts-extra-params <json>           Parameter object, e.g. stemmer_lang or cut_mode; {} clears

At least one FTS option is required. Supplied lists and parameter objects replace
the previous value; omitted fields are preserved. FTS defaults apply to new
indexes and rebuilds after a version mismatch. Compatible indexes retain their
analysis. Use zg --index --rebuild with FTS options to change it.
These defaults are saved in ~/.zvec-grep/fts.json (tokenizer, filters, extraParams).
The initial defaults are standard + lowercase. Updating only filters or extra
parameters preserves the configured tokenizer.

Language presets are expanded before explicit FTS fields are applied. zh uses
jieba + lowercase; other built-in languages, including en/de/fr/es/pt/ru, use
standard + lowercase and a language-specific stemmer.
~/.zvec-grep/fts-languages.json can replace or add complete presets.
zg --config fts langs lists effective settings and sources. Mapping edits take
effect on the next explicit --fts-lang selection; saved defaults stay unchanged.

Other global settings are stored in ~/.zvec-grep/config.json.";

const AUTH_HELP: &str = r"Usage:
  zg --auth grant [root] --capability embedding --scope workspace [--embedding <model>]
  zg --auth status [root]
  zg --auth revoke [root]

Manage the Remote Embedding grant stored in the Workspace under
.zvec-grep/authorization.json. Workspace grants are shared by zg CLI and zg MCP.

--embedding selects the Remote Embedding model to authorize; it does not run
embedding. If omitted, auth grant uses the existing Workspace index model, then
ZVEC_GREP_EMBEDDING.

--endpoint selects the exact provider URL to authorize; otherwise the stored
index endpoint, ZVEC_GREP_ENDPOINT, or provider default is used. Grants bind the
canonical source root, username, model, and endpoint. Moving the source or changing
the username requires authorization again. A matching path and username can reuse
the grant on another machine. Granting sends no remote data.

Output:
  --color <auto|always|never>       Color output (default: auto)

Scopes used during operations:
  once                              Current CLI command or Agent tool call only
  workspace                         Persisted in this Workspace

Use --allow-remote on zg <query> or zg --index to authorize Remote Embedding for
that command only. This authorization is not persisted. API credentials
configure a provider but do not grant permission.

Environment used by auth grant:
  ZVEC_GREP_EMBEDDING               Default model for new indexes and auth grant
  ZVEC_GREP_API_KEY                 Embedding provider credential fallback
  ZVEC_GREP_ENDPOINT                Remote Embedding endpoint fallback";

const SERVER_HELP: &str = r"Usage:
  zg --server --stdio [--token-file <path>] [--mcp-toolset <agent|full>]
  zg --server on [--listen 127.0.0.1:7999] [--token-file <path>] [--mcp-toolset <agent|full>]
  zg --server off [--token-file <path>]
  zg --server status [--check-ready]
  zg --server run [--listen 127.0.0.1:7999] [--token-file <path>] [--mcp-toolset <agent|full>]

--stdio is the MCP client bootstrap transport. It safely starts or reuses the
shared daemon, proxies MCP over stdin/stdout, and leaves the daemon running
when the client disconnects.

The server listens on loopback. Authentication is disabled by default; pass a
token file or set ZVEC_GREP_SERVER_TOKEN to require Bearer authentication.
The public MCP endpoint defaults to the agent toolset (indexed search and callers/callees).
Use --mcp-toolset full, or ZVEC_GREP_MCP_TOOLSET=full, to expose managed rg and
the four index and status tools. CLI managed rg, index, and status commands
continue to use the daemon's internal administration endpoint.
--check-ready exits non-zero unless the server is ready.

Environment:
  ZVEC_GREP_HOME               Runtime and daemon state directory; Workspace indexes stay under <root>/.zvec-grep
  ZVEC_GREP_SERVER_URL         MCP server URL used by CLI clients
  ZVEC_GREP_SERVER_TOKEN       Server/client Bearer token
  ZVEC_GREP_SERVER_TOKEN_FILE  File containing the Server/client Bearer token
  ZVEC_GREP_MCP_TOOLSET        Server MCP surface: agent or full

See zg --help environment for daemon startup scope.";

const INSTALL_HELP: &str = r"Usage:
  zg --install [--target codex|claude|qwen|qoder|opencode|cursor|copilot|vscode|grok|pi|antigravity|all|auto] [--mcp-transport stdio|http] [--mcp-toolset agent|full] [--yes] [--force]
  zg --install --upgrade-installed [--dry-run]

Options:
  --target <agent>                  codex, claude, qwen, qoder, opencode, cursor, copilot, vscode, grok, pi, antigravity, auto, or all; repeatable
  --mcp-transport <stdio|http>      MCP connection mode (default: stdio)
  --mcp-toolset <agent|full>        Daemon MCP toolset (default: agent)
  --mcp-tool-timeout <seconds>      MCP tool timeout where supported (default: 600)
  --mcp-token-env <name>            HTTP mode Bearer token environment variable
  --yes                             Install detected agents without prompting
  --force                           Replace conflicting unmanaged configuration
  --upgrade-installed              Migrate existing integrations without installing new ones
  --launcher PATH                  Use a stable absolute executable with --upgrade-installed
  --dry-run                        Preview migration without writing files

Upgrade scans existing entries in known user configuration files.
It preserves transport, custom settings, permissions, guidance and comments;
HTTP entries are unchanged. Unsupported launchers require manual migration.
Changed files receive a unique .zg-upgrade-*.bak backup beside the original.
No daemon is started. Reconnect agents afterwards; HTTP users run zg --server on.
Upgrade options cannot be combined with target or installation settings.

The qoder target configures Qoder CLI and Qoder IDE together.
The copilot target configures GitHub Copilot CLI and Agent Host. The vscode
target configures detected VS Code profiles and shared Copilot instructions.
The grok target configures Grok Build's user-level config.toml, global
rules file, and tool pre-approval.
The pi target configures built-in MCP in ~/.pi/agent/mcp.json and the active
global context file. PI_CODING_AGENT_DIR overrides this directory; use native
filesystem paths (file:// and Windows shell drive paths are unsupported).
New servers use direct exposure and a timeout in seconds. Reinstall preserves
user exposure/enabled settings and existing HTTP authentication when no token
option is supplied. Use /reload or a new session; replacement MCP extensions
must be disabled separately. Remote Embedding may require the user to run
zg --auth grant in their terminal before retrying.
The antigravity target (alias: agy) configures CLI and IDE integrations in
~/.gemini/config/mcp_config.json. Check the result with agy mcp list.
For authenticated HTTP, configure the header in Antigravity. Its global MCP
config does not expand --mcp-token-env from the process environment.

Interactive setup detects supported agents, configures stdio by default, and
starts the shared daemon. In stdio mode an agent reconnect also starts the
daemon automatically after a reboot. HTTP users manage later daemon restarts.
Codex, Claude Code, Qwen Code, Qoder CLI, OpenCode, Copilot, VS Code,
Grok Build, Pi, and Antigravity receive managed guidance. Qoder IDE has no supported global Rules
file, so only its MCP configuration is managed.
Codex and Claude Code receive local tool pre-approval. Grok Build receives
pre-approval through its permission rules unless the configuration already
defines a [permission] table. Remote Embedding
authorization remains separate and is requested by zvec-grep on first remote
use. Restart the agent or open a new session after installation. This does not
install the npm package.";

const UNINSTALL_HELP: &str = r"Usage:
  zg --uninstall [--target codex|claude|qwen|qoder|opencode|cursor|copilot|vscode|grok|pi|antigravity|all|auto] [--yes]

Use --target agy as a shorthand for --target antigravity.

Removes zvec-grep-managed MCP configuration, agent-specific approval, and
guidance. The qoder target removes the managed Qoder CLI and IDE integration
together. The pi target removes its managed server and guidance blocks from
the effective agent directory; unrelated configuration and context are kept.";

const HELP_HELP: &str = r"Usage:
  zg --help [topic]
  zg -h [topic]
  zg <topic> --help

A single known positional topic with -h or --help selects that topic.
Other search input with -h or --help shows search help.

Topics:
  search                             Indexed search and managed ripgrep
  index, status, config, auth         Workspace management
  server, install, uninstall          Server and agent integrations
  help, version                      Help and version output
  models                             Supported embedding models
  file-types                         Supported file types and structural parsing
  environment, env                   Environment variables and precedence";

const VERSION_HELP: &str = r"Usage:
  zg -v
  zg --version";

const MODELS_HELP: &str = r"Usage:
  zg --help models

Supported text embedding models (one per workspace):
  MODEL                               RUNTIME  INPUT       DIMS  TOKENS  BACKEND
  ----------------------------------  -------  ----------  ----  ------  ---------------
  local/all-minilm-l6-v2              local    text         384     256  transformers
  local/bekko-256-int8                local    text         256   32768  bekko
  local/bge-small-en-v1.5             local    text         384     512  transformers
  local/embeddinggemma-2              local    text         768    8192  llama-cpp
  local/embeddinggemma-300m           local    text         768    2048  llama-cpp
  local/gte-modernbert-base           local    text         768    8192  transformers
  local/jina-embeddings-v2-base-code  local    text         768    8192  transformers
  local/multilingual-e5-small         local    text         384     512  transformers
  local/nomic-embed-text-v1.5         local    text         768    8192  transformers
  local/potion-code-16m-v2            local    text         256    1024  model2vec
  local/potion-multilingual-128m      local    text         256    1024  model2vec
  local/potion-retrieval-32m          local    text         512    1024  model2vec
  local/qwen3-embedding-0.6b          local    text        1024    8192  llama-cpp
  qwen/qwen3-vl-embedding             remote   text        2560   32000  qwen
  qwen/qwen3.7-text-embedding         remote   text        1024  128000  qwen
  qwen/qwen3.7-text-embedding-flash   remote   text        1024  128000  qwen
  qwen/text-embedding-v4              remote   text        1024    8192  qwen

Local models are downloaded to the model cache on first use. Remote models
require provider credentials plus --allow-remote or a Workspace authorization.
This version uses text input only, including for models with image capabilities.

Existing indexes keep their stored model. See zg --help environment for
new-index model selection and runtime precedence.";

const FILE_TYPES_HELP: &str = r"Usage:
  zg --help file-types

Structured code (symbols and scopes):
  TYPE        FILES
  ----------  -------------------------
  c           .c
  cpp         .cc, .cpp, .cxx, .h, .hpp
  go          .go
  java        .java
  javascript  .js, .mjs, .cjs
  jsx         .jsx
  php         .php, .phtml
  python      .py
  rust        .rs
  tsx         .tsx
  typescript  .ts

Component code (JavaScript and TypeScript script blocks):
  TYPE    FILES
  ------  -------
  svelte  .svelte
  vue     .vue

Other code (plain-text chunks):
  TYPE        FILES
  ----------  ----------------
  bash        .sh, .bash, .zsh
  csharp      .cs
  css         .css
  dockerfile  Dockerfile
  kotlin      .kt, .kts
  less        .less
  makefile    Makefile
  ruby        .rb
  scala       .scala
  scss        .scss
  sql         .sql
  swift       .swift

Documents and data:
  TYPE      FILES
  --------  -------------
  csv       .csv
  html      .html, .htm
  json      .json, .jsonc
  markdown  .md, .mdx
  pdf       .pdf (native text + layout; no OCR)
  rst       .rst
  text      .txt
  toml      .toml
  word      .docx (native headings, tables, formulas, images; no OCR)
  xml       .xml
  yaml      .yaml, .yml
  Markdown, PDF, and Word preserve heading structure; other formats use text chunks.
  PDF and Word results include verified physical page numbers when layout is available.

Images outside Word documents and other non-text binary content are not indexed in this version.

Other text:
  Unknown non-binary extensions and extensionless files use text chunks.

Skipped binary types:
  GROUP      EXTENSIONS
  ---------  ----------------------------------------------------------
  Archives   .zip, .tar, .gz, .bz2, .xz, .7z, .rar
  Compiled   .exe, .dll, .dylib, .so, .a, .o, .obj, .wasm, .class, .jar
  Documents  .doc, .docm, .dotx, .dotm, .ppt, .pptx, .xls, .xlsx
  Media      .mp3, .mp4, .mov, .avi, .mkv
  Databases  .db, .sqlite
  Files detected as binary by content are also skipped.

Indexing rules:
  Default size limits:
  KIND   MAX SIZE
  -----  --------
  Code   1 MiB
  Text   256 MiB
  Word   64 MiB
  Data   16 MiB
  Image  10 MiB
  Empty files are skipped. Use --max-filesize to override the size limit.
  Common dependencies, build output, generated files, and lock files are
  ignored by default. .git and .zvec-grep are always skipped.";

const ENVIRONMENT_HELP: &str = r"Usage:
  zg --help environment
  zg --help env

Client and Server:
  ZVEC_GREP_MODE               Default client mode: direct, server, or auto
  ZVEC_GREP_SERVER_URL         MCP server URL used by CLI clients
  ZVEC_GREP_SERVER_TOKEN       Server/client Bearer token
  ZVEC_GREP_SERVER_TOKEN_FILE  File containing the Server/client Bearer token
  ZVEC_GREP_MCP_TOOLSET        Server MCP surface: agent or full

Embedding:
  ZVEC_GREP_EMBEDDING    Default model for new indexes and auth grant
  ZVEC_GREP_API_KEY      Embedding provider credential fallback
  ZVEC_GREP_ENDPOINT     Remote Embedding endpoint fallback
  ZVEC_GREP_MODEL_CACHE  Local embedding model cache directory
  ZVEC_GREP_DEVICE       Local embedding device: auto, cpu, metal, vulkan, or cuda
  ZVEC_GREP_ORT_THREAD_BUDGET  Global ORT CPU intra-op thread configuration
    Default: half the available logical threads, rounded up; capped by hardware.
    All model/device pools share it. It is not a total process thread limit.
    Restart the Server after changing it.

Embedding concurrency:
  ZVEC_GREP_EMBEDDING_CONCURRENCY  Index/update concurrency default
    ORT: direct-mode session count, or fixed per-model/device Server pool capacity.
    CPU/CUDA default to 1. Client index overrides only limit pool execution;
    they cannot expand Server capacity. Queries share the same model pool.
    Other backends retain their index-only defaults and override precedence.
  CLI/API index setting, this variable, llama.cpp context setting, then defaults.
  Invalid values warn and use defaults. Restart the Server after environment changes.
  These settings are not persisted in workspace configuration.

Qwen credential aliases:
  DASHSCOPE_API_KEY  Qwen credential fallback after ZVEC_GREP_API_KEY
  QWEN_API_KEY       Qwen credential fallback after DASHSCOPE_API_KEY

State:
  ZVEC_GREP_HOME                    Runtime and daemon state directory; Workspace indexes stay under <root>/.zvec-grep

Advanced:
  ZVEC_GREP_METAL_KEEP_RESIDENCY       Set to 1 to keep llama.cpp Metal residency enabled (advanced)
  ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM  llama.cpp context capacity (default 1)
    Direct index fallback after ZVEC_GREP_EMBEDDING_CONCURRENCY;
    fixed Server execution limit across llama.cpp models/devices.
  ZVEC_GREP_LLAMA_THREADS_PER_CONTEXT  CPU threads per context in Direct and Server mode
  NO_COLOR                             Disable automatic terminal colors; --color overrides it

Agent integration paths:
  CODEX_HOME            Codex configuration directory used by zg --install
  CLAUDE_CONFIG_DIR     Claude configuration directory used by zg --install
  GROK_HOME             Grok Build configuration directory used by zg --install
  PI_CODING_AGENT_DIR   Pi agent directory used by zg --install/--uninstall
  QWEN_HOME             Qwen Code configuration directory used by zg --install
  QODER_CONFIG_DIR      Qoder CLI configuration directory used by zg --install
  QODER_IDE_MCP_PATH    Full Qoder IDE SharedClientCache/mcp.json path used by zg --install
  QODER_IDE_EXECUTABLE  Qoder IDE executable used by automatic install-target detection
  OPENCODE_CONFIG       OpenCode configuration file used by zg --install
  CURSOR_CONFIG_DIR     Cursor configuration directory used by zg --install
  COPILOT_HOME          GitHub Copilot configuration and instructions directory
  VSCODE_USER_DIR       Complete VS Code User profile directory override
  VSCODE_PORTABLE       VS Code portable installation directory
  VSCODE_APPDATA        Base directory for VS Code release channels

Precedence:
  Remote credentials               CLI > Workspace snapshot > Global config > Environment
  Device/model cache               CLI > Environment > Workspace > Global config > Backend default
  New-index model                  --embedding > ZVEC_GREP_EMBEDDING > Global config
  Client mode                      --mode > ZVEC_GREP_MODE > Global config
  Qwen environment credential      ZVEC_GREP_API_KEY > DASHSCOPE_API_KEY > QWEN_API_KEY

Server scope:
  zg --index forwards its ZVEC_GREP_EMBEDDING default to Server and auto modes.
  Direct MCP calls use the embedding environment inherited by the daemon.
  Restart the daemon after changing its embedding runtime environment.

Explicit CLI options take priority. Help output never prints or stores
environment values.";

#[cfg(test)]
mod output_tests {
    use super::*;
    use crate::{OutputOptions, PreviewMode};
    use zg_engine::api::context::result::{
        ContextContentRole, ContextCoverage, ContextDiagnostics, ContextItemKind, ContextSource,
        MatchedBy,
    };

    #[test]
    fn incompatible_index_without_a_root_requires_an_explicit_directory() {
        let report = zg_engine::EngineError::index_incompatible("missing root").report();
        let mut output = Vec::new();
        write_index_incompatible_error(&mut output, &report, OutputOptions::default(), false)
            .expect("render recovery guidance");
        let output = String::from_utf8(output).expect("UTF-8 output");
        assert!(output.contains("zg --index --rebuild <index-directory>"));
        assert!(
            !output
                .lines()
                .any(|line| line.trim() == "zg --index --rebuild")
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_output_preserves_non_utf8_path_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(b"file-\xff.ts".to_vec()));
        let mut output = Vec::new();
        write_file_paths(&mut output, &[path], true).expect("file output");
        assert_eq!(output, b"file-\xff.ts\0");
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
            source_page_spans: Vec::new(),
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
            media: Vec::new(),
            retrieval_evidence: Vec::new(),
            embedding_truncated: false,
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
            ContextMediaItem, LocalPageLocation, MediaRenderStatus, WordMediaKind, WordMetadata,
            WordPageCompleteness, WordPageLocatorMethod, WordPageUnavailableReason, WordUnitKind,
        };

        // T17: Short preview where match is near the bottom (top truncated, bottom not truncated),
        // with long single line, embedding_truncated, and omitted media handle.
        let mut lines: Vec<String> = (1..=14).map(|i| format!("Paragraph {i} body text.")).collect();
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
            occurrence_id: "occ-formula-1".into(),
            kind: WordMediaKind::Formula,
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
        assert!(rendered.contains("note: embedding_input_truncated"), "{rendered}");
        assert!(rendered.contains("\n  …\n"), "top truncation marker missing: {rendered}");
        assert!(rendered.contains("..."), "single-line truncation missing: {rendered}");
        assert!(rendered.contains("needle_target"), "{rendered}");
        assert!(
            rendered.contains("(use --export-media, --media, or zvec_grep_read_media) handle=zgmv1.signed.handle"),
            "{rendered}"
        );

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
            indexed_rendered.contains("[Deployment > Canary > Rollback | body | p.8-10]"),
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
            rg_out.contains("[Deployment > Canary > Rollback | body | p.2,9]"),
            "{rg_out}"
        );
        assert!(rg_out.contains("[pages: 2]"), "window 1 page label missing: {rg_out}");
        assert!(rg_out.contains("[pages: 9]"), "window 2 page label missing: {rg_out}");
        assert!(rg_out.contains("page two match"), "{rg_out}");
        assert!(rg_out.contains("page nine match"), "{rg_out}");
        assert!(rg_out.contains("…"), "{rg_out}");
        assert!(!rg_out.contains("SECRET_GAP_TEXT_OMITTED"), "gap text leaked: {rg_out}");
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
                location_part: Some(WordLocationPart::Body),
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
                location_part: Some(WordLocationPart::Table),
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
                location_part: Some(WordLocationPart::Comment),
                author: Some("Legal".into()),
                ..WordMetadata::default()
            },
            "请确认间接损失豁免条款。",
        );

        let mut res = indexed_result();
        res.items = vec![body_item, table_item, comment_item];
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
        .expect("render docx items");
        let rendered = String::from_utf8(out).expect("UTF-8");
        assert!(
            rendered.contains("#1 docs/msa.docx [3. 违约责任 > 3.2.1 赔偿上限 | body p#42-45 | ~p.8]\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("#2 docs/msa.docx [3. 违约责任 > 3.2.1 赔偿上限 | table#2 r1-6]\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("#3 docs/msa.docx [3. 违约责任 > 3.2.1 赔偿上限 | comment by Legal]\n"),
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

    #[test]
    #[allow(clippy::too_many_lines)]
    fn s07_short_preview_truncation_projects_exact_preview_pages_and_s08_unifies_media_indices() {
        use zg_engine::api::context::result::{
            ContextMediaItem, ContextPageSpan, LocalPageLocation, MediaRenderStatus,
            WordMediaKind, WordMetadata, WordPageCompleteness, WordPageLocatorMethod,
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
            occurrence_id: occ.to_owned(),
            kind: WordMediaKind::Image,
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

        // 1. CLI text mode: short preview projects exact `preview_pages: 9` (NOT 8,9!) and
        //    assigns unified global `#1`, `#2`, `#1 (deduplicated -> #1)` across both hits!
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
            rendered.contains("#1 runbook.docx [Deploy > Rollback | body | p.8-9]\n"),
            "{rendered}"
        );
        assert!(
            rendered.contains("preview_pages: 9\n"),
            "short preview showing only page 9 lines must project preview_pages: 9: {rendered}"
        );
        assert!(rendered.contains("media: #1 [image] occ-a"), "{rendered}");
        assert!(rendered.contains("media: #2 [image] occ-b"), "{rendered}");
        assert!(
            rendered.contains("media: #1 [image] occ-a-dup")
                && rendered.contains("(deduplicated -> #1)"),
            "{rendered}"
        );
        // Must NOT reset numbering to #1 on hit 2's distinct image B!
        assert!(
            !rendered.contains("media: #1 [image] occ-b"),
            "distinct media on hit 2 must be #2, not #1: {rendered}"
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
        write_context_with_options_and_media_plan(
            &mut mcp_out,
            &res,
            OutputOptions {
                preview: PreviewMode::Short,
                color: crate::ColorMode::Never,
                ..OutputOptions::default()
            },
            false,
            &plan,
        )
        .expect("render with plan");
        let mcp_rendered = String::from_utf8(mcp_out).expect("utf8");
        assert!(mcp_rendered.contains("media: #1 [image] occ-a") && mcp_rendered.contains("(attached)"));
        assert!(mcp_rendered.contains("media: #2 [image] occ-b") && mcp_rendered.contains("(attached)"));
        assert!(
            !mcp_rendered.contains("omitted"),
            "attached media must never emit contradictory omitted wording: {mcp_rendered}"
        );
    }
}
