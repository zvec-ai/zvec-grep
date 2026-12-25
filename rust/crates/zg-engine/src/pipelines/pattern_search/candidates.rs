//! Collect one ranking hint per file for single-line literal symbol searches.
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use ripgrep::{
    Input, Reporter, SearchResult,
    grep::{
        matcher::Matcher,
        searcher::{Searcher, sinks::Bytes},
    },
};
use tokio_util::sync::CancellationToken;

use super::{
    PatternSearchRequest, PatternSearchService, check_paths, collect_workspace, compile,
    diagnostics, trim_line_terminator, worker_threads_for_search, workspace_filter,
};
use crate::{EngineError, EngineResult, api::context::result::RgDiagnostics};

#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    pub relative_path: PathBuf,
    pub preferred: bool,
}

impl PatternSearchService {
    pub(crate) async fn search_candidates(
        &self,
        root: &Path,
        request: PatternSearchRequest,
        prefer: fn(&str, &str) -> bool,
    ) -> EngineResult<(Vec<Candidate>, RgDiagnostics)> {
        self.run_search(root, request, move |root, request, threads| {
            let [name] = request.patterns.as_slice() else {
                return Err(EngineError::invalid_argument(
                    "candidate search requires one symbol",
                ));
            };
            let paths = check_paths(root, &request.paths);
            let diagnostics = diagnostics(&request, &paths, false);
            let threads = worker_threads_for_search(root, &request, threads);
            let mut plan = compile(root, &request, threads)?;
            if !plan.matches_possible() {
                return Ok((Vec::new(), diagnostics));
            }
            plan.filter_entry(workspace_filter(root, &request.paths)?);
            let reporter = CandidateHits {
                name: Arc::from(name.as_str()),
                prefer,
                limit: request.options.matching.max_count.unwrap_or(usize::MAX),
                signal: request.signal.clone(),
                hint: None,
            };
            let worker = plan
                .worker(reporter)
                .map_err(|error| EngineError::invalid_argument(error.to_string()))?;
            let (mut files, _) = collect_workspace(
                root,
                &request,
                &plan,
                None,
                worker,
                |reporter, _, relative, files| {
                    if let Some(preferred) = reporter.hint.take() {
                        files.push(Candidate {
                            relative_path: relative.to_owned(),
                            preferred,
                        });
                    }
                },
            )?;
            files.sort_unstable_by(|a, b| a.relative_path.cmp(&b.relative_path));
            Ok((files, diagnostics))
        })
        .await
    }
}

#[derive(Clone)]
struct CandidateHits {
    name: Arc<str>,
    prefer: fn(&str, &str) -> bool,
    limit: usize,
    signal: Option<CancellationToken>,
    // None means no valid match. A use still qualifies as a candidate.
    hint: Option<bool>,
}

impl Reporter for CandidateHits {
    fn report<M: Matcher>(
        &mut self,
        _: &Path,
        matcher: &M,
        searcher: &mut Searcher,
        input: Input<'_>,
    ) -> io::Result<SearchResult> {
        let mut count = 0;
        input.search(
            searcher,
            matcher,
            Bytes(|_, bytes: &[u8]| {
                if self
                    .signal
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled)
                    || count >= self.limit
                {
                    return Ok(false);
                }
                let Ok(line) = std::str::from_utf8(trim_line_terminator(bytes, false)) else {
                    return Ok(true);
                };
                count += 1;
                let preferred = (self.prefer)(line, &self.name);
                self.hint = Some(preferred);
                Ok(!preferred && count < self.limit)
            }),
        )?;
        Ok(SearchResult::from_match(self.hint.is_some()))
    }
}
