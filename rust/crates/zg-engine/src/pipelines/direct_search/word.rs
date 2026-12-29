//! On-demand Word text for both native and structured grep.

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

use crate::{
    domain::{
        Content, EntityFragment, EntityId, EntityMetadata, FileId, FragmentId, IndexedEntity,
        Range, WordSourceMap,
    },
    extraction::extract_word_for_search,
};

/// Notes have their own zero-based coordinates. Append them after the body for grep
/// without changing the original coordinates used to project a matched selection.
#[derive(Default)]
pub(super) struct SearchOffsets {
    end: usize,
}

impl SearchOffsets {
    pub(super) fn next(&mut self, map: &WordSourceMap, metadata: Option<&EntityMetadata>) -> usize {
        let start = if matches!(metadata, Some(EntityMetadata::Word(word)) if word.note_id.is_some())
        {
            self.end.saturating_add(1)
        } else {
            map.document_start
        };
        self.end = self.end.max(start.saturating_add(map.text_len));
        start
    }
}

pub(super) fn read(path: &Path, max_filesize: Option<u64>) -> io::Result<Vec<IndexedEntity>> {
    let mut limits = zg_ooxml::OoxmlLimits::default();
    if let Some(limit) = max_filesize {
        limits.max_raw_file_bytes = limit;
    }
    let file = File::open(path)?;
    let limit = limits.max_raw_file_bytes;
    if file.metadata()?.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("DOCX exceeds {limit} bytes"),
        ));
    }
    // Bound the read even if the file grows after the metadata check.
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    let sections = extract_word_for_search(&bytes, &limits).map_err(io::Error::other)?;
    sections
        .into_iter()
        .map(|section| {
            // Identities are local to this one document. Only stored matches expose IDs or media.
            let file_id = FileId::new(0);
            let id = EntityId::new_with_entity_source_map(
                file_id,
                &section.content,
                &section.source_range,
                section.source_map.as_ref(),
            )?;
            let Content::Text(text) = section.content else {
                return Err(crate::EngineError::internal("Expected Word search text"));
            };
            let fragment = EntityFragment::simple(FragmentId::new(&id, 0), Range::Full);
            IndexedEntity::new(
                id,
                file_id,
                section.source_range,
                Content::Text(text),
                section.metadata,
                vec![fragment],
            )?
            .with_source_map(section.source_map)
        })
        .collect::<crate::EngineResult<_>>()
        .map_err(io::Error::other)
}

pub(super) fn warning(path: &Path, error: &io::Error) -> String {
    format!(
        "Skipped Word document {}: {error} (use -a/--text for raw bytes).",
        path.display()
    )
}
