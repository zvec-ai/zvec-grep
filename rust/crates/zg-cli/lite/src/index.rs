//! `zg --index`: build or refresh a workspace index with the shared storage.
//!
//! The pass mirrors the engine pipeline for lexical content: walk with the
//! same selection semantics, diff against stored snapshots, extract text,
//! bind entities, and write FTS bodies plus a walk-time graph. Embedding
//! vectors are not computed; fragments carry placeholder vectors so the
//! canonical collections stay valid, and a refresh keeps the saved model
//! settings. Cross-file resolution runs once per pass like the engine's.

use std::{
    borrow::Cow,
    collections::HashMap,
    ffi::OsString,
    fs, io,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use ripgrep::ignore::{
    DirEntry, Match, WalkBuilder,
    gitignore::{Gitignore, GitignoreBuilder},
};
use uuid::Uuid;
use zg_code::{
    EngineError, EngineResult,
    domain::{
        Content, ContentKind, FileCategory, FileFormat, FileId, FileIndexStatus, FileRecord,
        FileSnapshot, IndexDescriptor, IndexState, Range, SourcePath,
        model::{EmbeddingMetric, EmbeddingModelInfo, ModelInfo},
    },
    extraction::{ChunkOptions, TextSource, extract_text},
    utils::{DecodeFailure, collapse_whitespace, decode_index_text, sha256_hex, slice_text},
};
use zg_store::{
    indexing::{
        bind::{bind_indexed_entities, graph_language},
        fts::{aligned_bodies, lexical_text},
        graph_assembly::assemble_file_graph,
        scan,
    },
    resolver::resolve_pending,
    store::IndexStore,
    types::{IndexedFragment, StorageBackend, WorkspaceIndexStorageOptions},
    workspace::{
        CURRENT_INDEX_VERSION,
        domain::{ScanRules, Workspace, WorkspaceLayout},
        index::{
            cleanup_committed_build, discard_build, prepare_build, publish_build, recover_build,
            recover_build_for_rebuild,
        },
        lock::{LockMode, acquire_workspace_lock},
        manifest::{inspect_workspace_manifest, write_workspace_manifest},
    },
};

use super::{print_error, print_info};

const INDEX_USAGE: &str = "Usage:
  zg --index [root] [--graph|--no-graph] [--rebuild]

Builds or refreshes the workspace index under <root>/.zvec-grep using the
shared storage: full-text search bodies and, with --graph, the code call
graph. Embedding vectors are not computed, so semantic search is served by
the full engine only. A refresh inherits the saved scan rules and index
settings; --rebuild replaces the index from scratch, keeping the saved
graph setting unless --graph or --no-graph is passed.";
/// Matches the engine's minimum default limit for code files.
const MIN_DEFAULT_FILE_SIZE_BYTES: u64 = 1024 * 1024;
const MAX_IGNORE_BYTES: u64 = 1_048_576;
const MAX_IGNORE_RULES: usize = 16_384;

/// Entry point for parsed `--index` arguments.
pub(crate) fn run(args: &[OsString]) -> ExitCode {
    let parsed = match parse_index_args(args) {
        Ok(parsed) => parsed,
        Err(message) => return print_error(message),
    };
    let ParsedIndex::Args {
        root,
        graph,
        rebuild,
    } = parsed
    else {
        return print_info(INDEX_USAGE);
    };
    match index_workspace(root.as_deref().map(Path::new), graph, rebuild) {
        Ok(summary) => {
            for failure in &summary.failed {
                let _ = writeln!(
                    io::stderr().lock(),
                    "failed {}: {}",
                    failure.0.display(),
                    failure.1
                );
            }
            print_info(&format!(
                "indexed {} files ({} entities); {} unchanged, {} skipped, {} deleted, {} failed",
                summary.files_indexed,
                summary.entities,
                summary.files_unchanged,
                summary.files_skipped,
                summary.files_deleted,
                summary.files_failed,
            ))
        }
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "error: {error:#}");
            if let Some(help) = error.help() {
                let _ = writeln!(io::stderr().lock(), "help: {help}");
            }
            ExitCode::from(2)
        }
    }
}

/// Parsed `--index` arguments, or a request for the help text.
enum ParsedIndex {
    Help,
    Args {
        root: Option<OsString>,
        graph: Option<bool>,
        rebuild: bool,
    },
}

