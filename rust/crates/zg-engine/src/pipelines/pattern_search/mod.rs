//! Structured pattern queries, extracted sources and engine diagnostics.

mod candidates;
mod diagnostics;
pub(crate) mod extracted;
pub(crate) mod files;
mod matches;
mod revision;
pub(crate) mod types;

use std::{
    collections::HashMap,
    io::{self, BufRead, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    EngineError, EngineResult,
    utils::{decode_text, line_byte_offsets},
};
use ripgrep::{
    BoundaryMode, CaseMode, Plan, SearchConfig, SearchOptions, SearchWorker, WalkConfig, grep,
    ignore::{self, WalkBuilder},
};
use tokio::sync::Semaphore;

pub(crate) use self::candidates::Candidate;
use self::diagnostics::diagnostics;
use self::matches::{Hits, trim_line_terminator};
use self::types::{DeferredSources, PatternMatch, PatternSearchReply, PatternSearchRequest};
#[cfg(test)]
use crate::domain::TextRange;
use zg_pattern::{
    modified::in_modified_range,
    selection::{HARD_IGNORED_DIRECTORIES, resolve_match_path, within_size_limit},
};

const DEFAULT_MAX_SEARCH_THREADS: usize = 12;

#[derive(Clone, Debug)]
pub(crate) struct PatternSearchService {
    search_slots: Arc<Semaphore>,
    worker_threads: usize,
}

impl PatternSearchService {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            search_slots: Arc::new(Semaphore::new(1)),
            worker_threads: default_worker_threads(),
        }
    }

    #[must_use]
    pub(crate) fn with_max_searches(mut self, maximum: usize) -> Self {
        self.search_slots = Arc::new(Semaphore::new(maximum.max(1)));
        self
    }

    #[must_use]
    #[cfg(test)]
    fn with_worker_threads(mut self, worker_threads: usize) -> Self {
        self.worker_threads = worker_threads.max(1);
        self
    }
}

impl Default for PatternSearchService {
    fn default() -> Self {
        Self::new()
    }
}

impl PatternSearchService {
    pub(crate) async fn search(
        &self,
        root: &Path,
        request: &PatternSearchRequest,
    ) -> Result<PatternSearchReply, EngineError> {
        self.execute(root, request.clone(), None).await
    }

    /// A fallback is a subset of the original walk. Only its input paths
    /// change. Keep the same matcher, even if a pattern file has since changed.
    pub(crate) async fn search_raw(
        &self,
        root: &Path,
        request: &PatternSearchRequest,
        paths: Vec<PathBuf>,
        plan: Arc<Plan>,
    ) -> EngineResult<PatternSearchReply> {
        let request = PatternSearchRequest {
            paths,
            paths_selected: true,
            ..request.clone()
        };
        self.execute(root, request, Some(plan)).await
    }

    async fn execute(
        &self,
        root: &Path,
        request: PatternSearchRequest,
        fallback: Option<Arc<Plan>>,
    ) -> EngineResult<PatternSearchReply> {
        self.run_search(root, request, move |root, mut request, threads| {
            if request.revision.is_some() {
                let threads = request
                    .options
                    .matching
                    .threads
                    .filter(|n| *n > 0)
                    .unwrap_or(threads);
                let plan = compile(root, &request, threads)?;
                return revision::search(root, &request, &plan);
            }
            let paths = check_paths(root, &request.paths);
            if (request.paths_selected || !request.paths.is_empty()) && paths.existing.is_empty() {
                return Ok(empty_reply(root, &request, &paths));
            }
            if let Some(plan) = fallback {
                return search_sync(root, &request, &paths, plan, Some(&paths.existing));
            }
            let threads = worker_threads_for_search(root, &request, threads);
            request.paths.clone_from(&paths.existing);
            let mut plan = compile(root, &request, threads)?;
            if !plan.matches_possible() {
                return Ok(empty_reply(root, &request, &paths));
            }
            plan.filter_entry(workspace_filter(root, &request.paths)?);
            search_sync(root, &request, &paths, Arc::new(plan), None)
        })
        .await
    }

