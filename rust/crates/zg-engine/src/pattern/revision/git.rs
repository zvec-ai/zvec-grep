//! Resolve revision syntax with Git and provide a fallback reader for repositories
//! that gix cannot open. The matcher and path selection are shared with gix.

use std::{
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, Write},
    ops::ControlFlow,
    path::Path,
    process::{Command, Stdio},
};

use super::{File, RevisionQuery};
use crate::{EngineError, EngineResult};
use gix::bstr::ByteSlice;

fn git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    // In particular, a caller may be running inside a hook for a different repo.
    cmd.current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

fn output(root: &Path, args: &[&str]) -> EngineResult<Vec<u8>> {
    let result = git(root)
        .args(args)
        .output()
        .map_err(|e| EngineError::from_io("failed to run Git", &e))?;
    if !result.status.success() {
        let reason = String::from_utf8_lossy(&result.stderr);
        return Err(EngineError::invalid_argument(format!(
            "git {} failed: {}",
            args[0],
            reason.trim()
        )));
    }
    Ok(result.stdout)
}

// Require full object names for tree reads and the cat-file batch protocol.
fn validate_oid(oid: &str) -> EngineResult<()> {
    if matches!(oid.len(), 40 | 64) && oid.bytes().all(|c| c.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(EngineError::invalid_argument("invalid Git object ID"))
    }
}

pub(super) fn resolve(root: &Path, rev: &str) -> EngineResult<String> {
    if rev.trim().is_empty() || rev.starts_with('-') || rev.contains([':', '\0', '\n', '\r']) {
        return Err(EngineError::invalid_argument(
            "expected a Git commit revision",
        ));
    }
    // Resolve the name once, including for mutable branch refs. Peeling to a
    // commit first prevents a tree or blob argument from changing the contract.
    let result = output(
        root,
        &[
            "rev-parse",
            "--is-inside-work-tree",
            "--show-prefix",
            "--verify",
            "--end-of-options",
            &format!("{rev}^{{commit}}^{{tree}}"),
        ],
    )?;
    let mut lines = std::str::from_utf8(&result)
        .map_err(|_| invalid_output())?
        .lines();
    if lines.next() != Some("true") || lines.next() != Some("") {
        return Err(EngineError::invalid_argument(
            "Git revision search must run at the repository root",
        ));
    }
    let oid = lines.next().ok_or_else(invalid_output)?;
    validate_oid(oid)?;
    if lines.next().is_some() {
        return Err(invalid_output());
    }
    Ok(oid.to_owned())
}

fn invalid_output() -> EngineError {
    EngineError::storage_failure("malformed Git tree or blob response")
}

