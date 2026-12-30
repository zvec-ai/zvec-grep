//! Common filesystem utilities.

use std::{
    env,
    fs::{self, File, Permissions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use tempfile::{NamedTempFile, PersistError};

use crate::{EngineError, EngineResult};

fn metadata(path: &Path) -> EngineResult<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => Err(EngineError::invalid_argument(format!(
            "cannot use '{}': symbolic links are not supported",
            path.display(),
        ))),
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(EngineError::from_io(
            format!("cannot inspect path '{}'", path.display()),
            &error,
        )),
    }
}

pub(crate) fn directory_exists(path: &Path) -> EngineResult<bool> {
    match metadata(path)? {
        Some(metadata) if !metadata.is_dir() => Err(EngineError::invalid_argument(format!(
            "cannot use '{}': expected a directory, found {}",
            path.display(),
            if metadata.is_file() {
                "a regular file"
            } else {
                "a special file"
            },
        ))),
        metadata => Ok(metadata.is_some()),
    }
}

pub(crate) fn ensure_directory(path: &Path) -> EngineResult<()> {
    if directory_exists(path)? {
        return Ok(());
    }
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && directory_exists(path)? => {
            Ok(())
        }
        Err(error) => Err(EngineError::from_io(
            format!("create directory '{}'", path.display()),
            &error,
        )),
    }
}

pub(crate) fn file_exists(path: &Path) -> EngineResult<bool> {
    match metadata(path)? {
        Some(metadata) if !metadata.is_file() => Err(EngineError::invalid_argument(format!(
            "cannot use '{}': expected a regular file, found {}",
            path.display(),
            if metadata.is_dir() {
                "a directory"
            } else {
                "a special file"
            },
        ))),
        metadata => Ok(metadata.is_some()),
    }
}

/// Rejects a symbolic-link entry; missing paths are allowed.
pub(crate) fn reject_symlink(path: &Path) -> EngineResult<()> {
    metadata(path).map(|_| ())
}

pub(crate) fn resolve_directory(path: Option<&Path>) -> EngineResult<PathBuf> {
    let path = match path {
        Some(path) => path.to_path_buf(),
        None => env::current_dir()
            .map_err(|error| EngineError::from_io("resolve current directory", &error))?,
    };
    let path = fs::canonicalize(&path).map_err(|error| {
        EngineError::from_io(format!("resolve directory '{}'", path.display()), &error)
    })?;
    if !path.is_dir() {
        return Err(EngineError::invalid_argument(format!(
            "path must be a directory: {}",
            path.display(),
        )));
    }
    Ok(path)
}

pub(crate) fn sync_directory(path: &Path) -> EngineResult<()> {
    open_directory(nonempty_directory(path))
        .and_then(|directory| directory.sync_all())
        .map_err(|source| {
            EngineError::from_io(
                format!("failed to sync directory '{}'", path.display()),
                &source,
            )
        })
}

/// Prepare a complete file, atomically publish it, then sync its parent.
#[expect(
    clippy::too_many_lines,
    reason = "keep publication stages and error context together"
)]
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> EngineResult<()> {
    let failure = |operation: &str, source: &io::Error, cleanup: Option<io::Error>| {
        let cleanup = cleanup.map_or_else(String::new, |error| {
            format!(" (cleanup also failed: {error})")
        });
        EngineError::from_io(
            format!(
                "atomic file write failed {operation} for '{}'{cleanup}",
                path.display()
            ),
            source,
        )
    };
    // file_name() ignores trailing separators and '/.'; preserve the input's meaning.
    let input = path.as_os_str().as_encoded_bytes();
    let name = path
        .file_name()
        .filter(|name| input.ends_with(name.as_encoded_bytes()));
    // Normalize ordinary Windows names before canonicalize introduces a verbatim prefix.
    #[cfg(windows)]
    let normalized = std::path::absolute(path).map_err(|e| {
        failure(
            "while resolving destination path (destination not published)",
            &e,
            None,
        )
    })?;
    #[cfg(windows)]
    let (parent, name) = (
        normalized.parent(),
        name.and_then(|_| normalized.file_name()),
    );
    #[cfg(not(windows))]
    let parent = path.parent();
    let (Some(parent), Some(name)) = (parent, name) else {
        return Err(failure(
            "during path validation (destination not published)",
            &io::Error::new(
                io::ErrorKind::InvalidInput,
                "destination must end with a file name, not a separator or '.'",
            ),
            None,
        ));
    };
    let parent = fs::canonicalize(nonempty_directory(parent)).map_err(|e| {
        failure(
            "while resolving parent directory (destination not published)",
            &e,
            None,
        )
    })?;
    let destination = parent.join(name);
    let permissions = destination_permissions(&destination).map_err(|e| {
        failure(
            "while reading permissions (destination not published)",
            &e,
            None,
        )
    })?;
    let directory = open_directory(&parent).map_err(|e| {
        failure(
            "while opening parent directory (destination not published)",
            &e,
            None,
        )
    })?;
    directory.sync_all().map_err(|e| {
        failure(
            "during directory sync preflight (destination not published)",
            &e,
            None,
        )
    })?;

    let mut temporary = create_temporary(&parent).map_err(|e| {
        failure(
            "while creating temporary file (destination not published)",
            &e,
            None,
        )
    })?;
    if let Err(source) = prepare(temporary.as_file_mut(), bytes, permissions.as_ref()) {
        return Err(failure(
            "while preparing temporary file (destination not published)",
            &source,
            temporary.close().err(),
        ));
    }

    let file = publish(temporary, &destination, permissions.is_some()).map_err(|error| {
        failure(
            "during publication (outcome unknown)",
            &error.error,
            error.file.close().err(),
        )
    })?;
    // Windows no-clobber publication resets file attributes.
    #[cfg(windows)]
    file.sync_all().map_err(|e| {
        failure(
            "during file sync (destination published; durability unconfirmed)",
            &e,
            None,
        )
    })?;
    drop(file);
    directory.sync_all().map_err(|e| {
        failure(
            "during parent sync (destination published; durability unconfirmed)",
            &e,
            None,
        )
    })
}

