//! Process entry point. rg owns parsing, traversal, worker scheduling, output
//! and exit status. Only workspace policy and additional inputs live here.
use std::{ffi::OsString, process::ExitCode};

use crate::{api::pattern::parse_modified_time, pipelines::direct_search::PdfSources};

pub(crate) fn run_cli(args: &[OsString]) -> ExitCode {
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
            let include = super::workspace_filter(&root, paths)?;
            plan.filter_entry(move |entry| {
                include(entry)
                    && (entry.is_stdin()
                        || entry.file_type().is_some_and(|kind| kind.is_dir())
                        || super::in_modified_range(entry.path(), after, before))
            });
        }
        let pdfs = PdfSources::default();
        plan.set_source(move |path| {
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
            {
                pdfs.read(path)
            } else {
                Ok(None)
            }
        });
        plan.print_worktree()
    })
}