fn parse_index_args(args: &[OsString]) -> Result<ParsedIndex, String> {
    let mut root: Option<OsString> = None;
    let mut graph: Option<bool> = None;
    let mut rebuild = false;
    let mut positional_only = false;
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        i += 1;
        let flag = if positional_only { None } else { arg.to_str() };
        let Some(flag) = flag else {
            push_positional(arg, &mut root)?;
            continue;
        };
        match flag {
            "--" => positional_only = true,
            "-h" | "--help" => return Ok(ParsedIndex::Help),
            "--graph" => graph = Some(true),
            "--no-graph" => graph = Some(false),
            "--rebuild" => rebuild = true,
            _ => {
                if flag.starts_with('-') && flag != "-" {
                    return Err(format!("unknown option: {flag}"));
                }
                push_positional(arg, &mut root)?;
            }
        }
    }
    Ok(ParsedIndex::Args {
        root,
        graph,
        rebuild,
    })
}

fn push_positional(arg: &OsString, root: &mut Option<OsString>) -> Result<(), String> {
    if root.is_none() {
        *root = Some(arg.clone());
    } else {
        return Err(format!(
            "unexpected extra argument: {}",
            arg.to_string_lossy()
        ));
    }
    Ok(())
}

/// Outcome of one indexing pass.
#[derive(Default)]
struct Summary {
    files_indexed: usize,
    files_unchanged: usize,
    files_skipped: usize,
    files_failed: usize,
    entities: usize,
    files_deleted: usize,
    failed: Vec<(PathBuf, String)>,
}

fn index_workspace(
    root: Option<&Path>,
    graph: Option<bool>,
    rebuild: bool,
) -> Result<Summary, EngineError> {
    let root = zg_store::utils::resolve_directory(root)?;
    let storage_dir = root.join(".zvec-grep");
    fs::create_dir_all(&storage_dir)
        .map_err(|error| EngineError::from_io("create index directory", &error))?;
    let layout = WorkspaceLayout::at(storage_dir)?;
    let operation = if rebuild { "index.rebuild" } else { "index" };
    let _lock = acquire_workspace_lock(&layout, LockMode::Exclusive, operation)?;
    let manifest = inspect_workspace_manifest(&root, &layout)?;
    let existing = manifest.into_workspace(rebuild)?;
    let rebuilding = rebuild || !existing.as_ref().is_some_and(Workspace::index_enabled);
    // A refresh inherits the saved scan rules; a rebuild keeps them too, like
    // the engine's resolve_scan without an explicit selection change.
    let scan = existing
        .as_ref()
        .map(Workspace::scan)
        .cloned()
        .unwrap_or_default();
    let saved = existing
        .as_ref()
        .and_then(|workspace| workspace.index().descriptor())
        .cloned();
    let graph = graph.unwrap_or_else(|| saved.as_ref().is_some_and(IndexDescriptor::graph));
    let descriptor = if rebuilding {
        lite_descriptor(graph)?
    } else {
        // One workspace setting drives extraction, assembly, and storage: a
        // flipped switch is a configuration change that only a rebuild applies.
        let saved = saved.expect("refresh target has a descriptor");
        if graph != saved.graph() {
            return Err(EngineError::index_incompatible(
                "graph indexing cannot change on a refresh; pass --graph on the rebuild to enable it",
            ));
        }
        saved
    };
    if rebuilding {
        recover_build_for_rebuild(&layout)?;
    } else {
        recover_build(&layout)?;
    }
    let now = epoch_millis();
    let generation = if rebuilding {
        Uuid::new_v4().to_string()
    } else {
        existing
            .as_ref()
            .and_then(Workspace::storage_generation)
            .expect("existing index generation")
            .to_owned()
    };
    let workspace = Workspace::new(
        &root,
        layout.clone(),
        scan,
        CURRENT_INDEX_VERSION,
        Some(generation),
        existing.as_ref().map_or(now, Workspace::created_epoch_ms),
        now,
        existing
            .as_ref()
            .and_then(Workspace::model_cache_dir)
            .map(Path::to_path_buf),
        IndexState::Enabled(Box::new(descriptor)),
    )?;
    if rebuilding {
        prepare_build(&workspace)?;
    }
    let result = match build_pass(&workspace, rebuilding) {
        Ok(summary) => summary,
        Err(error) => {
            if rebuilding {
                let _ = discard_build(&workspace);
            }
            return Err(error);
        }
    };
    if rebuilding {
        publish_build(workspace.clone(), now)?;
        cleanup_committed_build(&layout);
    } else {
        let mut workspace = workspace;
        workspace.record_update(now);
        write_workspace_manifest(layout.manifest_path(), &workspace)?;
    }
    Ok(result)
}

