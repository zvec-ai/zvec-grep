//! Typed pattern search. No CLI state, index, process logger or stdin probes.

use std::{
    borrow::Cow,
    fs::File,
    io::{self, BufRead, Read},
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::{Context, Result, ensure};
use ripgrep::{
    Input, Plan, Reporter, SearchOptions, SearchResult, SearchWorker,
    grep::{
        matcher::Matcher,
        searcher::{Searcher, sinks::Bytes},
    },
    ignore::{DirEntry, WalkState},
};

use crate::{
    revision::Snapshot,
    selection::{StorageExclusions, resolve_match_path, within_size_limit, workspace_filter},
};

/// A typed search with rg's matching and file selection options.
pub struct PatternQuery {
    /// Alternative patterns, as with repeated `-e`.
    pub patterns: Vec<String>,
    /// At most this many hits collected per file; the file stops being read
    /// once reached. Unbounded by default, as on the rg command line.
    pub max_hits_per_file: Option<usize>,
    pub options: SearchOptions,
}

impl PatternQuery {
    /// Start with a regular expression and skip binary inputs by default.
    pub fn new(pattern: impl Into<String>) -> Self {
        let mut options = SearchOptions::default();
        options.search.ban_nul = true;
        Self {
            patterns: vec![pattern.into()],
            max_hits_per_file: None,
            options,
        }
    }
}

/// One matching line or multiline span. Preserve non-UTF-8 content and paths.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchHit {
    /// Relative to the search root for files underneath it.
    pub path: PathBuf,
    /// One-based line number at the start of the match.
    pub line_number: u64,
    /// Matching bytes without the trailing LF.
    pub content: Vec<u8>,
}

#[derive(Clone, Default)]
struct Lines {
    hits: Vec<SearchHit>,
    max_per_file: Option<usize>,
}

impl Reporter for Lines {
    fn report<M: Matcher>(
        &mut self,
        path: &Path,
        matcher: &M,
        searcher: &mut Searcher,
        input: Input<'_>,
    ) -> io::Result<SearchResult> {
        // One report call is one file, so the hits collected so far double
        // as that file's hit count; the walker drains them after each file.
        let base = self.hits.len();
        let max_per_file = self.max_per_file;
        input.search(
            searcher,
            matcher,
            Bytes(|line_number, bytes| {
                self.hits.push(SearchHit {
                    path: path.to_owned(),
                    line_number,
                    content: bytes.strip_suffix(b"\n").unwrap_or(bytes).to_vec(),
                });
                Ok(max_per_file.is_none_or(|maximum| self.hits.len() - base < maximum))
            }),
        )?;
        Ok(SearchResult::from_match(!self.hits.is_empty()))
    }
}

/// Search local files or a Git revision without changing the working directory.
/// The options use paths relative to `root`. Multiple patterns are alternatives.
///
/// # Errors
/// Returns invalid query, traversal, repository or file read errors.
pub fn pattern_search(root: &Path, query: PatternQuery) -> Result<Vec<SearchHit>> {
    search(root, query, &|| false, None)
}

/// Collect hits from source files with cooperative cancellation and strict BOM decoding.
///
/// # Errors
/// Returns invalid query, traversal, read or cancellation errors.
pub fn search_source(
    root: &Path,
    mut query: PatternQuery,
    cancelled: &(impl Fn() -> bool + Sync),
    decode_bom: fn(&[u8]) -> Option<Cow<'_, str>>,
) -> Result<Vec<SearchHit>> {
    ensure!(
        query.options.revision.is_none(),
        "source search requires the working tree"
    );
    // The source reader handles BOM decoding itself; do not let rg reinterpret it.
    query.options.raw = true;
    search(root, query, cancelled, Some(decode_bom))
}

type BomDecoder = fn(&[u8]) -> Option<Cow<'_, str>>;

