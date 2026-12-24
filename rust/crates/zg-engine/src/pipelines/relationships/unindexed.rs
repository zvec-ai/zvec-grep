//! Resolve only the call sites for the requested roots, without opening a store.
mod binding;

use crate::{
    EngineError, EngineResult,
    api::relationships::{
        Direction, MAX_SYMBOL_MATCHES, RelationshipEdge, RelationshipOptions, RelationshipResult,
        SourceScanInfo, SymbolDefinition, SymbolRelationships,
    },
    domain::{CodeMetadata, EntityMetadata, FileFormat, GraphEdgeKind, formats_for_path},
    extraction::{ChunkOptions, PartitionedGraph, PendingNameRef, TextSource, extract_text},
    file_selection::GlobMatcher,
    pipelines::{
        pattern_search::{PatternSearchService, types::PatternMatch},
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
    aliases: HashMap<String, String>,
    rust_modules: HashSet<String>,
}

impl File {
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
    signal: CancellationToken,
}

impl Query {
    fn check(&self) -> EngineResult<()> {
        if self.signal.is_cancelled() {
            return Err(EngineError::cancelled("relationship query was cancelled"));
        }
        Ok(())
    }

    fn load(&mut self, hits: Vec<PatternMatch>) -> EngineResult<()> {
        for hit in hits {
            self.check()?;
            let path = hit.relative_path();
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
        if roots.len() > MAX_SYMBOL_MATCHES {
            return Err(EngineError::invalid_argument(format!(
                "symbol query matches more than {MAX_SYMBOL_MATCHES} definitions; use a narrower scope::name or glob filter"
            )));
        }
        if roots.iter().any(|id| !self.def(*id).code.is_declaration) {
            roots.retain(|id| !self.def(*id).code.is_declaration);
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
                    Some(crate::domain::Language::C | crate::domain::Language::Cpp)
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
            for call in &file.graph.pending {
                if call.ref_kind == GraphEdgeKind::Calls && call.owner_index == root.ordinal {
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
        }
        (names, directories)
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
                incomplete: self.scan.incomplete,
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
    let reply = pattern.search(&root, &request).await?;
    let (scan, mut hits) = SourceScan::new(&root, reply);
    let filter = GlobMatcher::new(Path::new(""), &options.globs)?;
    let (mut state, roots, (names, directories)) = tokio::task::spawn_blocking(move || {
        let mut state = Query {
            files: vec![],
            visited: HashSet::new(),
            go_module: None,
            by_name: HashMap::new(),
            scan,
            signal,
        };
        hits.sort_by(|a, b| a.relative_path().cmp(b.relative_path()));
        prioritize_candidates(&mut hits, &query);
        // Globs select roots. Other files are still needed to prove bindings.
        hits.sort_by_key(|h| !filter.matches_path(h.relative_path()));
        state.load(hits)?;
        let roots = state.select(&symbol, &filter)?;
        state.read_go_module()?;
        let names = if direction == Direction::Out {
            state.outgoing_names(&roots)
        } else {
            (BTreeSet::new(), None)
        };
        Ok::<_, EngineError>((state, roots, names))
    })
    .await
    .map_err(|e| worker_error(&e))??;
    // Discover unresolved callees in one additional pass pinned to the same commit.
    let more = if names.is_empty() {
        vec![]
    } else if state.scan.visited >= MAX_FILES {
        state.scan.incomplete = true;
        vec![]
    } else {
        request.revision = state
            .scan
            .revision_tree
            .as_ref()
            .map(|tree| tree.commit_id());
        request.patterns = names.into_iter().collect();
        request.options.matching.word_regexp = request
            .patterns
            .iter()
            .all(|s| s.chars().all(|c| c.is_alphanumeric() || c == '_'));
        request.options.matching.max_count = Some(1);
        let reply = pattern.search(&root, &request).await?;
        state.scan.incomplete |= reply.diagnostics.skipped_non_utf8_paths.is_some();
        let mut hits = reply.matches;
        if let Some(dirs) = directories {
            hits.retain(|h| {
                h.relative_path().extension().is_some_and(|ext| ext == "go")
                    && h.relative_path()
                        .parent()
                        .is_some_and(|dir| dirs.contains(dir))
            });
        }
        hits.sort_by(|a, b| a.relative_path().cmp(b.relative_path()));
        hits
    };
    let limit = options.limit.unwrap_or(20);
    tokio::task::spawn_blocking(move || {
        state.load(more)?;
        state.finish(&roots, direction, limit)
    })
    .await
    .map_err(|e| worker_error(&e))?
}

fn worker_error(error: &tokio::task::JoinError) -> EngineError {
    EngineError::internal(format!("call lookup worker failed: {error}"))
}
