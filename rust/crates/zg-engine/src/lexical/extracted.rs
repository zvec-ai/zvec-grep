//! Reuse the embedded grep matcher and sink for extracted entity text.
use super::{
    LexicalMatch, LexicalMatchBuilder, LexicalSearchRequest, MatchSink, RegexMatcher,
    build_matcher, build_searcher, check_cancelled, load_patterns,
};
use crate::{EngineError, domain::TextRange};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

pub(crate) struct ExtractedMatcher {
    matcher: RegexMatcher,
    request: LexicalSearchRequest,
    pub(crate) truncated: AtomicBool,
}

/// Search limits and stop-on-nonmatch state belong to the source file, even
/// when its searchable text is stored in several independently matched entities.
#[derive(Default)]
pub(crate) struct ExtractedFileState {
    count: usize,
    seen: SeenMatches,
    searched_end: u64,
    pub(crate) stopped: bool,
}

#[derive(Default)]
struct SeenMatches {
    // A window can start or end in the middle of an already selected line.
    lines: BTreeMap<u64, u64>,
    spans: BTreeSet<(u64, u64)>,
}

impl ExtractedFileState {
    /// A window ending mid-line can select the line before its terminator is
    /// visible. Keep that selection through its remaining bytes, including
    /// windows containing no further occurrence.
    fn extend_selected_line(&mut self, text: &str, start: u64, end: u64) -> u64 {
        if start > self.searched_end || end <= self.searched_end {
            return start.max(self.searched_end);
        }
        let Some(line_end) = self.seen.lines.values_mut().next_back() else {
            return self.searched_end;
        };
        if *line_end != self.searched_end {
            return self.searched_end;
        }
        let local = usize::try_from(self.searched_end - start).expect("offset inside current text");
        if let Some(lf) = text.as_bytes()[local..].iter().position(|&b| b == b'\n') {
            *line_end += lf as u64;
            *line_end + 1
        } else {
            *line_end = end;
            end
        }
    }
}

/// Per-entity observations, with matching-line identity in the source document.
pub(super) struct SourceMatches<'a> {
    offset: u64,
    seen: &'a mut SeenMatches,
    first: Option<u64>,
    last_line: Option<usize>,
}

impl SourceMatches<'_> {
    /// Keep unseen exact matches. Charge one line for a new group, zero for
    /// new matches on a previously selected line. None indicates a duplicate.
    pub(super) fn observe(
        &mut self,
        range: TextRange,
        matches: &mut Vec<TextRange>,
        at_limit: bool,
    ) -> Option<usize> {
        let offset = self.offset;
        let absolute = |r: &TextRange| {
            (
                offset + r.start_byte_offset() as u64,
                offset + r.end_byte_offset() as u64,
            )
        };
        let (start, end) = absolute(&range);
        self.first.get_or_insert(start);
        self.last_line = Some(range.end_line());
        let line = self
            .seen
            .lines
            .range_mut(..=start)
            .next_back()
            .filter(|(_, previous_end)| start <= **previous_end);
        let new_line = line.is_none();
        if let Some((_, previous_end)) = line {
            *previous_end = (*previous_end).max(end);
        }
        if matches.is_empty() {
            // Inverted and zero-width searches select a line without highlights.
            if !new_line {
                return None;
            }
        } else {
            matches.retain(|r| !self.seen.spans.contains(&absolute(r)));
            if matches.is_empty() {
                return None;
            }
        }
        if new_line {
            if at_limit {
                return Some(1);
            }
            self.seen.lines.insert(start, end);
        }
        self.seen.spans.extend(matches.iter().map(absolute));
        Some(usize::from(new_line))
    }
}

impl ExtractedMatcher {
    pub(crate) fn new(root: &Path, request: &LexicalSearchRequest) -> Result<Self, EngineError> {
        let patterns = load_patterns(root, request)?;
        Ok(Self {
            matcher: build_matcher(&patterns, request)?,
            request: request.clone(),
            truncated: AtomicBool::new(false),
        })
    }
    pub(crate) fn search(
        &self,
        text: &str,
        source_offset: u64,
        state: &mut ExtractedFileState,
    ) -> Result<Vec<LexicalMatch>, EngineError> {
        check_cancelled(&self.request)?;
        if state.stopped {
            return Ok(Vec::new());
        }
        let source_end = u64::try_from(text.len())
            .ok()
            .and_then(|len| source_offset.checked_add(len))
            .ok_or_else(|| EngineError::invalid_argument("Extracted source offset overflow"))?;
        let next_line = state.extend_selected_line(text, source_offset, source_end);
        let mut positions = SourceMatches {
            offset: source_offset,
            seen: &mut state.seen,
            first: None,
            last_line: None,
        };
        let mut collected = LexicalMatchBuilder::default();
        let mut sink = MatchSink {
            matcher: &self.matcher,
            signal: self.request.signal.as_ref(),
            results: &mut collected,
            options: &self.request.options.matching,
            count: state.count,
            source_matches: Some(&mut positions),
            count_truncated: &self.truncated,
        };
        build_searcher(&self.request)
            .search_slice(&self.matcher, text.as_bytes(), &mut sink)
            .map_err(|e| EngineError::from_io("search extracted PDF text", &e))?;
        let count = sink.count;
        check_cancelled(&self.request)?;
        let mut matches = Vec::new();
        collected.append_to(PathBuf::new(), PathBuf::new(), &mut matches);
        if self.request.options.matching.stop_on_nonmatch {
            // The grep searcher handles gaps inside an entity. Carry its file
            // semantics across boundaries: after a previous match, this entity
            // must start with a selected line, and a trailing gap stops the file.
            if state.count > 0
                && source_end > next_line
                && positions.first.is_none_or(|start| start > next_line)
            {
                state.stopped = true;
                return Ok(Vec::new());
            }
            if let Some(last_line) = positions.last_line {
                state.stopped = last_line < text.lines().count();
                self.truncated.store(true, Ordering::Relaxed);
            }
        }
        state.searched_end = state.searched_end.max(source_end);
        state.count = count;
        Ok(matches)
    }
}

#[cfg(test)]
mod tests;
