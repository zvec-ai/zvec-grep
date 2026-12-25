use std::{
    fmt, io,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{PatternSearchRequest, extracted::SourceMatches};
use crate::{api::context::options::RgOptions, domain::TextRange, utils::line_byte_offsets};
use ripgrep::{
    Input, Reporter, SearchResult,
    grep::{
        self,
        matcher::Matcher,
        searcher::{Searcher, Sink, SinkMatch},
    },
};

struct PatternFile {
    absolute_path: PathBuf,
    relative_path: PathBuf,
}

/// Matches share file paths and immutable source text until API conversion.
#[derive(Clone)]
pub(crate) struct PatternMatch {
    pub rank: usize,
    pub range: TextRange,
    pub excerpt_range: Option<TextRange>,
    /// Source coordinates of the returned lines, which may extend beyond the match.
    pub content_range: TextRange,
    pub match_ranges: Vec<TextRange>,
    file: Arc<PatternFile>,
    // Keep the String allocation movable for the common single-hit file.
    text: Arc<String>,
    content_span: Range<usize>,
}

impl PatternMatch {
    pub(crate) fn absolute_path(&self) -> &Path {
        &self.file.absolute_path
    }

    pub(crate) fn relative_path(&self) -> &Path {
        &self.file.relative_path
    }

    pub(crate) fn content(&self) -> &str {
        &self.text[self.content_span.clone()]
    }

    pub(super) fn set_content(&mut self, text: Arc<String>, span: Range<usize>) {
        self.text = text;
        self.content_span = span;
    }

    /// Materialize owned API fields only after sorting, truncation, and deduplication.
    pub(crate) fn into_paths_and_content(self) -> (PathBuf, PathBuf, String) {
        let (absolute_path, relative_path) = match Arc::try_unwrap(self.file) {
            Ok(file) => (file.absolute_path, file.relative_path),
            Err(file) => (file.absolute_path.clone(), file.relative_path.clone()),
        };
        let content = match Arc::try_unwrap(self.text) {
            Ok(text) if self.content_span == (0..text.len()) => text,
            Ok(text) => text[self.content_span].to_owned(),
            Err(text) => text[self.content_span].to_owned(),
        };
        (absolute_path, relative_path, content)
    }

    #[cfg(test)]
    pub(crate) fn new(
        absolute_path: PathBuf,
        relative_path: PathBuf,
        range: TextRange,
        content_range: TextRange,
        content: String,
    ) -> Self {
        Self {
            rank: 0,
            range,
            excerpt_range: None,
            content_range,
            match_ranges: Vec::new(),
            file: Arc::new(PatternFile {
                absolute_path,
                relative_path,
            }),
            content_span: 0..content.len(),
            text: Arc::new(content),
        }
    }
}

impl PartialEq for PatternMatch {
    fn eq(&self, other: &Self) -> bool {
        self.rank == other.rank
            && self.absolute_path() == other.absolute_path()
            && self.relative_path() == other.relative_path()
            && self.range == other.range
            && self.excerpt_range == other.excerpt_range
            && self.content_range == other.content_range
            && self.match_ranges == other.match_ranges
            && self.content() == other.content()
    }
}

impl Eq for PatternMatch {}

impl fmt::Debug for PatternMatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PatternMatch")
            .field("rank", &self.rank)
            .field("absolute_path", &self.absolute_path())
            .field("relative_path", &self.relative_path())
            .field("range", &self.range)
            .field("excerpt_range", &self.excerpt_range)
            .field("content_range", &self.content_range)
            .field("match_ranges", &self.match_ranges)
            .field("content", &self.content())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct PendingMatch {
    range: TextRange,
    content_range: TextRange,
    match_ranges: Vec<TextRange>,
    content_span: Range<usize>,
}

#[derive(Clone, Default)]
struct PatternMatchBuilder {
    text: String,
    matches: Vec<PendingMatch>,
}

impl PatternMatchBuilder {
    pub(super) fn is_empty(&self) -> bool {
        self.matches.is_empty()
    }

    pub(super) fn push(
        &mut self,
        range: TextRange,
        content_range: TextRange,
        match_ranges: Vec<TextRange>,
        content: &str,
    ) {
        let start = self.text.len();
        self.text.push_str(content);
        self.matches.push(PendingMatch {
            range,
            content_range,
            match_ranges,
            content_span: start..self.text.len(),
        });
    }

    pub(super) fn append_to(
        self,
        absolute_path: PathBuf,
        relative_path: PathBuf,
        results: &mut Vec<PatternMatch>,
    ) {
        if self.matches.is_empty() {
            return;
        }
        let file = Arc::new(PatternFile {
            absolute_path,
            relative_path,
        });
        let text = Arc::new(self.text);
        results.extend(self.matches.into_iter().map(|matched| PatternMatch {
            rank: 0,
            file: Arc::clone(&file),
            range: matched.range,
            excerpt_range: None,
            content_range: matched.content_range,
            match_ranges: matched.match_ranges,
            text: Arc::clone(&text),
            content_span: matched.content_span,
        }));
    }
}

/// Structured reporter shared by the filesystem, Git and PDF workers.
#[derive(Clone)]
pub(super) struct Hits {
    signal: Option<tokio_util::sync::CancellationToken>,
    options: Arc<RgOptions>,
    keep_cr: bool,
    truncated: Arc<AtomicBool>,
    results: PatternMatchBuilder,
    pub(super) source: Option<SourceMatches>,
    pub(super) count: usize,
}

impl Hits {
    pub(super) fn new(request: &PatternSearchRequest, truncated: Arc<AtomicBool>) -> Self {
        Self {
            signal: request.signal.clone(),
            options: Arc::new(request.options.matching.clone()),
            keep_cr: request.revision.is_some() && !request.options.matching.crlf,
            truncated,
            results: PatternMatchBuilder::default(),
            source: None,
            count: 0,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.results.is_empty()
    }

    pub(super) fn append(&mut self, path: &Path, relative: &Path, hits: &mut Vec<PatternMatch>) {
        if !self.is_empty() {
            std::mem::take(&mut self.results).append_to(path.to_owned(), relative.to_owned(), hits);
        }
    }
}

impl Reporter for Hits {
    fn report<M: Matcher>(
        &mut self,
        _: &Path,
        matcher: &M,
        searcher: &mut Searcher,
        input: Input<'_>,
    ) -> io::Result<SearchResult> {
        // Extracted entities share a per-file count across worker calls.
        let excluded = self
            .source
            .as_mut()
            .map(|source| std::mem::take(&mut source.excluded))
            .unwrap_or_default();
        let mut sink = MatchSink {
            excluded_ranges: &excluded,
            keep_cr: self.keep_cr,
            matcher,
            signal: self.signal.as_ref(),
            results: &mut self.results,
            options: &self.options,
            count: if self.source.is_some() { self.count } else { 0 },
            source_matches: self.source.as_mut(),
            count_truncated: &self.truncated,
        };
        match input {
            Input::Bytes(bytes) if self.options.invert_match && !excluded.is_empty() => {
                let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
                search_extracted_inverted_with_exclusions(
                    matcher, searcher, text, &excluded, &mut sink,
                )?;
            }
            input => input.search(searcher, matcher, &mut sink)?,
        }
        self.count = sink.count;
        Ok(SearchResult::from_match(!self.is_empty()))
    }
}

fn overlaps_excluded(
    excluded: &[std::ops::Range<usize>],
    abs_start: usize,
    abs_end: usize,
) -> bool {
    if excluded.is_empty() {
        return false;
    }
    let idx = excluded.partition_point(|r| r.end <= abs_start);
    let Some(cand) = excluded.get(idx) else {
        return false;
    };
    if abs_start == abs_end {
        cand.start <= abs_start && abs_start < cand.end
    } else {
        cand.start < abs_end
    }
}

struct ForwardMatchedLines<'a, M> {
    signal: Option<&'a tokio_util::sync::CancellationToken>,
    matcher: &'a M,
    excluded_ranges: &'a [std::ops::Range<usize>],
    matched_lines: std::collections::BTreeSet<usize>,
}

impl<M: Matcher> Sink for ForwardMatchedLines<'_, M> {
    type Error = io::Error;

    fn matched(
        &mut self,
        _searcher: &grep::searcher::Searcher,
        matched: &SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        if self
            .signal
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Ok(false);
        }
        let bytes = matched.bytes();
        let base_line = matched
            .line_number()
            .and_then(|line| usize::try_from(line).ok())
            .ok_or_else(|| io::Error::other("search match has no representable line number"))?;
        let base_offset = usize::try_from(matched.absolute_byte_offset())
            .map_err(|e| io::Error::other(e.to_string()))?;
        self.matcher
            .find_iter(bytes, |found| {
                if overlaps_excluded(
                    self.excluded_ranges,
                    base_offset + found.start(),
                    base_offset + found.end(),
                ) {
                    return true;
                }
                let start_line_delta = bytes[..found.start()]
                    .split(|b| *b == b'\n')
                    .count()
                    .saturating_sub(1);
                let end_excl = if found.end() > found.start() && bytes[found.end() - 1] == b'\n' {
                    found.end() - 1
                } else {
                    found.end()
                };
                let end_line_delta = bytes[..end_excl]
                    .split(|b| *b == b'\n')
                    .count()
                    .saturating_sub(1);
                for delta in start_line_delta..=end_line_delta {
                    self.matched_lines.insert(base_line + delta);
                }
                true
            })
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(true)
    }
}

