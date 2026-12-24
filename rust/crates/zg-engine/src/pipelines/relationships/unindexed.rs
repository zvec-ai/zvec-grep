//! Resolve only the call sites for the requested roots, without opening a store.
mod binding;

use crate::{
    EngineError, EngineResult,
    api::relationships::{
        Direction, MAX_SYMBOL_MATCHES, RelationshipEdge, RelationshipOptions, RelationshipResult,
        SourceScanInfo, SymbolDefinition, SymbolRelationships,
    },
    domain::{CodeMetadata, EntityMetadata, FileFormat, GraphEdgeKind, Language, formats_for_path},
    extraction::{ChunkOptions, PartitionedGraph, PendingNameRef, TextSource, extract_text},
    file_selection::GlobMatcher,
    pipelines::{
        indexing::preprocessor::MacroTimeline,
        pattern_search::{
            PatternSearchService,
            types::{PatternMatch, PatternSearchRequest},
        },
        symbols::{
            lookup::{
                compare_symbols, describe_symbol, dotted_symbol, matches_relative_cpp, split_symbol,
            },
            source::{
                MAX_FILES, SourceScan, candidate_request, is_code_candidate, prioritize_candidates,
            },
        },
    },
};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

// Each split re-searches every candidate path, independently of the AST budget.
pub(super) const MAX_CALLEE_RESCANS: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
struct Id {
    file: usize,
    ordinal: usize,
}

struct Definition {
    symbol: SymbolDefinition,
    code: CodeMetadata,
}

struct File {
    path: PathBuf,
    // The partition refers to extraction ordinals, including unnamed entities.
    definitions: Vec<Option<Definition>>,
    graph: PartitionedGraph,
    imports: Vec<PendingNameRef>,
    // Include line and index into the files parsed for this query.
    headers: Vec<(usize, usize)>,
    macros: MacroTimeline,
    aliases: HashMap<String, String>,
    rust_modules: HashSet<String>,
}

impl File {
    fn pending_calls(&self, ordinal: usize) -> impl Iterator<Item = &PendingNameRef> {
        self.graph.pending.iter().filter(move |call| {
            call.ref_kind == GraphEdgeKind::Calls && call.owner_index == ordinal
        })
    }

    fn parse(path: &Path, text: &str) -> EngineResult<Option<Self>> {
        let formats = formats_for_path(path);
        if formats.contains(&FileFormat::TypeScript) && text.trim_start().starts_with("<?xml") {
            return Ok(None);
        }
        let mut output = extract_text(
            TextSource {
                relative_path: path,
                formats: &formats,
                text,
            },
            ChunkOptions::default(),
            true,
        )?;
        let Some(mut graph) = output.graph else {
            return Ok(None);
        };
        let imports: Vec<_> = graph
            .pending
            .extract_if(.., |r| r.ref_kind == GraphEdgeKind::Imports)
            .collect();
        let aliases = binding::aliases(&imports, &formats);
        let definitions = graph
            .head_fragment_indices
            .iter()
            .map(|&head| {
                let fragment = &mut output.fragments[head];
                let EntityMetadata::Code(mut code) = fragment.metadata.take()? else {
                    return None;
                };
                let symbol = describe_symbol(&code, path, &fragment.source_range)?;
                code.documentation = None;
                Some(Definition { symbol, code })
            })
            .collect();
        let rust_modules = if formats.contains(&FileFormat::Rust) {
            crate::extraction::rust_file_modules(text)?
        } else {
            HashSet::new()
        };
        Ok(Some(Self {
            path: path.to_owned(),
            definitions,
            graph,
            imports,
            headers: Vec::new(),
            macros: MacroTimeline::default(),
            aliases,
            rust_modules,
        }))
    }
}

struct Query {
    scan: SourceScan,
    files: Vec<File>,
    visited: HashSet<PathBuf>,
    go_module: Option<String>,
    by_name: HashMap<String, Vec<Id>>,
    incomplete_names: HashSet<String>,
    signal: CancellationToken,
}

impl Query {
    fn new(scan: SourceScan, signal: CancellationToken) -> Self {
        Self {
            files: vec![],
            visited: HashSet::new(),
            go_module: None,
            by_name: HashMap::new(),
            incomplete_names: HashSet::new(),
            scan,
            signal,
        }
    }