fn prepare(file: &mut File, bytes: &[u8], permissions: Option<&Permissions>) -> io::Result<()> {
    file.write_all(bytes)?;
    #[cfg(unix)]
    if let Some(permissions) = permissions {
        file.set_permissions(permissions.clone())?;
        if file.metadata()?.permissions() != *permissions {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "filesystem did not preserve destination permissions",
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = permissions; // Windows readonly destinations were already rejected.
    file.sync_all()
}

fn destination_permissions(path: &Path) -> io::Result<Option<Permissions>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            let permissions = metadata.permissions();
            #[cfg(windows)]
            if permissions.readonly() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "destination is readonly",
                ));
            }
            Ok(Some(permissions))
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination must be a regular file, not a symlink or directory",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn create_temporary(parent: &Path) -> io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".atomic-");
    #[cfg(windows)]
    {
        // Keep tempfile's naming and cleanup, but omit FILE_ATTRIBUTE_TEMPORARY:
        // std::fs::rename preserves attributes when publishing the file.
        builder.make_in(parent, |path| File::create_new(path))
    }
    #[cfg(not(windows))]
    {
        builder.tempfile_in(parent) // Unix 0600, restricted by umask.
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn publish_new(
    source: &Path,
    destination: &Path,
    rename: impl FnOnce(&Path, &Path) -> rustix::io::Result<()>,
    unlink: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    use rustix::io::Errno;

    let Err(error) = rename(source, destination) else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    let unsupported = matches!(error, Errno::NOTSUP | Errno::OPNOTSUPP);
    #[cfg(target_os = "linux")]
    let unsupported = matches!(error, Errno::OPNOTSUPP | Errno::INVAL | Errno::NOSYS);
    if !unsupported {
        return Err(error.into());
    }
    // Some volumes lack exclusive rename. Linking publishes the complete file
    // atomically and still fails if another writer created the destination.
    fs::hard_link(source, destination).map_err(|link| hard_link_error(error, &link))?;
    // The destination is already published. Cleanup must not prevent parent sync.
    let _ = unlink(source);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn hard_link_error(rename: rustix::io::Errno, link: &io::Error) -> io::Error {
    use rustix::io::Errno;

    let errno = Errno::from_io_error(link);
    #[cfg(target_os = "macos")]
    let unsupported = matches!(errno, Some(Errno::NOTSUP | Errno::OPNOTSUPP));
    // Linux can also return EPERM when the filesystem lacks hard links.
    #[cfg(target_os = "linux")]
    let unsupported = matches!(errno, Some(Errno::OPNOTSUPP | Errno::NOSYS | Errno::PERM));
    let hint = if unsupported {
        ". For workspace indexes, use --index-dir on a filesystem supporting exclusive rename or hard links"
    } else {
        ""
    };
    io::Error::new(
        link.kind(),
        format!("exclusive rename failed: {rename}, hard link failed: {link}{hint}"),
    )
}

fn publish(
    temporary: NamedTempFile,
    destination: &Path,
    overwrite: bool,
) -> Result<File, PersistError> {
    let result = if overwrite {
        // Unlike tempfile::persist, Windows std::fs::rename supports open readers.
        fs::rename(temporary.path(), destination)
    } else {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use rustix::fs::{CWD, RenameFlags, renameat_with};
            publish_new(
                temporary.path(),
                destination,
                |from, to| renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE),
                |path| fs::remove_file(path),
            )
        }
        #[cfg(windows)]
        {
            return temporary.persist_noclobber(destination);
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "atomic creation is unsupported",
            ))
        }
    };
    if let Err(error) = result {
        return Err(PersistError {
            file: temporary,
            error,
        });
    }
    let mut temporary = temporary;
    temporary.disable_cleanup(true);
    Ok(temporary.into_file())
}

