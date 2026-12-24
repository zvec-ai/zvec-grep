//! Collect edits before publishing any configuration, then publish guidance last.
use std::{
    collections::HashSet,
    fs::{self, File, Permissions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use same_file::Handle;
use tempfile::TempPath;
use uuid::Uuid;

use super::{InstallError, install_warning, resolve_atomic_target};

#[cfg(unix)]
mod portable;

#[derive(Default)]
pub(super) struct FileUpdatePlan {
    files: Vec<PlannedFile>,
}

struct PlannedFile {
    paths: Vec<PathBuf>,
    target: PathBuf,
    original: Option<Snapshot>,
    kind: Kind,
    change: Option<Change>,
}

struct Snapshot {
    handle: Handle,
    permissions: Permissions,
    text: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Config,
    Guidance,
    OptionalGuidance,
}

enum Change {
    Write(String),
    Remove,
}

enum StagedChange {
    Write(TempPath),
    Remove,
}

#[derive(Default)]
struct CreatedDirs(Vec<(PathBuf, Handle)>);

impl CreatedDirs {
    fn ensure(&mut self, path: &Path) -> io::Result<()> {
        if path.is_dir() {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            self.ensure(parent)?;
        }
        match fs::create_dir(path) {
            Ok(()) => self.0.push((path.to_owned(), Handle::from_path(path)?)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
            Err(err) => return Err(err),
        }
        Ok(())
    }
}

impl Drop for CreatedDirs {
    fn drop(&mut self) {
        // Never recurse or remove directories another process replaced or populated.
        while let Some((path, original)) = self.0.pop() {
            if Handle::from_path(&path).is_ok_and(|current| current == original) {
                drop(original);
                let _ = fs::remove_dir(path);
            }
        }
    }
}

struct PreparedPlan<'a> {
    pending: Vec<(&'a PlannedFile, StagedChange)>,
    dependencies: Vec<&'a PlannedFile>,
    // Drop staged files before attempting to remove empty directories.
    _directories: CreatedDirs,
}

impl FileUpdatePlan {
    pub(super) fn read(&mut self, path: &Path, kind: Kind) -> Result<String, InstallError> {
        let file = self.entry(path, kind)?;
        Ok(match &file.change {
            Some(Change::Write(text)) => text.clone(),
            Some(Change::Remove) => String::new(),
            None => file
                .original
                .as_ref()
                .map(|s| s.text.clone())
                .unwrap_or_default(),
        })
    }

    pub(super) fn write(
        &mut self,
        path: &Path,
        kind: Kind,
        text: String,
    ) -> Result<(), InstallError> {
        self.entry(path, kind)?.change = Some(Change::Write(text));
        Ok(())
    }

    // Only for dedicated, fully managed files. Never unlink a symlink or its referent.
    pub(super) fn delete_guidance(&mut self, path: &Path) -> Result<(), InstallError> {
        let file = self.entry(path, Kind::Guidance)?;
        file.change = Some(if fs::symlink_metadata(path)?.is_symlink() {
            Change::Write(String::new())
        } else {
            Change::Remove
        });
        Ok(())
    }

    fn entry(&mut self, path: &Path, kind: Kind) -> Result<&mut PlannedFile, InstallError> {
        if let Some(index) = self
            .files
            .iter()
            .position(|file| file.paths.iter().any(|p| p == path))
        {
            return self.files[index].require_kind(kind);
        }
        let target = resolve_target(path).map_err(|err| {
            InstallError::Message(format!("Cannot resolve {}: {err}", path.display()))
        })?;
        if let Some(index) = self.files.iter().position(|file| file.target == target) {
            let file = self.files[index].require_kind(kind)?;
            file.paths.push(path.to_owned());
            return Ok(file);
        }
        let original = Snapshot::read(&target).map_err(|err| {
            InstallError::Message(format!("Cannot read {}: {err}", path.display()))
        })?;
        for file in &self.files {
            if let (Some(old), Some(new)) = (&file.original, &original)
                && old.handle == new.handle
            {
                return Err(InstallError::Message(format!(
                    "Conflicting file aliases: {} and {}",
                    file.target.display(),
                    path.display()
                )));
            }
            #[cfg(any(windows, target_os = "macos"))]
            if original.is_none()
                && file.original.is_none()
                && file
                    .target
                    .as_os_str()
                    .eq_ignore_ascii_case(target.as_os_str())
            {
                return Err(InstallError::Message(format!(
                    "Ambiguous filename: {}",
                    path.display()
                )));
            }
        }
        self.files.push(PlannedFile {
            paths: vec![path.to_owned()],
            target,
            original,
            kind,
            change: None,
        });
        Ok(self.files.last_mut().expect("just inserted"))
    }

    pub(super) fn ensure_distinct_guidance(
        &mut self,
        first: &Path,
        second: &Path,
    ) -> Result<(), InstallError> {
        self.entry(first, Kind::Guidance)?;
        if self
            .entry(second, Kind::Guidance)?
            .paths
            .iter()
            .any(|path| path == first)
        {
            return Err(InstallError::Message(format!(
                "Cannot determine ownership of shared guidance: {} and {}",
                first.display(),
                second.display()
            )));
        }
        Ok(())
    }

    pub(super) fn backup(&mut self, target: &Path) -> Result<PathBuf, InstallError> {
        let file = self.entry(target, Kind::Config)?;
        #[cfg(windows)]
        file.check_writable()?;
        let original = file
            .original
            .as_ref()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let path = file.target.with_file_name(format!(
            "{}.zg-upgrade-{}.bak",
            target.file_name().unwrap_or_default().to_string_lossy(),
            Uuid::new_v4()
        ));
        let backup = file.stage(&original.text)?;
        file.validate()?;
        persist_new(backup, &path)?;
        sync_parent(&path)?;
        Ok(path)
    }

    pub(super) fn commit(self) -> Result<(), InstallError> {
        self.prepare()?.publish()
    }

    fn prepare(&self) -> Result<PreparedPlan<'_>, InstallError> {
        let required = self
            .files
            .iter()
            .any(|file| !file.optional() && file.changed());
        let mut files: Vec<_> = self.files.iter().collect();
        files.sort_by_key(|file| file.kind != Kind::Config);
        let validate = || {
            if required {
                for file in files.iter().filter(|file| !file.optional()) {
                    file.validate()?;
                }
            }
            Ok::<_, InstallError>(())
        };
        validate()?;
        let mut directories = CreatedDirs::default();
        let mut pending = Vec::new();
        let mut dependencies = Vec::new();
        for &file in &files {
            if !file.changed() {
                if !file.optional() {
                    dependencies.push(file);
                }
                continue;
            }
            match file.stage_change(&mut directories) {
                Ok(staged) => pending.push((file, staged)),
                Err(error) if file.optional() => file.warn(&error),
                Err(error) => {
                    return Err(InstallError::Message(format!(
                        "Cannot stage {}: {error}",
                        file.target.display()
                    )));
                }
            }
        }
        validate()?;
        Ok(PreparedPlan {
            pending,
            dependencies,
            _directories: directories,
        })
    }
}

impl PreparedPlan<'_> {
    fn publish(self) -> Result<(), InstallError> {
        let mut published = Vec::new();
        for (file, staged) in self.pending {
            // A second consumer may appear without changing the shared server itself.
            let dependencies = self.dependencies.iter().try_for_each(|dep| dep.validate());
            if file.optional()
                && let Err(error) = &dependencies
            {
                install_warning(&format!(
                    "Skipping optional cleanup of {} because a dependency changed: {error}",
                    file.paths[0].display()
                ));
                continue;
            }
            let result = dependencies
                .and_then(|()| file.validate())
                .and_then(|()| file.publish(staged));
            let path = file.target.display();
            if let Err(error) = result {
                if file.optional() {
                    file.warn(&error);
                    continue;
                }
                let progress = if published.is_empty() {
                    String::new()
                } else {
                    format!(" Already published: {}.", published.join(", "))
                };
                return Err(InstallError::Message(format!(
                    "Could not complete update of {path}: {}.{progress} Check the files and retry.",
                    error.to_string().trim_end_matches('.')
                )));
            }
            published.push(path.to_string());
        }
        Ok(())
    }
}

impl PlannedFile {
    fn require_kind(&mut self, kind: Kind) -> Result<&mut Self, InstallError> {
        if (self.kind == Kind::Config) != (kind == Kind::Config) {
            return Err(InstallError::Message(format!(
                "Configuration and guidance share a file: {}",
                self.target.display()
            )));
        }
        // A required edit takes precedence over best-effort cleanup of the same file.
        if self.optional() {
            self.kind = kind;
        }
        Ok(self)
    }

    fn optional(&self) -> bool {
        self.kind == Kind::OptionalGuidance
    }

    fn warn(&self, error: &InstallError) {
        install_warning(&format!(
            "Could not clean guidance {}: {error}",
            self.paths[0].display()
        ));
    }

    fn validate(&self) -> Result<(), InstallError> {
        for path in &self.paths {
            if resolve_target(path).map_err(|err| {
                InstallError::Message(format!("Cannot recheck {}: {err}", path.display()))
            })? != self.target
            {
                return Err(InstallError::Message(format!(
                    "Target changed: {}",
                    path.display()
                )));
            }
        }
        let current = Snapshot::read(&self.target).map_err(|err| {
            InstallError::Message(format!("Cannot recheck {}: {err}", self.target.display()))
        })?;
        let matches = match (&self.original, current) {
            (Some(old), Some(current)) => old.matches(&current),
            (None, None) => true,
            _ => false,
        };
        if !matches {
            return Err(InstallError::Message(format!(
                "File changed during update: {}",
                self.target.display()
            )));
        }
        Ok(())
    }

    fn changed(&self) -> bool {
        match &self.change {
            Some(Change::Write(text)) => self.original.as_ref().is_none_or(|s| s.text != *text),
            Some(Change::Remove) => self.original.is_some(),
            None => false,
        }
    }

    #[cfg(windows)]
    fn check_writable(&self) -> Result<(), InstallError> {
        if self
            .original
            .as_ref()
            .is_some_and(|s| s.permissions.readonly())
        {
            return Err(InstallError::Message(format!(
                "Read-only file: {}",
                self.target.display()
            )));
        }
        Ok(())
    }

    fn stage_change(&self, directories: &mut CreatedDirs) -> Result<StagedChange, InstallError> {
        #[cfg(windows)]
        self.check_writable()?;
        match self.change.as_ref().expect("pending change") {
            Change::Write(text) => {
                directories.ensure(self.target.parent().expect("absolute file path"))?;
                self.stage(text).map(StagedChange::Write)
            }
            Change::Remove => Ok(StagedChange::Remove),
        }
    }

    fn stage(&self, text: &str) -> Result<TempPath, InstallError> {
        let parent = self.target.parent().expect("absolute file path");
        let mut builder = tempfile::Builder::new();
        builder.prefix(".zg-update-");
        #[cfg(windows)]
        let mut file = builder.make_in(parent, |path| File::create_new(path))?;
        // Keep new user configuration and guidance private (0600 before umask).
        #[cfg(not(windows))]
        let mut file = builder.tempfile_in(parent)?;
        file.write_all(text.as_bytes())?;
        if let Some(original) = &self.original {
            file.as_file()
                .set_permissions(original.permissions.clone())?;
        }
        file.as_file().sync_all()?;
        Ok(file.into_temp_path())
    }

    fn publish(&self, mut staged: StagedChange) -> Result<(), InstallError> {
        if let Some(original) = &self.original {
            let displaced = match &mut staged {
                StagedChange::Write(new) => replace(&self.target, new),
                StagedChange::Remove => {
                    let saved = self
                        .target
                        .with_file_name(format!(".zg-removed-{}", Uuid::new_v4()));
                    move_exclusive(&self.target, &saved).map(|()| saved)
                }
            };
            match displaced {
                Ok(saved) => {
                    original.finish(
                        &self.target,
                        &saved,
                        matches!(staged, StagedChange::Remove),
                    )?;
                }
                #[cfg(unix)]
                Err(error) if portable::unsupported(&error) => {
                    portable::publish(self, original, staged)?;
                }
                Err(error) => return Err(error.into()),
            }
        } else if let StagedChange::Write(new) = staged {
            persist_new(new, &self.target)?;
        }
        sync_parent(&self.target).map_err(|error| {
            InstallError::Message(format!(
                "Change published but directory sync failed: {error}"
            ))
        })
    }
}

impl Snapshot {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let mut file = match open_regular(path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a regular file",
            ));
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        if metadata.len() != text.len() as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "File size changed while reading",
            ));
        }
        Ok(Some(Self {
            handle: Handle::from_file(file)?,
            permissions: metadata.permissions(),
            text,
        }))
    }

    fn matches(&self, other: &Self) -> bool {
        self.handle == other.handle
            && self.permissions == other.permissions
            && self.text == other.text
    }

    // The displaced object is never owned by a temporary-file destructor.
    fn finish(&self, target: &Path, saved: &Path, deleting: bool) -> Result<(), InstallError> {
        let verified = Self::read(saved).is_ok_and(|old| old.is_some_and(|old| self.matches(&old)));
        if !verified {
            if deleting {
                match restore(saved, target) {
                    Ok(()) => {
                        sync_parent(target)?;
                        return Err(InstallError::Message(
                            "File changed during removal and was restored".to_owned(),
                        ));
                    }
                    Err(error) => {
                        let _ = sync_parent(target);
                        return Err(InstallError::Message(format!(
                            "Could not restore {} after a concurrent edit ({error}). The displaced file remains at {}",
                            target.display(),
                            saved.display()
                        )));
                    }
                }
            }
            let sync_error = sync_parent(target)
                .err()
                .map(|err| format!(" Directory sync failed: {err}"))
                .unwrap_or_default();
            return Err(InstallError::Message(format!(
                "Change published during a concurrent edit. Recover the displaced file from {}.{sync_error}",
                saved.display()
            )));
        }
        fs::remove_file(saved).map_err(|err| {
            InstallError::Message(format!(
                "Change published. Could not clean up {}: {err}",
                saved.display()
            ))
        })
    }
}

