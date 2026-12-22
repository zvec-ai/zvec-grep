//! Match canonical symbols, read selected edges, and assemble bounded result groups.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::ControlFlow,
    path::{Path, PathBuf},
};

use super::{rust_modules::RustModules, storage::RelationshipStorage};

use tokio_util::sync::CancellationToken;

use crate::{
    EngineError, EngineResult,
    api::relationships::{
        DEFAULT_DEFINITION_LIMIT, DefinitionMatch, DefinitionOptions, DefinitionResult,
        MAX_SYMBOL_MATCHES, RelationshipEdge, RelationshipOptions, RelationshipResult,
        SymbolDefinition, SymbolRelationships,
    },
    domain::{
        CodeMetadata, Entity, EntityId, EntityMetadata, FileEdge, FileRecord, GraphEdgeKind,
        Language, Range, SymbolType,
    },
    pipelines::indexed_search::path_filter::resolve_glob_filter,
    storage::{
        ReadView,
        graph::Direction,
        types::{StorageSearchFilter, StoredEntity},
    },
};

const MAX_SYMBOL_SUGGESTIONS: usize = 5;
const ENDPOINT_BATCH_SIZE: usize = 256;

pub(super) fn split_symbol(symbol: &str) -> (String, Option<String>) {
    let (absolute, path) = symbol
        .strip_prefix("::")
        .map_or((false, symbol), |rest| (true, rest));
    let (scope, name) = match path.rsplit_once("::") {
        Some((scope, name)) => (Some(scope), name),
        // `::main` names a top-level definition; plain `main` matches any scope.
        None if absolute => (Some(""), path),
        None => (None, path),
    };
    (name.to_owned(), scope.map(|scope| scope.replace('.', "::")))
}

pub(super) fn query_symbols(
    storage: &impl RelationshipStorage,
    options: &RelationshipOptions,
    direction: Direction,
) -> EngineResult<RelationshipResult> {
    check_cancelled(options.signal.as_ref())?;
    let filter = symbol_filter(storage, &options.globs)?;
    let mut result = collect_relationships(storage, Some(&filter), options, direction)?;
    result
        .matches
        .sort_by(|a, b| compare_symbols(&a.symbol, &b.symbol));
    Ok(result)
}

pub(super) fn compare_symbols(a: &SymbolDefinition, b: &SymbolDefinition) -> std::cmp::Ordering {
    a.file_path
        .cmp(&b.file_path)
        .then_with(|| a.start_line.cmp(&b.start_line))
        .then_with(|| a.name.cmp(&b.name))
}

fn symbol_filter(
    storage: &impl RelationshipStorage,
    globs: &[crate::domain::GlobRule],
) -> EngineResult<StorageSearchFilter> {
    resolve_glob_filter(
        std::path::Path::new(""),
        globs,
        || storage.has_non_unicode_file_names(),
        false,
        || storage.list_file_paths(),
    )
}

