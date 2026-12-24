//! Rust impl identities follow module-scoped use paths inside their own crate.
//! Source/module and import evidence is cached for one sweep; unresolved paths
//! never justify matching a different file's same-named type.
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use tree_sitter::{Node, Parser};

use crate::domain::{EntityId, SymbolType};

use super::{ConfigDependencies, IndexStore, ResolutionSnapshot, RuleCaches, is_type_scope};

#[derive(Default)]
pub(super) struct TypeCache {
    identities: HashMap<(u32, String), (u32, String)>,
    imports: HashMap<u32, Arc<Imports>>,
    modules: HashMap<u32, Module>,
    crate_directories: HashMap<String, Option<String>>,
}

#[derive(Default)]
struct Imports {
    named: HashMap<String, Option<String>>,
    globs: Vec<String>,
}

#[derive(Clone)]
struct Module {
    source_base: String,
    directory: String,
}

const MAX_GLOB_DEPTH: usize = 8;

enum IdentityOutcome {
    /// Resolved to a canonical type identity. `min_back` is the lowest active
    /// `visiting` depth reached via a cycle back-edge; when `Some(depth)` with
    /// `depth < base_depth`, this result depended on an unfinished ancestor
    /// and must not be cached yet.
    Resolved {
        identity: (u32, String),
        min_back: Option<usize>,
    },
    /// Every explored path led only into active cycle back-edges, with no
    /// concrete declaration reached and no depth truncation.
    CycleOnly { min_back: usize },
    /// Exploration hit `glob_depth == 0`, so reachability is incomplete.
    Truncated,
}

enum IdentityStep {
    Next((u32, String)),
    Done(IdentityOutcome),
}

