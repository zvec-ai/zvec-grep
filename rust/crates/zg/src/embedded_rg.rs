//! Dispatch before zg initializes tracing or Tokio. The ripgrep CLI owns
//! process-wide logging, stdio, config loading and the final exit status.

use std::{ffi::OsString, process::ExitCode, sync::Mutex};

use clap::ValueEnum;
use lexopt::{Arg, Parser};
use zg_cli::ClientMode;

/// Remove only zg's routing switches. Preserve the original OS strings,
/// including short option groups, empty values and everything after `--`.
pub(super) fn arguments(args: &[OsString]) -> Option<Vec<OsString>> {
    if !args.iter().any(|arg| arg == "--rg") {
        return None;
    }
    let mut parser = Parser::from_args(args);
    let mut selected = false;
    let mut mode_seen = false;
    let mut direct_seen = false;
    let mut start = 0;
    let mut forwarded = Vec::with_capacity(args.len() - 1);
    while let Ok(Some(arg)) = parser.next() {
        let width = match arg {
            Arg::Long("rg") if !selected => {
                selected = true;
                1
            }
            Arg::Long("force-direct") if !direct_seen => {
                direct_seen = true;
                1
            }
            Arg::Long("mode") if !mode_seen => {
                mode_seen = true;
                let attached = parser.try_raw_args().is_none();
                let mode = parser.value().ok()?;
                ClientMode::from_str(mode.to_str()?, false).ok()?;
                if attached { 1 } else { 2 }
            }
            Arg::Long("hidden" | "no-ignore" | "follow") => {
                // Skip an attached managed boolean (e.g. --hidden=false) so we
                // still see a later --rev. The selected CLI validates the value.
                let _ = parser.optional_value();
                continue;
            }
            // Keep zg extensions, their validation and the MCP engine together.
            Arg::Long(
                "rev" | "limit" | "modified-after" | "modified-before" | "home" | "model-cache"
                | "api-key" | "device" | "allow-remote" | "mode" | "force-direct" | "rg",
            ) => return None,
            Arg::Value(_) if selected => continue,
            _ => {
                // A value such as `-Fe --rev` must never select Git search.
                match ripgrep_cli::takes_value(&arg) {
                    Some(true) => {
                        if parser.value().is_err() {
                            break;
                        }
                    }
                    None if !selected => return None,
                    _ => {}
                }
                continue;
            }
        };
        let end = args.len() - parser.try_raw_args()?.as_slice().len();
        forwarded.extend_from_slice(&args[start..end - width]);
        start = end;
    }
    if !selected {
        return None;
    }
    forwarded.extend_from_slice(&args[start..]);
    Some(forwarded)
}

pub(super) fn run(mut args: Vec<OsString>) -> ExitCode {
    // Put exclusions before any literal "--" or positional arguments.
    args.insert(0, "--glob=!**/.zvec-grep/".into());
    if let Ok(cwd) = std::env::current_dir()
        && let Ok(globs) = zg_engine::workspace_location::storage_exclusion_globs(&cwd)
    {
        for glob in globs {
            args.insert(0, format!("--glob={glob}").into());
        }
    }

    let pdf = Mutex::new(zg_engine::IndexedPdfReader::default());
    ripgrep_cli::run_cli(args, &|path| {
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
        {
            return Ok(None);
        }
        pdf.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .read(path)
            .map_err(|err| std::io::Error::other(err.help().unwrap_or(err.message()).to_owned()))
    })
}