/// The placeholder model lite indexes carry: dimension one with zero vectors.
///
/// Fragments need a projection and a finite vector of the schema dimension,
/// so lite writes zeros. Lexical and graph queries never touch them, and
/// vector search in the full engine fails loudly instead of matching noise.
fn lite_descriptor(graph: bool) -> EngineResult<IndexDescriptor> {
    let model = ModelInfo::new(
        "local",
        "zg-lite",
        [ContentKind::Text, ContentKind::Code],
        1,
    )?;
    let embedding = EmbeddingModelInfo::new(model, 1, EmbeddingMetric::DotProduct, None, None)?;
    let mut routes = std::collections::BTreeMap::new();
    routes.insert(ContentKind::Text, embedding.clone());
    IndexDescriptor::new(
        zg_code::domain::FtsConfig::default(),
        std::collections::BTreeMap::new(),
        routes,
        embedding,
        graph,
        zg_code::domain::ImageIndexing::Disabled,
    )
}

/// Runs one pass and closes storage before the manifest can select it.
fn build_pass(workspace: &Workspace, rebuilding: bool) -> Result<Summary, EngineError> {
    let layout = workspace.layout();
    let storage_path = if rebuilding {
        layout.staged_index_dir()
    } else {
        layout.index_dir()
    };
    let descriptor = workspace.index().descriptor().expect("indexed workspace");
    let store = IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        backend: StorageBackend::Sqlite,
        graph_enabled: descriptor.graph(),
        storage_path: storage_path.to_path_buf(),
        indexes: descriptor.content_indexes(),
        fts: descriptor.fts(),
    })?;
    let result = run_pass(&store, workspace);
    if result.is_ok() && !rebuilding {
        // An incremental pass patches the previous graph: requeue the rows an
        // earlier sweep resolved, then resolve once per pass. Both steps
        // degrade like a failed engine sweep: references stay pending.
        if let Err(error) = store.requeue_stale_resolutions() {
            let _ = writeln!(io::stderr().lock(), "warning: {error}");
        }
        if let Err(error) = resolve_pending(&store, Some(workspace.source_root()), None) {
            let _ = writeln!(io::stderr().lock(), "warning: {error}");
        }
    }
    let close_result = store.close();
    let summary = result?;
    close_result?;
    Ok(summary)
}

/// One indexing pass: walk, diff, index, delete stale, finalize.
fn run_pass(store: &IndexStore, workspace: &Workspace) -> Result<Summary, EngineError> {
    let root = workspace.source_root();
    let stored = store.list_files()?;
    let mut scanned = walk_sources(root, workspace.scan(), &stored)?;
    resolve_scanned_identities(store, &mut scanned)?;
    let diff = compute_diff(scanned, &stored);
    let mut summary = Summary {
        files_unchanged: diff.unchanged,
        ..Summary::default()
    };
    for candidate in diff.candidates {
        match index_one(store, workspace, candidate) {
            Ok(Outcome::Indexed { entities }) => {
                summary.files_indexed += 1;
                summary.entities += entities;
            }
            Ok(Outcome::Unchanged) => summary.files_unchanged += 1,
            Ok(Outcome::Skipped) => summary.files_skipped += 1,
            Ok(Outcome::Failed(reason)) => {
                summary.files_failed += 1;
                if summary.failed.len() < MAX_FAILURE_SAMPLES {
                    summary.failed.push(reason);
                }
            }
            Err(error) => return Err(error),
        }
    }
    for file in &diff.deleted {
        store.delete_file(file.id()).map_err(|error| {
            EngineError::storage_failure(format!(
                "delete stale file {}: {error}",
                file.relative_path().display()
            ))
        })?;
        summary.files_deleted += 1;
    }
    store.finalize_writes().map_err(|error| {
        EngineError::storage_failure(format!("failed to finalize index storage: {error}"))
    })?;
    Ok(summary)
}

/// Like the engine's failed-file retry limit: failures report a bounded sample.
const MAX_FAILURE_SAMPLES: usize = 50;

/// A discovered source file before identity resolution.
struct Scanned {
    id: Option<FileId>,
    relative_path: SourcePath,
    /// Runtime formats, absent when detection is skipped or fails.
    formats: Option<Vec<FileFormat>>,
    detection_error: Option<EngineError>,
    discovered: Discovered,
}

