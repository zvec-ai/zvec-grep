//! Dispatch before zg initializes tracing or Tokio. The ripgrep CLI owns
//! process-wide logging, stdio, config loading and the final exit status.

use std::ffi::OsString;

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
            // Keep zg extensions, their validation and the MCP engine together.
            Arg::Long(
                "managed" | "rev" | "limit" | "modified-after" | "modified-before" | "home"
                | "model-cache" | "api-key" | "device" | "allow-remote" | "mode" | "force-direct"
                | "rg",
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
