//! Rust impl identities follow module-scoped use paths inside their own crate.
//! Source/module and import evidence is cached for one sweep; unresolved paths
//! never justify matching a different file's same-named type.
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use tree_sitter::{Node, Parser};

use crate::domain::{EntityId, SymbolType};

use super::super::pipeline::throw_if_cancelled;
use super::{ConfigDependencies, IndexStore, ResolutionSnapshot, RuleCaches, is_type_scope};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct TypeCache {
    identities: HashMap<(u32, String), CachedIdentity>,
    expanded: HashMap<(u32, String), NodeExpansion>,
    declared_types: HashMap<(u32, String), bool>,
    rust_parser: Option<Parser>,
    imports: HashMap<u32, Arc<Imports>>,
    modules: HashMap<u32, Module>,
    crate_directories: HashMap<String, Option<String>>,
    #[cfg(test)]
    pub(super) metadata_fetches: usize,
}

/// Bounded join-semilattice over the terminal type declarations reachable from
/// one `(file, scope)` node in the static import graph. Caching each queried
/// root node (and any acyclic single-successor prefix leading out of it) as
/// `F(T(node))` and joining cached entries during subsequent traversals is
/// provably order-independent across arbitrary DAGs and cycles.
#[derive(Clone, Debug, Eq, PartialEq)]
enum CachedIdentity {
    /// Zero terminal declarations reachable (a pure import cycle).
    Unresolved,
    /// Exactly one terminal declaration reachable.
    Unique((u32, String)),
    /// Two or more distinct terminal declarations reachable.
    Ambiguous,
}

impl CachedIdentity {
    fn join(&mut self, other: &Self) {
        match (&*self, other) {
            (_, Self::Unresolved) | (Self::Ambiguous, _) => {}
            (Self::Unresolved, _) | (_, Self::Ambiguous) => *self = other.clone(),
            (Self::Unique(left), Self::Unique(right)) if left == right => {}
            (Self::Unique(_), Self::Unique(_)) => *self = Self::Ambiguous,
        }
    }

