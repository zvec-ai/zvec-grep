use std::path::{Path, PathBuf};

use super::{CollectionKind, ContentIndex};

/// Paths within one published, staged, or backup index directory.
#[derive(Clone, Copy, Debug)]
pub struct IndexLayout<'a> {
    root: &'a Path,
}

impl<'a> IndexLayout<'a> {
    #[must_use]
    pub fn new(root: &'a Path) -> Self {
        Self { root }
    }

    #[must_use]
    pub fn root(self) -> &'a Path {
        self.root
    }

    #[must_use]
    pub fn files_dir(self) -> PathBuf {
        self.root.join("files")
    }

    #[must_use]
    pub fn directories_dir(self) -> PathBuf {
        self.root.join("directories")
    }

    #[must_use]
    pub fn entities_dir(self) -> PathBuf {
        self.root.join("entities")
    }

    #[must_use]
    pub fn file_ids_path(self) -> PathBuf {
        self.root.join("file-ids.json")
    }

    #[must_use]
    pub fn schema_path(self) -> PathBuf {
        self.root.join("schema.json")
    }

    #[must_use]
    pub fn lock_path(self) -> PathBuf {
        self.root.join("storage.lock")
    }

    #[must_use]
    pub fn optimize_marker_path(self) -> PathBuf {
        self.root.join("optimize.pending")
    }

    #[must_use]
    pub fn graph_dir(self) -> PathBuf {
        self.root.join("graph")
    }

    #[must_use]
    pub fn graph_db_path(self) -> PathBuf {
        self.graph_dir().join("graph.sqlite")
    }

    /// The single database file of the SQLite table backend. Unused by zvec
    /// collections, which live in their own sibling directories.
    #[must_use]
    pub fn tables_db_path(self) -> PathBuf {
        self.root.join("tables.sqlite")
    }

    #[must_use]
    pub fn content_dir(self, kind: CollectionKind) -> PathBuf {
        self.root.join(kind.as_str())
    }

    /// Every native zvec collection that must exist and participate in WAL recovery.
    pub fn collection_dirs(self, indexes: &[ContentIndex]) -> impl Iterator<Item = PathBuf> {
        [
            self.files_dir(),
            self.directories_dir(),
            self.entities_dir(),
        ]
        .into_iter()
        .chain(
            indexes
                .iter()
                .map(move |index| self.content_dir(index.kind)),
        )
    }
}
