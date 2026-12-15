use std::path::{Path, PathBuf};

use crate::{domain::EmbeddingModelInfo, utils::sha256_hex_parts};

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

    pub(crate) fn fragment_collection_name(embedding: &EmbeddingModelInfo) -> String {
        let space = format!(
            "{}\0{}\0{}\0{:?}",
            embedding.model().provider(),
            embedding.model().name(),
            embedding.dimension(),
            embedding.metric()
        );
        let hash = sha256_hex_parts([b"space\0".as_slice(), space.as_bytes()]);
        format!("fragments_{hash:.4}")
    }

    pub(crate) fn fragments_dir(self, embedding: &EmbeddingModelInfo) -> PathBuf {
        self.root.join(Self::fragment_collection_name(embedding))
    }

    /// Every native zvec collection that must exist and participate in WAL recovery.
    pub(crate) fn collection_dirs(
        self,
        embeddings: &[EmbeddingModelInfo],
    ) -> impl Iterator<Item = PathBuf> {
        [
            self.files_dir(),
            self.directories_dir(),
            self.entities_dir(),
        ]
        .into_iter()
        .chain(
            embeddings
                .iter()
                .map(move |model| self.fragments_dir(model)),
        )
    }
}
