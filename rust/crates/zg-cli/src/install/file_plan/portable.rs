//! Unix filesystems can support ordinary rename without supporting rename flags.
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use rustix::io::Errno;
use tempfile::TempPath;
use uuid::Uuid;

use super::{InstallError, PlannedFile, Snapshot, StagedChange};

pub(super) fn unsupported(error: &io::Error) -> bool {
    // Darwin assigns different error numbers to ENOTSUP and EOPNOTSUPP.
    error.kind() == io::ErrorKind::Unsupported
        || [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP]
            .iter()
            .any(|errno| Some(errno.raw_os_error()) == error.raw_os_error())
}

pub(super) fn cannot_link(error: &io::Error) -> bool {
    unsupported(error) || error.raw_os_error() == Some(Errno::PERM.raw_os_error())
}

// The exclusive open is the last resort when neither no-replace rename nor
// hard links are available. Never truncate or unlink a path after a failed copy.
pub(super) fn copy_exclusive(staged: &Path, target: &Path) -> io::Result<()> {
    let mut source = File::open(staged)?;
    let metadata = source.metadata()?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)?;
    let mut copy = || -> io::Result<()> {
        if io::copy(&mut source, &mut output)? != metadata.len() {
            return Err(io::Error::other("Staged file changed during copy"));
        }
        if output.metadata()?.permissions() != metadata.permissions() {
            output.set_permissions(metadata.permissions())?;
        }
        output.sync_all()
    };
    copy().map_err(|err| {
        io::Error::other(format!(
            "New file {} may be incomplete: {err}",
            target.display()
        ))
    })
}

fn remove(target: &Path, original: &Snapshot) -> Result<(), InstallError> {
    // Only move into a freshly reserved directory. A recursive tempdir cleanup
    // could otherwise delete the displaced file on a conflict or an I/O error.
    let directory = tempfile::Builder::new()
        .prefix(".zg-removed-")
        .tempdir_in(target.parent().expect("absolute file path"))?
        .keep();
    let saved = directory.join("original");
    let result = match fs::rename(target, &saved) {
        Ok(()) => original.finish(target, &saved, true),
        Err(error) if saved.try_exists().unwrap_or(true) => Err(InstallError::Message(format!(
            "Removal failed: {error}. Check the recovery path {}",
            saved.display()
        ))),
        Err(error) => Err(error.into()),
    };
    let _ = fs::remove_dir(directory);
    result
}

