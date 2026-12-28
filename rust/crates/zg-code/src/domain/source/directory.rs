use std::fmt;

use super::path::SourcePath;

/// A directory relative to the workspace root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectoryRecord {
    pub id: DirectoryId,
    pub relative_path: SourcePath,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DirectoryId(u32);

impl DirectoryId {
    #[must_use]
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for DirectoryId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}