    fn check(&self) -> EngineResult<()> {
        if self.signal.is_cancelled() {
            return Err(EngineError::cancelled("relationship query was cancelled"));
        }
        Ok(())
    }

    fn load<'a>(&mut self, paths: impl Iterator<Item = &'a Path>) -> EngineResult<()> {
        for path in paths {
            self.check()?;
            if self.visited.contains(path) || !is_code_candidate(path) {
                continue;
            }
            if self.scan.visited == MAX_FILES {
                self.scan.incomplete = true;
                break;
            }
            self.visited.insert(path.to_owned());
            if let Some(text) = self.scan.read(path)?
                && let Some(file) = File::parse(path, &text)?
            {
                for (ordinal, def) in file.definitions.iter().enumerate() {
                    if let Some(name) = def.as_ref().and_then(|d| d.code.symbol_name.as_ref()) {
                        self.by_name.entry(name.clone()).or_default().push(Id {
                            file: self.files.len(),
                            ordinal,
                        });
                    }
                }
                self.files.push(file);
            }
        }
        Ok(())
    }

    fn select(&mut self, symbol: &str, filter: &GlobMatcher) -> EngineResult<Vec<Id>> {
        let literal = split_symbol(symbol);
        let dotted = dotted_symbol(symbol, &literal.0);
        let mut exact = vec![];
        let mut qualified = vec![];
        let mut relative = vec![];
        for (file, source) in self.files.iter().enumerate() {
            if !filter.matches_path(&source.path) {
                continue;
            }
            for (ordinal, item) in source.definitions.iter().enumerate() {
                let Some(def) = item else { continue };
                let id = Id { file, ordinal };
                if self.scan.is_match(&source.path, &def.code, &literal)? {
                    exact.push(id);
                } else if let Some(query) = &dotted
                    && self.scan.is_match(&source.path, &def.code, query)?
                {
                    qualified.push(id);
                } else if matches_relative_cpp(&def.code, symbol) {
                    relative.push(id);
                }
            }
        }
        let mut roots = [exact, qualified, relative]
            .into_iter()
            .find(|v| !v.is_empty())
            .unwrap_or_default();
        if roots.iter().any(|id| !self.def(*id).code.is_declaration) {
            roots.retain(|id| !self.def(*id).code.is_declaration);
        }
        if roots.len() > MAX_SYMBOL_MATCHES {
            return Err(EngineError::invalid_argument(format!(
                "symbol query matches more than {MAX_SYMBOL_MATCHES} definitions; use a narrower scope::name or glob filter"
            )));
        }
        roots.sort_by(|a, b| compare_symbols(&self.def(*a).symbol, &self.def(*b).symbol));
        Ok(roots)
    }

    fn def(&self, id: Id) -> &Definition {
        self.files[id.file].definitions[id.ordinal]
            .as_ref()
            .expect("selected named entity")
    }

    fn read_go_module(&mut self) -> EngineResult<()> {
        if self.files.iter().any(|f| f.graph.go_package.is_some())
            && self.scan.is_file(Path::new("go.mod"))?
        {
            self.go_module = self.scan.read(Path::new("go.mod"))?.and_then(|s| {
                s.lines().find_map(|line| {
                    line.trim()
                        .strip_prefix("module ")
                        .and_then(|p| p.split_whitespace().next())
                        .map(|p| p.trim_matches('"').to_owned())
                })
            });
        }
        Ok(())
    }

    // A header can rename the caller without ever mentioning the queried callee.
    fn caller_macro_patterns(&self, roots: &[Id]) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for file in &self.files {
            if file.imports.is_empty() {
                continue;
            }
            let resolved = file
                .graph
                .resolved
                .iter()
                .filter(|e| e.ref_kind == GraphEdgeKind::Calls)
                .map(|e| (e.source_index, &e.ref_name));
            let pending = file
                .graph
                .pending
                .iter()
                .filter(|c| c.ref_kind == GraphEdgeKind::Calls)
                .map(|c| (c.owner_index, &c.ref_name));
            for (index, name) in resolved.chain(pending) {
                if let Some(owner) = &file.definitions[index]
                    && matches!(owner.code.language, Some(Language::C | Language::Cpp))
                    && roots
                        .iter()
                        .any(|id| self.def(*id).code.symbol_name.as_ref() == Some(name))
                    && file
                        .imports
                        .iter()
                        .any(|i| i.line < owner.symbol.start_line)
                    && let Some(caller) = &owner.code.symbol_name
                    && caller.chars().all(|c| c.is_alphanumeric() || c == '_')
                {
                    names.insert(format!(r"^[ \t]*#[ \t]*define[ \t]+{caller}\b"));
                }
            }
        }
        names
    }

    fn outgoing_names(&self, roots: &[Id]) -> (BTreeSet<String>, Option<HashSet<PathBuf>>) {
        // Go imports identify package directories. Scanning other packages for
        // common methods like Get would consume the budget without adding evidence.
        let mut directories = Some(HashSet::new());
        let mut names = BTreeSet::new();
        for root in roots {
            let file = &self.files[root.file];
            // A direct include may redefine even a file-local function as a macro.
            if !file.imports.is_empty()
                && matches!(
                    self.def(*root).code.language,
                    Some(Language::C | Language::Cpp)
                )
            {
                directories = None;
                names.extend(
                    file.graph
                        .resolved
                        .iter()
                        .filter(|edge| {
                            edge.ref_kind == GraphEdgeKind::Calls
                                && edge.source_index == root.ordinal
                        })
                        .map(|edge| edge.ref_name.clone()),
                );
            }
            for call in file.pending_calls(root.ordinal) {
                let name = binding::imported_name(file, call);
                if file.graph.go_package.is_some() {
                    let Some(dir) = binding::go_directory(self, file, call, name) else {
                        continue;
                    };
                    if let Some(dirs) = &mut directories {
                        dirs.insert(dir);
                    }
                } else {
                    directories = None;
                }
                names.insert(name.to_owned());
            }
        }
        (names, directories)
    }

    async fn caller_macro_paths(
        &mut self,
        pattern: &PatternSearchService,
        root: &Path,
        request: &mut PatternSearchRequest,
        patterns: BTreeSet<String>,
        headers: &[PathBuf],
    ) -> EngineResult<Vec<PathBuf>> {
        if patterns.is_empty() {
            return Ok(vec![]);
        }
        request.paths.extend(
            headers
                .iter()
                .filter(|p| !self.visited.contains(*p))
                .cloned(),
        );
        if request.paths.is_empty() {
            return Ok(vec![]);
        }
        request.options.matching.fixed_strings = false;
        self.candidate_paths(pattern, root, request, patterns).await
    }

    async fn candidate_paths(
        &mut self,
        pattern: &PatternSearchService,
        root: &Path,
        request: &mut PatternSearchRequest,
        names: BTreeSet<String>,
    ) -> EngineResult<Vec<PathBuf>> {
        if names.is_empty() {
            return Ok(vec![]);
        }
        if self.scan.visited >= MAX_FILES {
            self.scan.incomplete = true;
            return Ok(vec![]);
        }
        request.patterns = names.into_iter().collect();
        request.options.matching.word_regexp = request
            .patterns
            .iter()
            .all(|s| s.chars().all(|c| c.is_alphanumeric() || c == '_'));
        request.options.matching.max_count = Some(1);
        let reply = pattern.search(root, request).await?;
        self.scan.incomplete |= reply.diagnostics.skipped_non_utf8_paths.is_some();
        let mut paths: Vec<_> = reply
            .matches
            .iter()
            .map(PatternMatch::relative_path)
            .filter(|path| !self.visited.contains(*path) && is_code_candidate(path))
            .map(Path::to_owned)
            .collect();
        paths.sort_unstable();
        paths.dedup();
        Ok(paths)
    }

    // Only split an overflowing set of declared callees. A file's first
    // text hit need not be its only name, so check each name across the set.
    async fn implementation_paths(
        &mut self,
        pattern: &PatternSearchService,
        root: &Path,
        request: &mut PatternSearchRequest,
        names: BTreeSet<String>,
    ) -> EngineResult<Vec<PathBuf>> {
        if request.paths.is_empty() {
            return Ok(vec![]);
        }
        let paths = self.candidate_paths(pattern, root, request, names).await?;
        let remaining = MAX_FILES - self.scan.visited;
        if paths.len() <= remaining || self.scan.incomplete {
            return Ok(paths);
        }
        request.paths = paths;
        let names = std::mem::take(&mut request.patterns);
        if names.len() == 1 {
            self.incomplete_names.extend(names);
            return Ok(vec![]);
        }
        let mut groups = Vec::new();
        let mut names = names.into_iter();
        for name in names.by_ref().take(MAX_CALLEE_RESCANS) {
            let files = self
                .candidate_paths(pattern, root, request, BTreeSet::from([name.clone()]))
                .await?;
            if files.len() > remaining {
                self.incomplete_names.insert(name);
            } else {
                groups.push((name, files));
            }
        }
        self.incomplete_names.extend(names);
        groups.sort_by_key(|(_, files)| files.len());
        let mut selected = BTreeSet::new();
        for (name, files) in groups {
            let cost = files.iter().filter(|p| !selected.contains(*p)).count();
            if selected.len() + cost <= remaining {
                selected.extend(files);
            } else {
                self.incomplete_names.insert(name);
            }
        }
        Ok(selected.into_iter().collect())
    }

    fn visit_calls(
        &self,
        roots: &[Id],
        direction: Direction,
        add: &mut impl FnMut(Id, Id, usize, usize),
    ) -> EngineResult<()> {
        for (file, f) in self.files.iter().enumerate() {
            self.check()?;
            if direction == Direction::Out && !roots.iter().any(|r| r.file == file) {
                continue;
            }
            let at = |ordinal| Id { file, ordinal };
            for edge in &f.graph.resolved {
                if edge.ref_kind == GraphEdgeKind::Calls && binding::local(self, f, edge) {
                    add(
                        at(edge.source_index),
                        at(edge.target_index),
                        edge.line,
                        edge.column,
                    );
                }
            }
            for call in &f.graph.pending {
                if call.ref_kind != GraphEdgeKind::Calls {
                    continue;
                }
                let caller = at(call.owner_index);
                if direction == Direction::Out && !roots.contains(&caller) {
                    continue;
                }
                if f.definitions[call.owner_index].is_none() {
                    continue;
                }
                let name = binding::imported_name(f, call);
                if direction == Direction::In
                    && !roots
                        .iter()
                        .any(|r| self.def(*r).code.symbol_name.as_deref() == Some(name))
                {
                    continue;
                }
                self.check()?;
                if let Some(target) = binding::resolve(self, caller, call, name)? {
                    add(caller, target, call.line, call.column);
                }
            }
        }
        Ok(())
    }

    fn finish(
        self,
        roots: &[Id],
        direction: Direction,
        limit: usize,
    ) -> EngineResult<RelationshipResult> {
        let mut matches: Vec<_> = roots
            .iter()
            .map(|id| SymbolRelationships {
                symbol: self.def(*id).symbol.clone(),
                edges: vec![],
                truncated: false,
            })
            .collect();
        let mut add = |caller: Id, target: Id, line: usize, column: usize| {
            let (root, other) = if direction == Direction::In {
                (target, caller)
            } else {
                (caller, target)
            };
            let Some(index) = roots.iter().position(|id| *id == root) else {
                return;
            };
            let group = &mut matches[index];
            let Some(endpoint) = &self.files[other.file].definitions[other.ordinal] else {
                return;
            };
            let edge = RelationshipEdge {
                kind: GraphEdgeKind::Calls,
                direction: if caller == target {
                    Direction::Both
                } else {
                    direction
                },
                file_path: self.files[caller.file].path.clone(),
                symbol: Some(endpoint.symbol.clone()),
                line: Some(line),
                column: Some(column),
            };
            let key = |e: &RelationshipEdge| (e.line, e.column);
            let pos = group.edges.partition_point(|e| {
                e.file_path
                    .cmp(&edge.file_path)
                    .then_with(|| key(e).cmp(&key(&edge)))
                    .is_lt()
            });
            if group.edges.get(pos) == Some(&edge) {
                return;
            }
            group.edges.insert(pos, edge);
            if group.edges.len() > limit {
                group.edges.pop();
                group.truncated = true;
            }
        };
        self.visit_calls(roots, direction, &mut add)?;
        self.check()?;
        Ok(RelationshipResult {
            matches,
            suggestions: Vec::new(),
            source_scan: Some(SourceScanInfo {
                commit: self
                    .scan
                    .revision_tree
                    .as_ref()
                    .map(|tree| tree.commit_id()),
                incomplete: self.scan.incomplete || !self.incomplete_names.is_empty(),
            }),
        })
    }
}