    async fn run_search<T: Send + 'static>(
        &self,
        root: &Path,
        mut request: PatternSearchRequest,
        run: impl FnOnce(&Path, PatternSearchRequest, usize) -> EngineResult<T> + Send + 'static,
    ) -> EngineResult<T> {
        if request.patterns.is_empty() && request.options.matching.pattern_files.is_empty() {
            return Err(EngineError::invalid_argument(
                "pattern search requires a pattern or pattern file",
            ));
        }

        let signal = request.signal.as_ref().map_or_else(
            tokio_util::sync::CancellationToken::new,
            tokio_util::sync::CancellationToken::child_token,
        );
        let _cancel_on_drop = signal.clone().drop_guard();
        if signal.is_cancelled() {
            return Err(EngineError::cancelled("pattern search was cancelled"));
        }
        let search_slot = tokio::select! {
            biased;
            () = signal.cancelled() => return Err(EngineError::cancelled("pattern search was cancelled")),
            permit = Arc::clone(&self.search_slots).acquire_owned() => permit.map_err(|_| EngineError::internal("pattern search concurrency limiter closed unexpectedly"))?,
        };
        let root = root.to_path_buf();
        request.signal = Some(signal);
        let threads = self.worker_threads;
        run_blocking(move || {
            // Cancellation must not release admission until the worker exits.
            let _search_slot = search_slot;
            check_cancelled(&request)?;
            run(&root, request, threads)
        })
        .await
    }
}

fn default_worker_threads() -> usize {
    // Match ripgrep's automatic search-thread heuristic.
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(DEFAULT_MAX_SEARCH_THREADS)
}

fn worker_threads_for_search(
    root: &Path,
    request: &PatternSearchRequest,
    configured: usize,
) -> usize {
    if is_single_file_search(root, &request.paths) {
        1
    } else {
        request
            .options
            .matching
            .threads
            .filter(|threads| *threads > 0)
            .unwrap_or(configured)
            .max(1)
    }
}

fn is_single_file_search(root: &Path, paths: &[PathBuf]) -> bool {
    match paths {
        [] => !root.is_dir(),
        [path] => !resolve_path(root, path).is_dir(),
        _ => false,
    }
}

#[derive(Default)]
struct CheckedPaths {
    existing: Vec<PathBuf>,
    missing: Vec<PathBuf>,
}

async fn run_blocking<T, F>(function: F) -> Result<T, EngineError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, EngineError> + Send + 'static,
{
    tokio::task::spawn_blocking(function)
        .await
        .map_err(|error| EngineError::internal(format!("embedded grep worker failed: {error}")))?
}

fn check_cancelled(request: &PatternSearchRequest) -> Result<(), EngineError> {
    if request
        .signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        Err(EngineError::cancelled("pattern search was cancelled"))
    } else {
        Ok(())
    }
}

fn collect_workspace<P: ripgrep::Reporter + Clone + Send, T: Clone + Send>(
    root: &Path,
    request: &PatternSearchRequest,
    plan: &Plan,
    selected_files: Option<&[PathBuf]>,
    worker: SearchWorker<P>,
    append: fn(&mut P, &Path, &Path, &mut Vec<T>),
) -> EngineResult<(Vec<T>, Vec<PathBuf>)> {
    let files = Mutex::new(Vec::new());
    let matches = zg_pattern::collect_files(
        plan,
        selected_files,
        worker,
        |worker, entry, hits| {
            check_cancelled(request)?;
            if entry.file_type().is_some_and(|kind| kind.is_file())
                && request
                    .file_filter
                    .is_none_or(|filter| filter(entry.path()))
                && within_size_limit(entry, request.options.max_file_size_bytes)
                    .map_err(|error| EngineError::storage_failure(error.to_string()))?
                && matches_modified_time(entry.path(), request)
                && (selected_files.is_some() || !collect_extracted_source(entry.path(), &files)?)
            {
                let path = entry.path();
                search_file(path, worker, request)?;
                append(
                    worker.printer(),
                    path,
                    path.strip_prefix(root).unwrap_or(path),
                    hits,
                );
            }
            Ok(())
        },
        EngineError::storage_failure,
    )?;
    check_cancelled(request)?;
    let paths = files
        .into_inner()
        .map_err(|_| EngineError::internal("Extracted source path collector was poisoned"))?;
    Ok((matches, paths))
}