pub(super) fn identity(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    file: u32,
    scope: &str,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Option<(u32, String)>> {
    let mut visiting = HashMap::new();
    match identity_inner(
        store,
        snapshot,
        file,
        scope,
        caches,
        MAX_GLOB_DEPTH,
        &mut visiting,
    )? {
        IdentityOutcome::Resolved { identity, .. } => Ok(Some(identity)),
        IdentityOutcome::CycleOnly { .. } | IdentityOutcome::Truncated => Ok(None),
    }
}

/// Resolves a Rust type identity along reexport chains. Single-path named
/// reexports and single-successor glob hops are walked iteratively with cycle
/// detection (no arbitrary hop cutoff), while multi-branch glob fan-out bounds
/// recursion via `glob_depth`. Active cycle back-edges are separated from depth
/// truncation so cyclic glob reexports with a unique reachable declaration
/// still resolve cleanly without caching intermediate nodes that depend on an
/// active ancestor.
fn identity_inner(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    file: u32,
    scope: &str,
    caches: &mut RuleCaches,
    glob_depth: usize,
    visiting: &mut HashMap<(u32, String), usize>,
) -> crate::EngineResult<IdentityOutcome> {
    let base_depth = visiting.len();
    let mut current = (file, scope.to_owned());
    let mut chain = Vec::new();
    let outcome = loop {
        if glob_depth > 0
            && let Some(identity) = caches.rust_types.identities.get(&current)
        {
            break Ok(IdentityOutcome::Resolved {
                identity: identity.clone(),
                min_back: None,
            });
        }
        if let Some(&depth) = visiting.get(&current) {
            break Ok(IdentityOutcome::CycleOnly { min_back: depth });
        }
        let depth = visiting.len();
        visiting.insert(current.clone(), depth);
        chain.push(current.clone());
        match step_identity(store, snapshot, &current, caches, glob_depth, visiting) {
            Ok(IdentityStep::Next(next)) => current = next,
            Ok(IdentityStep::Done(result)) => break Ok(result),
            Err(error) => break Err(error),
        }
    };
    for node in &chain {
        visiting.remove(node);
    }
    let outcome = outcome?;
    match outcome {
        IdentityOutcome::Resolved { identity, min_back } => {
            if min_back.is_none_or(|depth| depth >= base_depth) {
                for node in chain {
                    caches.rust_types.identities.insert(node, identity.clone());
                }
                Ok(IdentityOutcome::Resolved {
                    identity,
                    min_back: None,
                })
            } else {
                Ok(IdentityOutcome::Resolved { identity, min_back })
            }
        }
        IdentityOutcome::CycleOnly { min_back } => Ok(IdentityOutcome::CycleOnly { min_back }),
        IdentityOutcome::Truncated => Ok(IdentityOutcome::Truncated),
    }
}

fn step_identity(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    key: &(u32, String),
    caches: &mut RuleCaches,
    glob_depth: usize,
    visiting: &mut HashMap<(u32, String), usize>,
) -> crate::EngineResult<IdentityStep> {
    let file = key.0;
    let scope = key.1.as_str();
    let (name, arguments) = scope.find('<').map_or((scope, ""), |at| scope.split_at(at));
    // A local type declaration in this file defines `name`'s canonical identity;
    // imports are aggregated file-wide, so a nested `mod tests` or function-local
    // `use` must never override the file's own declaration.
    if declares_type(store, snapshot, file, name)? {
        return Ok(IdentityStep::Done(IdentityOutcome::Resolved {
            identity: key.clone(),
            min_back: None,
        }));
    }
    let imports = imports(store, file, caches)?;
    let path = match imports.named.get(name) {
        Some(Some(path)) => Some(path.as_str()),
        Some(None) => {
            return Ok(IdentityStep::Done(IdentityOutcome::Resolved {
                identity: key.clone(),
                min_back: None,
            }));
        }
        None if imports.globs.is_empty() => {
            return Ok(IdentityStep::Done(IdentityOutcome::Resolved {
                identity: key.clone(),
                min_back: None,
            }));
        }
        None => None,
    };
    let Some(source) = snapshot.file_path(file) else {
        return Ok(IdentityStep::Done(IdentityOutcome::Resolved {
            identity: key.clone(),
            min_back: None,
        }));
    };
    let context = caches
        .rust_types
        .modules
        .entry(file)
        .or_insert_with(|| {
            Module::new(
                source,
                caches.source_root.as_deref(),
                &mut caches.rust_types.crate_directories,
                &mut caches.config_deps,
            )
        })
        .clone();
    let Some(path) = path else {
        let Some(targets) = collect_glob_targets(snapshot, key, &context, &imports.globs) else {
            return Ok(IdentityStep::Done(IdentityOutcome::Resolved {
                identity: key.clone(),
                min_back: None,
            }));
        };
        return match targets.as_slice() {
            [] => Ok(IdentityStep::Done(IdentityOutcome::Resolved {
                identity: key.clone(),
                min_back: None,
            })),
            // A single-successor glob chain carries no fan-out; advance
            // iteratively without consuming `glob_depth`, matching named chains.
            [only] => Ok(IdentityStep::Next((*only, key.1.clone()))),
            _ if glob_depth == 0 => Ok(IdentityStep::Done(IdentityOutcome::Truncated)),
            _ => Ok(IdentityStep::Done(glob_identity(
                store, snapshot, key, &targets, caches, glob_depth, visiting,
            )?)),
        };
    };
    let Some((module, original)) = path.rsplit_once("::") else {
        return Ok(IdentityStep::Done(IdentityOutcome::Resolved {
            identity: key.clone(),
            min_back: None,
        }));
    };
    let mut targets = context.files(snapshot, file, module);
    if targets.len() > 1 {
        // A package may have both lib.rs and main.rs; the indexed type must
        // select one rather than arbitrarily picking an entry point.
        targets.retain(|file| {
            snapshot
                .lookup_candidates(original)
                .unwrap_or_default()
                .iter()
                .any(|hit| {
                    hit.file_id == *file
                        && hit.qualified_name == original
                        && hit.symbol_type.is_some_and(is_type_scope)
                })
        });
    }
    if targets.len() == 1 {
        Ok(IdentityStep::Next((
            *targets.iter().next().expect("one module"),
            format!("{original}{arguments}"),
        )))
    } else {
        Ok(IdentityStep::Done(IdentityOutcome::Resolved {
            identity: key.clone(),
            min_back: None,
        }))
    }
}

/// An impl block is indexed as a class too, but does not declare a local type
/// that can shadow a glob or nested import. Read signatures only for this
/// file's type candidates when `declares_type` was not already recorded.
fn declares_type(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    file: u32,
    name: &str,
) -> crate::EngineResult<bool> {
    let tail = name.rsplit("::").next().unwrap_or(name);
    let matches: Vec<_> = snapshot
        .lookup_candidates(tail)
        .unwrap_or_default()
        .iter()
        .filter(|hit| {
            hit.file_id == file
                && hit.qualified_name == name
                && hit
                    .symbol_type
                    .is_none_or(|kind| is_type_scope(kind) || kind == SymbolType::Alias)
        })
        .collect();
    if matches.is_empty() {
        return Ok(false);
    }
    if matches.iter().any(|hit| hit.declares_type) {
        return Ok(true);
    }
    let ids = matches
        .into_iter()
        .map(|hit| EntityId::from_string(hit.entity_id.clone()))
        .collect::<Vec<_>>();
    let metadata = store.read_snapshot(|view| view.fetch_code_metadata(&ids))?;
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .expect("Rust grammar");
    Ok(metadata.values().any(|(_, metadata)| {
        let Some(signature) = &metadata.signature else {
            // Without a signature, this could be a local type declaration.
            return true;
        };
        let Some(tree) = parser.parse(format!("{signature} {{}}"), None) else {
            return true;
        };
        let mut cursor = tree.root_node().walk();
        tree.root_node().named_children(&mut cursor).any(|node| {
            matches!(
                node.kind(),
                "struct_item" | "enum_item" | "trait_item" | "union_item" | "type_item"
            )
        })
    }))
}

fn merge_min_back(current: Option<usize>, next: Option<usize>) -> Option<usize> {
    match (current, next) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (left, right) => left.or(right),
    }
}

