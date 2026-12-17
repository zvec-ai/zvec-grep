//! Match one Git tree using the ordinary embedded grep options and sink.
//! Path selection and context must never consult the current checkout.

use super::{
    AtomicBool, CheckedPaths, Component, ContextSource, EngineError, LexicalCoverage, LexicalMatch,
    LexicalMatchBuilder, LexicalSearchReply, LexicalSearchRequest, MatchSink, Ordering, Path,
    PathBuf, RegexMatcher, build_file_types, build_matcher, build_overrides, build_searcher,
    check_cancelled, decode_text, diagnostics, empty_reply, expand_context_with, load_patterns,
};
use crate::EngineResult;
use gix::bstr::ByteSlice;
use grep::searcher::Searcher;
use std::sync::atomic::AtomicUsize;

mod git;
mod objects;

type Worker = (RegexMatcher, Searcher);

struct RevisionQuery<'a> {
    root: &'a Path,
    request: &'a LexicalSearchRequest,
    matcher: RegexMatcher,
    globs: Option<ignore::overrides::Override>,
    suffix: Option<&'a str>,
    types: Option<ignore::types::Types>,
    paths: Vec<(PathBuf, bool, AtomicBool)>,
    skipped_non_utf8_paths: AtomicUsize,
    truncated: AtomicBool,
}

// Only a single case-sensitive include can replace the entire glob decision.
// Keep the dot so that "*.go" also matches a file named ".go".
fn simple_suffix(request: &LexicalSearchRequest) -> Option<&str> {
    // An explicitly named file bypasses glob filtering.
    if !request.paths.is_empty() {
        return None;
    }
    let mut rules = super::glob_rules(request);
    let (glob, insensitive) = rules.next()?;
    if insensitive || rules.next().is_some() {
        return None;
    }
    let suffix = glob.strip_prefix('*')?;
    let ext = suffix.strip_prefix('.')?;
    (!ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(suffix)
}

impl<'a> RevisionQuery<'a> {
    fn new(
        root: &'a Path,
        request: &'a LexicalSearchRequest,
        patterns: &[String],
    ) -> EngineResult<Self> {
        let options = &request.options;
        Ok(Self {
            root,
            request,
            matcher: build_matcher(patterns, request)?,
            globs: build_overrides(root, request)?,
            suffix: simple_suffix(request),
            types: if options.file_types.is_empty() && options.excluded_file_types.is_empty() {
                None
            } else {
                Some(build_file_types(request)?)
            },
            paths: request
                .paths
                .iter()
                .map(|p| {
                    let raw = p.as_os_str().as_encoded_bytes();
                    let directory = raw
                        .strip_suffix(b".")
                        .unwrap_or(raw)
                        .last()
                        .is_some_and(|b| std::path::is_separator(char::from(*b)));
                    let path = relative(root, p)?;
                    // The resolved tree itself exists even when it has no entries.
                    let found = AtomicBool::new(path.as_os_str().is_empty());
                    Ok((path, directory, found))
                })
                .collect::<EngineResult<_>>()?,
            skipped_non_utf8_paths: AtomicUsize::new(0),
            truncated: AtomicBool::new(false),
        })
    }

    fn record_entry(&self, path: &Path, is_tree: bool) {
        for (prefix, directory, found) in &self.paths {
            if path == prefix && (!directory || is_tree) {
                found.store(true, Ordering::Relaxed);
            }
        }
    }

    fn roots(&self) -> impl Iterator<Item = &Path> {
        self.paths.iter().map(|(path, ..)| path.as_path())
    }

    fn into_checked_paths(self) -> CheckedPaths {
        let mut checked = CheckedPaths {
            existing: Vec::new(),
            missing: Vec::new(),
        };
        for (path, (_, _, found)) in self.request.paths.iter().zip(self.paths) {
            if found.into_inner() {
                checked.existing.push(path.clone());
            } else {
                checked.missing.push(path.clone());
            }
        }
        checked
    }

    fn check_cancelled(&self) -> EngineResult<()> {
        check_cancelled(self.request)
    }

    fn matching_root(&self, name: &[u8]) -> Option<&Path> {
        if self.paths.is_empty() {
            return Some(Path::new(""));
        }
        // The deepest root has the fewest ancestors to prune and the shortest relative depth.
        self.paths
            .iter()
            .filter(|(prefix, directory, _)| {
                // Git always separates components with '/'. Compare the original bytes
                // before a lossy conversion can alias an invalid byte to a literal U+FFFD.
                let mut parts = name.split(|&byte| byte == b'/');
                prefix
                    .iter()
                    .all(|part| parts.next() == Some(part.as_encoded_bytes()))
                    && (!directory || parts.next().is_some())
            })
            .map(|(prefix, ..)| prefix.as_path())
            .max_by_key(|prefix| prefix.as_os_str().len())
    }

    fn selected_path<'b>(&self, name: &'b [u8]) -> Option<&'b Path> {
        let root = self.matching_root(name)?;
        // Unix can borrow arbitrary Git path bytes. Elsewhere, only use a
        // lossy view to decide whether an unrepresentable path merits a warning.
        if let Ok(path) = name.to_path() {
            return self.accepts(path, root).then_some(path);
        }
        if self.accepts(&name.to_path_lossy(), root) {
            self.skipped_non_utf8_paths.fetch_add(1, Ordering::Relaxed);
        }
        None
    }

    fn accepts(&self, path: &Path, root: &Path) -> bool {
        // Like the filesystem walker, apply glob and type filters only below
        // the search root. An explicitly named file is itself a root.
        if path == root {
            return true;
        }
        let mut included = false;
        if let Some(suffix) = self.suffix {
            if !path
                .as_os_str()
                .as_encoded_bytes()
                .ends_with(suffix.as_bytes())
            {
                return false;
            }
            included = true;
        } else if let Some(globs) = &self.globs {
            if globs.num_ignores() != 0
                && path
                    .ancestors()
                    .skip(1)
                    .take_while(|&dir| dir != root)
                    .any(|dir| globs.matched(dir, true).is_ignore())
            {
                return false;
            }
            match globs.matched(path, false) {
                ignore::Match::Ignore(_) => return false,
                ignore::Match::Whitelist(_) => included = true,
                ignore::Match::None => {}
            }
        }
        if !included
            && self
                .types
                .as_ref()
                .is_some_and(|t| t.matched(path, false).is_ignore())
        {
            return false;
        }
        self.request.options.max_depth.is_none_or(|limit| {
            path.strip_prefix(root)
                .is_ok_and(|p| p.components().count() <= limit)
        })
    }

    fn worker(&self) -> Worker {
        (self.matcher.clone(), build_searcher(self.request))
    }

    fn scan(
        &self,
        (matcher, searcher): &mut Worker,
        name: &Path,
        data: &[u8],
        hits: &mut Vec<LexicalMatch>,
    ) -> EngineResult<()> {
        check_cancelled(self.request)?;
        let mut collected = LexicalMatchBuilder::default();
        let sink = MatchSink {
            keep_cr: !self.request.options.matching.crlf,
            matcher,
            signal: self.request.signal.as_ref(),
            results: &mut collected,
            options: &self.request.options.matching,
            count: 0,
            source_matches: None,
            count_truncated: &self.truncated,
        };
        let decoded;
        let body = if data.starts_with(b"\xff\xfe")
            || data.starts_with(b"\xfe\xff")
            || data.starts_with(b"\0\0\xfe\xff")
        {
            let Some(text) = decode_text(data, true) else {
                return Ok(());
            };
            decoded = text;
            decoded.as_bytes()
        } else {
            data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data)
        };
        searcher.search_slice(&*matcher, body, sink).map_err(|e| {
            EngineError::from_io(format!("failed to search {}", name.display()), &e)
        })?;
        if !collected.is_empty() {
            let start = hits.len();
            collected.append_to(self.root.join(name), name.to_owned(), hits);
            expand_context_with(&mut hits[start..], self.request, |_| {
                ContextSource::from_bytes(data)
            });
        }
        Ok(())
    }
}