fn regular_file(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

pub(super) fn files(root: &Path, tree: &str, query: &RevisionQuery<'_>) -> EngineResult<Vec<File>> {
    validate_oid(tree)?;
    // Include trees only when explicit arguments need existence diagnostics.
    let flags = if query.needs_path_diagnostics() {
        "-rtz"
    } else {
        "-rz"
    };
    let listing = output(root, &["ls-tree", flags, "--full-tree", tree, "--"])?;
    parse_files(&listing, query)
}

fn parse_files(listing: &[u8], query: &RevisionQuery<'_>) -> EngineResult<Vec<File>> {
    let mut files = Vec::new();
    for row in listing.split_inclusive(|&b| b == 0) {
        let row = row.strip_suffix(b"\0").ok_or_else(invalid_output)?;
        let tab = row
            .iter()
            .position(|&b| b == b'\t')
            .ok_or_else(invalid_output)?;
        let meta = std::str::from_utf8(&row[..tab]).map_err(|_| invalid_output())?;
        let (mode, entry) = meta.split_once(' ').ok_or_else(invalid_output)?;
        let name = &row[tab + 1..];
        if query.needs_path_diagnostics()
            && let Ok(path) = name.to_path()
        {
            query.record_entry(path, mode == "040000");
        }
        if regular_file(mode) {
            let oid = entry.strip_prefix("blob ").ok_or_else(invalid_output)?;
            let oid = gix::ObjectId::from_hex(oid.as_bytes()).map_err(|_| invalid_output())?;
            if let Some(path) = query.selected_path(name) {
                files.push((path.to_owned(), oid));
            }
        }
    }
    Ok(files)
}

fn batch_io(error: &io::Error) -> EngineError {
    EngineError::from_io("failed to read Git object batch", error)
}

pub(super) fn blobs<E: From<EngineError>>(
    root: &Path,
    files: &[File],
    max_bytes: impl Fn(&Path) -> Option<u64>,
    mut consume: impl FnMut(&Path, &[u8]) -> Result<ControlFlow<()>, E>,
) -> Result<(), E> {
    if files.is_empty() {
        return Ok(());
    }
    // Spool just the object names so neither side can block writing a full pipe.
    // Reuse one buffer for all objects, including binary and empty blobs.
    let mut input = BufWriter::new(tempfile::tempfile().map_err(|e| batch_io(&e))?);
    for (_, id) in files {
        writeln!(input, "{id}").map_err(|e| batch_io(&e))?;
    }
    input.rewind().map_err(|e| batch_io(&e))?;
    let mut child = git(root)
        .args(["cat-file", "--batch", "--buffer"])
        .stdin(input.into_inner().map_err(|e| batch_io(e.error()))?)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| EngineError::from_io("failed to run git cat-file", &e))?;
    let result = (|| {
        let mut reader = BufReader::new(child.stdout.take().ok_or_else(invalid_output)?);
        let mut header = String::new();
        let mut data = Vec::new();
        for (path, id) in files {
            header.clear();
            reader.read_line(&mut header).map_err(|e| batch_io(&e))?;
            let mut fields = header.split_ascii_whitespace();
            if fields
                .next()
                .and_then(|s| gix::ObjectId::from_hex(s.as_bytes()).ok())
                .as_ref()
                != Some(id)
                || fields.next() != Some("blob")
            {
                return Err(
                    EngineError::storage_failure(format!("Git blob {id} is unavailable")).into(),
                );
            }
            let len = fields
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or_else(invalid_output)?;
            if max_bytes(path).is_some_and(|limit| len as u64 > limit) {
                // Discard this record, including its LF, without allocating a blob-sized buffer.
                let bytes = len as u64 + 1;
                let copied = io::copy(&mut reader.by_ref().take(bytes), &mut io::sink())
                    .map_err(|e| batch_io(&e))?;
                if copied != bytes {
                    return Err(invalid_output().into());
                }
                continue;
            }
            data.clear();
            data.try_reserve(len)
                .map_err(|_| EngineError::storage_failure("Git blob is too large to read"))?;
            data.resize(len, 0);
            reader.read_exact(&mut data).map_err(|e| batch_io(&e))?;
            let mut delimiter = [0];
            reader
                .read_exact(&mut delimiter)
                .map_err(|e| batch_io(&e))?;
            if delimiter[0] != b'\n' {
                return Err(invalid_output().into());
            }
            if consume(path, &data)?.is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok::<_, E>(ControlFlow::Continue(()))
    })();
    if !matches!(result, Ok(ControlFlow::Continue(()))) {
        let _ = child.kill();
    }
    let status = child.wait().map_err(|e| batch_io(&e))?;
    if result?.is_continue() && !status.success() {
        return Err(
            EngineError::storage_failure(format!("git cat-file exited with {status}")).into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::{PatternSearchRequest, compile};
    use std::path::PathBuf;

    #[test]
    fn rejects_object_names_that_could_change_the_batch_or_command() {
        for invalid in [
            "",
            "HEAD",
            "--help",
            &"g".repeat(40),
            &format!("{}\n", "0".repeat(39)),
        ] {
            assert!(validate_oid(invalid).is_err());
        }
        assert!(validate_oid(&"a".repeat(40)).is_ok());
        assert!(validate_oid(&"1".repeat(64)).is_ok());
    }

    #[test]
    fn fallback_checks_trees_and_links_before_selecting_files() -> EngineResult<()> {
        let request = PatternSearchRequest {
            paths: [".", "links/", "links/link", "sub", "sub/child", "file/"]
                .map(Into::into)
                .into(),
            ..PatternSearchRequest::default()
        };
        let plan = compile(Path::new("."), &request, 1)?;
        let query = RevisionQuery::new(Path::new("."), &plan, Some(&request))?;
        let oid = gix::ObjectId::from_hex(&[b'a'; 40]).expect("object ID");
        let listing = format!(
            "040000 tree {oid}\tlinks\0\
             120000 blob {oid}\tlinks/link\0\
             160000 commit {oid}\tsub\0\
             100644 blob {oid}\tfile\0"
        );
        assert_eq!(
            parse_files(listing.as_bytes(), &query)?,
            [(PathBuf::from("file"), oid)]
        );
        let checked = query.into_checked_paths();
        assert_eq!(checked.existing, request.paths[..4]);
        assert_eq!(checked.missing, request.paths[4..]);
        Ok(())
    }

    #[test]
    fn fallback_counts_only_unrepresentable_selected_paths() -> EngineResult<()> {
        let mut request = PatternSearchRequest::default();
        let plan = compile(Path::new("."), &request, 1)?;
        let query = RevisionQuery::new(Path::new("."), &plan, Some(&request))?;
        let oid = gix::ObjectId::from_hex(&[b'a'; 40]).expect("object ID");
        let mut listing = format!("120000 blob {oid}\tlink").into_bytes();
        listing.extend_from_slice(b"\xff\0");
        listing.extend_from_slice(format!("160000 commit {oid}\tmodule").as_bytes());
        listing.extend_from_slice(b"\xff\0");
        listing.extend_from_slice(format!("100755 blob {oid}\ta\tb.rs\0").as_bytes());
        listing.extend_from_slice(format!("100644 blob {oid}\tfile").as_bytes());
        listing.extend_from_slice(b"\xff\0");
        let selected = parse_files(&listing, &query)?;
        assert_eq!(selected[0], (PathBuf::from("a\tb.rs"), oid));
        #[cfg(unix)]
        {
            assert_eq!(selected.len(), 2);
            assert_eq!(selected[1].0.as_os_str().as_encoded_bytes(), b"file\xff");
        }
        #[cfg(not(unix))]
        assert_eq!(selected.len(), 1);
        assert_eq!(
            query.skipped_non_utf8_paths.into_inner(),
            usize::from(cfg!(not(unix)))
        );
        request.options.globs.push("*.rs".into());
        let plan = compile(Path::new("."), &request, 1)?;
        let query = RevisionQuery::new(Path::new("."), &plan, Some(&request))?;
        assert_eq!(
            parse_files(&listing, &query)?,
            [(PathBuf::from("a\tb.rs"), oid)]
        );
        assert_eq!(query.skipped_non_utf8_paths.into_inner(), 0);
        Ok(())
    }

    #[test]
    fn fallback_checks_raw_directory_bytes_before_counting_skips() -> EngineResult<()> {
        let oid = gix::ObjectId::from_hex(&[b'a'; 40]).expect("object ID");
        let dir = "src/a\u{fffd}";
        let mut listing = format!("100644 blob {oid}\t{dir}/ok.rs\0").into_bytes();
        listing.extend_from_slice(format!("100644 blob {oid}\tsrc/a").as_bytes());
        listing.extend_from_slice(b"\xff/other.rs\0");
        let mut inside = format!("100644 blob {oid}\t{dir}/inside").into_bytes();
        inside.extend_from_slice(b"\xff.rs\0");

        let requested = PathBuf::from(format!("{dir}/"));
        // With both roots, the raw sibling is below src/ but exceeds its depth limit.
        for paths in [vec![requested.clone()], vec!["src/".into(), requested]] {
            let mut request = PatternSearchRequest {
                paths,
                ..PatternSearchRequest::default()
            };
            request.options.max_depth = Some(1);
            let plan = compile(Path::new("."), &request, 1)?;
            let query = RevisionQuery::new(Path::new("."), &plan, Some(&request))?;
            assert_eq!(
                parse_files(&listing, &query)?,
                [(PathBuf::from(format!("{dir}/ok.rs")), oid)]
            );
            assert_eq!(
                query
                    .skipped_non_utf8_paths
                    .load(std::sync::atomic::Ordering::Relaxed),
                0
            );

            // An invalid filename in the requested directory still counts off Unix.
            assert_eq!(parse_files(&inside, &query)?.len(), usize::from(cfg!(unix)));
            assert_eq!(
                query.skipped_non_utf8_paths.into_inner(),
                usize::from(cfg!(not(unix)))
            );
        }
        Ok(())
    }

    #[test]
    fn reads_original_bytes_from_the_resolved_tree() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let run = |args: &[&str]| -> EngineResult<Vec<u8>> {
            output(
                root,
                &[
                    &[
                        "-c",
                        "user.name=Tester",
                        "-c",
                        "user.email=test@example.com",
                        "-c",
                        "commit.gpgSign=false",
                        "-c",
                        "core.hooksPath=disabled-hooks",
                    ][..],
                    args,
                ]
                .concat(),
            )
        };
        run(&["init", "-q"])?;
        std::fs::write(root.join("a b"), b"old\0bytes")?;
        std::fs::write(root.join("d"), [])?;
        run(&["add", "."])?;
        run(&["commit", "-qm", "base"])?;
        let a = resolve(root, "HEAD")?;
        assert!(resolve(root, &a).is_err());
        std::fs::rename(root.join("a b"), root.join("c"))?;
        std::fs::remove_file(root.join("d"))?;
        std::fs::write(root.join("b"), b"new")?;
        run(&["add", "-A"])?;
        run(&["commit", "-qm", "head"])?;
        let b = resolve(root, "HEAD")?;
        let request = PatternSearchRequest::default();
        let plan = compile(root, &request, 1)?;
        let query = RevisionQuery::new(root, &plan, Some(&request))?;
        let paths = files(root, &a, &query)?;
        let mut bytes = Vec::new();
        blobs::<EngineError>(
            root,
            &paths,
            |_| None,
            |_, blob| {
                bytes.push(blob.to_vec());
                Ok(ControlFlow::Continue(()))
            },
        )?;
        assert_eq!(bytes, [b"old\0bytes".to_vec(), vec![]]);
        let mut small = Vec::new();
        blobs::<EngineError>(
            root,
            &paths,
            |_| Some(1),
            |path, _| {
                small.push(path.to_owned());
                Ok(ControlFlow::Continue(()))
            },
        )?;
        assert_eq!(small, [Path::new("d")]);
        let mut visited = 0;
        blobs::<EngineError>(
            root,
            &paths,
            |_| None,
            |_, _| {
                visited += 1;
                Ok(ControlFlow::Break(()))
            },
        )?;
        assert_eq!(visited, 1);
        assert_ne!(a, b);
        assert_eq!(
            files(root, &b, &query)?
                .into_iter()
                .map(|(p, _)| p)
                .collect::<Vec<_>>(),
            [Path::new("b"), Path::new("c")]
        );
        Ok(())
    }
}