/// Collects the deterministic set of indexed candidate files reachable in one
/// glob step from `key`. Returns `None` when `key`'s name has no indexed
/// candidates or any glob names an unindexed module that could introduce a
/// conflicting type.
fn collect_glob_targets(
    snapshot: &ResolutionSnapshot,
    key: &(u32, String),
    context: &Module,
    globs: &[String],
) -> Option<Vec<u32>> {
    let name = key.1.split('<').next().unwrap_or(&key.1);
    let candidates = snapshot.lookup_candidates(name)?;
    let mut targets = Vec::new();
    for module in globs {
        let files = context.files(snapshot, key.0, module);
        if files.is_empty() {
            // An unindexed glob could introduce another same-named type.
            return None;
        }
        for file in files {
            if !candidates.iter().any(|hit| {
                hit.file_id == file
                    && hit.qualified_name == name
                    && hit.symbol_type.is_some_and(is_type_scope)
            }) {
                continue;
            }
            if !targets.contains(&file) {
                targets.push(file);
            }
        }
    }
    targets.sort_unstable();
    Some(targets)
}

#[allow(clippy::too_many_arguments)]
fn glob_identity(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    key: &(u32, String),
    targets: &[u32],
    caches: &mut RuleCaches,
    remaining: usize,
    visiting: &mut HashMap<(u32, String), usize>,
) -> crate::EngineResult<IdentityOutcome> {
    let mut target: Option<(u32, String)> = None;
    let mut min_back: Option<usize> = None;
    let mut ambiguous = false;
    for &file in targets {
        match identity_inner(
            store,
            snapshot,
            file,
            &key.1,
            caches,
            remaining - 1,
            visiting,
        )? {
            IdentityOutcome::Resolved {
                identity,
                min_back: child_back,
            } => {
                min_back = merge_min_back(min_back, child_back);
                if target
                    .as_ref()
                    .is_some_and(|previous| previous != &identity)
                {
                    ambiguous = true;
                } else {
                    target = Some(identity);
                }
            }
            IdentityOutcome::CycleOnly {
                min_back: child_back,
            } => {
                min_back = merge_min_back(min_back, Some(child_back));
            }
            IdentityOutcome::Truncated => {
                return Ok(IdentityOutcome::Truncated);
            }
        }
    }
    if ambiguous {
        return Ok(IdentityOutcome::Resolved {
            identity: key.clone(),
            min_back,
        });
    }
    match (target, min_back) {
        (Some(identity), min_back) => Ok(IdentityOutcome::Resolved { identity, min_back }),
        (None, Some(depth)) => Ok(IdentityOutcome::CycleOnly { min_back: depth }),
        (None, None) => Ok(IdentityOutcome::Resolved {
            identity: key.clone(),
            min_back: None,
        }),
    }
}

fn imports(
    store: &IndexStore,
    file: u32,
    caches: &mut RuleCaches,
) -> crate::EngineResult<Arc<Imports>> {
    if let Some(imports) = caches.rust_types.imports.get(&file) {
        return Ok(Arc::clone(imports));
    }
    let mut imports = Imports::default();
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .expect("Rust grammar");
    for import in caches.imports(store, file)?.iter() {
        let raw = import
            .raw_text
            .clone()
            .unwrap_or_else(|| format!("use {};", import.specifier));
        if let Some(tree) = parser.parse(&raw, None)
            && !tree.root_node().has_error()
        {
            let mut cursor = tree.root_node().walk();
            for node in tree.root_node().named_children(&mut cursor) {
                if let Some(argument) = node.child_by_field_name("argument") {
                    collect_use(argument, "", raw.as_bytes(), &mut imports);
                }
            }
        }
    }
    let imports = Arc::new(imports);
    caches.rust_types.imports.insert(file, Arc::clone(&imports));
    Ok(imports)
}

