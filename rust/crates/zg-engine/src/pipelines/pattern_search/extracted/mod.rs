//! Reuse the embedded grep matcher and sink for extracted entity text.
use super::{Hits, PatternMatch, PatternSearchRequest, check_cancelled, worker};
use crate::EngineError;
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) struct ExtractedMatcher {
    worker: ripgrep::SearchWorker<Hits>,
    request: PatternSearchRequest,
    pub(crate) truncated: Arc<AtomicBool>,
}

/// Search limits and stop-on-nonmatch state belong to the source file, even
/// when its searchable text is stored in several independently matched entities.
#[derive(Default)]
pub(crate) struct ExtractedFileState {
    count: usize,
    seen: BTreeSet<u64>,
    searched_end: u64,
    pub(crate) stopped: bool,
}

/// Per-entity observations, with matching-line identity in the source document.
#[derive(Clone)]
pub(super) struct SourceMatches {
    pub excluded: Vec<std::ops::Range<usize>>,
    pub offset: u64,
    pub seen: BTreeSet<u64>,
    pub first: Option<u64>,
    pub last_line: Option<usize>,
}

impl SourceMatches {
    pub fn observe(&mut self, range: crate::domain::TextRange) -> std::io::Result<bool> {
        let start = self
            .offset
            .checked_add(u64::try_from(range.start_byte_offset()).map_err(std::io::Error::other)?)
            .ok_or_else(|| std::io::Error::other("Extracted source offset overflow"))?;
        self.first.get_or_insert(start);
        self.last_line = Some(range.end_line());
        Ok(self.seen.insert(start))
    }
}

impl ExtractedMatcher {
    pub(crate) fn new(
        plan: &ripgrep::Plan,
        request: &PatternSearchRequest,
    ) -> Result<Self, EngineError> {
        let truncated = Arc::new(AtomicBool::new(false));
        Ok(Self {
            worker: worker(plan, request, &truncated)?,
            request: request.clone(),
            truncated,
        })
    }

    pub(crate) fn search(
        &mut self,
        text: &str,
        source_offset: u64,
        excluded_ranges: &[std::ops::Range<usize>],
        state: &mut ExtractedFileState,
    ) -> Result<Vec<PatternMatch>, EngineError> {
        check_cancelled(&self.request)?;
        if state.stopped {
            return Ok(Vec::new());
        }
        let reporter = self.worker.printer();
        reporter.count = state.count;
        reporter.source = Some(SourceMatches {
            excluded: excluded_ranges.to_vec(),
            offset: source_offset,
            seen: std::mem::take(&mut state.seen),
            first: None,
            last_line: None,
        });
        let empty = Path::new("");
        self.worker
            .search_bytes(empty, text.as_bytes())
            .map_err(|e| EngineError::from_io("search extracted PDF text", &e))?;
        check_cancelled(&self.request)?;
        let reporter = self.worker.printer();
        let positions = reporter.source.take().expect("PDF source");
        state.seen = positions.seen;
        let count = reporter.count;
        let mut matches = Vec::new();
        reporter.append(empty, empty, &mut matches);
        if self.request.options.matching.stop_on_nonmatch {
            // The grep searcher handles gaps inside an entity. Carry its file
            // semantics across boundaries: after a previous match, this entity
            // must start with a selected line, and a trailing gap stops the file.
            if state.count > 0
                && !text.is_empty()
                && positions
                    .first
                    .is_none_or(|start| start > state.searched_end.max(source_offset))
            {
                state.stopped = true;
                return Ok(Vec::new());
            }
            if let Some(last_line) = positions.last_line {
                state.stopped = last_line < text.lines().count();
                self.truncated.store(true, Ordering::Relaxed);
            }
        }
        state.searched_end = state
            .searched_end
            .max(source_offset.saturating_add(u64::try_from(text.len()).unwrap_or(u64::MAX)));
        state.count = count;
        Ok(matches)
    }
}

#[cfg(test)]
mod tests;