fn search_extracted_inverted_with_exclusions<M: Matcher>(
    matcher: &M,
    searcher: &Searcher,
    text: &str,
    excluded_ranges: &[std::ops::Range<usize>],
    sink: &mut MatchSink<'_, M>,
) -> io::Result<()> {
    // 1. Run a forward pass with `excluded_ranges` filtering FIRST so synthetic Word table framing
    //    separators (`| `, ` | `, ` |`) never mark a line as matched before inversion (D04).
    let mut forward = ForwardMatchedLines {
        signal: sink.signal,
        matcher,
        excluded_ranges,
        matched_lines: std::collections::BTreeSet::new(),
    };
    grep::searcher::SearcherBuilder::new()
        .multi_line(searcher.multi_line())
        .line_number(true)
        .line_terminator(searcher.line_terminator())
        .build()
        .search_slice(matcher, text.as_bytes(), &mut forward)?;

    // 2. Emit every line that had ZERO genuine non-synthetic matches, honoring `max_count`,
    //    `stop_on_nonmatch`, and cancellation identically to ripgrep's inverted line selection.
    let mut byte_offset = 0usize;
    let mut recorded_in_entity = false;
    for (idx, line_bytes) in text.as_bytes().split_inclusive(|b| *b == b'\n').enumerate() {
        if sink
            .signal
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            break;
        }
        let line_number = idx + 1;
        if forward.matched_lines.contains(&line_number) {
            if sink.options.stop_on_nonmatch && (sink.count > 0 || recorded_in_entity) {
                break;
            }
            byte_offset += line_bytes.len();
            continue;
        }
        let selection =
            grep::matcher::Match::new(0, trim_line_terminator(line_bytes, sink.keep_cr).len());
        let line_text = std::str::from_utf8(line_bytes).ok();
        let line_starts = line_text.map(line_byte_offsets).unwrap_or_default();
        recorded_in_entity = true;
        if !sink.record(
            line_text.map(|t| (t, line_starts.as_slice())),
            line_number,
            byte_offset,
            selection,
        )? {
            break;
        }
        byte_offset += line_bytes.len();
    }
    Ok(())
}

