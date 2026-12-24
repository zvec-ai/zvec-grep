//! Collect typed engine results and diagnostics from the shared Git snapshot.

use super::{CheckedPaths, PatternSearchReply, PatternSearchRequest, check_cancelled, diagnostics};
use crate::{EngineError, EngineResult};
use std::{
    ops::ControlFlow,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use zg_pattern::revision::{RevisionError, Snapshot};

impl From<RevisionError> for EngineError {
    fn from(error: RevisionError) -> Self {
        match error {
            RevisionError::InvalidArgument(message) => Self::invalid_argument(message),
            RevisionError::Storage(message) => Self::storage_failure(message),
            RevisionError::Io(context, error) => Self::from_io(context, &error),
            RevisionError::Cancelled => Self::cancelled(error.to_string()),
        }
    }
}

pub(super) fn search(
    root: &Path,
    request: &PatternSearchRequest,
    plan: &ripgrep::Plan,
) -> EngineResult<PatternSearchReply> {
    let cancelled = || check_cancelled(request).is_err();
    let Some(mut snapshot) = Snapshot::open(root, plan, &request.paths, &cancelled)? else {
        return Ok(super::empty_reply(root, request, &CheckedPaths::default()));
    };
    let mut collected_paths = Vec::new();
    if request.revision_file_filter.is_some() || request.collect_paths.is_some() {
        snapshot.retain_files(|path| {
            if request.collect_paths.is_some_and(|keep| keep(path)) {
                collected_paths.push(path.to_owned());
            }
            request.revision_file_filter.is_none_or(|keep| keep(path))
        });
    }
    let truncated = std::sync::Arc::new(AtomicBool::new(false));
    let mut matches = Vec::new();
    snapshot.scan(
        false,
        super::worker(plan, request, &truncated)?,
        |worker, path, data| {
            super::search_blob(worker, root, path, data, request)
                .map(|hits| (!hits.is_empty()).then_some(hits))
        },
        |mut hits| {
            // Delivery is in Git path order. Bound retained hits but still
            // propagate cancellation and errors from later objects.
            if let Some(limit) = request.limit {
                let remaining = limit - matches.len();
                if hits.len() > remaining {
                    hits.truncate(remaining);
                    truncated.store(true, Ordering::Relaxed);
                }
            }
            matches.append(&mut hits);
            Ok(ControlFlow::Continue(()))
        },
    )?;
    check_cancelled(request)?;
    let truncated = truncated.load(Ordering::Relaxed)
        || (request.options.matching.stop_on_nonmatch && !matches.is_empty());
    let skipped = snapshot.skipped_non_utf8_paths();
    let revision_tree = snapshot.revision_tree();
    let (existing, missing) = snapshot.into_checked_paths();
    let checked = CheckedPaths { existing, missing };
    let mut diagnostics = diagnostics(request, &checked, truncated);
    diagnostics.skipped_non_utf8_paths = std::num::NonZeroUsize::new(skipped);
    diagnostics.backend = "grep-gix".into();
    diagnostics.ignored_directories.clear();
    Ok(PatternSearchReply {
        root: root.to_path_buf(),
        revision_tree: Some(Box::new(revision_tree)),
        collected_paths,
        matches,
        deferred: None,
        diagnostics,
    })
}