fn replace(
    file: &PlannedFile,
    original: &Snapshot,
    mut staged: TempPath,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<(), InstallError> {
    let target = &file.target;
    let saved = target.with_file_name(format!(".zg-replaced-{}", Uuid::new_v4()));
    // Keep the live name in place. A link captures in-place edits, but cannot
    // capture another rename between these two filesystem operations.
    match link(target, &saved) {
        Ok(()) => {
            if let Err(error) = fs::rename(&staged, target) {
                if same_file::is_same_file(&saved, target).unwrap_or(false)
                    && fs::remove_file(&saved).is_ok()
                {
                    return Err(error.into());
                }
                return Err(InstallError::Message(format!(
                    "Replacement failed: {error}. Check the recovery path {}",
                    saved.display()
                )));
            }
            staged.disable_cleanup(true);
            original.finish(target, &saved, false)
        }
        Err(error) if cannot_link(&error) => {
            // With no exchange or links, recheck immediately before atomic replacement.
            file.validate()?;
            fs::rename(&staged, target)?;
            staged.disable_cleanup(true);
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

pub(super) fn publish(
    file: &PlannedFile,
    original: &Snapshot,
    staged: StagedChange,
) -> Result<(), InstallError> {
    match staged {
        StagedChange::Remove => remove(&file.target, original),
        StagedChange::Write(staged) => {
            replace(file, original, staged, |from, to| fs::hard_link(from, to))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{FileUpdatePlan, Kind};
    use super::*;

    #[test]
    fn fallback_is_limited_to_unsupported_operations() {
        for errno in [Errno::INVAL, Errno::NOSYS, Errno::NOTSUP, Errno::OPNOTSUPP] {
            assert!(unsupported(&errno.into()), "{errno}");
        }
        for errno in [Errno::EXIST, Errno::ACCESS, Errno::NOENT, Errno::IO] {
            assert!(!cannot_link(&errno.into()));
        }
        assert!(!unsupported(&Errno::PERM.into()));
        assert!(cannot_link(&Errno::PERM.into()));
    }

    #[test]
    fn replacement_keeps_the_live_name_with_or_without_hard_links() {
        for links in [true, false] {
            let dir = tempfile::tempdir().expect("directory");
            let path = dir.path().join("config");
            fs::write(&path, "old").expect("original");
            let mut plan = FileUpdatePlan::default();
            let file = plan.entry(&path, Kind::Config).expect("entry");
            let staged = file.stage("new").expect("stage");
            let original = file.original.as_ref().expect("snapshot");
            replace(file, original, staged, |target, saved| {
                assert_eq!(fs::read_to_string(target)?, "old");
                if !links {
                    return Err(Errno::OPNOTSUPP.into());
                }
                fs::hard_link(target, saved)?;
                assert!(same_file::is_same_file(target, saved)?);
                Ok(())
            })
            .expect("replace");
            assert_eq!(fs::read_to_string(path).expect("published"), "new");
            assert_eq!(fs::read_dir(dir.path()).expect("files").count(), 1);
        }
    }

    #[test]
    fn in_place_save_survives_both_rename_fallbacks() {
        for links in [true, false] {
            let dir = tempfile::tempdir().expect("directory");
            let path = dir.path().join("notes");
            fs::write(&path, "old").expect("original");
            let mut plan = FileUpdatePlan::default();
            let file = plan.entry(&path, Kind::Guidance).expect("entry");
            let staged = file.stage("managed").expect("stage");
            let original = file.original.as_ref().expect("snapshot");
            let mut recovery = None;
            let error = replace(file, original, staged, |target, saved| {
                if links {
                    fs::hard_link(target, saved)?;
                    recovery = Some(saved.to_owned());
                }
                fs::write(target, "editor save")?;
                if links {
                    Ok(())
                } else {
                    Err(Errno::PERM.into())
                }
            })
            .expect_err("concurrent edit");
            if let Some(saved) = recovery {
                assert!(error.to_string().contains(&saved.display().to_string()));
                assert_eq!(fs::read_to_string(saved).expect("saved"), "editor save");
                assert_eq!(fs::read_to_string(path).expect("published"), "managed");
            } else {
                assert_eq!(fs::read_to_string(path).expect("unchanged"), "editor save");
            }
        }
    }

    #[test]
    fn exclusive_copy_never_overwrites_an_existing_path() {
        let dir = tempfile::tempdir().expect("directory");
        let source = dir.path().join("staged");
        let target = dir.path().join("notes");
        fs::write(&source, "managed").expect("stage");
        copy_exclusive(&source, &target).expect("create");
        assert_eq!(fs::read_to_string(&target).expect("published"), "managed");
        fs::write(&target, "editor save").expect("save");
        let error = copy_exclusive(&source, &target).expect_err("occupied");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(target).expect("unchanged"),
            "editor save"
        );
    }

    #[test]
    fn removal_restores_a_late_save_without_leaving_a_directory() {
        for modified in [false, true] {
            let dir = tempfile::tempdir().expect("directory");
            let path = dir.path().join("notes");
            fs::write(&path, "managed").expect("notes");
            let original = Snapshot::read(&path).expect("read").expect("snapshot");
            if modified {
                fs::write(&path, "editor save").expect("save");
                remove(&path, &original).expect_err("concurrent edit");
                assert_eq!(fs::read_to_string(&path).expect("restored"), "editor save");
            } else {
                remove(&path, &original).expect("remove");
                assert!(!path.exists());
            }
            assert_eq!(
                fs::read_dir(dir.path()).expect("files").count(),
                usize::from(modified)
            );
        }
    }
}
