//! `zg --callers` and `zg --callees`: read call edges from a graph index.
//!
//! The query reads an existing workspace index through the shared storage and
//! renders the same text format as the full CLI's never-colored output. It
//! never refreshes or builds the index: build one with `zg --index --graph`
//! first. A query needs graph indexing enabled; the read holds the workspace
//! shared lock so a concurrent rebuild cannot remove the index mid-read.

use std::{
    ffi::OsString,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use zg_code::{
    EngineError,
    domain::{Direction, GlobRule, GraphEdgeKind},
    find::SymbolDefinition,
};
use zg_store::{
    query::{
        api::{RelationshipOptions, RelationshipResult},
        relationships::pipeline::query_symbols,
    },
    store::IndexStore,
    types::WorkspaceIndexStorageOptions,
    workspace::{
        domain::WorkspaceLayout,
        lock::{LockMode, acquire_workspace_lock},
        manifest::read_workspace_manifest,
    },
};

use super::{print_error, print_info};

const RELATIONSHIP_USAGE: &str = "Usage:
  zg --callers <symbol> [root] [options]
  zg --callees <symbol> [root] [options]

Options:
  -g, --glob <GLOB>    Workspace-relative glob; prefix ! to exclude; repeatable
  --iglob <GLOB>       Case-insensitive glob; repeatable
  --limit <N>          Maximum call sites per matching symbol (default: 20, max: 50)

Globs follow the same ordered rules as ordinary search and filter definitions
and suggestions, not call-site files.
Names may be scope-qualified, such as Class::method. Same-name definitions are
shown separately, with each related definition and its call-site location.
Text line and byte-column numbers are one-based.
A truncation notice indicates additional visible call sites beyond the limit.
Unresolved references are excluded, so empty results do not prove that a
relationship is absent.
Requires graph indexing enabled with zg --index --graph; add --rebuild for an
existing index. A query does not refresh or build the index.";

/// Entry point for parsed `--callers`/`--callees` arguments.
pub(crate) fn run(args: &[OsString], direction: Direction) -> ExitCode {
    let parsed = match parse_relationship_args(args) {
        Ok(parsed) => parsed,
        Err(message) => return print_error(message),
    };
    let ParsedRelationship::Args {
        symbol,
        root,
        globs,
        limit,
    } = parsed
    else {
        return print_info(RELATIONSHIP_USAGE);
    };
    let Some(symbol) = symbol else {
        let _ = writeln!(io::stderr().lock(), "{RELATIONSHIP_USAGE}");
        return print_error("a symbol is required");
    };
    let options = RelationshipOptions {
        symbol: symbol.to_string_lossy().trim().to_owned(),
        kinds: Some(vec![GraphEdgeKind::Calls]),
        globs,
        limit,
        ..RelationshipOptions::default()
    };
    if let Err(error) = options.validate() {
        return report_error(&error);
    }
    match query_relationships(root.as_deref().map(Path::new), &options, direction) {
        Ok(result) => match write_relationships(io::stdout().lock(), &result, direction) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(_) => ExitCode::from(2),
        },
        Err(error) => report_error(&error),
    }
}

/// Parsed relationship arguments, or a request for the help text.
enum ParsedRelationship {
    Help,
    Args {
        symbol: Option<OsString>,
        root: Option<OsString>,
        globs: Vec<GlobRule>,
        limit: Option<usize>,
    },
}

fn parse_relationship_args(args: &[OsString]) -> Result<ParsedRelationship, String> {
    let mut symbol: Option<OsString> = None;
    let mut root: Option<OsString> = None;
    let mut globs: Vec<GlobRule> = Vec::new();
    let mut limit: Option<usize> = None;
    let mut positional_only = false;
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        i += 1;
        let flag = if positional_only { None } else { arg.to_str() };
        let Some(flag) = flag else {
            push_positional(arg, &mut symbol, &mut root)?;
            continue;
        };
        let value = |i: &mut usize, flag: &str| -> Result<OsString, String> {
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
                .inspect(|_| *i += 1)
        };
        match flag {
            "--" => positional_only = true,
            "-h" | "--help" => return Ok(ParsedRelationship::Help),
            "-g" | "--glob" | "--iglob" => {
                let pattern = value(&mut i, flag)?;
                globs.push(GlobRule {
                    pattern: pattern.to_string_lossy().into_owned(),
                    case_insensitive: flag == "--iglob",
                });
            }
            "--limit" => {
                let text = value(&mut i, flag)?;
                limit = Some(
                    text.to_string_lossy()
                        .parse()
                        .map_err(|error| format!("invalid {flag} value: {error}"))?,
                );
            }
            _ => {
                if let Some(rest) = flag.strip_prefix("--")
                    && let Some((name, attached)) = rest.split_once('=')
                {
                    match name {
                        "glob" | "iglob" => globs.push(GlobRule {
                            pattern: attached.to_owned(),
                            case_insensitive: name == "iglob",
                        }),
                        "limit" => {
                            limit = Some(
                                attached
                                    .parse()
                                    .map_err(|error| format!("invalid --limit value: {error}"))?,
                            );
                        }
                        _ => return Err(format!("unknown option: --{name}")),
                    }
                    continue;
                }
                if flag.starts_with('-') && flag != "-" {
                    return Err(format!("unknown option: {flag}"));
                }
                push_positional(arg, &mut symbol, &mut root)?;
            }
        }
    }
    Ok(ParsedRelationship::Args {
        symbol,
        root,
        globs,
        limit,
    })
}