fn relative(root: &Path, path: &Path) -> EngineResult<PathBuf> {
    let input = path.strip_prefix(root).unwrap_or(path);
    if input
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(EngineError::invalid_argument(
            "Git search paths must stay inside the repository",
        ));
    }
    Ok(input
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect())
}

pub(super) fn search(
    root: &Path,
    request: &LexicalSearchRequest,
    default_threads: usize,
) -> EngineResult<LexicalSearchReply> {
    let revision = request.revision.as_deref().expect("revision request");
    let resolved = objects::resolve(root, revision)?;
    let options = &request.options;
    let patterns = load_patterns(root, request)?;
    if patterns.is_empty() {
        return Ok(empty_reply(
            root,
            request,
            &CheckedPaths {
                existing: Vec::new(),
                missing: Vec::new(),
            },
        ));
    }
    let query = RevisionQuery::new(root, request, &patterns)?;
    let threads = options
        .matching
        .threads
        .filter(|t| *t > 0)
        .unwrap_or(default_threads);
    let (source, mut matches) = if let Some(repo) = resolved.repo {
        (
            "gix",
            objects::search(&repo, &resolved.tree, threads, &query)?,
        )
    } else {
        // If gix cannot open this repository, still search the same immutable tree.
        ("git", git::search(root, &resolved.tree, &query)?)
    };
    tracing::debug!(source, tree = %resolved.tree, "rg revision source");
    check_cancelled(request)?;
    // Git tree names compare as bytes, not by platform path components.
    matches.sort_by(|a, b| {
        a.relative_path()
            .as_os_str()
            .cmp(b.relative_path().as_os_str())
            .then(
                a.range
                    .start_byte_offset()
                    .cmp(&b.range.start_byte_offset()),
            )
    });
    let truncated = query.truncated.load(Ordering::Relaxed)
        || (options.matching.stop_on_nonmatch && !matches.is_empty())
        || request.limit.is_some_and(|n| matches.len() > n);
    if let Some(limit) = request.limit {
        matches.truncate(limit);
    }
    for (i, m) in matches.iter_mut().enumerate() {
        m.rank = i + 1;
    }
    let skipped = query.skipped_non_utf8_paths.load(Ordering::Relaxed);
    let checked = query.into_checked_paths();
    let mut diagnostics = diagnostics(request, &checked, truncated);
    diagnostics.skipped_non_utf8_paths = std::num::NonZeroUsize::new(skipped);
    diagnostics.backend = format!("grep-{source}");
    diagnostics
        .args
        .extend(["--rev".to_owned(), revision.to_owned()]);
    diagnostics.ignored_directories.clear();
    Ok(LexicalSearchReply {
        root: root.to_path_buf(),
        coverage: if truncated {
            LexicalCoverage::Truncated
        } else {
            LexicalCoverage::Exhaustive
        },
        matches,
        extracted_paths: Vec::new(),
        diagnostics,
    })
}