struct Discovered {
    size_bytes: u64,
    modified_epoch_ms: Option<u64>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CandidateKind {
    Added,
    Modified,
    Pending,
}

struct Candidate {
    kind: CandidateKind,
    scanned: Scanned,
    existing: Option<FileRecord>,
}

struct DiffPlan {
    unchanged: usize,
    deleted: Vec<FileRecord>,
    candidates: Vec<Candidate>,
}

fn compute_diff(scanned: Vec<Scanned>, existing_files: &[FileRecord]) -> DiffPlan {
    let mut existing_by_path = existing_files
        .iter()
        .cloned()
        .map(|file| (file.relative_path().clone(), file))
        .collect::<HashMap<_, _>>();
    let mut plan = DiffPlan {
        unchanged: 0,
        deleted: Vec::new(),
        candidates: Vec::new(),
    };
    for scanned in scanned {
        let existing = existing_by_path.remove(&scanned.relative_path);
        let kind = match &existing {
            Some(file) if matches!(file.index_status(), FileIndexStatus::Deleting) => {
                plan.deleted.push(file.clone());
                continue;
            }
            None => CandidateKind::Added,
            // A skipped file answers for the bytes it read, exactly like a
            // published one: identical bytes mean there is nothing to redo.
            Some(existing)
                if scanned.detection_error.is_none()
                    && file_is_unchanged(existing, &scanned.discovered) =>
            {
                plan.unchanged += 1;
                continue;
            }
            Some(existing) if existing.index_status().needs_indexing() => CandidateKind::Pending,
            Some(_) => CandidateKind::Modified,
        };
        plan.candidates.push(Candidate {
            kind,
            scanned,
            existing,
        });
    }
    plan.deleted.extend(existing_by_path.into_values());
    plan.deleted
        .sort_by(|left, right| left.relative_path().cmp(right.relative_path()));
    plan
}

fn file_is_unchanged(existing: &FileRecord, discovered: &Discovered) -> bool {
    let status = existing.index_status();
    (status.is_indexed() || status.is_skipped())
        && existing.snapshot().modified_epoch_ms.is_some()
        && existing.snapshot().size_bytes == discovered.size_bytes
        && existing.snapshot().modified_epoch_ms == discovered.modified_epoch_ms
        && existing.snapshot().content_hash.is_some()
}

fn resolve_scanned_identities(
    store: &IndexStore,
    scanned: &mut [Scanned],
) -> Result<(), EngineError> {
    let paths = scanned
        .iter()
        .filter(|scan| scan.id.is_none())
        .map(|scan| scan.relative_path.to_path_buf())
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return Ok(());
    }
    let ids = store.resolve_file_ids(&paths)?;
    if ids.len() != paths.len() {
        return Err(EngineError::storage_failure(
            "storage returned an incorrect number of file IDs",
        ));
    }
    for (scan, id) in scanned.iter_mut().filter(|scan| scan.id.is_none()).zip(ids) {
        scan.id = Some(id);
    }
    Ok(())
}

/// Indexes one candidate file.
enum Outcome {
    Indexed { entities: usize },
    Unchanged,
    Skipped,
    Failed((PathBuf, String)),
}