fn nonempty_directory(path: &Path) -> &Path {
    if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    }
}

fn open_directory(path: &Path) -> io::Result<File> {
    // Check before opening so special files such as FIFOs cannot block the call.
    if !fs::metadata(path)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "path is not a directory",
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        // Directory access for FlushFileBuffers; ordinary ACL checks still apply.
        fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, ffi::OsString, io::Read};

    use super::*;

    #[test]
    fn path_queries_distinguish_missing_entries_and_wrong_types() {
        let root = tempfile::tempdir().expect("temporary directory");
        let file = root.path().join("file");
        let missing = root.path().join("missing");
        fs::write(&file, b"contents").expect("file");

        assert!(!file_exists(&missing).expect("missing file"));
        assert!(!directory_exists(&missing).expect("missing directory"));
        assert!(file_exists(&file).expect("regular file"));
        assert!(directory_exists(root.path()).expect("directory"));

        for (error, path) in [
            (
                directory_exists(&file).expect_err("wrong directory type"),
                file.as_path(),
            ),
            (
                file_exists(root.path()).expect_err("wrong file type"),
                root.path(),
            ),
        ] {
            assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
            assert!(error.message().contains(&path.display().to_string()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn path_queries_reject_dangling_links_and_invalid_parents() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("temporary directory");
        let file = root.path().join("file");
        let missing = root.path().join("missing");
        let link = root.path().join("link");
        fs::write(&file, b"contents").expect("file");
        symlink(&missing, &link).expect("dangling link");

        assert!(file_exists(&link).is_err());
        assert!(directory_exists(&link).is_err());
        assert!(reject_symlink(&link).is_err());
        assert!(file_exists(&file.join("child")).is_err());
    }

    fn assert_entries(directory: &Path, expected: &[&str]) {
        let entries: BTreeSet<_> = fs::read_dir(directory)
            .expect("read directory")
            .map(|entry| entry.expect("directory entry").file_name())
            .collect();
        assert_eq!(entries, expected.iter().map(OsString::from).collect());
    }

    fn assert_error(error: &EngineError, operation: &str, path: &Path) {
        assert!(error.message().contains(operation), "{error}");
        assert!(
            error.message().contains(&format!("'{}'", path.display())),
            "{error}"
        );
    }

    #[test]
    fn creates_and_replaces_files_without_residue() {
        let root = tempfile::tempdir().expect("temporary directory");
        let parent = root.path().join("中文目录");
        fs::create_dir(&parent).expect("prepare parent directory");
        let name = "中文 记录.txt";
        let path = parent.join(name);
        for contents in ["", "long original contents", "短", ""] {
            atomic_write(&path, contents.as_bytes()).expect("atomic write");
            assert_eq!(fs::read(&path).expect("read contents"), contents.as_bytes());
            assert_entries(&parent, &[name]);
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
                assert_eq!(
                    fs::metadata(&path)
                        .expect("file metadata")
                        .file_attributes()
                        & FILE_ATTRIBUTE_TEMPORARY,
                    0,
                );
            }
        }
    }

    #[test]
    fn rejects_invalid_destinations_without_changing_contents() {
        let root = tempfile::tempdir().expect("temporary directory");
        let file = root.path().join("file");
        fs::write(&file, b"unchanged").expect("existing parent file");
        let directory = root.path().join("directory");
        fs::create_dir(&directory).expect("existing directory");
        let missing = root.path().join("missing/record");
        let not_directory = file.join("record");
        let trailing_separator = file.join("");
        let trailing_dot = root.path().join("new/.");
        for path in [
            Path::new(""),
            &missing,
            &not_directory,
            &trailing_separator,
            &trailing_dot,
            &directory,
        ] {
            let error = atomic_write(path, b"new").expect_err("invalid destination");
            assert_error(&error, "atomic file write failed", path);
            assert!(error.message().contains("destination not published"));
            assert_eq!(
                fs::read(&file).expect("unchanged parent file"),
                b"unchanged"
            );
            assert_entries(&directory, &[]);
            assert_entries(root.path(), &["directory", "file"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_without_changing_the_link_or_target() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("temporary directory");
        let target = root.path().join("target");
        let missing = root.path().join("missing");
        let link = root.path().join("link");
        fs::write(&target, b"unchanged").expect("symlink target");
        for destination in [&target, &missing] {
            symlink(destination, &link).expect("create symlink");
            let error = atomic_write(&link, b"new").expect_err("symlink destination");
            assert_error(&error, "atomic file write failed", &link);
            assert!(error.message().contains("destination not published"));
            assert_eq!(fs::read_link(&link).expect("unchanged link"), *destination);
            assert_eq!(fs::read(&target).expect("unchanged target"), b"unchanged");
            assert_entries(root.path(), &["link", "target"]);
            fs::remove_file(&link).expect("remove test symlink");
        }
    }

    #[cfg(unix)]
    #[test]
    fn creates_private_files_and_preserves_existing_modes() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("temporary directory");
        fs::set_permissions(root.path(), Permissions::from_mode(0o750)).expect("parent mode");
        let path = root.path().join("record");
        atomic_write(&path, b"initial").expect("create private file");
        let mode = fs::metadata(&path)
            .expect("file metadata")
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode & !0o600, 0); // umask may further restrict the new file.
        for mode in [0o640, 0o444] {
            fs::set_permissions(&path, Permissions::from_mode(mode)).expect("existing file mode");
            atomic_write(&path, b"replacement").expect("replace with preserved mode");
            assert_eq!(
                fs::metadata(&path)
                    .expect("file metadata")
                    .permissions()
                    .mode()
                    & 0o7777,
                mode
            );
            assert_eq!(
                fs::read(&path).expect("replacement contents"),
                b"replacement"
            );
            assert_entries(root.path(), &["record"]);
        }
        assert_eq!(
            fs::metadata(root.path())
                .expect("parent metadata")
                .permissions()
                .mode()
                & 0o7777,
            0o750
        );
    }

    #[cfg(windows)]
    #[test]
    fn preserves_windows_path_normalization() {
        let root = tempfile::tempdir().expect("temporary directory");
        let parent = dunce::simplified(root.path());
        let destination = parent.join("record");
        for name in ["record.", "record "] {
            let path = parent.join(name);
            for contents in [b"initial".as_slice(), b"replacement"] {
                atomic_write(&path, contents).expect("write normalized path");
                assert_eq!(fs::read(&path).expect("read original path"), contents);
                assert_eq!(
                    fs::read(&destination).expect("read normalized path"),
                    contents
                );
                assert_entries(root.path(), &["record"]);
            }
            fs::remove_file(&destination).expect("remove test file");
        }

        let literal = fs::canonicalize(root.path())
            .expect("verbatim parent")
            .join("literal.");
        atomic_write(&literal, b"literal name").expect("write verbatim path");
        assert_eq!(
            fs::read(&literal).expect("read verbatim path"),
            b"literal name"
        );
        assert_entries(root.path(), &["literal."]);
    }

    #[cfg(windows)]
    #[test]
    fn rejects_readonly_files_without_changing_contents_or_permissions() {
        let root = tempfile::tempdir().expect("temporary directory");
        let path = root.path().join("record");
        fs::write(&path, b"unchanged").expect("existing file");
        let original = fs::metadata(&path).expect("file metadata").permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly.clone()).expect("readonly file");
        let result = atomic_write(&path, b"new");
        let metadata = fs::metadata(&path);
        fs::set_permissions(&path, original).expect("restore permissions for cleanup");
        let error = result.expect_err("readonly destination");
        assert_eq!(error.code(), EngineError::PERMISSION_DENIED);
        assert_error(&error, "atomic file write failed", &path);
        assert!(error.message().contains("destination not published"));
        assert_eq!(metadata.expect("unchanged file").permissions(), readonly);
        assert_eq!(fs::read(&path).expect("unchanged contents"), b"unchanged");
        assert_entries(root.path(), &["record"]);
    }

    #[test]
    fn replacement_preserves_contents_visible_to_an_open_reader() {
        let root = tempfile::tempdir().expect("temporary directory");
        let path = root.path().join("record");
        fs::write(&path, b"original").expect("existing file");
        let mut reader = File::open(&path).expect("old reader");
        atomic_write(&path, b"replacement").expect("replace with reader open");
        let mut contents = Vec::new();
        reader
            .read_to_end(&mut contents)
            .expect("read old contents");
        assert_eq!(contents, b"original");
        assert_eq!(fs::read(&path).expect("read new contents"), b"replacement");
        assert_entries(root.path(), &["record"]);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unsupported_exclusive_rename_still_publishes_without_clobbering() {
        use rustix::io::Errno;

        let root = tempfile::tempdir().expect("temporary directory");
        let source = root.path().join("temporary");
        let destination = root.path().join("record");
        fs::write(&source, b"first").expect("prepare file");
        let publish_with_error = |errno| {
            publish_new(
                &source,
                &destination,
                |_, _| Err(errno),
                |path| fs::remove_file(path),
            )
        };
        let error =
            publish_with_error(Errno::ACCESS).expect_err("permission errors must propagate");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_entries(root.path(), &["temporary"]);

        #[cfg(target_os = "macos")]
        let unsupported = Errno::NOTSUP;
        #[cfg(target_os = "linux")]
        let unsupported = Errno::INVAL;
        publish_with_error(unsupported).expect("publish file");
        assert_entries(root.path(), &["record"]);

        fs::write(&source, b"second").expect("prepare competing file");
        let assert_conflict = |errno| {
            let error = publish_with_error(errno).expect_err("must not replace existing file");
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
            assert!(error.to_string().contains(&errno.to_string()));
            assert!(error.to_string().contains("hard link failed"));
        };
        assert_conflict(Errno::OPNOTSUPP);
        #[cfg(target_os = "linux")]
        assert_conflict(Errno::NOSYS);
        assert_eq!(fs::read(&destination).expect("published file"), b"first");
        assert_eq!(fs::read(&source).expect("unpublished file"), b"second");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn failed_unlink_does_not_fail_publication() {
        let root = tempfile::tempdir().expect("temporary directory");
        let source = root.path().join("temporary");
        let destination = root.path().join("record");
        fs::write(&source, b"contents").expect("prepare file");
        let mut attempted = false;
        publish_new(
            &source,
            &destination,
            |_, _| Err(rustix::io::Errno::NOTSUP),
            |_| {
                attempted = true;
                Err(io::ErrorKind::PermissionDenied.into())
            },
        )
        .expect("hard link already published");
        assert!(attempted);
        assert_eq!(fs::read(&destination).expect("published file"), b"contents");
        assert_entries(root.path(), &["record", "temporary"]);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unavailable_hard_links_suggest_external_index_storage() {
        use rustix::io::Errno;

        let error = hard_link_error(Errno::NOTSUP, &Errno::NOTSUP.into());
        assert!(error.to_string().contains("--index-dir"));
        #[cfg(target_os = "linux")]
        {
            let error = hard_link_error(Errno::INVAL, &Errno::PERM.into());
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains("--index-dir"));
        }
        let error = hard_link_error(Errno::NOTSUP, &Errno::NOSPC.into());
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(error.to_string().contains(&Errno::NOSPC.to_string()));
        assert!(!error.to_string().contains("--index-dir"));
    }

    #[test]
    fn no_clobber_publication_preserves_a_competing_file() {
        let root = tempfile::tempdir().expect("temporary directory");
        let path = root.path().join("record");
        let mut temporary = create_temporary(root.path()).expect("temporary file");
        prepare(temporary.as_file_mut(), b"our contents", None).expect("prepare contents");
        fs::write(&path, b"competitor").expect("competing creator");
        let error = publish(temporary, &path, false).expect_err("must not replace competitor");
        error.file.close().expect("clean up unpublished file");
        assert_eq!(error.error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).expect("competitor contents"), b"competitor");
        assert_entries(root.path(), &["record"]);
    }

    #[test]
    fn syncs_existing_directories_and_reports_missing_ones() {
        let root = tempfile::tempdir().expect("temporary directory");
        sync_directory(root.path()).expect("sync existing directory");
        let file = root.path().join("record");
        fs::write(&file, b"unchanged").expect("ordinary file");
        let error = sync_directory(&file).expect_err("not a directory");
        assert_error(&error, "failed to sync directory", &file);
        let missing = root.path().join("missing");
        let error = sync_directory(&missing).expect_err("missing directory");
        assert_eq!(error.code(), EngineError::NOT_FOUND);
        assert_error(&error, "failed to sync directory", &missing);
        assert_entries(root.path(), &["record"]);
    }
}