    fn record_terminal(&mut self, terminal: (u32, String)) {
        match self {
            Self::Unresolved => *self = Self::Unique(terminal),
            Self::Unique(existing) if *existing == terminal => {}
            Self::Unique(_) | Self::Ambiguous => *self = Self::Ambiguous,
        }
    }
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

#[derive(Clone)]
enum NodeExpansion {
    Terminal,
    Neighbors(Vec<(u32, String)>),
}

/// Resolves a Rust type identity by full iterative reachability over the
/// finite `(file, scope)` import graph (named reexports and glob reexports),
/// with no arbitrary hop cutoff, memoized node expansion/metadata checks,
/// order-independent semilattice caching, and cancellation checks. Pure cycles
/// and ambiguous multi-target globs fall back to `(file, scope)` so same-file
/// calls keep resolving while cross-file mismatches stay blocked.
pub(super) fn identity(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    file: u32,
    scope: &str,
    caches: &mut RuleCaches,
    signal: Option<&CancellationToken>,
) -> crate::EngineResult<(u32, String)> {
    throw_if_cancelled(signal)?;
    let root = (file, scope.to_owned());
    if let Some(cached) = caches.rust_types.identities.get(&root) {
        return Ok(materialize_identity(cached, &root));
    }
    let mut visited = HashSet::from([root.clone()]);
    let mut worklist = vec![root.clone()];
    // Nodes along the initial single-successor prefix (out-degree 1) share the
    // exact same reachable terminal set as `root`, so all of them can be
    // backfilled into `identities` once `outcome` is known.
    let mut single_chain = vec![root.clone()];
    let mut tracing_chain = true;
    let mut outcome = CachedIdentity::Unresolved;
    while let Some(current) = worklist.pop() {
        throw_if_cancelled(signal)?;
        if current != root
            && let Some(cached) = caches.rust_types.identities.get(&current)
        {
            outcome.join(cached);
            if outcome == CachedIdentity::Ambiguous {
                break;
            }
            continue;
        }
        match expand_node_cached(store, snapshot, &current, caches)? {
            NodeExpansion::Terminal => {
                outcome.record_terminal(current);
                if outcome == CachedIdentity::Ambiguous {
                    break;
                }
            }
            NodeExpansion::Neighbors(neighbors) => {
                if neighbors.len() != 1 {
                    tracing_chain = false;
                }
                for next in neighbors {
                    if visited.insert(next.clone()) {
                        if tracing_chain {
                            single_chain.push(next.clone());
                        }
                        worklist.push(next);
                    }
                }
            }
        }
    }
    let resolved = materialize_identity(&outcome, &root);
    for node in single_chain {
        caches
            .rust_types
            .identities
            .entry(node)
            .or_insert_with(|| outcome.clone());
    }
    Ok(resolved)
}

fn expand_node_cached(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    current: &(u32, String),
    caches: &mut RuleCaches,
) -> crate::EngineResult<NodeExpansion> {
    if let Some(cached) = caches.rust_types.expanded.get(current) {
        return Ok(cached.clone());
    }
    let expansion = expand_node(store, snapshot, current, caches)?;
    caches
        .rust_types
        .expanded
        .insert(current.clone(), expansion.clone());
    Ok(expansion)
}

fn expand_node(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    current: &(u32, String),
    caches: &mut RuleCaches,
) -> crate::EngineResult<NodeExpansion> {
    let (cur_file, cur_scope) = current;
    let (name, arguments) = cur_scope
        .find('<')
        .map_or((cur_scope.as_str(), ""), |at| cur_scope.split_at(at));
    // A local type declaration in this file defines `name`'s canonical
    // identity; file-aggregated imports from nested `mod tests` or local
    // function scopes must never override the file's own declaration.
    if declares_type(store, snapshot, *cur_file, name, caches)? {
        return Ok(NodeExpansion::Terminal);
    }
    let imports = imports(store, *cur_file, caches)?;
    let path = match imports.named.get(name) {
        Some(Some(path)) => Some(path.as_str()),
        Some(None) => return Ok(NodeExpansion::Terminal),
        None if imports.globs.is_empty() => return Ok(NodeExpansion::Terminal),
        None => None,
    };
    let Some(source) = snapshot.file_path(*cur_file) else {
        return Ok(NodeExpansion::Terminal);
    };
    let context = caches
        .rust_types
        .modules
        .entry(*cur_file)
        .or_insert_with(|| {
            Module::new(
                source,
                caches.source_root.as_deref(),
                &mut caches.rust_types.crate_directories,
                &mut caches.config_deps,
            )
        })
        .clone();
    if let Some(path) = path {
        return Ok(
            match named_target(snapshot, *cur_file, path, arguments, &context) {
                Some(next) => NodeExpansion::Neighbors(vec![next]),
                None => NodeExpansion::Terminal,
            },
        );
    }
    let Some(targets) = collect_glob_targets(snapshot, current, &context, &imports.globs) else {
        return Ok(NodeExpansion::Terminal);
    };
    if targets.is_empty() {
        return Ok(NodeExpansion::Terminal);
    }
    Ok(NodeExpansion::Neighbors(
        targets
            .into_iter()
            .map(|target_file| (target_file, cur_scope.clone()))
            .collect(),
    ))
}

fn materialize_identity(cached: &CachedIdentity, root: &(u32, String)) -> (u32, String) {
    match cached {
        CachedIdentity::Unique(target) => target.clone(),
        CachedIdentity::Unresolved | CachedIdentity::Ambiguous => root.clone(),
    }
}

fn named_target(
    snapshot: &ResolutionSnapshot,
    file: u32,
    path: &str,
    arguments: &str,
    context: &Module,
) -> Option<(u32, String)> {
    let (module, original) = path.rsplit_once("::")?;
    let mut targets = context.files(snapshot, file, module);
    if targets.len() > 1 {
        // A package may have both lib.rs and main.rs; the indexed type must
        // select one rather than arbitrarily picking an entry point.
        targets.retain(|target_file| {
            snapshot
                .lookup_candidates(original)
                .unwrap_or_default()
                .iter()
                .any(|hit| {
                    hit.file_id == *target_file
                        && hit.qualified_name == original
                        && hit.symbol_type.is_some_and(is_type_scope)
                })
        });
    }
    if targets.len() == 1 {
        Some((
            *targets.iter().next().expect("one module"),
            format!("{original}{arguments}"),
        ))
    } else {
        None
    }
}

/// An impl block is indexed as a class too, but does not declare a local type
/// that can shadow a glob or nested import. Read signatures only for this
/// file's type candidates when `declares_type` was not already recorded, and
/// memoize the result per `(file, name)` across the sweep.
fn declares_type(
    store: &IndexStore,
    snapshot: &ResolutionSnapshot,
    file: u32,
    name: &str,
    caches: &mut RuleCaches,
) -> crate::EngineResult<bool> {
    let cache_key = (file, name.to_owned());
    if let Some(&declared) = caches.rust_types.declared_types.get(&cache_key) {
        return Ok(declared);
    }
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
    let declared = if matches.is_empty() {
        false
    } else if matches.iter().any(|hit| hit.declares_type) {
        true
    } else {
        let ids = matches
            .into_iter()
            .map(|hit| EntityId::from_string(hit.entity_id.clone()))
            .collect::<Vec<_>>();
        #[cfg(test)]
        {
            caches.rust_types.metadata_fetches += 1;
        }
        let metadata = store.read_snapshot(|view| view.fetch_code_metadata(&ids))?;
        let parser = caches.rust_types.rust_parser.get_or_insert_with(|| {
            let mut parser = Parser::new();
            parser
                .set_language(&tree_sitter_rust::LANGUAGE.into())
                .expect("Rust grammar");
            parser
        });
        metadata.values().any(|(_, metadata)| {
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
        })
    };
    caches.rust_types.declared_types.insert(cache_key, declared);
    Ok(declared)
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
