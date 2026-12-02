//! Shared source freshness checks for indexed and extracted searches.
use crate::{
    api::context::result::ContextItemStatus,
    domain::{ContentKind, FileRecord},
    utils::sha256_hex,
};
use std::{fs, path::Path};

pub(super) fn file_freshness_status(
    workspace_root: &Path,
    file: &FileRecord,
    kind: ContentKind,
) -> ContextItemStatus {
    let absolute_path = workspace_root.join(file.relative_path());
    let metadata = match fs::metadata(&absolute_path) {
        Ok(metadata) => metadata,
        Err(error) => {
            // Missing sources prove drift; inaccessible metadata alone does not.
            return if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) {
                ContextItemStatus::PossiblyStale
            } else {
                ContextItemStatus::Fresh
            };
        }
    };
    if !metadata.is_file() || metadata.len() != file.snapshot().size_bytes {
        return ContextItemStatus::PossiblyStale;
    }
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| duration.as_millis().try_into().ok());
    if modified.is_some() && modified == file.snapshot().modified_epoch_ms {
        return ContextItemStatus::Fresh;
    }
    // Image hits use metadata alone, even if the source was replaced after indexing.
    if kind != ContentKind::Image
        && let Some(expected) = &file.snapshot().content_hash
        && let Ok(bytes) = fs::read(&absolute_path)
    {
        #[cfg(test)]
        tests::SOURCE_READS.with(|reads| {
            let (count, total) = reads.get();
            reads.set((count + 1, total + bytes.len()));
        });
        return if sha256_hex(&bytes) == *expected {
            ContextItemStatus::Fresh
        } else {
            ContextItemStatus::PossiblyStale
        };
    }
    let metadata_changed = modified
        .zip(file.snapshot().modified_epoch_ms)
        .is_some_and(|(current, indexed)| current != indexed);
    if metadata_changed {
        ContextItemStatus::PossiblyStale
    } else {
        // Missing index, timestamp or hash information is not proof of an update.
        ContextItemStatus::Fresh
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::domain::{FileId, FileIndexStatus, FileSnapshot, SourcePath};

    thread_local! {
        pub(crate) static SOURCE_READS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    pub(crate) fn fixture() -> (tempfile::TempDir, FileRecord) {
        let directory = tempfile::tempdir().expect("workspace");
        let bytes = vec![b'a'; 4 * 1024 * 1024];
        fs::write(directory.path().join("source.txt"), &bytes).expect("source");
        let file = FileRecord::new(
            FileId::new(1),
            SourcePath::new("source.txt").expect("source path"),
            FileSnapshot {
                size_bytes: bytes.len() as u64,
                modified_epoch_ms: Some(1),
                content_hash: Some(sha256_hex(&bytes)),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 1,
                entity_count: 20,
            },
        )
        .expect("file");
        (directory, file)
    }

    #[test]
    fn size_change_is_stale_without_source_reads() {
        use std::io::Write;

        let (directory, file) = fixture();
        fs::OpenOptions::new()
            .append(true)
            .open(directory.path().join("source.txt"))
            .expect("source")
            .write_all(b"b")
            .expect("append");
        SOURCE_READS.set((0, 0));
        assert_eq!(
            file_freshness_status(directory.path(), &file, ContentKind::Text),
            ContextItemStatus::PossiblyStale
        );
        assert_eq!(SOURCE_READS.get(), (0, 0));
    }
}