fn search_sync(
    root: &Path,
    request: &PatternSearchRequest,
    checked_paths: &CheckedPaths,
    plan: Arc<Plan>,
    selected_files: Option<&[PathBuf]>,
) -> EngineResult<PatternSearchReply> {
    let truncated = Arc::new(AtomicBool::new(false));
    let (mut matches, paths) = collect_workspace(
        root,
        request,
        &plan,
        selected_files,
        worker(&plan, request, &truncated)?,
        Hits::append,
    )?;
    matches.sort_by(|left, right| {
        left.relative_path().cmp(right.relative_path()).then(
            left.range
                .start_byte_offset()
                .cmp(&right.range.start_byte_offset()),
        )
    });
    let truncated = truncated.load(Ordering::Relaxed)
        || (request.options.matching.stop_on_nonmatch && !matches.is_empty())
        || request.limit.is_some_and(|limit| matches.len() > limit);
    if let Some(limit) = request.limit {
        matches.truncate(limit);
    }
    // Read context only for retained matches. Git expands from its original blob.
    expand_context(&mut matches, request);
    check_cancelled(request)?;
    Ok(PatternSearchReply {
        root: root.to_path_buf(),
        deferred: (!paths.is_empty()).then_some(DeferredSources { paths, plan }),
        matches,
        diagnostics: diagnostics(request, checked_paths, truncated),
    })
}

fn search_config(request: &PatternSearchRequest) -> SearchConfig {
    let options = &request.options.matching;
    SearchConfig {
        case: if options.ignore_case {
            CaseMode::Insensitive
        } else if options.smart_case {
            CaseMode::Smart
        } else {
            CaseMode::Sensitive
        },
        boundary: if options.line_regexp {
            Some(BoundaryMode::Line)
        } else if options.word_regexp {
            Some(BoundaryMode::Word)
        } else {
            None
        },
        fixed_strings: options.fixed_strings,
        line_terminator: if options.crlf {
            grep::matcher::LineTerminator::crlf()
        } else {
            grep::matcher::LineTerminator::default()
        },
        ban_nul: !options.text,
        multiline: options.multiline,
        multiline_dotall: options.multiline_dotall,
        no_unicode: options.no_unicode,
        invert_match: options.invert_match,
        stop_on_nonmatch: options.stop_on_nonmatch,
        regex_size_limit: options.regex_size_limit,
        dfa_size_limit: options.dfa_size_limit,
    }
}