fn index_one(
    store: &IndexStore,
    workspace: &Workspace,
    candidate: Candidate,
) -> Result<Outcome, EngineError> {
    let root = workspace.source_root();
    let relative = candidate.scanned.relative_path.clone();
    let bytes = fs::read(root.join(relative.as_path())).map_err(|error| {
        EngineError::from_io(format!("read source file {}", relative.display()), &error)
    })?;
    let mut file = to_record(&candidate.scanned)?;
    file.set_snapshot(FileSnapshot {
        size_bytes: u64::try_from(bytes.len())
            .map_err(|_| EngineError::invalid_argument("source byte length exceeds u64"))?,
        modified_epoch_ms: file.snapshot().modified_epoch_ms,
        content_hash: Some(sha256_hex(&bytes)),
    })?;
    if candidate.kind == CandidateKind::Modified
        && candidate.existing.as_ref().is_some_and(|existing| {
            existing.snapshot().size_bytes == file.snapshot().size_bytes
                && existing.snapshot().content_hash == file.snapshot().content_hash
        })
    {
        // Modified stamp, identical bytes: keep the published state.
        file.set_index_status(
            candidate
                .existing
                .as_ref()
                .expect("unchanged indexed file")
                .index_status()
                .clone(),
        )?;
        store.update_file_snapshot(&file)?;
        return Ok(Outcome::Unchanged);
    }
    let Some(formats) = candidate.scanned.formats.as_ref() else {
        let error = candidate.scanned.detection_error.unwrap_or_else(|| {
            EngineError::internal("index candidate must have a detected format")
        });
        return mark_failed(store, &file, "prepare", &error);
    };
    let text = match decode_or_outcome(store, &file, formats, bytes)? {
        DecodeOutcome::Text(text) => text,
        DecodeOutcome::Done(outcome) => return Ok(outcome),
    };
    let graph_enabled = store.graph_enabled();
    let extracted = match extract_text(
        TextSource {
            relative_path: relative.as_path(),
            formats,
            text: &text,
        },
        ChunkOptions::default(),
        graph_enabled,
    ) {
        Ok(extracted) => extracted,
        Err(error) => return mark_failed(store, &file, "prepare", &error),
    };
    let bound = match bind_indexed_entities(&file, extracted.fragments) {
        Ok(bound) => bound,
        Err(error) => return mark_failed(store, &file, "prepare", &error),
    };
    let entities = bound.entities.len();
    let entries = match fragment_entries(workspace, &file, &bound.entities, formats) {
        Ok(entries) => entries,
        Err(error) => return mark_failed(store, &file, "prepare", &error),
    };
    // A store without graph storage rejects any non-empty graph write, so the
    // walk-time graph is only assembled when the store would accept it.
    let graph = if graph_enabled {
        extracted
            .graph
            .as_ref()
            .map(|graph| {
                assemble_file_graph(
                    &file.id().get().to_string(),
                    graph_language(formats),
                    graph,
                    &bound,
                )
            })
            .unwrap_or_default()
    } else {
        zg_code::domain::FileGraphResult::default()
    };
    if let Err(error) = store.replace_file_with_graph(&file, &bound.entities, &entries, &graph) {
        // Invalid file content or graph data is local to this file. Native write
        // failures must still abort the pass, including failure to record Failed.
        if error.code() == EngineError::INVALID_ARGUMENT {
            return mark_failed(store, &file, "validate", &error);
        }
        return Err(EngineError::storage_failure(format!(
            "cannot store index data for {}: {error}",
            file.relative_path().display()
        )));
    }
    Ok(Outcome::Indexed { entities })
}

fn to_record(scanned: &Scanned) -> Result<FileRecord, EngineError> {
    FileRecord::new(
        scanned
            .id
            .ok_or_else(|| EngineError::internal("file must be registered before indexing"))?,
        scanned.relative_path.clone(),
        FileSnapshot {
            size_bytes: scanned.discovered.size_bytes,
            modified_epoch_ms: scanned.discovered.modified_epoch_ms,
            content_hash: None,
        },
        FileIndexStatus::NotIndexed,
    )
}

/// Decoding outcome: usable text, or a terminal per-file outcome.
enum DecodeOutcome {
    Text(String),
    Done(Outcome),
}

/// Decodes file bytes with the engine's semantics: no indexable text is a
/// skip, a broken BOM is a prepare failure.
fn decode_or_outcome(
    store: &IndexStore,
    file: &FileRecord,
    formats: &[FileFormat],
    bytes: Vec<u8>,
) -> Result<DecodeOutcome, EngineError> {
    match decode_index_text(formats, bytes) {
        Ok(text) => Ok(DecodeOutcome::Text(text)),
        Err(DecodeFailure::Binary) => {
            store.mark_file_skipped(file).map_err(|error| {
                EngineError::storage_failure(format!(
                    "record skip for {}: {error}",
                    file.relative_path().display()
                ))
            })?;
            Ok(DecodeOutcome::Done(Outcome::Skipped))
        }
        Err(DecodeFailure::MalformedBom) => {
            let error = EngineError::invalid_argument(format!(
                "cannot extract text from {}: malformed BOM-marked text",
                file.relative_path().display()
            ));
            mark_failed(store, file, "prepare", &error).map(DecodeOutcome::Done)
        }
    }
}

/// Records a file failure, mirroring the engine's stage-prefixed reasons.
fn mark_failed(
    store: &IndexStore,
    file: &FileRecord,
    stage: &str,
    error: &EngineError,
) -> Result<Outcome, EngineError> {
    let reason = collapse_whitespace(&format!("{stage}: {error}"));
    store
        .mark_file_failed(file, &reason)
        .map_err(|mark_error| {
            EngineError::storage_failure(format!(
                "record failure for {}: {mark_error}; original={reason}",
                file.relative_path().display()
            ))
        })?;
    Ok(Outcome::Failed((
        file.relative_path().to_path_buf(),
        reason,
    )))
}

