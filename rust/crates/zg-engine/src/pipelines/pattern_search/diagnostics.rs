//! Describe the structured search request in MCP and engine responses.
use crate::api::context::result::RgDiagnostics;
use std::path::PathBuf;

use super::{CheckedPaths, HARD_IGNORED_DIRECTORIES, types::PatternSearchRequest};

const EMBEDDED_BACKEND: &str = "grep";
const EMBEDDED_COMMAND: &str = "[embedded-grep]";

pub(super) fn diagnostics(
    request: &PatternSearchRequest,
    checked_paths: &CheckedPaths,
    truncated: bool,
) -> RgDiagnostics {
    RgDiagnostics {
        revision: request.revision.clone(),
        unindexed_files: Vec::new(),
        index_warnings: Vec::new(),
        skipped_non_utf8_paths: None,
        backend: EMBEDDED_BACKEND.to_owned(),
        command: PathBuf::from(EMBEDDED_COMMAND),
        args: diagnostic_args(request),
        ignored_directories: HARD_IGNORED_DIRECTORIES
            .into_iter()
            .map(PathBuf::from)
            .collect(),
        missing_paths: checked_paths.missing.clone(),
        searched_paths: checked_paths.existing.clone(),
        limit: request.limit,
        truncated,
    }
}

fn diagnostic_args(request: &PatternSearchRequest) -> Vec<String> {
    let scan = &request.options;
    let options = &scan.matching;
    let mut args = Vec::new();
    for (enabled, name) in [
        (options.smart_case, "--smart-case"),
        (options.line_regexp, "--line-regexp"),
        (options.invert_match, "--invert-match"),
        (options.multiline, "--multiline"),
        (options.multiline_dotall, "--multiline-dotall"),
        (options.crlf, "--crlf"),
        (options.text, "--text"),
        (options.no_unicode, "--no-unicode"),
        (options.stop_on_nonmatch, "--stop-on-nonmatch"),
        (options.no_ignore_dot, "--no-ignore-dot"),
        (options.no_ignore_files, "--no-ignore-files"),
        (options.no_ignore_global, "--no-ignore-global"),
        (options.no_ignore_parent, "--no-ignore-parent"),
        (options.no_ignore_vcs, "--no-ignore-vcs"),
        (options.one_file_system, "--one-file-system"),
        (options.glob_case_insensitive, "--glob-case-insensitive"),
    ] {
        if enabled {
            args.push(name.to_owned());
        }
    }
    for (value, name) in [
        (options.max_count, "--max-count"),
        (options.threads, "--threads"),
        (options.regex_size_limit, "--regex-size-limit"),
        (options.dfa_size_limit, "--dfa-size-limit"),
    ] {
        push_diagnostic_value(&mut args, name, value.map(|value| value.to_string()));
    }
    for (enabled, name) in [
        (options.fixed_strings, "--fixed-strings"),
        (options.ignore_case, "--ignore-case"),
        (options.word_regexp, "--word-regexp"),
        (scan.hidden, "--hidden"),
        (scan.no_ignore, "--no-ignore"),
        (scan.follow, "--follow"),
    ] {
        if enabled {
            args.push(name.to_owned());
        }
    }
    push_diagnostic_value(
        &mut args,
        "--max-depth",
        scan.max_depth.map(|n| n.to_string()),
    );
    push_diagnostic_value(
        &mut args,
        "--max-filesize",
        scan.max_file_size_bytes.map(|n| n.to_string()),
    );
    for glob in &scan.globs {
        args.extend(["--glob".to_owned(), glob.clone()]);
    }
    for glob in &scan.insensitive_globs {
        args.extend(["--iglob".to_owned(), glob.clone()]);
    }
    for rule in &options.glob_rules {
        args.extend([
            if rule.case_insensitive {
                "--iglob"
            } else {
                "--glob"
            }
            .to_owned(),
            rule.pattern.clone(),
        ]);
    }
    for (name, values) in [
        ("--type", &scan.file_types),
        ("--type-not", &scan.excluded_file_types),
        ("--regexp", &request.patterns),
    ] {
        for value in values {
            args.extend([name.to_owned(), value.clone()]);
        }
    }
    for pattern_file in &options.pattern_files {
        args.extend([
            "--file".to_owned(),
            pattern_file.to_string_lossy().into_owned(),
        ]);
    }
    if let Some(revision) = &request.revision {
        args.extend(["--rev".to_owned(), revision.clone()]);
    }
    args
}

fn push_diagnostic_value(args: &mut Vec<String>, name: &str, value: Option<String>) {
    if let Some(value) = value {
        args.extend([name.to_owned(), value]);
    }
}
