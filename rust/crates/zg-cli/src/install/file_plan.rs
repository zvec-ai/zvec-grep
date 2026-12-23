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

type StagedFile<'a> = (&'a PlannedFile, Option<TempPath>);

struct PreparedPlan<'a> {
    pending: Vec<StagedFile<'a>>,
    dependencies: Vec<&'a PlannedFile>,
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
        backup.persist_noclobber(&path).map_err(|err| err.error)?;
        sync_parent(&path)?;
        Ok(path)
    }

    pub(super) fn commit(self) -> Result<(), InstallError> {
        self.prepare()?.publish()
    }

    fn prepare(&self) -> Result<PreparedPlan<'_>, InstallError> {
        let mut pending = Vec::new();
        let mut dependencies = Vec::new();
        for file in &self.files {
            let staged = match &file.change {
                Some(Change::Write(text))
                    if file.original.as_ref().is_none_or(|s| s.text != *text) =>
                {
                    match file.stage(text) {
                        Ok(staged) => Some(staged),
                        Err(error) if file.optional() => {
                            file.warn(&error);
                            continue;
                        }
                        Err(error) => {
                            return Err(InstallError::Message(format!(
                                "Cannot stage {}: {error}",
                                file.target.display()
                            )));
                        }
                    }
                }
                Some(Change::Remove) if file.original.is_some() => None,
                _ => {
                    if !file.optional() {
                        dependencies.push(file);
                    }
                    continue;
                }
            };
            pending.push((file, staged));
        }
        if !pending.is_empty() {
            for file in self.files.iter().filter(|file| !file.optional()) {
                file.validate()?;
            }
        }
        pending.sort_by_key(|(file, _)| file.kind != Kind::Config);
        Ok(PreparedPlan {
            pending,
            dependencies,
        })
    }
}

impl PreparedPlan<'_> {
    fn publish(self) -> Result<(), InstallError> {
        let mut published = Vec::new();
        for (file, staged) in self.pending {
            // A second consumer may appear without changing the shared server itself.
            let result = self
                .dependencies
                .iter()
                .try_for_each(|dep| dep.validate())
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
            if resolve_target(path)? != self.target {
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

    fn stage(&self, text: &str) -> Result<TempPath, InstallError> {
        let parent = self.target.parent().expect("absolute file path");
        fs::create_dir_all(parent)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix(".zg-update-");
        #[cfg(windows)]
        let mut file = builder.make_in(parent, |path| File::create_new(path))?;
        #[cfg(not(windows))]
        let mut file = builder.tempfile_in(parent)?;
        file.write_all(text.as_bytes())?;
        if let Some(original) = &self.original {
            #[cfg(windows)]
            if original.permissions.readonly() {
                return Err(InstallError::Message(format!(
                    "Read-only file: {}",
                    self.target.display()
                )));
            }
            file.as_file()
                .set_permissions(original.permissions.clone())?;
        }
        file.as_file().sync_all()?;
        Ok(file.into_temp_path())
    }

    fn publish(&self, staged: Option<TempPath>) -> Result<(), InstallError> {
        match (&self.original, staged) {
            (None, Some(new)) => new
                .persist_noclobber(&self.target)
                .map_err(|err| err.error)?,
            (Some(original), Some(new)) => {
                let saved = replace(&self.target, new)?;
                original.finish(&self.target, &saved, false)?;
            }
            (Some(original), None) => {
                let saved = self
                    .target
                    .with_file_name(format!(".zg-removed-{}", Uuid::new_v4()));
                move_exclusive(&self.target, &saved)?;
                original.finish(&self.target, &saved, true)?;
            }
            (None, None) => return Ok(()),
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
            if deleting && move_exclusive(saved, target).is_ok() {
                sync_parent(target)?;
                return Err(InstallError::Message(
                    "File changed during removal and was restored".to_owned(),
                ));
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
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn replace(target: &Path, mut staged: TempPath) -> io::Result<PathBuf> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, &*staged, CWD, target, RenameFlags::EXCHANGE)?;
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
fn replace(target: &Path, mut staged: TempPath) -> io::Result<PathBuf> {
    use windows_sys::Win32::{
        Foundation::ERROR_UNABLE_TO_MOVE_REPLACEMENT_2, Storage::FileSystem::ReplaceFileW,
    };
    let saved = target.with_file_name(format!(".zg-replaced-{}", Uuid::new_v4()));
    // SAFETY: All paths are live, NUL-terminated UTF-16 buffers for this call.
    let ok = unsafe {
        ReplaceFileW(
            wide(target).as_ptr(),
            wide(&staged).as_ptr(),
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
fn replace(_: &Path, _: TempPath) -> io::Result<PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn move_exclusive(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path.parent().expect("absolute file path"))?.sync_all()?;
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
            let error = file.publish(Some(staged)).expect_err("concurrent edit");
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
                assert!(file.publish(None).is_err());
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
