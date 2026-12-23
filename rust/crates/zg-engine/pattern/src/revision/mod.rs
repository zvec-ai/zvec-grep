//! Select a Git tree once, then stream its blobs to ripgrep or the structured match sink.
//! Path selection and context must never consult the current checkout.

use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

mod objects;

pub use objects::{BlobRead, RevisionTree, Snapshot, validate_revision};

#[derive(Debug, thiserror::Error)]
pub enum RevisionError {
    #[error("{0}")]
    InvalidArgument(String),
    #[error("{0}")]
    Storage(String),
    #[error("{0}: {1}")]
    Io(&'static str, std::io::Error),
    #[error("pattern search was cancelled")]
    Cancelled,
}

type RevisionResult<T> = Result<T, RevisionError>;
type File = (PathBuf, gix::ObjectId);

struct RevisionQuery<'a> {
    selection: ripgrep::Selection<'a>,
    structured: bool,
    cancelled: &'a (dyn Fn() -> bool + Sync),
    // Group equivalent paths while keeping diagnostics in argument order.
    roots: BTreeMap<PathBuf, Vec<usize>>,
    found: Vec<bool>,
    skipped_non_utf8_paths: usize,
}

impl<'a> RevisionQuery<'a> {
    fn new(
        root: &Path,
        plan: &'a ripgrep::Plan,
        paths: Option<&'a [PathBuf]>,
        cancelled: &'a (dyn Fn() -> bool + Sync),
    ) -> RevisionResult<Self> {
        let mut selection = plan.selection();
        // Keep the caller's paths for diagnostics, excluding rg's implicit ".".
        if let Some(paths) = paths {
            selection.paths = paths;
        }
        let mut roots = BTreeMap::new();
        for (i, path) in selection.paths.iter().enumerate() {
            roots
                .entry(relative(root, path)?)
                .or_insert_with(Vec::new)
                .push(i);
        }
        Ok(Self {
            structured: paths.is_some(),
            cancelled,
            roots,
            found: vec![false; selection.paths.len()],
            selection,
            skipped_non_utf8_paths: 0,
        })
    }

    fn into_checked_paths(self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut existing = Vec::new();
        let mut missing = Vec::new();
        for (path, found) in self.selection.paths.iter().zip(self.found) {
            if found {
                existing.push(path.clone());
            } else {
                missing.push(path.clone());
            }
        }
        (existing, missing)
    }

    fn check_cancelled(&self) -> RevisionResult<()> {
        if (self.cancelled)() {
            Err(RevisionError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn max_bytes(&self, path: &Path) -> Option<u64> {
        let limit = self.selection.max_filesize?;
        // Like ripgrep's walker, the CLI bypasses the size filter for an explicit file.
        if !self.structured && self.roots.contains_key(path) {
            return None;
        }
        Some(limit)
    }
}

fn directory_only(path: &Path) -> bool {
    let raw = path.as_os_str().as_encoded_bytes();
    raw.strip_suffix(b".")
        .unwrap_or(raw)
        .last()
        .is_some_and(|b| std::path::is_separator(char::from(*b)))
}

fn relative(root: &Path, path: &Path) -> RevisionResult<PathBuf> {
    let input = path.strip_prefix(root).unwrap_or(path);
    if input
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(RevisionError::InvalidArgument(
            "Git search paths must stay inside the search root".into(),
        ));
    }
    Ok(input
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect())
}

/// Print a snapshot through the same printer and worker as the filesystem CLI.
///
/// # Errors
/// Returns Git resolution, object read, search or output errors.
pub fn print(plan: &ripgrep::Plan, root: &Path) -> anyhow::Result<bool> {
    let query = RevisionQuery::new(root, plan, None, &|| false)?;
    let Some(snapshot) = Snapshot::from_query(root, plan, query)? else {
        return Ok(false);
    };
    let skipped = snapshot.skipped_non_utf8_paths();
    if skipped != 0 {
        ripgrep::message(format_args!(
            "Warning: skipped {skipped} Git paths not representable on this platform"
        ));
    }
    if plan.is_listing() {
        return plan.print_paths(&snapshot.into_paths());
    }
    plan.print_blobs(|worker, emit| {
        snapshot.scan(
            plan.first_blob_only(),
            worker,
            ripgrep::Worker::search,
            emit,
        )
    })
}