fn collect_use(node: Node<'_>, prefix: &str, source: &[u8], imports: &mut Imports) {
    let text = |node: Node<'_>| {
        node.utf8_text(source)
            .unwrap_or_default()
            .split_whitespace()
            .collect::<String>()
    };
    match node.kind() {
        "scoped_use_list" => {
            let path = node
                .child_by_field_name("path")
                .map(text)
                .unwrap_or_default();
            if let Some(list) = node.child_by_field_name("list") {
                collect_use(list, &qualified(prefix, &path), source, imports);
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                collect_use(child, prefix, source, imports);
            }
        }
        "use_as_clause" => {
            if let (Some(path), Some(alias)) = (
                node.child_by_field_name("path"),
                node.child_by_field_name("alias"),
            ) {
                add_import(
                    &mut imports.named,
                    text(alias),
                    qualified(prefix, &text(path)),
                );
            }
        }
        "identifier" | "scoped_identifier" | "self" | "super" | "crate" => {
            let path = qualified(prefix, &text(node));
            if let Some(name) = path.rsplit("::").next() {
                add_import(&mut imports.named, name.to_owned(), path);
            }
        }
        "use_wildcard" => {
            let path = qualified(prefix, &text(node));
            if let Some(module) = path.strip_suffix("::*") {
                imports.globs.push(module.to_owned());
            }
        }
        _ => {}
    }
}

fn add_import(imports: &mut HashMap<String, Option<String>>, name: String, path: String) {
    imports
        .entry(name)
        .and_modify(|previous| {
            if previous.as_deref() != Some(&path) {
                *previous = None;
            }
        })
        .or_insert(Some(path));
}

fn qualified(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else if name.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}::{name}")
    }
}

impl Module {
    fn new(
        file: &str,
        root: Option<&Path>,
        directories: &mut HashMap<String, Option<String>>,
        config_deps: &mut ConfigDependencies,
    ) -> Self {
        let parent = super::importing_dir(file);
        let crate_directory = nearest_crate(parent, root, directories, config_deps);
        let inferred = file
            .rsplit_once("/src/")
            .map(|(prefix, _)| format!("{prefix}/src"));
        let source_base = crate_directory.map_or_else(
            || {
                inferred.unwrap_or_else(|| {
                    if file.starts_with("src/") {
                        "src".into()
                    } else {
                        String::new()
                    }
                })
            },
            |directory| {
                let src = slash_join(&directory, "src");
                if file.starts_with(&format!("{src}/")) {
                    src
                } else {
                    directory
                }
            },
        );
        let directory = if matches!(
            file.rsplit('/').next(),
            Some("lib.rs" | "main.rs" | "mod.rs")
        ) {
            parent.to_owned()
        } else {
            file.strip_suffix(".rs").unwrap_or(file).to_owned()
        };
        Self {
            source_base,
            directory,
        }
    }

    fn files(&self, snapshot: &ResolutionSnapshot, file: u32, module: &str) -> HashSet<u32> {
        if module == "self" {
            return HashSet::from([file]);
        }
        let mut parts = module.split("::").peekable();
        let mut base = match parts.peek().copied() {
            Some("self" | "super") => self.directory.clone(),
            Some("crate") => {
                parts.next();
                self.source_base.clone()
            }
            _ => self.source_base.clone(),
        };
        if parts.peek() == Some(&"self") {
            parts.next();
        }
        while parts.peek() == Some(&"super") {
            if base == self.source_base {
                return HashSet::new();
            }
            base = super::importing_dir(&base).to_owned();
            parts.next();
        }
        for part in parts {
            if part.is_empty() || matches!(part, "self" | "super" | "crate") {
                return HashSet::new();
            }
            base = slash_join(&base, part);
        }
        let mut paths = vec![format!("{base}.rs"), slash_join(&base, "mod.rs")];
        if base == self.source_base {
            paths.extend([slash_join(&base, "lib.rs"), slash_join(&base, "main.rs")]);
        }
        paths
            .iter()
            .filter_map(|path| snapshot.file_id_by_path(path))
            .collect()
    }
}

fn slash_join(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_owned()
    } else {
        format!("{directory}/{name}")
    }
}

fn nearest_crate(
    directory: &str,
    root: Option<&Path>,
    cache: &mut HashMap<String, Option<String>>,
    config_deps: &mut ConfigDependencies,
) -> Option<String> {
    let root = root?;
    let mut current = directory;
    let mut visited = Vec::new();
    let found = loop {
        if let Some(found) = cache.get(current) {
            break found.clone();
        }
        visited.push(current.to_owned());
        let relative = slash_join(current, "Cargo.toml");
        match std::fs::metadata(root.join(&relative)) {
            Ok(metadata) if metadata.is_file() => {
                config_deps.record_exists(&relative);
                break Some(current.to_owned());
            }
            Ok(_) => config_deps.record_missing(&relative),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                config_deps.record_missing(&relative);
            }
            Err(_) => config_deps.record_io_error(),
        }
        if current.is_empty() {
            break None;
        }
        current = super::importing_dir(current);
    };
    for directory in visited {
        cache.insert(directory, found.clone());
    }
    found
}