pub(super) async fn query(
    pattern: &PatternSearchService,
    root: PathBuf,
    options: &RelationshipOptions,
    direction: Direction,
) -> EngineResult<RelationshipResult> {
    let symbol = options.symbol.trim().to_owned();
    let literal = split_symbol(&symbol);
    let query = dotted_symbol(&symbol, &literal.0).unwrap_or(literal);
    let signal = options.signal.clone().unwrap_or_default().child_token();
    let _guard = signal.clone().drop_guard();
    let mut request = candidate_request(
        &query.0,
        options.revision.clone(),
        Some(signal.clone()),
        &[],
    );
    request.collect_paths = Some(binding::is_header);
    let mut reply = pattern.search(&root, &request).await?;
    let header_paths = std::mem::take(&mut reply.collected_paths);
    let (scan, mut hits) = SourceScan::new(&root, reply);
    let filter = GlobMatcher::new(Path::new(""), &options.globs)?;
    let (mut state, roots, (names, directories)) = tokio::task::spawn_blocking(move || {
        let mut state = Query::new(scan, signal);
        hits.sort_by(|a, b| a.relative_path().cmp(b.relative_path()));
        prioritize_candidates(&mut hits, &query);
        // Globs select roots. Other files are still needed to prove bindings.
        hits.sort_by_key(|h| !filter.matches_path(h.relative_path()));
        state.load(hits.iter().map(PatternMatch::relative_path))?;
        let roots = state.select(&symbol, &filter)?;
        state.read_go_module()?;
        let names = if direction == Direction::Out {
            state.outgoing_names(&roots)
        } else {
            (state.caller_macro_patterns(&roots), None)
        };
        Ok::<_, EngineError>((state, roots, names))
    })
    .await
    .map_err(|e| worker_error(&e))??;
    request.revision = state
        .scan
        .revision_tree
        .as_ref()
        .map(|tree| tree.commit_id());
    request.collect_paths = None;
    let incoming = direction == Direction::In;
    let mut paths = if incoming {
        state
            .caller_macro_paths(pattern, &root, &mut request, names, &header_paths)
            .await?
    } else {
        state
            .candidate_paths(pattern, &root, &mut request, names)
            .await?
    };
    if let Some(dirs) = directories {
        paths.retain(|path| {
            path.extension().is_some_and(|ext| ext == "go")
                && path.parent().is_some_and(|dir| dirs.contains(dir))
        });
    }
    let narrow = !incoming
        && state.scan.visited + paths.len() > MAX_FILES
        && !state.scan.incomplete
        && roots.iter().all(|id| {
            matches!(
                state.def(*id).code.language,
                Some(Language::C | Language::Cpp)
            )
        });
    let (mut state, mut roots, header_paths) = if narrow {
        let (mut state, roots, headers, remaining) = tokio::task::spawn_blocking(move || {
            binding::load_direct_headers(&mut state, &header_paths, &roots, &paths)?;
            paths.retain(|path| !state.visited.contains(path));
            Ok::<_, EngineError>((state, roots, header_paths, paths))
        })
        .await
        .map_err(|e| worker_error(&e))??;
        // The same lookup must also cover file-local names: a nested header
        // can turn a seemingly resolved call into a macro.
        let names = request
            .patterns
            .iter()
            .filter(|n| state.by_name.contains_key(*n))
            .cloned()
            .collect();
        request.paths = remaining;
        paths = state
            .implementation_paths(pattern, &root, &mut request, names)
            .await?;
        (state, roots, headers)
    } else {
        (state, roots, header_paths)
    };
    let limit = options.limit.unwrap_or(20);
    tokio::task::spawn_blocking(move || {
        state.load(paths.iter().map(PathBuf::as_path))?;
        binding::link_headers(&mut state, &header_paths, &roots, direction)?;
        roots.retain(|id| !binding::macro_definition(&state.files[id.file], state.def(*id)));
        state.finish(&roots, direction, limit)
    })
    .await
    .map_err(|e| worker_error(&e))?
}

fn worker_error(error: &tokio::task::JoinError) -> EngineError {
    EngineError::internal(format!("call lookup worker failed: {error}"))
}