/// Builds the FTS bodies and placeholder vectors for one file's fragments.
///
/// Mirrors the engine's `prepare_fragments`: aligned bodies keep whole words
/// across fragment edges, byte ranges slice the entity content, and every
/// fragment carries the text model's reference and a zero vector of the
/// schema dimension.
fn fragment_entries(
    workspace: &Workspace,
    file: &FileRecord,
    entities: &[zg_code::domain::Entity],
    _formats: &[FileFormat],
) -> Result<Vec<IndexedFragment>, EngineError> {
    let descriptor = workspace.index().descriptor().expect("enabled workspace");
    let embedding = descriptor.text_embedding_model();
    let model = embedding.model().reference();
    let dimension = embedding.dimension();
    let relative_path = file.relative_path().as_path();
    let aligned = aligned_bodies(entities, descriptor.fts_tokenizer())?;
    let mut entries = Vec::new();
    for entity in entities {
        let code_path = (entity.content().kind() == ContentKind::Code).then_some(relative_path);
        for fragment in entity.fragments() {
            let content = match (fragment.range.clone(), entity.content()) {
                (Range::Full, content) => Cow::Borrowed(content),
                (Range::Byte(range), Content::Text(text) | Content::Code(text)) => {
                    let start = usize::try_from(range.start_offset()).map_err(|_| {
                        EngineError::invalid_argument(
                            "fragment start offset exceeds platform limits",
                        )
                    })?;
                    let end = usize::try_from(range.end_offset()).map_err(|_| {
                        EngineError::invalid_argument("fragment end offset exceeds platform limits")
                    })?;
                    let selected = slice_text(text, start, end)?.to_owned();
                    Cow::Owned(match entity.content() {
                        Content::Code(_) => Content::Code(selected),
                        _ => Content::Text(selected),
                    })
                }
                _ => {
                    return Err(EngineError::invalid_argument(
                        "fragments use Full or entity-relative byte ranges for text and code; images require Full",
                    ));
                }
            };
            entries.push(IndexedFragment {
                model: model.clone(),
                entity_id: entity.id().clone(),
                fragment_id: fragment.id.clone(),
                fts_text: lexical_text(
                    aligned.get(&fragment.id).unwrap_or(&content),
                    entity.metadata(),
                    code_path,
                ),
                vector: vec![0.0; dimension],
            });
        }
    }
    Ok(entries)
}

/// Walks the workspace and classifies files, mirroring the engine's selection.
fn walk_sources(
    root: &Path,
    scan: &ScanRules,
    stored: &[FileRecord],
) -> Result<Vec<Scanned>, EngineError> {
    let existing = stored
        .iter()
        .map(|file| (file.relative_path(), file))
        .collect::<HashMap<_, _>>();
    let walk = Arc::new(SourceWalk::new(root, scan)?);
    let filter = Arc::clone(&walk);
    let mut builder = WalkBuilder::new(root);
    builder
        .standard_filters(false)
        .follow_links(scan.follow_symlinks())
        .max_depth(scan.max_depth());
    builder.filter_entry(move |entry| filter.admit(entry));
    let mut scanned = Vec::new();
    for entry in builder.build() {
        // A traversal error (permissions, racing removal) skips the entry.
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let metadata = entry.metadata().map_err(|error| {
            let message = format!("read file metadata: {error}");
            match error.into_io_error() {
                Some(error) => EngineError::from_io("read file metadata", &error),
                None => EngineError::internal(message),
            }
        })?;
        let discovered = Discovered {
            size_bytes: metadata.len(),
            modified_epoch_ms: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis().try_into().unwrap_or(u64::MAX)),
        };
        // The native scanner reports empty files as skipped up front.
        if discovered.size_bytes == 0 {
            continue;
        }
        let relative_path = SourcePath::new(relative.to_path_buf())?;
        let id = existing.get(&relative_path).map(|file| file.id());
        // A saved successful index proves support, but larger files still need
        // classification when their limit depends on the format.
        let known_limit = scan
            .max_file_size_bytes()
            .unwrap_or(MIN_DEFAULT_FILE_SIZE_BYTES);
        if discovered.size_bytes <= known_limit
            && existing
                .get(&relative_path)
                .is_some_and(|file| file_is_unchanged(file, &discovered))
        {
            scanned.push(Scanned {
                id,
                relative_path,
                formats: None,
                detection_error: None,
                discovered,
            });
            continue;
        }
        let (formats, detection_error) = match FileFormat::from_path(path) {
            Ok(formats) => (Some(formats), None),
            Err(error) => (None, Some(error)),
        };
        if let Some(formats) = &formats {
            // Lite indexes text: PDF needs the full engine's extractor and
            // images need its model runtime.
            let supported = !formats.contains(&FileFormat::Pdf)
                && !FileCategory::Image.matches_any(formats)
                && (FileCategory::Code.matches_any(formats)
                    || FileCategory::Data.matches_any(formats)
                    || formats
                        .iter()
                        .copied()
                        .any(zg_code::domain::is_text_document));
            let maximum = scan
                .max_file_size_bytes()
                .unwrap_or_else(|| default_file_size_limit(formats));
            if !supported || discovered.size_bytes > maximum {
                // Unsupported formats stay out of the scan set, so records
                // they published before are removed by the stale-file sweep.
                continue;
            }
        }
        scanned.push(Scanned {
            id,
            relative_path,
            formats,
            detection_error,
            discovered,
        });
    }
    if let Some(error) = walk.take_failure() {
        return Err(error);
    }
    Ok(scanned)
}

