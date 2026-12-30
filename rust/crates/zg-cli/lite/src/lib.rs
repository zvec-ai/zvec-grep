//! Minimal standalone process CLI around the shared pattern and code kernels.

use std::{
    ffi::OsString,
    io::{self, Write},
    process::ExitCode,
};

#[cfg(feature = "code")]
use std::path::Path;

#[cfg(feature = "code")]
use zg_code::{
    domain::GlobRule,
    find::{self, DefinitionOptions, DefinitionPreview, DefinitionResult, DefinitionSource},
};
use zg_pattern::selection::StorageExclusions;
pub use zg_pattern::{
    BoundaryMode, CaseMode, PatternQuery, SearchConfig, SearchHit, SearchOptions, WalkConfig,
    pattern_search,
};

#[cfg(not(feature = "code"))]
const USAGE: &str = "Usage: zg --rg [OPTIONS] PATTERN [PATH ...]";
#[cfg(feature = "code")]
const USAGE: &str = "Usage: zg --rg [OPTIONS] PATTERN [PATH ...]
       zg --find-definition [OPTIONS] <symbol> [root]";

fn print_info(message: &str) -> ExitCode {
    match writeln!(io::stdout().lock(), "{message}") {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(2),
    }
}

#[cfg(feature = "code")]
fn print_error(message: impl std::fmt::Display) -> ExitCode {
    let _ = writeln!(io::stderr().lock(), "error: {message}");
    ExitCode::from(2)
}

/// Run the process CLI once with arguments following the executable name.
/// Use [`pattern_search`] for repeated queries without global CLI state.
pub fn run(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    let mut args: Vec<_> = args.into_iter().collect();
    if let [arg] = args.as_slice() {
        match arg.to_str() {
            Some("-v" | "--version") => return print_info(env!("CARGO_PKG_VERSION")),
            Some("-h" | "--help") => {
                return print_info(&format!("{USAGE}\nRun zg --rg --help for search options."));
            }
            _ => {}
        }
    }
    // A literal flag may be the value of -e, a replacement or a path after --.
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        if arg == "--" {
            break;
        }
        #[cfg(feature = "code")]
        if arg == "--find-definition" {
            args.remove(i);
            return find_definition(&args);
        }
        if arg == "--rg" {
            args.remove(i);
            return zg_pattern::run_pattern_cli(&args, StorageExclusions::load, |_| {});
        }
        i += 1 + usize::from(arg.to_str().is_some_and(zg_pattern::takes_separate_value));
    }
    let _ = writeln!(io::stderr().lock(), "{USAGE}");
    ExitCode::from(2)
}

#[cfg(feature = "code")]
/// Parsed `--find-definition` arguments, or a request for the help text.
enum ParsedDefinition {
    Help,
    Args {
        symbol: Option<OsString>,
        root: Option<OsString>,
        globs: Vec<GlobRule>,
        limit: Option<usize>,
        preview: DefinitionPreview,
    },
}

#[cfg(feature = "code")]
fn find_definition(args: &[OsString]) -> ExitCode {
    let parsed = match parse_definition_args(args) {
        Ok(parsed) => parsed,
        Err(message) => return print_error(message),
    };
    let ParsedDefinition::Args {
        symbol,
        root,
        globs,
        limit,
        preview,
    } = parsed
    else {
        return print_info(DEFINITION_USAGE);
    };
    let Some(symbol) = symbol else {
        let _ = writeln!(io::stderr().lock(), "{DEFINITION_USAGE}");
        return print_error("a symbol is required");
    };
    let Some(symbol) = symbol.to_str() else {
        return print_error("symbol must be valid UTF-8");
    };
    let options = DefinitionOptions {
        symbol: symbol.to_owned(),
        globs,
        limit,
        preview,
    };
    let root = root.as_deref().map(Path::new);
    let result = match find::search_definitions(root, &options, None, || false) {
        Ok(result) => result,
        Err(error) => return print_error(error),
    };
    match write_definitions(io::stdout().lock(), &result) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(2),
    }
}

#[cfg(feature = "code")]
fn parse_definition_args(args: &[OsString]) -> Result<ParsedDefinition, String> {
    let mut symbol: Option<OsString> = None;
    let mut root: Option<OsString> = None;
    let mut globs: Vec<GlobRule> = Vec::new();
    let mut limit: Option<usize> = None;
    let mut preview = DefinitionPreview::Short;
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
            let next = args
                .get(*i)
                .ok_or_else(|| format!("{flag} requires a value"))?;
            // The next token looking like another option means the value is
            // missing, as in the full CLI: a lone "-" is still a value.
            if next
                .to_str()
                .is_some_and(|text| text.starts_with('-') && text != "-")
            {
                return Err(format!("{flag} requires a value"));
            }
            *i += 1;
            Ok(next.clone())
        };
        match flag {
            "--" => positional_only = true,
            "-h" | "--help" => {
                return Ok(ParsedDefinition::Help);
            }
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
            "--preview" => {
                let text = value(&mut i, flag)?;
                preview = parse_preview(&text.to_string_lossy())?;
            }
            _ => {
                if let Some(rest) = flag.strip_prefix("--")
                    && let Some((name, attached)) = rest.split_once('=')
                {
                    let flag = format!("--{name}");
                    parse_definition_option(&flag, attached, &mut globs, &mut limit, &mut preview)?;
                    continue;
                }
                // As with clap, the rest of a short option token is its
                // attached value, with an optional '=' separator.
                if let Some(rest) = flag.strip_prefix("-g") {
                    globs.push(GlobRule {
                        pattern: rest.strip_prefix('=').unwrap_or(rest).to_owned(),
                        case_insensitive: false,
                    });
                    continue;
                }
                if flag.starts_with('-') && flag != "-" {
                    return Err(format!("unknown option: {flag}"));
                }
                push_positional(arg, &mut symbol, &mut root)?;
            }
        }
    }
    Ok(ParsedDefinition::Args {
        symbol,
        root,
        globs,
        limit,
        preview,
    })
}