pub(super) fn resolve_target(path: &Path) -> Result<PathBuf, InstallError> {
    let target = resolve_atomic_target(path, &mut HashSet::new())?;
    let mut parent = target.as_path();
    loop {
        match fs::canonicalize(parent) {
            Ok(mut resolved) => {
                if parent != target {
                    if !fs::metadata(&resolved)?.is_dir() {
                        return Err(io::Error::from(io::ErrorKind::NotADirectory).into());
                    }
                    resolved.push(target.strip_prefix(parent).expect("ancestor"));
                }
                return Ok(resolved);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                parent = parent.parent().ok_or(err)?;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

#[cfg(unix)]
fn open_regular(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, open};
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    Ok(open(path, flags, Mode::empty())?.into())
}

#[cfg(windows)]
fn open_regular(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 || !metadata.is_file() {
        return Ok(file);
    }
    // Let storage providers supply file data, but reject a redirected second open.
    let original = Handle::from_file(file)?;
    let reopened = Handle::from_file(File::open(path)?)?;
    if original != reopened {
        return Err(io::Error::other("Reparse point changed the file identity"));
    }
    reopened.as_file().try_clone()
}

fn persist_new(staged: TempPath, target: &Path) -> io::Result<()> {
    match staged.persist_noclobber(target) {
        Ok(()) => Ok(()),
        #[cfg(unix)]
        Err(err) if portable::cannot_link(&err.error) => match fs::hard_link(&err.path, target) {
            // Some providers reject no-replace rename before tempfile tries a link.
            Ok(()) => Ok(()),
            Err(error) if portable::cannot_link(&error) => {
                portable::copy_exclusive(&err.path, target)
            }
            Err(error) => Err(error),
        },
        Err(err) => Err(err.error),
    }
}

fn restore(saved: &Path, target: &Path) -> io::Result<()> {
    match move_exclusive(saved, target) {
        #[cfg(unix)]
        Err(err) if portable::unsupported(&err) => {
            // Only unlink our private recovery path after linking into a vacant slot.
            fs::hard_link(saved, target)?;
            fs::remove_file(saved)
        }
        result => result,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn replace(target: &Path, staged: &mut TempPath) -> io::Result<PathBuf> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, &**staged, CWD, target, RenameFlags::EXCHANGE)?;
    staged.disable_cleanup(true);
    Ok(staged.to_path_buf())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn move_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

#[cfg(windows)]
#[allow(unsafe_code, reason = "Windows file replacement with a recovery copy")]
fn replace(target: &Path, staged: &mut TempPath) -> io::Result<PathBuf> {
    use windows_sys::Win32::{
        Foundation::ERROR_UNABLE_TO_MOVE_REPLACEMENT_2, Storage::FileSystem::ReplaceFileW,
    };
    let saved = target.with_file_name(format!(".zg-replaced-{}", Uuid::new_v4()));
    // SAFETY: All paths are live, NUL-terminated UTF-16 buffers for this call.
    let ok = unsafe {
        ReplaceFileW(
            wide(target).as_ptr(),
            wide(staged).as_ptr(),
            wide(&saved).as_ptr(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_UNABLE_TO_MOVE_REPLACEMENT_2.cast_signed())
            || saved.try_exists().unwrap_or(true)
        {
            staged.disable_cleanup(true);
            return Err(io::Error::other(format!(
                "{err}. Check recovery paths {} and {}",
                saved.display(),
                staged.display()
            )));
        }
        return Err(err);
    }
    staged.disable_cleanup(true);
    Ok(saved)
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "Windows move without replacing any concurrently created file"
)]
fn move_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;
    // SAFETY: Both paths are live, NUL-terminated UTF-16 buffers for this call.
    if unsafe { MoveFileW(wide(from).as_ptr(), wide(to).as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn replace(_: &Path, _: &mut TempPath) -> io::Result<PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn move_exclusive(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Err(error) = File::open(path.parent().expect("absolute file path"))?.sync_all()
        && !portable::unsupported(&error)
    {
        return Err(error);
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_failure_leaves_all_live_files_alone() {
        let dir = tempfile::tempdir().expect("directory");
        let config = dir.path().join("config");
        let blocked = dir.path().join("blocked");
        fs::write(&config, "old").expect("config");
        let mut plan = FileUpdatePlan::default();
        plan.write(&config, Kind::Config, "new".into())
            .expect("edit");
        plan.write(&blocked.join("notes"), Kind::Guidance, "notes".into())
            .expect("edit");
        fs::write(&blocked, "occupied").expect("block parent");
        let error = plan.commit().expect_err("cannot stage guidance");
        assert!(error.to_string().contains("notes"));
        assert_eq!(fs::read_to_string(config).expect("config"), "old");
        assert_eq!(fs::read_dir(dir.path()).expect("files").count(), 2);
    }

    #[test]
    fn failed_publication_only_cleans_empty_directories_created_by_the_plan() {
        let dir = tempfile::tempdir().expect("directory");
        let parent = dir.path().join("new");
        let notes = parent.join("nested/notes");
        let server = dir.path().join("server");
        let mut plan = FileUpdatePlan::default();
        plan.write(&server, Kind::Config, "new".into())
            .expect("server");
        plan.write(&notes, Kind::Guidance, "managed".into())
            .expect("notes");
        let pending = plan.prepare().expect("stage");
        fs::write(parent.join("user"), "editor save").expect("save");
        fs::write(&server, "occupied").expect("conflict");
        pending.publish().expect_err("conflict");
        assert!(!parent.join("nested").exists());
        assert_eq!(
            fs::read_to_string(parent.join("user")).expect("user file"),
            "editor save"
        );
    }

    #[test]
    fn optional_only_cleanup_skips_a_changed_dependency_consistently() {
        for before_staging in [true, false] {
            let dir = tempfile::tempdir().expect("directory");
            let server = dir.path().join("config");
            let notes = dir.path().join("notes");
            fs::write(&notes, "managed").expect("notes");
            let mut plan = FileUpdatePlan::default();
            plan.read(&server, Kind::Config).expect("missing server");
            plan.write(&notes, Kind::OptionalGuidance, String::new())
                .expect("cleanup");
            if before_staging {
                fs::write(&server, "new server").expect("reinstall");
            }
            let pending = plan.prepare().expect("optional only");
            if !before_staging {
                fs::write(&server, "new server").expect("reinstall");
            }
            pending.publish().expect("optional cleanup");
            assert_eq!(fs::read_to_string(notes).expect("guidance"), "managed");
        }
    }

    #[cfg(windows)]
    #[test]
    fn read_only_remove_stops_before_any_publication() {
        let dir = tempfile::tempdir().expect("directory");
        let notes = dir.path().join("notes");
        let config = dir.path().join("server");
        fs::write(&notes, "managed").expect("notes");
        let permissions = fs::metadata(&notes).expect("metadata").permissions();
        let mut locked = permissions.clone();
        locked.set_readonly(true);
        fs::set_permissions(&notes, locked).expect("lock");
        let mut plan = FileUpdatePlan::default();
        plan.write(&config, Kind::Config, "updated".into())
            .expect("config");
        plan.delete_guidance(&notes).expect("remove");
        let error = plan.commit().expect_err("read-only file");
        fs::set_permissions(&notes, permissions).expect("restore");
        assert!(error.to_string().contains("Read-only"));
        assert!(!config.exists());
        assert_eq!(fs::read_to_string(&notes).expect("unchanged"), "managed");
        assert_eq!(fs::read_dir(dir.path()).expect("files").count(), 1);
    }

    #[test]
    fn optional_cleanup_skips_a_late_save_and_continues() {
        let dir = tempfile::tempdir().expect("directory");
        let old = dir.path().join("old.md");
        let active = dir.path().join("active.md");
        let config = dir.path().join("server.json");
        fs::write(&old, "managed").expect("old notes");
        let mut plan = FileUpdatePlan::default();
        plan.write(&old, Kind::OptionalGuidance, String::new())
            .expect("cleanup");
        plan.write(&active, Kind::Guidance, "required".into())
            .expect("required edit");
        plan.write(&config, Kind::Config, "removed".into())
            .expect("uninstall");
        let pending = plan.prepare().expect("ready");
        fs::write(&old, "user save").expect("editor save");
        pending.publish().expect("optional cleanup");
        assert_eq!(fs::read_to_string(old).expect("saved"), "user save");
        assert_eq!(fs::read_to_string(active).expect("required"), "required");
        assert_eq!(fs::read_to_string(config).expect("config"), "removed");
        assert_eq!(fs::read_dir(dir.path()).expect("files").count(), 3);
    }

    #[test]
    fn late_shared_server_dependency_changes_stop_publication() {
        for installing in [false, true] {
            let dir = tempfile::tempdir().expect("directory");
            let server = dir.path().join("server.json");
            let notes = dir.path().join("notes");
            fs::write(&server, "configured").expect("config");
            let mut plan = FileUpdatePlan::default();
            if installing {
                plan.write(&server, Kind::Config, "configured".into())
                    .expect("unchanged");
                plan.write(&notes, Kind::Guidance, "managed".into())
                    .expect("install");
            } else {
                assert!(
                    plan.read(&notes, Kind::Guidance)
                        .expect("other consumer")
                        .is_empty()
                );
                plan.write(&server, Kind::Config, "removed".into())
                    .expect("uninstall");
            }
            let pending = plan.prepare().expect("ready");
            if installing {
                fs::write(&server, "removed").expect("concurrent uninstall");
            } else {
                fs::write(&notes, "managed").expect("concurrent install");
            }
            assert!(pending.publish().is_err());
            assert_eq!(notes.exists(), !installing);
            assert_eq!(
                fs::read_to_string(server).expect("config"),
                if installing { "removed" } else { "configured" }
            );
        }
    }

    #[test]
    fn late_config_conflict_reports_partial_progress_and_keeps_guidance() {
        let dir = tempfile::tempdir().expect("directory");
        let first = dir.path().join("first.json");
        let second = dir.path().join("second.json");
        let notes = dir.path().join("notes");
        fs::write(&notes, "original").expect("notes");
        let mut plan = FileUpdatePlan::default();
        plan.write(&notes, Kind::Guidance, "managed".into())
            .expect("edit");
        plan.write(&first, Kind::Config, "first".into())
            .expect("edit");
        plan.write(&second, Kind::Config, "second".into())
            .expect("edit");
        let pending = plan.prepare().expect("ready");
        fs::write(&second, "user save").expect("editor save");
        let error = pending.publish().expect_err("conflict").to_string();
        assert!(error.contains("Already published") && error.contains("first.json"));
        assert!(error.contains("second.json"));
        assert_eq!(fs::read_to_string(first).expect("published"), "first");
        assert_eq!(fs::read_to_string(second).expect("saved"), "user save");
        assert_eq!(fs::read_to_string(notes).expect("notes"), "original");
        assert_eq!(fs::read_dir(dir.path()).expect("files").count(), 3);
    }

    #[test]
    fn replacement_with_identical_text_invalidates_the_whole_plan() {
        let dir = tempfile::tempdir().expect("directory");
        let config = dir.path().join("config");
        let notes = dir.path().join("notes");
        fs::write(&notes, "original").expect("notes");
        let mut plan = FileUpdatePlan::default();
        plan.write(&config, Kind::Config, "new".into())
            .expect("edit");
        plan.write(&notes, Kind::Guidance, "managed".into())
            .expect("edit");
        fs::rename(&notes, dir.path().join("old")).expect("move");
        fs::write(&notes, "original").expect("editor save");
        assert!(plan.commit().is_err());
        assert!(!config.exists());
        assert_eq!(fs::read_to_string(notes).expect("notes"), "original");
    }

    // Interleave an editor save between the last validation and the filesystem operation.
    #[test]
    fn late_save_is_preserved_on_create_and_replace() {
        for exists in [false, true] {
            let dir = tempfile::tempdir().expect("directory");
            let path = dir.path().join("notes");
            if exists {
                fs::write(&path, "original").expect("notes");
            }
            let mut plan = FileUpdatePlan::default();
            let file = plan.entry(&path, Kind::Guidance).expect("snapshot");
            let staged = file.stage("managed").expect("stage");
            file.validate().expect("validate");
            fs::write(&path, "user save").expect("editor save");
            let error = file
                .publish(StagedChange::Write(staged))
                .expect_err("concurrent edit");
            if exists {
                let saved = fs::read_dir(file.target.parent().expect("parent"))
                    .expect("directory")
                    .map(|entry| entry.expect("file").path())
                    .find(|p| p != &file.target)
                    .expect("recovery copy");
                assert!(error.to_string().contains(&saved.display().to_string()));
                assert_eq!(fs::read_to_string(saved).expect("saved"), "user save");
                assert_eq!(fs::read_to_string(path).expect("published"), "managed");
            } else {
                assert_eq!(fs::read_to_string(path).expect("notes"), "user save");
                assert_eq!(fs::read_dir(dir.path()).expect("files").count(), 1);
            }
        }
    }

    #[test]
    fn late_save_on_removal_is_restored_only_to_a_vacant_path() {
        for occupied in [false, true] {
            let dir = tempfile::tempdir().expect("directory");
            let path = dir.path().join("notes");
            fs::write(&path, "managed").expect("notes");
            let mut plan = FileUpdatePlan::default();
            let file = plan.entry(&path, Kind::Guidance).expect("snapshot");
            file.validate().expect("validate");
            fs::write(&path, "first save").expect("editor save");
            if occupied {
                let saved = dir.path().join("saved");
                move_exclusive(&path, &saved).expect("isolate");
                fs::write(&path, "second save").expect("another save");
                let original = file.original.as_ref().expect("snapshot");
                let error = original.finish(&path, &saved, true).expect_err("conflict");
                assert!(error.to_string().contains(&saved.display().to_string()));
                assert_eq!(fs::read_to_string(saved).expect("saved"), "first save");
                assert_eq!(fs::read_to_string(path).expect("notes"), "second save");
            } else {
                assert!(file.publish(StagedChange::Remove).is_err());
                assert_eq!(fs::read_to_string(path).expect("restored"), "first save");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn retargeted_alias_cancels_pending_edits() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().expect("directory");
        let path = dir.path().join("config");
        let link = dir.path().join("alias");
        fs::write(&path, "original").expect("config");
        symlink(&path, &link).expect("symlink");
        let mut plan = FileUpdatePlan::default();
        plan.write(&path, Kind::Config, "new".into()).expect("edit");
        assert_eq!(plan.read(&link, Kind::Config).expect("pending edit"), "new");
        fs::remove_file(&link).expect("unlink");
        symlink("other", &link).expect("retarget");
        assert!(plan.commit().is_err());
        assert_eq!(fs::read_to_string(path).expect("config"), "original");
        assert!(!dir.path().join("other").exists());
    }
}