/// Compile the typed request without consulting process arguments, stdin or rg config.
fn compile(root: &Path, request: &PatternSearchRequest, threads: usize) -> EngineResult<Plan> {
    let scan = &request.options;
    let options = &scan.matching;
    let paths = request
        .paths
        .iter()
        .map(|path| resolve_match_path(root, path))
        .collect();
    let config = SearchOptions {
        revision: request.revision.clone(),
        paths,
        threads,
        // Coordinates are relative to zg's strict decoding of BOM-marked input.
        raw: true,
        search: search_config(request),
        walk: WalkConfig {
            hidden: scan.hidden,
            follow: scan.follow,
            max_depth: scan.max_depth,
            max_filesize: scan.max_file_size_bytes,
            one_file_system: options.one_file_system,
            no_ignore_parent: scan.no_ignore || options.no_ignore_parent,
            no_ignore_dot: scan.no_ignore || options.no_ignore_dot,
            no_ignore_vcs: scan.no_ignore || options.no_ignore_vcs,
            no_ignore_global: scan.no_ignore || options.no_ignore_global,
            ..WalkConfig::default()
        },
        pattern_files: options.pattern_files.clone(),
        ignore_files: if options.no_ignore_files {
            Vec::new()
        } else {
            scan.ignore_files.clone()
        },
        file_types: scan.file_types.clone(),
        excluded_file_types: scan.excluded_file_types.clone(),
        globs: glob_rules(request)
            .map(|(glob, insensitive)| (glob.to_owned(), insensitive))
            .collect(),
    };
    Plan::compile(root, &request.patterns, config).map_err(|error| {
        use grep::regex::ErrorKind;
        if let Some(regex) = error.downcast_ref::<grep::regex::Error>() {
            let invalid = EngineError::invalid_argument(format!("invalid search pattern: {regex}"));
            return match regex.kind() {
                ErrorKind::NotAllowed(_) => {
                    invalid.with_help("Use --multiline (-U) to match line endings.")
                }
                ErrorKind::Banned(0) => invalid.with_help("Use --text (-a) to match NUL bytes."),
                _ => invalid,
            };
        }
        if error.is::<io::Error>() {
            return EngineError::storage_failure(format!(
                "pattern file could not be read: {error:#}"
            ));
        }
        EngineError::invalid_argument(format!("{error:#}"))
    })
}

fn walk(plan: &Plan) -> EngineResult<WalkBuilder> {
    plan.walk()
        .map_err(|error| EngineError::storage_failure(format!("{error:#}")))
}

fn worker(
    plan: &Plan,
    request: &PatternSearchRequest,
    truncated: &Arc<AtomicBool>,
) -> EngineResult<SearchWorker<Hits>> {
    plan.worker(Hits::new(request, Arc::clone(truncated)))
        .map_err(|error| EngineError::invalid_argument(error.to_string()))
}

fn workspace_filter(
    root: &Path,
    inputs: &[PathBuf],
) -> EngineResult<impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static> {
    let storage = crate::workspace::location::storage_exclusions(root)?;
    Ok(zg_pattern::selection::workspace_filter(
        root, inputs, storage,
    ))
}

fn glob_rules(request: &PatternSearchRequest) -> impl Iterator<Item = (&str, bool)> {
    let options = &request.options;
    options
        .globs
        .iter()
        .map(|glob| (glob, false))
        .chain(options.insensitive_globs.iter().map(|glob| (glob, true)))
        .chain(
            options
                .matching
                .glob_rules
                .iter()
                .map(|rule| (&rule.pattern, rule.case_insensitive)),
        )
        .map(|(glob, insensitive)| {
            (
                glob.as_str(),
                insensitive || options.matching.glob_case_insensitive,
            )
        })
}

struct CancellableReader<'a, R> {
    reader: R,
    signal: Option<&'a tokio_util::sync::CancellationToken>,
}

impl<R: io::Read> io::Read for CancellableReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self
            .signal
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Err(io::Error::other("pattern search was cancelled"));
        }
        self.reader.read(buffer)
    }
}

fn collect_extracted_source(path: &Path, paths: &Mutex<Vec<PathBuf>>) -> Result<bool, EngineError> {
    if !path.file_name().is_some_and(|name| {
        crate::domain::FileFormat::from_file_name(name)
            .iter()
            .any(|format| format.requires_extracted_search())
    }) {
        return Ok(false);
    }
    paths
        .lock()
        .map_err(|_| EngineError::internal("Extracted source path collector was poisoned"))?
        .push(path.to_path_buf());
    Ok(true)
}

fn unicode_bom(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\xff\xfe")
        || bytes.starts_with(b"\xfe\xff")
        || bytes.starts_with(b"\0\0\xfe\xff")
}

