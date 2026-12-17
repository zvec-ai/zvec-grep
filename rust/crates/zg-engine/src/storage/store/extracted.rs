//! Read-only file and entity lookup without opening vector, FTS or graph tables.
use super::{
    EngineResult, Entities, Entity, File, FileId, FileRecord, Files, HashSet, IndexLayout, Path,
    WorkspaceIndexStorageOptions, initialize, prepare_storage,
};

pub(crate) struct ExtractedTextStore {
    files: Files,
    entities: Entities,
    // Drop the collection handles before releasing the shared storage lock.
    _lock: File,
}

impl ExtractedTextStore {
    /// The caller holds the workspace read lock until this reader is dropped.
    pub(crate) fn open(index: &Path) -> EngineResult<Self> {
        crate::utils::directory_exists(index)?;
        initialize()?;
        let layout = IndexLayout::new(index);
        let options = WorkspaceIndexStorageOptions::ReadOnly {
            storage_path: index.to_owned(),
            graph_enabled: false,
        };
        let (lock, _, _) = prepare_storage(layout, options)?;
        Ok(Self {
            files: Files::open(layout, true)?,
            entities: Entities::open(layout, true)?,
            _lock: lock,
        })
    }

    pub(crate) fn file_by_path(&self, path: &Path) -> EngineResult<Option<FileRecord>> {
        let paths = HashSet::from([path.to_owned()]);
        let Some((id, _)) = self.files.lookup_paths(&paths)?.pop() else {
            return Ok(None);
        };
        Ok(self.files.fetch(&[id])?.remove(&id))
    }

    pub(crate) fn entities_for_file(&self, id: FileId) -> EngineResult<Vec<Entity>> {
        self.entities.for_file(id)
    }
}