/// Default per-category size limits, as in the engine's classifier.
fn default_file_size_limit(formats: &[FileFormat]) -> u64 {
    if FileCategory::Image.matches_any(formats) {
        256 * 1024 * 1024
    } else if FileCategory::Data.matches_any(formats) {
        16 * 1024 * 1024
    } else if FileCategory::Code.matches_any(formats) {
        MIN_DEFAULT_FILE_SIZE_BYTES
    } else {
        256 * 1024 * 1024
    }
}

/// The workspace file-selection policy, evaluated for every walked entry.
///
/// Mirrors the engine's `ScanPolicy`: storage component pruning, saved scan
/// rules, explicit and discovered ignore files, built-in defaults, and the
/// hidden-name check last, after any whitelist. Walk errors land in a
/// failure slot instead of aborting mid-iteration.
struct SourceWalk {
    root: PathBuf,
    options: ScanRules,
    ignore_files: Vec<PathBuf>,
    matcher: zg_store::query::glob::GlobMatcher,
    defaults: Gitignore,
    rules: Mutex<HashMap<PathBuf, Arc<Gitignore>>>,
    repositories: Mutex<HashMap<PathBuf, bool>>,
    failure: Mutex<Option<EngineError>>,
}

impl SourceWalk {
    fn new(root: &Path, options: &ScanRules) -> EngineResult<Self> {
        let matcher = zg_store::query::glob::GlobMatcher::new(root, options.globs())?;
        let ignore_files = options.resolve_ignore_files(root);
        // Index scans apply the shared built-in exclusions; image indexing is
        // off, so image patterns are excluded too.
        let defaults = if options.use_default_ignores() {
            scan::default_ignores(root, false)?
        } else {
            Gitignore::empty()
        };
        Ok(Self {
            root: root.to_path_buf(),
            options: options.clone(),
            ignore_files,
            matcher,
            defaults,
            rules: Mutex::new(HashMap::new()),
            repositories: Mutex::new(HashMap::new()),
            failure: Mutex::new(None),
        })
    }

    fn admit(&self, entry: &DirEntry) -> bool {
        let directory = entry.file_type().is_some_and(|kind| kind.is_dir());
        match self.selected(entry.path(), directory) {
            Ok(selected) => selected,
            Err(error) => {
                *self
                    .failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
                false
            }
        }
    }

    fn take_failure(&self) -> Option<EngineError> {
        self.failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Walk order already validates every ancestor, so each entry is judged
    /// on its own rule match plus directory policy.
    fn selected(&self, path: &Path, directory: bool) -> EngineResult<bool> {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return Ok(false);
        };
        if relative.as_os_str().is_empty() {
            return Ok(true);
        }
        if relative
            .components()
            .any(|part| matches!(part.as_os_str().to_str(), Some(".git" | ".zvec-grep")))
        {
            return Ok(false);
        }
        if !self.matches_rules(path, directory)? {
            return Ok(false);
        }
        Ok(!directory || self.options.nested_git() || !self.is_nested_repository(path)?)
    }