fn push_positional(
    arg: &OsString,
    symbol: &mut Option<OsString>,
    root: &mut Option<OsString>,
) -> Result<(), String> {
    if symbol.is_none() {
        *symbol = Some(arg.clone());
    } else if root.is_none() {
        *root = Some(arg.clone());
    } else {
        return Err(format!(
            "unexpected extra argument: {}",
            arg.to_string_lossy()
        ));
    }
    Ok(())
}

/// Reads the query under the workspace shared lock.
fn query_relationships(
    root: Option<&Path>,
    options: &RelationshipOptions,
    direction: Direction,
) -> Result<RelationshipResult, EngineError> {
    let requested = zg_store::utils::resolve_directory(root)?;
    let Some((source_root, layout)) = find_workspace(&requested)? else {
        return Err(missing_index());
    };
    let operation = match direction {
        Direction::In => "callers",
        Direction::Out => "callees",
        Direction::Both => "relationships",
    };
    let _lock = acquire_workspace_lock(&layout, LockMode::Shared, operation)?;
    // The lock keeps a concurrent rebuild from swapping the index; the
    // manifest is read again under the lock, as the engine's admission does.
    let workspace = read_workspace_manifest(&source_root, &layout)?.ok_or_else(missing_index)?;
    let descriptor = workspace.index().descriptor().ok_or_else(missing_index)?;
    if !descriptor.graph() {
        return Err(EngineError::unsupported("graph support is disabled")
            .with_help("Rebuild the index with `zg --index --rebuild --graph`."));
    }
    let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadOnly {
        storage_path: layout.index_dir().to_path_buf(),
        graph_enabled: true,
    })?;
    let result = query_symbols(&store, options, direction);
    let close = store.close();
    let result = result?;
    close?;
    Ok(result)
}

/// Finds the nearest workspace at or above the directory with a published
/// manifest. Lite keeps the index inside the workspace, so no external
/// storage registry participates in discovery.
fn find_workspace(directory: &Path) -> Result<Option<(PathBuf, WorkspaceLayout)>, EngineError> {
    let mut root = directory.to_path_buf();
    loop {
        let storage = root.join(".zvec-grep");
        if storage.join("manifest.json").is_file() {
            return Ok(Some((root.clone(), WorkspaceLayout::at(storage)?)));
        }
        if !root.pop() {
            return Ok(None);
        }
    }
}

fn missing_index() -> EngineError {
    EngineError::not_found("workspace index is unavailable; run `zg --index` first")
}

fn report_error(error: &EngineError) -> ExitCode {
    let _ = writeln!(io::stderr().lock(), "error: {error:#}");
    if let Some(help) = error.help() {
        let _ = writeln!(io::stderr().lock(), "help: {help}");
    }
    ExitCode::from(2)
}

/// Writes the plain-text rendering shared with the full CLI's color-off form.
///
/// # Errors
/// Returns the underlying writer error.
fn write_relationships(
    mut writer: impl Write,
    result: &RelationshipResult,
    direction: Direction,
) -> io::Result<()> {
    // Lite queries always filter to Calls, so the label is always call-based.
    let label = match direction {
        Direction::In => "Callers",
        Direction::Out => "Callees",
        Direction::Both => "Callers and callees",
    };
    if result.matches.is_empty() {
        writeln!(writer, "No matches.")?;
    }
    for (index, matched) in result.matches.iter().enumerate() {
        if index > 0 {
            writeln!(writer)?;
        }
        writeln!(writer, "{}", definition(&matched.symbol))?;
        writeln!(writer, "  {label}:")?;
        if matched.edges.is_empty() {
            writeln!(writer, "    No resolved call sites.")?;
        }
        for edge in &matched.edges {
            let endpoint = edge
                .symbol
                .as_ref()
                .map_or_else(|| "(symbol unavailable)".to_owned(), definition);
            if direction == Direction::Both {
                let orientation = match edge.direction {
                    Direction::In => "in",
                    Direction::Out => "out",
                    Direction::Both => "both",
                };
                writeln!(
                    writer,
                    "    {} ({orientation}) {endpoint}",
                    edge.kind.as_str()
                )?;
            } else {
                writeln!(writer, "    {endpoint}")?;
            }
            let path = &edge.file_path.display();
            let location = match (edge.line, edge.column) {
                (Some(line), Some(column)) => {
                    format!("{path}:{line}:{}", column.saturating_add(1))
                }
                (Some(line), None) => format!("{path}:{line}"),
                (None, _) => format!("{path} (position unavailable)"),
            };
            let marker = if edge.kind == GraphEdgeKind::Calls {
                "call at"
            } else {
                "at"
            };
            writeln!(writer, "      {marker} {location}")?;
        }
        if matched.truncated {
            writeln!(writer, "    ... more call sites omitted")?;
        }
    }
    if !result.suggestions.is_empty() {
        writeln!(writer, "\nSuggestions (retry with an exact name):")?;
        for symbol in &result.suggestions {
            writeln!(writer, "  {}", definition(symbol))?;
        }
    }
    Ok(())
}

/// One definition header: control characters are blanked as in the engine.
fn definition(symbol: &SymbolDefinition) -> String {
    let name = clean(&symbol.name);
    let location = format!("{}:{}", symbol.file_path.display(), symbol.start_line);
    format!("{name}  {}", clean(&location))
}

fn clean(value: &str) -> String {
    value
        .chars()
        .map(|value| if value.is_control() { ' ' } else { value })
        .collect()
}
