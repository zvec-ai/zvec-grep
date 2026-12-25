use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use zg_host_native::PathPolicy;
use zg_pattern::selection::within_size_limit;

use crate::{
    EngineError, EngineResult,
    api::{
        context::options::RgOptions,
        files::{FilesOptions, FilesResult},
    },
};

use super::{
    check_cancelled, compile, matches_modified_time, run_blocking,
    types::{PatternSearchRequest, ScanOptions},
    walk, workspace_filter,
};

pub(crate) async fn list(options: FilesOptions) -> EngineResult<FilesResult> {
    list_with_selection(options, None).await
}

pub(crate) async fn list_with_policy(
    options: FilesOptions,
    policy: Arc<dyn PathPolicy>,
) -> EngineResult<FilesResult> {
    list_with_selection(options, Some(policy)).await
}

async fn list_with_selection(
    options: FilesOptions,
    policy: Option<Arc<dyn PathPolicy>>,
) -> EngineResult<FilesResult> {
    let root = std::path::absolute(options.root.as_deref().unwrap_or_else(|| Path::new(".")))
        .map_err(|error| EngineError::from_io("failed to resolve file discovery root", &error))?;
    let signal = options.signal.as_ref().map_or_else(
        tokio_util::sync::CancellationToken::new,
        tokio_util::sync::CancellationToken::child_token,
    );
    let _cancel_on_drop = signal.clone().drop_guard();
    let request = PatternSearchRequest {
        signal: Some(signal),
        paths: options.paths,
        options: ScanOptions {
            matching: RgOptions {
                glob_rules: options.globs,
                glob_case_insensitive: options.glob_case_insensitive,
                no_ignore_dot: options.no_ignore_dot,
                no_ignore_files: options.no_ignore_files,
                no_ignore_global: options.no_ignore_global,
                no_ignore_parent: options.no_ignore_parent,
                no_ignore_vcs: options.no_ignore_vcs,
                one_file_system: options.one_file_system,
                modified_after_epoch_ms: options.modified_after_epoch_ms,
                modified_before_epoch_ms: options.modified_before_epoch_ms,
                ..RgOptions::default()
            },
            hidden: options.hidden,
            no_ignore: options.no_ignore,
            follow: options.follow,
            file_types: options.file_types,
            excluded_file_types: options.excluded_file_types,
            ignore_files: options.ignore_files,
            max_depth: options.max_depth,
            max_file_size_bytes: options.max_file_size_bytes,
            ..ScanOptions::default()
        },
        ..PatternSearchRequest::default()
    };
    check_cancelled(&request)?;
    run_blocking(move || list_sync(&root, request, policy)).await
}