pub(super) fn definitions(
    storage: &impl RelationshipStorage,
    options: &DefinitionOptions,
) -> EngineResult<DefinitionResult> {
    check_cancelled(options.signal.as_ref())?;
    let filter = symbol_filter(storage, &options.globs)?;
    let limit = options.limit.unwrap_or(DEFAULT_DEFINITION_LIMIT);
    storage.read_snapshot(|view| {
        check_cancelled(options.signal.as_ref())?;
        let (_, _, groups) = select_exact(&options.symbol, |name, scope| {
            definition_groups(view, name, scope, &filter, options, limit)
        })?;
        load_definitions(view, groups, limit, options.signal.as_ref())
    })
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum DefinitionRank {
    Definition,
    Implementation,
    Declaration,
}

pub(super) fn definition_rank(code: &CodeMetadata) -> DefinitionRank {
    if code.is_declaration {
        return DefinitionRank::Declaration;
    }
    // Graph-free indexes classify both structs and impl blocks as Class and
    // leave declares_type unset. The indexed signature retains the impl keyword.
    if code.language == Some(Language::Rust)
        && code.symbol_type == Some(SymbolType::Class)
        && !code.declares_type
        && code.signature.as_deref().is_some_and(|signature| {
            signature
                .split(|c: char| c.is_whitespace() || c == '<')
                .any(|word| word == "impl")
        })
    {
        return DefinitionRank::Implementation;
    }
    DefinitionRank::Definition
}

fn definition_groups(
    view: &ReadView<'_>,
    name: &str,
    scope: Option<&str>,
    filter: &StorageSearchFilter,
    options: &DefinitionOptions,
    limit: usize,
) -> EngineResult<Vec<(FileRecord, Vec<EntityId>)>> {
    let mut groups = BTreeMap::new();
    let mut relative = BTreeMap::new();
    visit_symbols(
        view,
        name,
        scope,
        Some(filter),
        Some(options),
        |id, file, code| {
            let groups = if matches_relative_cpp(code, &options.symbol) {
                &mut relative
            } else {
                &mut groups
            };
            let key = (definition_rank(code), file.relative_path().clone());
            let (_, ids) = groups
                .entry(key)
                .or_insert_with(|| (file.clone(), Vec::new()));
            ids.push(id.clone());
            // Each group has at least one candidate. One extra group is
            // enough to tell whether the result was truncated.
            if groups.len() > limit + 1 {
                groups.pop_last();
            }
            ControlFlow::Continue(())
        },
    )?;
    if groups.is_empty() {
        groups = relative;
    }
    Ok(groups.into_values().collect())
}

fn load_definitions(
    view: &ReadView<'_>,
    groups: Vec<(FileRecord, Vec<EntityId>)>,
    limit: usize,
    signal: Option<&CancellationToken>,
) -> EngineResult<DefinitionResult> {
    let truncated = groups.iter().map(|(_, ids)| ids.len()).sum::<usize>() > limit;
    // Lines live in the entity payload. Only load files that can still
    // contribute a result, including ties in the file at the cutoff.
    let mut matches = Vec::new();
    for (file, ids) in groups {
        let start = matches.len();
        for batch in ids.chunks(128) {
            check_cancelled(signal)?;
            let selected = batch.iter().map(|id| (id.clone(), file.clone())).collect();
            for stored in load_symbols(view, selected)? {
                if let Some(EntityMetadata::Code(code)) = stored.entity.metadata()
                    && let Some(symbol) = describe(&stored)
                {
                    matches.push(DefinitionMatch {
                        symbol,
                        declaration: code.is_declaration,
                        signature: code.signature.clone(),
                    });
                }
            }
            matches[start..].sort_by(|a, b| compare_symbols(&a.symbol, &b.symbol));
            matches.truncate(limit);
        }
        if matches.len() == limit {
            break;
        }
    }
    Ok(DefinitionResult {
        matches,
        truncated,
        scan_incomplete: false,
    })
}

pub(super) fn dotted_symbol(symbol: &str, name: &str) -> Option<(String, Option<String>)> {
    name.rsplit_once('.')
        .filter(|(scope, name)| !scope.is_empty() && !name.is_empty())
        .map(|_| split_symbol(&symbol.replace('.', "::")))
}

fn select_exact<T>(
    symbol: &str,
    mut select: impl FnMut(&str, Option<&str>) -> EngineResult<Vec<T>>,
) -> EngineResult<(String, Option<String>, Vec<T>)> {
    // Preserve literal dots (e.g. api::user.get) before trying dotted qualification.
    let symbol = symbol.trim();
    let (mut name, mut scope) = split_symbol(symbol);
    let mut matches = select(&name, scope.as_deref())?;
    if matches.is_empty()
        && let Some(dotted) = dotted_symbol(symbol, &name)
    {
        (name, scope) = dotted;
        matches = select(&name, scope.as_deref())?;
    }
    Ok((name, scope, matches))
}

fn collect_relationships(
    storage: &impl RelationshipStorage,
    filter: Option<&StorageSearchFilter>,
    options: &RelationshipOptions,
    direction: Direction,
) -> EngineResult<RelationshipResult> {
    check_cancelled(options.signal.as_ref())?;
    // Selection reads metadata, file records and bodies together: file_id alone
    // cannot detect a same-ID rewrite between these steps.
    let (name, scope, definitions) = storage.read_snapshot(|view| {
        check_cancelled(options.signal.as_ref())?;
        view.ensure_graph()?;
        select_exact(&options.symbol, |name, scope| {
            find_symbols(view, name, scope, filter)
        })
    })?;
    let definitions = prefer_definitions(definitions);
    let mut matches = Vec::new();
    for stored in &definitions {
        check_cancelled(options.signal.as_ref())?;
        // Keep the root recheck, edges, every visibility batch and endpoint
        // descriptions together. Writers may run between definitions, never
        // between reading an edge and checking its endpoints.
        if let Some(group) = storage.read_snapshot(|view| {
            check_cancelled(options.signal.as_ref())?;
            collect_match(
                view,
                stored,
                options.limit.unwrap_or(20),
                direction,
                options.kinds.as_deref(),
                options.signal.as_ref(),
            )
        })? {
            matches.push(group);
        }
    }
    // Stored definitions may lack text coordinates and be impossible to describe.
    // Only usable matches should suppress suggestions, including exact-name suggestions.
    let mut suggestions = Vec::new();
    if matches.is_empty() {
        if scope.is_some() {
            suggestions = storage
                .read_snapshot(|view| suggest_exact_symbols(view, &name, filter))
                .unwrap_or_default()
                .iter()
                .filter_map(describe)
                .collect();
        }
        if suggestions.is_empty() {
            // Suggestions are optional: FTS syntax/storage errors must not turn
            // a successful exact lookup with no usable matches into a failed query.
            suggestions = storage
                .read_snapshot(|view| suggest_symbols(view, &name, filter))
                .unwrap_or_default()
                .iter()
                .filter_map(describe)
                .collect();
        }
    }
    Ok(RelationshipResult {
        matches,
        suggestions,
    })
}

pub(super) fn check_cancelled(signal: Option<&CancellationToken>) -> EngineResult<()> {
    if signal.is_some_and(CancellationToken::is_cancelled) {
        return Err(EngineError::cancelled("relationship query was cancelled"));
    }
    Ok(())
}

/// Drops the pure declarations among equally named definitions.
///
/// A C++ member is a prototype in the header and a bounded body in the
/// implementation file, so the workspace holds two entities under one name.
/// A declaration states no calls of its own — its node would answer every edge
/// list with an empty one — and the repository already treats it as the
/// weaker location for name-based binding, so a query reports the definition
/// and leaves the prototype out. A workspace that holds only the declaration
/// still answers, since that is the one known location.
///
/// The name is the symbol, not the statement: an in-class prototype and the
/// out-of-class body written in one file are one implementation, and reporting
/// them apart would answer one implementation twice.
fn prefer_definitions(definitions: Vec<StoredEntity>) -> Vec<StoredEntity> {
    let is_declaration = |stored: &StoredEntity| {
        matches!(
            stored.entity.metadata(),
            Some(EntityMetadata::Code(metadata)) if metadata.is_declaration
        )
    };
    let has_body = definitions.iter().any(|stored| !is_declaration(stored));
    definitions
        .into_iter()
        .filter(|stored| !has_body || !is_declaration(stored))
        .collect()
}

fn collect_match(
    storage: &ReadView<'_>,
    stored: &StoredEntity,
    limit: usize,
    direction: Direction,
    kinds: Option<&[GraphEdgeKind]>,
    signal: Option<&CancellationToken>,
) -> EngineResult<Option<SymbolRelationships>> {
    let id = stored.entity.id();
    let current = get_entities(storage, std::slice::from_ref(id))?
        .remove(id)
        .filter(|current| current.file.index_status().is_indexed());
    // Entity IDs do not encode metadata or the containing file's revision.
    // Skip roots changed since selection rather than mix their old description
    // with newer edges. A later query can select the updated definition.
    if current.as_ref() != Some(stored) {
        return Ok(None);
    }
    let Some(symbol) = describe(stored) else {
        return Ok(None);
    };
    // Cache only within this definition's snapshot, including self-loops.
    let mut symbols = HashMap::from([(id.clone(), Some(symbol.clone()))]);
    let mut edges = neighborhood(
        storage,
        id.as_str(),
        direction,
        kinds,
        limit.saturating_add(1),
        signal,
    )?;
    let truncated = edges.len() > limit;
    edges.truncate(limit);
    let targets: Vec<_> = edges
        .iter()
        .map(|(edge, _)| {
            EntityId::from_string(if edge.source == id.as_str() {
                edge.target.clone()
            } else {
                edge.source.clone()
            })
        })
        .collect();
    let missing: Vec<_> = targets
        .iter()
        .filter(|target| !symbols.contains_key(*target))
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    check_cancelled(signal)?;
    let endpoints = get_entities(storage, &missing)?;
    check_cancelled(signal)?;
    for id in missing {
        symbols.insert(id.clone(), endpoints.get(&id).and_then(describe));
    }
    Ok(Some(SymbolRelationships {
        symbol,
        truncated,
        edges: edges
            .into_iter()
            .zip(targets)
            .map(|((edge, file_path), target)| RelationshipEdge {
                kind: edge.kind,
                direction: if edge.source == edge.target {
                    Direction::Both
                } else if edge.source == id.as_str() {
                    Direction::Out
                } else {
                    Direction::In
                },
                file_path,
                symbol: symbols.get(&target).cloned().flatten(),
                line: edge.line,
                column: edge.column,
            })
            .collect(),
    }))
}

fn describe(stored: &StoredEntity) -> Option<SymbolDefinition> {
    let Some(EntityMetadata::Code(metadata)) = stored.entity.metadata() else {
        return None;
    };
    describe_symbol(
        metadata,
        stored.file.relative_path().as_path(),
        &stored.entity.source_range(),
    )
}

pub(super) fn describe_symbol(
    metadata: &CodeMetadata,
    path: &Path,
    range: &Range,
) -> Option<SymbolDefinition> {
    let name = metadata
        .symbol_name
        .as_deref()
        .filter(|name| !name.is_empty())?;
    let Range::Text(range) = range else {
        return None;
    };
    Some(SymbolDefinition {
        name: match metadata.scope.as_deref().filter(|scope| !scope.is_empty()) {
            Some(scope) => format!("{scope}::{name}"),
            None => name.to_owned(),
        },
        file_path: path.to_path_buf(),
        start_line: range.start_line(),
        end_line: range.end_line(),
    })
}

/// Bounded best-effort suggestions, never relationship query roots.
/// Do not require the requested scope: a misspelled scope is a useful retry case.
fn suggest_symbols(
    storage: &ReadView<'_>,
    name: &str,
    filter: Option<&StorageSearchFilter>,
) -> EngineResult<Vec<StoredEntity>> {
    let query = name.to_lowercase();
    let hits = storage.search_fts(&query, 100, filter)?;
    let mut seen = HashSet::new();
    let ids: Vec<_> = hits
        .into_iter()
        .map(|hit| hit.entity_id)
        .filter(|id| seen.insert(id.clone()))
        .collect();
    let mut metadata = storage.fetch_code_metadata(&ids)?;
    let mut candidates: Vec<_> = ids
        .into_iter()
        .filter_map(|id| {
            let (file_id, metadata) = metadata.remove(&id)?;
            let rank = suggestion_rank(&query, metadata.symbol_name.as_deref()?)?;
            Some((id, file_id, rank))
        })
        .collect();
    // Stable sort preserves FTS relevance within each name-match category.
    // Rank before limiting, and hydrate only the selected visible definitions.
    candidates.sort_by_key(|(_, _, rank)| *rank);
    let file_ids: Vec<_> = candidates
        .iter()
        .map(|(_, file_id, _)| *file_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let files = storage.fetch_files(&file_ids)?;
    let selected: Vec<_> = candidates
        .into_iter()
        .filter_map(|(id, file_id, _)| {
            let file = files.get(&file_id)?;
            file.index_status().is_indexed().then(|| (id, file.clone()))
        })
        .take(MAX_SYMBOL_SUGGESTIONS)
        .collect();
    load_symbols(storage, selected)
}

/// Resolve bounded roots and reuse their checked file records while hydrating.
pub(super) fn find_symbols(
    storage: &ReadView<'_>,
    name: &str,
    scope: Option<&str>,
    filter: Option<&StorageSearchFilter>,
) -> EngineResult<Vec<StoredEntity>> {
    let selected = select_symbols(storage, name, scope, filter, MAX_SYMBOL_MATCHES + 1)?;
    if selected.len() > MAX_SYMBOL_MATCHES {
        return Err(EngineError::invalid_argument(format!(
            "symbol query matches more than {MAX_SYMBOL_MATCHES} indexed definitions; use a narrower scope::name or glob filter",
        )));
    }
    load_symbols(storage, selected)
}

/// Exact bare-name candidates for a wrong scope, bounded without an overflow error.
fn suggest_exact_symbols(
    storage: &ReadView<'_>,
    name: &str,
    filter: Option<&StorageSearchFilter>,
) -> EngineResult<Vec<StoredEntity>> {
    let selected = select_symbols(storage, name, None, filter, MAX_SYMBOL_SUGGESTIONS)?;
    load_symbols(storage, selected)
}

fn select_symbols(
    storage: &ReadView<'_>,
    name: &str,
    scope: Option<&str>,
    filter: Option<&StorageSearchFilter>,
    limit: usize,
) -> EngineResult<Vec<(EntityId, FileRecord)>> {
    let mut selected = Vec::new();
    visit_symbols(storage, name, scope, filter, None, |id, file, _| {
        selected.push((id.clone(), file.clone()));
        if selected.len() == limit {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })?;
    Ok(selected)
}

fn visit_symbols(
    storage: &ReadView<'_>,
    name: &str,
    scope: Option<&str>,
    filter: Option<&StorageSearchFilter>,
    definition: Option<&DefinitionOptions>,
    mut visit: impl FnMut(&EntityId, &FileRecord, &CodeMetadata) -> ControlFlow<()>,
) -> EngineResult<()> {
    if name.is_empty() {
        return Err(EngineError::invalid_argument(
            "symbol name must not be empty",
        ));
    }
    let ids = storage.find_symbol_entity_ids(name, filter)?;
    let mut modules = RustModules::default();
    'batches: for batch in ids.chunks(128) {
        check_cancelled(definition.and_then(|request| request.signal.as_ref()))?;
        let mut owners: HashMap<_, _> = storage
            .fetch_code_metadata(batch)?
            .into_iter()
            .filter_map(|(id, (file_id, metadata))| {
                if metadata.symbol_name.as_deref() != Some(name) {
                    return None;
                }
                let module = scope.filter(|scope| {
                    !matches_scope(&metadata, scope, definition.is_some())
                        && !definition.is_some_and(|q| matches_relative_cpp(&metadata, &q.symbol))
                });
                (module.is_none() || metadata.language == Some(Language::Rust))
                    .then_some((id, (file_id, metadata, module)))
            })
            .collect();
        let file_ids: Vec<_> = owners
            .values()
            .map(|(file_id, _, _)| *file_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let files = storage.fetch_files(&file_ids)?;
        for id in batch {
            if let Some((file_id, metadata, module)) = owners.remove(id)
                && let Some(file) = files
                    .get(&file_id)
                    .filter(|file| file.index_status().is_indexed())
            {
                if let Some(scope) = module
                    && !modules.matches_scope(storage, file, &metadata, scope)?
                {
                    continue;
                }
                if visit(id, file, &metadata).is_break() {
                    break 'batches;
                }
            }
        }
    }
    Ok(())
}

// Only fall back from Type::method to a namespace-qualified C++ function.
// Absolute queries and explicit namespace paths must match in full.
pub(super) fn matches_relative_cpp(code: &CodeMetadata, symbol: &str) -> bool {
    let symbol = symbol.trim();
    let Some((owner, name)) = symbol.split_once("::").or_else(|| symbol.split_once('.')) else {
        return false;
    };
    code.language == Some(Language::Cpp)
        && code.symbol_type == Some(SymbolType::Function)
        && !owner.is_empty()
        && code.symbol_name.as_deref() == Some(name)
        && code
            .scope
            .as_deref()
            .and_then(|s| s.rsplit_once("::"))
            .is_some_and(|(_, last)| last == owner)
}

pub(super) fn matches_scope(code: &CodeMetadata, scope: &str, include_package: bool) -> bool {
    let lexical = code.scope.as_deref().unwrap_or("").replace('.', "::");
    if lexical == scope {
        return true;
    }
    if !include_package {
        return false;
    }
    let Some(package) = code.package.as_deref().filter(|p| !p.is_empty()) else {
        return false;
    };
    let package = package.replace('.', "::");
    if lexical.is_empty() {
        scope == package
    } else {
        scope == format!("{package}::{lexical}")
    }
}

fn load_symbols(
    storage: &ReadView<'_>,
    selected: Vec<(EntityId, FileRecord)>,
) -> EngineResult<Vec<StoredEntity>> {
    let ids: Vec<_> = selected.iter().map(|(id, _)| id.clone()).collect();
    let mut entities = storage.fetch_entities(&ids)?;
    // Selection already read and checked these records under the same store lock.
    Ok(selected
        .into_iter()
        .filter_map(|(id, file)| {
            let entity = entities.remove(&id)?;
            (entity.file_id() == file.id()).then_some(StoredEntity { entity, file })
        })
        .collect())
}

/// Filter resolved edges by endpoint visibility before applying the limit.
fn neighborhood(
    storage: &ReadView<'_>,
    id: &str,
    direction: Direction,
    kinds: Option<&[GraphEdgeKind]>,
    limit: usize,
    signal: Option<&CancellationToken>,
) -> EngineResult<Vec<(FileEdge, PathBuf)>> {
    check_cancelled(signal)?;
    storage.neighborhood(id, direction, kinds, |rows| {
        let mut edges = Vec::new();
        let mut hydration_size = limit.clamp(1, ENDPOINT_BATCH_SIZE);
        let mut checked = HashSet::new();
        let mut visible = HashMap::new();
        while edges.len() < limit {
            check_cancelled(signal)?;
            let mut batch = Vec::with_capacity(hydration_size);
            for _ in 0..hydration_size {
                check_cancelled(signal)?;
                let Some(edge) = rows.next() else { break };
                batch.push(edge?);
                check_cancelled(signal)?;
            }
            if batch.is_empty() {
                break;
            }
            // SQLite can be ahead of zvec after a failed write. Filter both
            // endpoints before counting a row toward the requested limit.
            let ids: Vec<_> = batch
                .iter()
                .flat_map(|edge| [&edge.source, &edge.target])
                .map(|id| EntityId::from_string(id.clone()))
                .filter(|id| checked.insert(id.clone()))
                .collect();
            visible.extend(endpoint_paths(storage, &ids)?);
            check_cancelled(signal)?;
            let before = edges.len();
            let remaining = limit - before;
            edges.extend(
                batch
                    .into_iter()
                    .filter_map(|edge| {
                        let path = visible.get(&EntityId::from_string(edge.source.clone()))?;
                        visible.get(&EntityId::from_string(edge.target.clone()))?;
                        Some((edge, path.clone()))
                    })
                    .take(remaining),
            );
            // Avoid reading unused endpoints, but grow batches across invisible stretches.
            hydration_size = if edges.len() == before {
                hydration_size.saturating_mul(2).min(ENDPOINT_BATCH_SIZE)
            } else {
                (limit - edges.len()).clamp(1, ENDPOINT_BATCH_SIZE)
            };
        }
        Ok(edges)
    })
}

/// Smaller ranks are better; reverse containment needs a meaningful name length.
fn suggestion_rank(query: &str, candidate: &str) -> Option<u8> {
    let candidate = candidate.to_lowercase();
    if candidate.is_empty() {
        None
    } else if candidate == query {
        Some(0)
    } else if candidate.starts_with(query) {
        Some(1)
    } else if candidate.contains(query) {
        Some(2)
    } else if candidate.chars().count() >= 3 && query.contains(&candidate) {
        Some(3)
    } else {
        None
    }
}

fn get_entities(
    storage: &ReadView<'_>,
    ids: &[EntityId],
) -> EngineResult<HashMap<EntityId, StoredEntity>> {
    let entities = storage.fetch_entities(ids)?;
    let file_ids = entities
        .values()
        .map(Entity::file_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let files = storage.fetch_files(&file_ids)?;
    Ok(entities
        .into_iter()
        .filter_map(|(id, entity)| {
            let file = files.get(&entity.file_id())?;
            Some((
                id,
                StoredEntity {
                    entity,
                    file: file.clone(),
                },
            ))
        })
        .collect())
}

fn endpoint_paths(
    storage: &ReadView<'_>,
    ids: &[EntityId],
) -> EngineResult<HashMap<EntityId, PathBuf>> {
    Ok(storage
        .visible_endpoint_files(ids)?
        .into_iter()
        .map(|(id, file)| (id, file.relative_path().to_path_buf()))
        .collect())
}