fn search(
    root: &Path,
    query: PatternQuery,
    cancelled: &(impl Fn() -> bool + Sync),
    decode_bom: Option<BomDecoder>,
) -> Result<Vec<SearchHit>> {
    ensure!(!cancelled(), "pattern search was cancelled");
    let PatternQuery {
        patterns,
        max_hits_per_file,
        mut options,
    } = query;
    ensure!(
        !patterns.is_empty() || !options.pattern_files.is_empty(),
        "a search pattern is required"
    );
    let root = std::path::absolute(root)?;
    let paths = std::mem::take(&mut options.paths);
    options.paths = paths
        .iter()
        .map(|path| resolve_match_path(&root, path))
        .collect();
    let mut plan = Plan::compile(&root, &patterns, options)?;
    let max_filesize = plan.selection().max_filesize;
    if plan.revision().is_none() && (!plan.matches_possible() || max_filesize == Some(0)) {
        return Ok(Vec::new());
    }
    let worker = plan.worker(Lines {
        hits: Vec::new(),
        max_per_file: max_hits_per_file,
    })?;
    if plan.revision().is_some() {
        let mut matches = Vec::new();
        if let Some(snapshot) = Snapshot::open(&root, &plan, &paths, &|| false)? {
            snapshot.scan(
                false,
                worker,
                |worker, path, data| -> Result<_> {
                    worker.search_bytes(path, data)?;
                    let lines = &mut worker.printer().hits;
                    Ok((!lines.is_empty()).then(|| std::mem::take(lines)))
                },
                |mut lines| {
                    matches.append(&mut lines);
                    Ok(ControlFlow::Continue(()))
                },
            )?;
        }
        return Ok(matches);
    }
    plan.filter_entry(workspace_filter(
        &root,
        &paths,
        StorageExclusions::load(&root)?,
    ));
    let mut matches = collect_files(
        &plan,
        None,
        worker,
        |worker, entry, hits| -> Result<()> {
            ensure!(!cancelled(), "pattern search was cancelled");
            if entry.file_type().is_some_and(|kind| kind.is_file())
                && within_size_limit(entry, max_filesize)?
            {
                let path = entry.path();
                let mut file =
                    File::open(path).with_context(|| format!("opening {}", path.display()))?;
                let label = match path.strip_prefix(&root) {
                    Ok(name) if name.as_os_str().is_empty() => {
                        root.file_name().map_or(path, Path::new)
                    }
                    Ok(name) => name,
                    Err(_) => path,
                };
                if let Some(decode) = decode_bom {
                    search_bom_aware(worker, label, file, cancelled, decode)
                } else {
                    worker.search_reader(label, &mut file).map(|_| ())
                }
                .with_context(|| format!("failed to search {}", path.display()))?;
                hits.append(&mut worker.printer().hits);
            }
            Ok(())
        },
        anyhow::Error::msg,
    )?;
    matches.sort_by(|a, b| (&a.path, a.line_number).cmp(&(&b.path, b.line_number)));
    Ok(matches)
}

fn search_bom_aware(
    worker: &mut SearchWorker<Lines>,
    path: &Path,
    file: File,
    cancelled: &impl Fn() -> bool,
    decode: BomDecoder,
) -> io::Result<()> {
    let mut reader = io::BufReader::new(CancellableReader {
        reader: file,
        cancelled,
    });
    let header = reader.fill_buf()?;
    if header.starts_with(b"\xff\xfe")
        || header.starts_with(b"\xfe\xff")
        || header.starts_with(b"\0\0\xfe\xff")
    {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        if let Some(text) = decode(&bytes) {
            worker.search_bytes(path, text.as_bytes())?;
        }
    } else {
        if header.starts_with(b"\xef\xbb\xbf") {
            reader.consume(3);
        }
        worker.search_reader(path, &mut reader)?;
    }
    Ok(())
}

struct CancellableReader<'a, R, F> {
    reader: R,
    cancelled: &'a F,
}

impl<R: Read, F: Fn() -> bool> Read for CancellableReader<'_, R, F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if (self.cancelled)() {
            return Err(io::Error::other("pattern search was cancelled"));
        }
        self.reader.read(buffer)
    }
}

/// Use rg's per-thread workers for both structured result collectors.
/// Only matching files and errors acquire the shared output lock.
///
/// # Errors
/// Stops the walk on the first error from the visitor or the filesystem.
pub fn collect_files<W: Clone + Send, T: Clone + Send, E: Send>(
    plan: &Plan,
    selected: Option<&[PathBuf]>,
    worker: W,
    visit: impl Fn(&mut W, &DirEntry, &mut Vec<T>) -> Result<(), E> + Sync,
    walk_error: impl Fn(String) -> E + Sync,
) -> Result<Vec<T>, E> {
    let collected = Mutex::new(Ok(Vec::new()));
    plan.visit(
        selected,
        &mut (worker, Vec::new()),
        |(worker, hits), entry| {
            let result = match entry {
                Ok(entry) => visit(worker, &entry, hits),
                Err(error) => Err(walk_error(format!("failed to traverse workspace: {error}"))),
            };
            if result.is_ok() && hits.is_empty() {
                return WalkState::Continue;
            }
            let mut all = collected
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Ok(items) = &mut *all else {
                return WalkState::Quit;
            };
            if let Err(error) = result {
                *all = Err(error);
                return WalkState::Quit;
            }
            items.append(hits);
            WalkState::Continue
        },
    )
    .map_err(|error| walk_error(format!("{error:#}")))?;
    collected
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