struct MatchSink<'a, M> {
    excluded_ranges: &'a [Range<usize>],
    // Git's LF-delimited output preserves CR in a CRLF blob.
    keep_cr: bool,
    signal: Option<&'a tokio_util::sync::CancellationToken>,
    matcher: &'a M,
    results: &'a mut PatternMatchBuilder,
    options: &'a crate::api::context::options::RgOptions,
    count: usize,
    source_matches: Option<&'a mut SourceMatches>,
    count_truncated: &'a AtomicBool,
}

impl<M: Matcher> Sink for MatchSink<'_, M> {
    type Error = io::Error;

    fn matched(
        &mut self,
        searcher: &grep::searcher::Searcher,
        matched: &SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        if self
            .signal
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Ok(false);
        }
        let bytes = matched.bytes();
        let line_number = matched
            .line_number()
            .and_then(|line| usize::try_from(line).ok())
            .ok_or_else(|| io::Error::other("search match has no representable line number"))?;
        let line_offset =
            usize::try_from(matched.absolute_byte_offset()).map_err(io::Error::other)?;
        if self.options.invert_match {
            let mut offset = 0;
            for (line, bytes) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
                let selection =
                    grep::matcher::Match::new(0, trim_line_terminator(bytes, self.keep_cr).len());
                let text = std::str::from_utf8(bytes).ok();
                let line_starts = text.map(line_byte_offsets).unwrap_or_default();
                if !self.record(
                    text.map(|text| (text, line_starts.as_slice())),
                    line_number + line,
                    line_offset + offset,
                    selection,
                )? {
                    return Ok(false);
                }
                offset += bytes.len();
            }
            return Ok(true);
        }
        let mut selections: Vec<grep::matcher::Match> = Vec::new();
        let multiline = searcher.multi_line_with_matcher(self.matcher);
        self.matcher
            .find_iter(bytes, |found| {
                // Reject matches overlapping synthetic framing separators before grouping/counting (D04).
                if overlaps_excluded(
                    self.excluded_ranges,
                    line_offset + found.start(),
                    line_offset + found.end(),
                ) {
                    return true;
                }
                // Multiline matching may report several matches on the same line.
                // Keep one source span per overlapping group of matching lines,
                // so max-count has the same line-based meaning as ripgrep.
                if let Some(previous) = selections.last_mut() {
                    let previous_end = previous.end().saturating_sub(usize::from(
                        previous.end() > previous.start() && bytes[previous.end() - 1] == b'\n',
                    ));
                    if found.start() <= previous_end
                        || !bytes[previous_end..found.start()].contains(&b'\n')
                    {
                        *previous = grep::matcher::Match::new(previous.start(), found.end());
                        return true;
                    }
                }
                selections.push(found);
                multiline
                    && (self.source_matches.is_some()
                        || self.options.max_count.is_none_or(|maximum| {
                            selections.len() <= maximum.saturating_sub(self.count)
                        }))
            })
            .map_err(|e| io::Error::other(e.to_string()))?;
        let text = std::str::from_utf8(bytes).ok();
        let line_starts = text.map(line_byte_offsets).unwrap_or_default();
        for selection in selections {
            if !self.record(
                text.map(|text| (text, line_starts.as_slice())),
                line_number,
                line_offset,
                selection,
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl<M: Matcher> MatchSink<'_, M> {
    fn record(
        &mut self,
        text: Option<(&str, &[usize])>,
        line_number: usize,
        line_offset: usize,
        first: grep::matcher::Match,
    ) -> io::Result<bool> {
        let Some((text, line_starts)) = text else {
            return Ok(true);
        };
        let Ok(local) =
            crate::utils::text_range_from_offsets(text, line_starts, first.start(), first.end())
        else {
            return Ok(true);
        };
        let map_range = |local: TextRange| {
            let end_byte_offset = line_offset
                .checked_add(local.end_byte_offset())
                .ok_or_else(|| io::Error::other("search match byte offset exceeds usize"))?;
            let end_line = line_number
                .checked_add(local.end_line() - 1)
                .ok_or_else(|| io::Error::other("search match line number exceeds usize"))?;
            TextRange::from_coordinates(
                line_offset + local.start_byte_offset(),
                end_byte_offset,
                line_number + (local.start_line() - 1),
                end_line,
                local.start_byte_column(),
                local.end_byte_column(),
            )
            .map_err(io::Error::other)
        };
        let range = map_range(local)?;
        let bytes = text.as_bytes();
        let content_start = line_starts[local.start_line() - 1];
        let content_end = if first.end() > first.start() && bytes[first.end() - 1] == b'\n' {
            first.end()
        } else {
            line_starts
                .get(local.end_line())
                .copied()
                .unwrap_or(bytes.len())
        };
        let content_end = content_start
            + trim_line_terminator(&bytes[content_start..content_end], self.keep_cr).len();
        let content_range = map_range(
            crate::utils::text_range_from_offsets(text, line_starts, content_start, content_end)
                .map_err(io::Error::other)?,
        )?;
        if let Some(positions) = &mut self.source_matches
            && !positions.observe(content_range)?
        {
            return Ok(true);
        }
        if self
            .options
            .max_count
            .is_some_and(|maximum| self.count >= maximum)
        {
            self.count_truncated.store(true, Ordering::Relaxed);
            return Ok(false);
        }
        let match_ranges = self
            .match_ranges(text, line_starts, content_start, content_end, line_offset)?
            .into_iter()
            .map(map_range)
            .collect::<io::Result<Vec<_>>>()?;
        self.count += 1;
        self.results.push(
            range,
            content_range,
            match_ranges,
            &text[content_start..content_end],
        );
        Ok(true)
    }

    fn match_ranges(
        &self,
        text: &str,
        line_starts: &[usize],
        start: usize,
        end: usize,
        line_offset: usize,
    ) -> io::Result<Vec<TextRange>> {
        if self.options.invert_match {
            return Ok(Vec::new());
        }
        let mut matches = Vec::new();
        // Keep the original haystack so anchors and word boundaries retain their search meaning.
        self.matcher
            .find_iter_at(text.as_bytes(), start, |found| {
                if found.start() >= end {
                    return false;
                }
                if !overlaps_excluded(
                    self.excluded_ranges,
                    line_offset + found.start(),
                    line_offset + found.end(),
                ) && found.start() < found.end()
                    && text.is_char_boundary(found.start())
                    && text.is_char_boundary(found.end())
                {
                    matches.push(found);
                }
                found.end() <= end
            })
            .map_err(|e| io::Error::other(e.to_string()))?;
        matches
            .into_iter()
            .map(|found| {
                crate::utils::text_range_from_offsets(text, line_starts, found.start(), found.end())
                    .map_err(io::Error::other)
            })
            .collect()
    }
}

pub(super) fn trim_line_terminator(bytes: &[u8], keep_cr: bool) -> &[u8] {
    if let Some(stripped) = bytes.strip_suffix(b"\n") {
        if keep_cr {
            stripped
        } else {
            stripped.strip_suffix(b"\r").unwrap_or(stripped)
        }
    } else {
        bytes
    }
}