fn list_sync(
    root: &Path,
    mut request: PatternSearchRequest,
    policy: Option<Arc<dyn PathPolicy>>,
) -> EngineResult<FilesResult> {
    let mut result = FilesResult::default();
    let include = workspace_filter(root, &request.paths)?;
    let explicit = !request.paths.is_empty();
    request.paths.retain(|path| {
        if path.as_os_str().is_empty() {
            result
                .errors
                .push("file discovery input path must not be empty".into());
        } else if path == Path::new("-") {
            result.paths.push(PathBuf::from("<stdin>"));
        } else {
            return true;
        }
        false
    });
    check_cancelled(&request)?;
    if explicit && request.paths.is_empty() {
        return Ok(result);
    }
    let plan = compile(root, &request, 1)?;
    let mut walker = walk(&plan)?;
    let policy_errors = Arc::new(Mutex::new(Vec::new()));
    let errors = Arc::clone(&policy_errors);
    walker.filter_entry(move |entry| {
        if !include(entry) {
            return false;
        }
        let Some(policy) = &policy else {
            return true;
        };
        let selected = if entry.file_type().is_some_and(|kind| kind.is_dir()) {
            policy.can_descend(entry.path())
        } else {
            policy.includes_file(entry.path())
        };
        selected.unwrap_or_else(|error| {
            errors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(error.to_string());
            false
        })
    });

    // The serial walker visits roots in order. Keep each argument's spelling,
    // even when several arguments resolve to the same directory. Missing roots
    // yield errors without a depth-zero entry.
    let mut roots = request.paths.iter().zip(plan.selection().paths);
    let mut current = None;
    for entry in walker.build() {
        check_cancelled(&request)?;
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                result.errors.push(error.to_string());
                continue;
            }
        };
        if let Some(error) = entry.error() {
            result.errors.push(error.to_string());
        }
        if entry.depth() == 0 {
            current = roots.find(|(_, base)| base.as_os_str() == entry.path().as_os_str());
        }
        let file = entry.file_type().is_some_and(|kind| kind.is_file())
            || (entry.depth() == 0 && entry.path().is_file());
        if !file
            || !within_size_limit(&entry, request.options.max_file_size_bytes).unwrap_or_else(
                |error| {
                    result.errors.push(error.to_string());
                    false
                },
            )
            || !matches_modified_time(entry.path(), &request)
        {
            continue;
        }
        let path = entry.path();
        result.paths.push(match current {
            None => path.strip_prefix(root).unwrap_or(path).to_path_buf(),
            Some((input, _)) if input.is_absolute() => entry.into_path(),
            Some((input, _)) if entry.depth() == 0 => input.clone(),
            Some((input, base)) => input.join(path.strip_prefix(base).unwrap_or(path)),
        });
    }
    check_cancelled(&request)?;
    result.errors.append(
        &mut policy_errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    result.paths.sort();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::context::options::RgGlob;

    #[tokio::test]
    async fn zero_size_limit_excludes_empty_and_explicit_files() {
        let root = tempfile::tempdir().expect("workspace");
        std::fs::write(root.path().join("empty.txt"), "").expect("empty file");
        std::fs::write(root.path().join("source.txt"), "needle\n").expect("source file");
        let policy = Arc::new(
            crate::file_selection::ScanPolicy::for_current_source(
                root.path(),
                &crate::domain::ScanRules::default(),
            )
            .expect("scan policy"),
        );
        for paths in [
            Vec::new(),
            vec![PathBuf::from("empty.txt"), PathBuf::from("source.txt")],
        ] {
            let options = FilesOptions {
                root: Some(root.path().to_path_buf()),
                paths,
                max_file_size_bytes: Some(0),
                ..FilesOptions::default()
            };
            let result = list(options.clone()).await.expect("file listing");
            assert!(result.paths.is_empty());
            assert!(result.errors.is_empty());
            let result = list_with_policy(options, policy.clone())
                .await
                .expect("file listing with policy");
            assert!(result.paths.is_empty());
            assert!(result.errors.is_empty());
        }
    }

    #[tokio::test]
    async fn size_limit_applies_to_explicit_files() {
        let root = tempfile::tempdir().expect("workspace");
        std::fs::write(root.path().join("small"), "a").expect("small file");
        std::fs::write(root.path().join("large"), "ab").expect("large file");
        let result = list(FilesOptions {
            root: Some(root.path().to_path_buf()),
            paths: vec!["small".into(), "large".into()],
            max_file_size_bytes: Some(1),
            ..FilesOptions::default()
        })
        .await
        .expect("file listing");
        assert_eq!(result.paths, [Path::new("small")]);
        assert!(result.errors.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_inputs_spelled_as_directories_report_errors() {
        let root = tempfile::tempdir().expect("workspace");
        std::fs::create_dir(root.path().join("src")).expect("src dir");
        std::fs::write(root.path().join("src/keep.rs"), "needle\n").expect("source file");
        for input in [
            "src/keep.rs/",
            "src/keep.rs/.",
            "./src/keep.rs/",
            "./src/keep.rs/.",
        ] {
            let result = list(FilesOptions {
                root: Some(root.path().to_path_buf()),
                paths: vec![PathBuf::from(input)],
                ..FilesOptions::default()
            })
            .await
            .expect("file listing");
            assert!(result.paths.is_empty(), "{input}: {:?}", result.paths);
            assert_eq!(result.errors.len(), 1, "{input}: {:?}", result.errors);
            assert!(
                result.errors[0].contains("keep.rs/")
                    && result.errors[0].contains("Not a directory"),
                "{input}: {:?}",
                result.errors
            );
        }
    }

    #[tokio::test]
    async fn path_globs_match_inputs_with_a_current_directory_prefix() {
        let root = tempfile::tempdir().expect("workspace");
        std::fs::create_dir(root.path().join("src")).expect("src dir");
        std::fs::create_dir(root.path().join("docs")).expect("docs dir");
        std::fs::write(root.path().join("src/keep.rs"), "").expect("src file");
        std::fs::write(root.path().join("docs/drop.rs"), "").expect("docs file");
        for input in [".", "./", "./src/"] {
            let result = list(FilesOptions {
                root: Some(root.path().to_path_buf()),
                paths: vec![PathBuf::from(input)],
                globs: vec![RgGlob {
                    pattern: "src/**".to_owned(),
                    case_insensitive: false,
                }],
                ..FilesOptions::default()
            })
            .await
            .expect("file listing");
            assert_eq!(result.paths, [Path::new("./src/keep.rs")], "{input}");
            assert!(result.errors.is_empty(), "{input}: {:?}", result.errors);
        }
    }

    #[tokio::test]
    async fn mixed_roots_keep_each_prefix_after_a_missing_input() -> EngineResult<()> {
        let root = tempfile::tempdir().expect("workspace");
        let file = root.path().join("keep");
        std::fs::write(&file, "").expect("file");
        let mut expected = [file, "./keep".into(), "keep".into(), "<stdin>".into()];
        let mut paths = ["missing", ".", "keep", "-"].map(PathBuf::from).to_vec();
        paths.push(root.path().to_owned());
        let result = list(FilesOptions {
            root: Some(root.path().to_owned()),
            paths,
            ..FilesOptions::default()
        })
        .await?;
        expected.sort();
        assert_eq!(result.paths, expected);
        assert_eq!(result.errors.len(), 1);
        assert!(result.errors[0].contains("missing"));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn path_globs_match_inputs_under_a_double_slash_root() {
        let workspace = tempfile::tempdir().expect("workspace");
        std::fs::create_dir(workspace.path().join("src")).expect("src dir");
        std::fs::write(workspace.path().join("src/keep.rs"), "").expect("src file");
        // `std::path::absolute` keeps exactly two leading slashes on Unix.
        let root = PathBuf::from(format!("/{}", workspace.path().display()));
        for (input, pattern, expected) in [
            ("src", "src/**", 1),
            ("./src", "src/**", 1),
            ("src", "!src/**", 0),
            ("./src", "!src/**", 0),
        ] {
            let result = list(FilesOptions {
                root: Some(root.clone()),
                paths: vec![PathBuf::from(input)],
                globs: vec![RgGlob {
                    pattern: pattern.to_owned(),
                    case_insensitive: false,
                }],
                ..FilesOptions::default()
            })
            .await
            .expect("file listing");
            assert_eq!(
                result.paths.len(),
                expected,
                "{input} {pattern}: {:?}",
                result.paths
            );
            assert!(
                result.errors.is_empty(),
                "{input} {pattern}: {:?}",
                result.errors
            );
        }
    }

    #[tokio::test]
    async fn cancelled_discovery_returns_before_traversal() {
        let signal = tokio_util::sync::CancellationToken::new();
        signal.cancel();
        let error = list(FilesOptions {
            signal: Some(signal),
            ..FilesOptions::default()
        })
        .await
        .expect_err("cancelled discovery");
        assert_eq!(error.code(), EngineError::CANCELLED);
    }
}