fn search_file<P: ripgrep::Reporter>(
    path: &Path,
    worker: &mut SearchWorker<P>,
    request: &PatternSearchRequest,
) -> EngineResult<()> {
    let result = (|| {
        let mut reader = io::BufReader::new(CancellableReader {
            reader: std::fs::File::open(path)?,
            signal: request.signal.as_ref(),
        });
        let header = reader.fill_buf()?;
        if unicode_bom(header) {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes)?;
            if let Some(text) = decode_text(&bytes, true) {
                worker.search_bytes(path, text.as_bytes())?;
            }
        } else {
            if header.starts_with(b"\xef\xbb\xbf") {
                reader.consume(3);
            }
            worker.search_reader(path, &mut reader)?;
        }
        Ok::<_, io::Error>(())
    })();
    check_cancelled(request)?;
    result.map_err(|error| {
        EngineError::from_io(format!("failed to search {}", path.display()), &error)
    })?;
    Ok(())
}

fn search_blob(
    worker: &mut SearchWorker<Hits>,
    root: &Path,
    name: &Path,
    data: &[u8],
    request: &PatternSearchRequest,
) -> EngineResult<Vec<PatternMatch>> {
    let decoded;
    let body = if unicode_bom(data) {
        let Some(text) = decode_text(data, true) else {
            return Ok(Vec::new());
        };
        decoded = text;
        decoded.as_bytes()
    } else {
        data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data)
    };
    worker.search_bytes(name, body).map_err(|error| {
        EngineError::from_io(format!("failed to search {}", name.display()), &error)
    })?;
    check_cancelled(request)?;
    let mut hits = Vec::new();
    if !worker.printer().is_empty() {
        worker.printer().append(&root.join(name), name, &mut hits);
        expand_context_with(&mut hits, request, |_| ContextSource::from_bytes(data));
    }
    Ok(hits)
}

fn check_paths(root: &Path, paths: &[PathBuf]) -> CheckedPaths {
    let (existing, missing) = paths
        .iter()
        .cloned()
        .partition(|path| resolve_path(root, path).exists());
    CheckedPaths { existing, missing }
}

fn resolve_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn empty_reply(
    root: &Path,
    request: &PatternSearchRequest,
    checked_paths: &CheckedPaths,
) -> PatternSearchReply {
    PatternSearchReply {
        root: root.to_path_buf(),
        matches: Vec::new(),
        deferred: None,
        diagnostics: diagnostics(request, checked_paths, false),
    }
}

fn matches_modified_time(path: &Path, request: &PatternSearchRequest) -> bool {
    let matching = &request.options.matching;
    let after = matching.modified_after_epoch_ms;
    let before = matching.modified_before_epoch_ms;
    in_modified_range(path, after, before)
}

struct ContextSource {
    text: Arc<String>,
    line_starts: Vec<usize>,
}

impl ContextSource {
    fn read(path: &Path) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        Self::from_bytes(&bytes)
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let text = decode_text(bytes, true)?.into_owned();
        let line_starts = line_byte_offsets(&text);
        Some(Self {
            text: Arc::new(text),
            line_starts,
        })
    }

    fn line_end(&self, line: usize) -> usize {
        self.line_starts
            .get(line)
            .copied()
            .unwrap_or(self.text.len())
    }
}

fn expand_context(matches: &mut [PatternMatch], request: &PatternSearchRequest) {
    expand_context_with(matches, request, ContextSource::read);
}

