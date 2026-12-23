//! Local pattern search without a daemon, index or model runtime.

use std::{
    ffi::OsString,
    io::{self, Write},
    process::ExitCode,
};

use zg_pattern::selection::StorageExclusions;
pub use zg_pattern::{
    BoundaryMode, CaseMode, PatternQuery, SearchConfig, SearchHit, SearchOptions, WalkConfig,
    pattern_search,
};

const USAGE: &str = "Usage: zg --rg [OPTIONS] PATTERN [PATH ...]";

fn print_info(message: &str) -> ExitCode {
    match writeln!(io::stdout().lock(), "{message}") {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(2),
    }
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
    // A literal --rg may be the value of -e, a replacement or a path after --.
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        if arg == "--" {
            break;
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
