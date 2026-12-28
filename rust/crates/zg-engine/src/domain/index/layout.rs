use std::path::{Path, PathBuf};

use super::{CollectionKind, ContentIndex};

/// Paths within one published, staged, or backup index directory.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IndexLayout<'a> {
    root: &'a Path,
}

impl<'a> IndexLayout<'a> {
    pub(crate) fn new(root: &'a Path) -> Self {
        Self { root }
    }

    pub(crate) fn root(self) -> &'a Path {
        self.root
    }

    pub(crate) fn files_dir(self) -> PathBuf {
        self.root.join("files")
    }

    pub(crate) fn directories_dir(self) -> PathBuf {
        self.root.join("directories")
    }

    pub(crate) fn entities_dir(self) -> PathBuf {
        self.root.join("entities")
    }

    pub(crate) fn file_ids_path(self) -> PathBuf {
        self.root.join("file-ids.json")
    }

    pub(crate) fn schema_path(self) -> PathBuf {
        self.root.join("schema.json")
    }

    pub(crate) fn lock_path(self) -> PathBuf {
        self.root.join("storage.lock")
    }

    pub(crate) fn optimize_marker_path(self) -> PathBuf {
        self.root.join("optimize.pending")
    }

    pub(crate) fn graph_dir(self) -> PathBuf {
        self.root.join("graph")
    }

    pub(crate) fn graph_db_path(self) -> PathBuf {
        self.graph_dir().join("graph.sqlite")
    }

    pub(crate) fn content_dir(self, kind: CollectionKind) -> PathBuf {
        self.root.join(kind.as_str())
    }

    pub(crate) fn symbols_dir(self) -> PathBuf {
        self.root.join("symbols")
    }

    /// Every native zvec collection that must exist and participate in WAL recovery.
    pub(crate) fn collection_dirs(self, indexes: &[ContentIndex]) -> impl Iterator<Item = PathBuf> {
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
        .chain(indexes.is_empty().then(|| self.symbols_dir()))
    }
}