    fn matches_rules(&self, absolute: &Path, directory: bool) -> EngineResult<bool> {
        let relative = absolute.strip_prefix(&self.root).unwrap_or(absolute);
        if !directory
            && (!self.options.included_formats().is_empty()
                || !self.options.excluded_formats().is_empty())
        {
            let formats = FileFormat::from_file_name(relative.file_name().unwrap_or_default());
            if formats
                .iter()
                .any(|format| self.options.excluded_formats().contains(format))
                || (!self.options.included_formats().is_empty()
                    && !formats
                        .iter()
                        .any(|format| self.options.included_formats().contains(format)))
            {
                return Ok(false);
            }
        }
        match self.matcher.path_match(relative, directory) {
            Match::Ignore(()) => return Ok(false),
            Match::Whitelist(()) => return Ok(true),
            Match::None => {}
        }
        for file in self.ignore_files.iter().rev() {
            match self.rule_match(file, true, absolute, directory)? {
                Match::Ignore(()) => return Ok(false),
                Match::Whitelist(()) => return Ok(true),
                Match::None => {}
            }
        }
        if self.options.use_default_ignores() {
            for parent in absolute
                .parent()
                .into_iter()
                .flat_map(Path::ancestors)
                .take_while(|parent| parent.starts_with(&self.root))
            {
                for name in scan::IGNORE_NAMES.into_iter().rev() {
                    match self.rule_match(&parent.join(name), false, absolute, directory)? {
                        Match::Ignore(()) => return Ok(false),
                        Match::Whitelist(()) => return Ok(true),
                        Match::None => {}
                    }
                }
            }
            if self.defaults.matched(absolute, directory).is_ignore() {
                return Ok(false);
            }
        }
        Ok(self.options.include_hidden()
            || !absolute
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b".")))
    }

    fn rule_match(
        &self,
        file: &Path,
        explicit: bool,
        absolute: &Path,
        directory: bool,
    ) -> EngineResult<Match<()>> {
        Ok(self
            .rules(file, explicit)?
            .matched(absolute, directory)
            .map(|_| ()))
    }

    /// Loads and caches one ignore file, with the engine's size and rule limits.
    fn rules(&self, path: &Path, explicit: bool) -> EngineResult<Arc<Gitignore>> {
        let cache = self
            .rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(value) = cache.get(path) {
            return Ok(Arc::clone(value));
        }
        drop(cache);
        let base = if explicit {
            self.root.as_path()
        } else {
            path.parent().unwrap_or(&self.root)
        };
        let mut builder = GitignoreBuilder::new(base);
        match fs::File::open(path) {
            Ok(mut file) => {
                let mut contents = String::new();
                (&mut file)
                    .take(MAX_IGNORE_BYTES + 1)
                    .read_to_string(&mut contents)
                    .map_err(|error| {
                        EngineError::from_io(format!("read ignore file {}", path.display()), &error)
                    })?;
                if contents.len() as u64 > MAX_IGNORE_BYTES
                    || contents.lines().count() > MAX_IGNORE_RULES
                {
                    return Err(EngineError::invalid_argument(format!(
                        "ignore file {} exceeds the rule or size limit",
                        path.display()
                    )));
                }
                for line in contents.lines() {
                    builder
                        .add_line(Some(path.to_path_buf()), line)
                        .map_err(|error| {
                            EngineError::invalid_argument(format!(
                                "invalid ignore rule in {}: {error}",
                                path.display()
                            ))
                        })?;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if explicit {
                    validate_ignore_parent(path)?;
                }
            }
            Err(error) if !explicit && error.kind() == io::ErrorKind::NotADirectory => {}
            Err(error) => {
                return Err(EngineError::from_io(
                    format!("open ignore file {}", path.display()),
                    &error,
                ));
            }
        }
        let value = Arc::new(builder.build().map_err(|error| {
            EngineError::invalid_argument(format!(
                "invalid ignore file {}: {error}",
                path.display()
            ))
        })?);
        self.rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path.to_path_buf(), Arc::clone(&value));
        Ok(value)
    }

    fn is_nested_repository(&self, directory: &Path) -> EngineResult<bool> {
        let cache = self
            .repositories
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(nested) = cache.get(directory) {
            return Ok(*nested);
        }
        drop(cache);
        let marker = directory.join(".git");
        let nested = match fs::symlink_metadata(&marker) {
            Ok(_) => true,
            // Link selection may test the directory policy before knowing the
            // target type.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                false
            }
            Err(error) => {
                return Err(EngineError::from_io(
                    format!("inspect repository marker {}", marker.display()),
                    &error,
                ));
            }
        };
        self.repositories
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(directory.to_path_buf(), nested);
        Ok(nested)
    }
}

/// An explicit ignore file must have a readable ancestor directory.
fn validate_ignore_parent(path: &Path) -> EngineResult<()> {
    for parent in path.ancestors().skip(1) {
        let error = match fs::metadata(parent) {
            Ok(metadata) if metadata.is_dir() => return Ok(()),
            Ok(_) => io::Error::from(io::ErrorKind::NotADirectory),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => error,
        };
        return Err(EngineError::from_io(
            format!(
                "open ignore file {}: parent {}",
                path.display(),
                parent.display()
            ),
            &error,
        ));
    }
    Ok(())
}

fn epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().try_into().unwrap_or(u64::MAX)
        })
}
