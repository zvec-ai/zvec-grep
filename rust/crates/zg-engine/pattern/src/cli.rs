//! Process entry point. rg owns parsing, traversal, worker scheduling, output
//! and exit status. Only workspace policy and additional inputs live here.
use std::{ffi::OsString, path::Path, process::ExitCode};

use crate::{
    modified::{in_modified_range, parse_modified_time},
    selection::{StorageExclusions, filter_entries},
};

/// Run native rg once, before installing a process logger. Only a worktree
/// search needs storage exclusions or host-provided document sources.
pub fn run_pattern_cli(
    args: &[OsString],
    storage: impl FnOnce(&Path) -> anyhow::Result<StorageExclusions>,
    configure: impl FnOnce(&mut ripgrep::Plan),
) -> ExitCode {
    ripgrep::run_cli(args, |mut plan| {
        let root = std::env::current_dir()?;
        if plan.revision().is_some() {
            return super::revision::print(&plan, &root);
        }

        let (after, before) = plan.modified_range();
        let parse = |name: &str, value: Option<&str>| {
            value
                .map(parse_modified_time)
                .transpose()
                .map_err(|err| anyhow::anyhow!("{name} {err}"))
        };
        let after = parse("--modified-after", after)?;
        let before = parse("--modified-before", before)?;
        anyhow::ensure!(
            after.zip(before).is_none_or(|(min, max)| min <= max),
            "--modified-after must not be later than --modified-before"
        );
        let paths = plan.selection().paths;
        if after.is_some() || before.is_some() || paths.len() != 1 || paths[0].is_dir() {
            // Let rg handle .git like any other hidden directory.
            let include = filter_entries(&root, paths, storage(&root)?, &[".zvec-grep"]);
            plan.filter_entry(move |entry| {
                include(entry)
                    && (entry.is_stdin()
                        || entry.file_type().is_some_and(|kind| kind.is_dir())
                        || in_modified_range(entry.path(), after, before))
            });
        }
        configure(&mut plan);
        plan.print_worktree()
    })
}
