use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

use super::{InstallError, atomic_write, read_if_exists, resolve_atomic_target};

pub(super) struct GuidanceFile {
    path: PathBuf,
    original: Option<String>,
}

impl GuidanceFile {
    pub(super) fn read(path: &Path) -> Result<Self, InstallError> {
        let path = resolve_atomic_target(path, &mut HashSet::new())?;
        let original = match fs::read_to_string(&path) {
            Ok(source) => Some(source),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        Ok(Self { path, original })
    }

    pub(super) fn source(&self) -> &str {
        self.original.as_deref().unwrap_or_default()
    }

    pub(super) fn update(
        &self,
        start: &str,
        end: &str,
        block: Option<&str>,
        write_config: impl FnOnce() -> Result<(), InstallError>,
    ) -> Result<(), InstallError> {
        let path = &self.path;
        let next = updated_guidance(self.source(), start, end, block).ok_or_else(|| {
            InstallError::Message(format!(
                "Unpaired zvec-grep guidance markers in {}",
                path.display()
            ))
        })?;
        if next == self.source() {
            return write_config();
        }
        atomic_write(path, &next)?;
        if let Err(err) = write_config() {
            // Restore only our own write if another process edited the rules in the meantime.
            if read_if_exists(path)? == next {
                match &self.original {
                    Some(original) => atomic_write(path, original)?,
                    None => fs::remove_file(path)?,
                }
            }
            return Err(err);
        }
        Ok(())
    }
}

fn updated_guidance(source: &str, start: &str, end: &str, block: Option<&str>) -> Option<String> {
    let (bom, text) = source
        .strip_prefix('\u{feff}')
        .map_or(("", source), |s| ("\u{feff}", s));
    let mut result = String::from(bom);
    let mut replacement = block.map(|block| format!("{block}\n"));
    let mut inside = false;
    for line in text.split_inclusive('\n') {
        match line.trim() {
            marker if marker == start && !inside => {
                if let Some(block) = replacement.take() {
                    result.push_str(&block);
                }
                inside = true;
            }
            marker if marker == end && inside => inside = false,
            marker if marker == start || marker == end => return None,
            _ if !inside => result.push_str(line),
            _ => {}
        }
    }
    if let Some(block) = replacement {
        result.insert_str(bom.len(), &block);
    }
    (!inside).then_some(result)
}