#[cfg(feature = "code")]
const DEFINITION_USAGE: &str = "Usage:
  zg --find-definition <symbol> [root] [-g GLOB] [--iglob GLOB] [--limit N]
                       [--preview none|short|full]

Use name, scope::name, scope.name, or ::name for top-level definitions.
Scans source files with embedded grep and parses up to 128 matching code
files (2 MiB each) without an index. An incomplete scan is marked.
A miss does not prove absence. Returns up to 10 locations by default
(maximum 50) and marks omitted matches.
Preview: short (default) shares 24 lines and 3 KiB across up to two
definitions. Use none for signatures only or full for complete entities
within 16 KiB total.";

#[cfg(feature = "code")]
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

#[cfg(feature = "code")]
fn parse_preview(value: &str) -> Result<DefinitionPreview, String> {
    match value {
        "none" => Ok(DefinitionPreview::None),
        "short" => Ok(DefinitionPreview::Short),
        "full" => Ok(DefinitionPreview::Full),
        value => Err(format!("invalid --preview value: {value}")),
    }
}

/// Parses one `--name=value` form of a find-definition option.
#[cfg(feature = "code")]
fn parse_definition_option(
    flag: &str,
    value: &str,
    globs: &mut Vec<GlobRule>,
    limit: &mut Option<usize>,
    preview: &mut DefinitionPreview,
) -> Result<(), String> {
    match flag {
        "--glob" | "--iglob" => globs.push(GlobRule {
            pattern: value.to_owned(),
            case_insensitive: flag == "--iglob",
        }),
        "--limit" => {
            *limit = Some(
                value
                    .parse()
                    .map_err(|error| format!("invalid {flag} value: {error}"))?,
            );
        }
        "--preview" => *preview = parse_preview(value)?,
        _ => return Err(format!("unknown option: {flag}")),
    }
    Ok(())
}

/// Writes the plain-text definition report, mirroring the full CLI without color.
#[cfg(feature = "code")]
fn write_definitions(mut writer: impl Write, result: &DefinitionResult) -> io::Result<()> {
    if result.matches.is_empty() {
        writeln!(writer, "No matches.")?;
    }
    for item in &result.matches {
        let symbol = &item.symbol;
        let lines = if symbol.end_line > symbol.start_line {
            format!("{}-{}", symbol.start_line, symbol.end_line)
        } else {
            symbol.start_line.to_string()
        };
        let location = format!("{}:{lines}", symbol.file_path.display());
        write!(writer, "{}  {}", clean(&symbol.name), clean(&location))?;
        if item.declaration {
            write!(writer, " (declaration)")?;
        }
        writeln!(writer)?;
        match &item.source {
            Some(DefinitionSource::Complete(text) | DefinitionSource::Truncated(text)) => {
                let mut number = symbol.start_line;
                for line in text.lines() {
                    let line = line.replace(|c: char| c.is_control() && c != '\t', " ");
                    writeln!(writer, "  {number} | {line}")?;
                    number += 1;
                }
                if matches!(item.source, Some(DefinitionSource::Truncated(_))) {
                    writeln!(writer, "  … lines {number}-{} omitted", symbol.end_line)?;
                }
            }
            Some(DefinitionSource::Omitted) | None => {
                if let Some(signature) = &item.signature {
                    writeln!(writer, "  {}", signature_preview(signature))?;
                }
                if item.source.is_some() {
                    writeln!(
                        writer,
                        "  … source omitted (byte limit); read the file range above"
                    )?;
                }
            }
        }
    }
    if result.scan_incomplete {
        writeln!(
            writer,
            "... source scan incomplete; narrow the globs or use an index"
        )?;
    }
    if result.truncated {
        writeln!(
            writer,
            "... more matches omitted; narrow the scope or globs"
        )?;
    }
    Ok(())
}

#[cfg(feature = "code")]
fn clean(value: &str) -> String {
    value
        .chars()
        .map(|value| if value.is_control() { ' ' } else { value })
        .collect()
}

#[cfg(feature = "code")]
fn signature_preview(signature: &str) -> String {
    const MAX_CHARS: usize = 512;
    let mut chars = signature.chars();
    let mut preview: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        preview.pop();
        preview.push('…');
    }
    clean(&preview)
}