fn expand_context_with(
    matches: &mut [PatternMatch],
    request: &PatternSearchRequest,
    read: impl Fn(&Path) -> Option<ContextSource>,
) {
    let before = request.options.matching.before_context;
    let after = request.options.matching.after_context;
    let keep_cr = request.revision.is_some() && !request.options.matching.crlf;
    if before == 0 && after == 0 {
        return;
    }

    let mut cache: HashMap<PathBuf, Option<ContextSource>> = HashMap::new();
    for item in matches {
        if !cache.contains_key(item.absolute_path()) {
            cache.insert(
                item.absolute_path().to_path_buf(),
                read(item.absolute_path()),
            );
        }
        let source = &cache[item.absolute_path()];
        let Some(source) = source else {
            continue;
        };
        let excerpt = item.range;
        if crate::utils::text_range_from_offsets(
            &source.text,
            &source.line_starts,
            excerpt.start_byte_offset(),
            excerpt.end_byte_offset(),
        )
        .ok()
            != Some(excerpt)
        {
            continue;
        }
        let last_matched_line = if excerpt.end_byte_column() == 0
            && excerpt.end_byte_offset() > excerpt.start_byte_offset()
        {
            excerpt.end_line() - 1
        } else {
            excerpt.end_line()
        };
        let matched_start = source.line_starts[excerpt.start_line() - 1];
        let matched_end = source.line_end(last_matched_line);
        let matched_lines = &source.text[matched_start..matched_end];
        if trim_line_terminator(matched_lines.as_bytes(), keep_cr) != item.content().as_bytes() {
            continue;
        }

        let start_line = excerpt.start_line().saturating_sub(before).max(1);
        let line_count = source.line_starts.len() - usize::from(source.text.ends_with('\n'));
        let end_line = last_matched_line
            .saturating_add(after)
            .min(line_count.max(last_matched_line));
        let last_start = source.line_starts[end_line - 1];
        let last_line = &source.text[last_start..source.line_end(end_line)];
        let start_byte_offset = source.line_starts[start_line - 1];
        let visible_end = last_start + trim_line_terminator(last_line.as_bytes(), keep_cr).len();
        let range_to = |end| {
            crate::utils::text_range_from_offsets(
                &source.text,
                &source.line_starts,
                start_byte_offset,
                end,
            )
        };
        let Ok(range) = range_to(visible_end.max(excerpt.end_byte_offset())) else {
            continue;
        };
        // A match may consume the final line ending. Keep it in the source
        // range, but let the revision renderer supply the final newline.
        // With a real blank context line, visible_end already includes that LF.
        let content_range = if request.revision.is_some() && visible_end < range.end_byte_offset() {
            let Ok(visible) = range_to(visible_end) else {
                continue;
            };
            visible
        } else {
            range
        };
        item.excerpt_range = Some(excerpt);
        item.range = range;
        item.content_range = content_range;
        item.set_content(
            Arc::clone(&source.text),
            start_byte_offset..content_range.end_byte_offset(),
        );
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod cancellation_tests {
    use super::*;

    #[test]
    fn cancelled_reader_stops_before_reading_more_source() {
        let signal = tokio_util::sync::CancellationToken::new();
        let mut reader = CancellableReader {
            reader: io::Cursor::new(b"source"),
            signal: Some(&signal),
        };
        let mut buffer = [0; 2];
        assert_eq!(reader.read(&mut buffer).expect("initial read"), 2);
        signal.cancel();
        assert!(reader.read(&mut buffer).is_err());
        assert_eq!(reader.reader.position(), 2);
    }

    #[tokio::test]
    async fn cancelled_search_does_not_wait_for_admission() {
        let service = PatternSearchService::new().with_max_searches(1);
        let _slot = service.search_slots.acquire().await.expect("occupied slot");
        let signal = tokio_util::sync::CancellationToken::new();
        let request = PatternSearchRequest {
            patterns: vec!["needle".into()],
            signal: Some(signal.clone()),
            ..PatternSearchRequest::default()
        };
        let search = service.search(Path::new("."), &request);
        let cancel = async {
            tokio::task::yield_now().await;
            signal.cancel();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(search, cancel)
        })
        .await
        .expect("cancel releases waiter");
        assert_eq!(
            result.err().expect("cancelled").code(),
            EngineError::CANCELLED
        );
    }
}
