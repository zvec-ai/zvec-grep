//! Exact symbol lookup in source files, without an index or storage.
//!
//! Full and Lite share candidate collection, ranking, and source-scan budgets.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    io::Read,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{
    lookup::{
        compare_symbols, describe_symbol, dotted_symbol, lexical_scope, split_symbol,
        validate_symbol,
    },
    preview,
    rust_modules::{file_module, is_crate_root},
    symbols::SymbolDefinition,
};
use crate::{
    EngineError, EngineResult,
    domain::{
        CodeMetadata, Content, EntityMetadata, FileFormat, Language, SymbolType, formats_for_path,
    },
    extraction::{
        ChunkOptions, TextSource, extract, rust_file_modules, supports_symbol_extraction,
    },
    utils::decode_text,
};

/// Default number of source locations returned by a definition lookup.
pub const DEFAULT_DEFINITION_LIMIT: usize = 10;
/// Maximum number of source locations returned by a definition lookup.
pub const MAX_DEFINITION_LIMIT: usize = 50;

/// Controls source output independently of the number of locations.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DefinitionPreview {
    None,
    #[default]
    Short,
    Full,
}

/// Shared lookup options for indexed and source-only definition queries.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DefinitionOptions {
    /// Exact name or qualification such as `scope::name`, `scope.name` or `::name`.
    pub symbol: String,
    /// Ordered workspace-relative glob rules.
    pub globs: Vec<crate::domain::GlobRule>,
    /// Maximum number of returned locations.
    pub limit: Option<usize>,
    /// Include bounded snippets, complete entities within budget, or signatures only.
    pub preview: DefinitionPreview,
}

impl DefinitionOptions {
    /// Validate options before opening a workspace or collecting candidates.
    ///
    /// # Errors
    /// Returns an invalid-argument error for malformed symbols, globs or limits.
    pub fn validate(&self) -> EngineResult<()> {
        validate_symbol(&self.symbol, &self.globs)?;
        if self
            .limit
            .is_some_and(|limit| !(1..=MAX_DEFINITION_LIMIT).contains(&limit))
        {
            return Err(EngineError::invalid_argument(format!(
                "definition limit must be between 1 and {MAX_DEFINITION_LIMIT}"
            )));
        }
        Ok(())
    }
}

fn resolve_definition_root(root: Option<&Path>) -> EngineResult<PathBuf> {
    let path = match root {
        Some(path) => path.to_path_buf(),
        None => std::env::current_dir()
            .map_err(|error| EngineError::from_io("resolve current directory", &error))?,
    };
    let root = path.canonicalize().map_err(|error| {
        EngineError::from_io(format!("resolve directory '{}'", path.display()), &error)
    })?;
    if !root.is_dir() {
        return Err(EngineError::invalid_argument(format!(
            "path must be a directory: {}",
            root.display()
        )));
    }
    Ok(root)
}

struct DefinitionCandidate {
    absolute_path: PathBuf,
    relative_path: PathBuf,
    content: String,
}

/// Source from the same entity as the reported location.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DefinitionSource {
    Complete(String),
    /// A prefix ending at a line boundary.
    Truncated(String),
    /// The first line or complete entity exceeded its byte budget.
    Omitted,
}

/// One exact source location, which can be a body or a declaration.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionMatch {
    #[serde(flatten)]
    pub symbol: SymbolDefinition,
    pub declaration: bool,
    pub signature: Option<String>,
    pub source: Option<DefinitionSource>,
}

/// The exact source locations found for a symbol lookup.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionResult {
    pub matches: Vec<DefinitionMatch>,
    /// Locations and source came from the stored snapshot.
    pub indexed: bool,
    /// Whether additional matches were omitted by the limit.
    pub truncated: bool,
    /// The on-demand scan could not inspect every candidate within its budget.
    #[serde(default)]
    pub scan_incomplete: bool,
}

const MAX_FILES: usize = 128;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Find exact definitions under `root`, or under the current directory if omitted.
///
/// # Errors
/// Returns invalid input, filesystem, parsing or cancellation errors.
pub fn search_definitions(
    root: Option<&Path>,
    options: &DefinitionOptions,
    threads: Option<usize>,
    cancelled: impl Fn() -> bool + Sync,
) -> EngineResult<DefinitionResult> {
    options.validate()?;
    check_cancelled(&cancelled)?;
    let root = resolve_definition_root(root)?;
    let symbol = options.symbol.trim();
    let literal = split_symbol(symbol);
    let dotted = dotted_symbol(symbol, &literal.0);
    let name = &dotted.as_ref().unwrap_or(&literal).0;
    let mut query = zg_pattern::PatternQuery::new(name.clone());
    query.options.search.case = zg_pattern::CaseMode::Sensitive;
    query.options.search.fixed_strings = true;
    if name.chars().all(|ch| ch.is_alphanumeric() || ch == '_') {
        query.options.search.boundary = Some(zg_pattern::BoundaryMode::Word);
    }
    query.options.globs = options
        .globs
        .iter()
        .map(|rule| (rule.pattern.clone(), rule.case_insensitive))
        .collect();
    if let Some(threads) = threads {
        query.options.threads = threads;
    }
    // An import or a use can precede the definition in the same file.
    query.max_hits_per_file = Some(2);
    let hits =
        zg_pattern::search_source(&root, query, &cancelled, |bytes| decode_text(bytes, true));
    check_cancelled(&cancelled)?;
    let candidates = hits
        .map_err(|error| {
            let message = format!("search source candidates: {error:#}");
            error.downcast_ref::<std::io::Error>().map_or_else(
                || EngineError::storage_failure(&message),
                |source| EngineError::from_io("search source candidates", source),
            )
        })?
        .into_iter()
        .map(|hit| DefinitionCandidate {
            absolute_path: root.join(&hit.path),
            relative_path: hit.path,
            content: String::from_utf8_lossy(&hit.content).into_owned(),
        })
        .collect();
    let mut result = scan(candidates, &root, options, &cancelled)?;
    preview::apply_budget(&mut result.matches, options.preview);
    Ok(result)
}

fn scan(
    candidates: Vec<DefinitionCandidate>,
    root: &Path,
    options: &DefinitionOptions,
    cancelled: &impl Fn() -> bool,
) -> EngineResult<DefinitionResult> {
    let symbol = options.symbol.trim().to_owned();
    let literal = split_symbol(&symbol);
    let dotted = dotted_symbol(&symbol, &literal.0);
    let mut files = candidates;
    let mut scan = SourceScan {
        root: root.to_owned(),
        incomplete: false,
        visited: 0,
        bytes: Vec::new(),
        modules: HashMap::new(),
    };
    let limit = options.limit.unwrap_or(DEFAULT_DEFINITION_LIMIT);
    let mode = options.preview;
    files.retain(|file| supports_symbol_extraction(&formats_for_path(&file.relative_path)));
    prioritize_candidates(&mut files, dotted.as_ref().unwrap_or(&literal));
    let mut matches = Vec::new();
    let mut qualified = Vec::new();
    let mut relative = Vec::new();

    for file in files {
        check_cancelled(cancelled)?;
        if scan.visited == MAX_FILES {
            scan.incomplete = true;
            break;
        }
        let Some(text) = scan.read(&file.absolute_path)? else {
            continue;
        };
        let formats = formats_for_path(&file.relative_path);
        // Qt translation catalogs also use .ts. Parsing their XML as
        // TypeScript produces costly error recovery and spurious symbols.
        if formats.contains(&FileFormat::TypeScript) && text.trim_start().starts_with("<?xml") {
            continue;
        }
        let source = TextSource {
            relative_path: &file.relative_path,
            formats: &formats,
            text: &text,
        };
        for entity in extract(source, ChunkOptions::default())? {
            let Some(EntityMetadata::Code(code)) = entity.metadata else {
                continue;
            };
            let out = if scan.is_match(&file.relative_path, &code, &literal)? {
                &mut matches
            } else if let Some(query) = &dotted
                && scan.is_match(&file.relative_path, &code, query)?
            {
                &mut qualified
            } else if matches_relative_cpp(&code, &symbol) {
                &mut relative
            } else {
                continue;
            };
            if let Some(symbol) = describe_symbol(&code, &file.relative_path, &entity.source_range)
            {
                insert_match(out, limit, symbol, code, &entity.content, mode);
            }
        }
    }
    check_cancelled(&cancelled)?;
    let matches = [matches, qualified, relative]
        .into_iter()
        .find(|group| !group.is_empty())
        .unwrap_or_default();
    let truncated = matches.len() > limit;
    let matches = matches
        .into_iter()
        .take(limit)
        .map(|(_, item)| item)
        .collect();
    Ok(DefinitionResult {
        matches,
        indexed: false,
        truncated,
        scan_incomplete: scan.incomplete,
    })
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> EngineResult<()> {
    if cancelled() {
        return Err(EngineError::cancelled("definition lookup was cancelled"));
    }
    Ok(())
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
pub enum DefinitionRank {
    Definition,
    Implementation,
    Declaration,
}

#[must_use]
pub fn definition_rank(code: &CodeMetadata) -> DefinitionRank {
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

// Only fall back from Type::method to a namespace-qualified C++ function.
// Absolute queries and explicit namespace paths must match in full.
#[must_use]
pub fn matches_relative_cpp(code: &CodeMetadata, symbol: &str) -> bool {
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

#[must_use]
pub fn matches_scope(code: &CodeMetadata, scope: &str) -> bool {
    let lexical = lexical_scope(code);
    if lexical == scope {
        return true;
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

// Keep one extra location to detect truncation. A later body can outrank a declaration.
fn insert_match(
    matches: &mut Vec<(DefinitionRank, DefinitionMatch)>,
    limit: usize,
    symbol: SymbolDefinition,
    code: CodeMetadata,
    content: &Content,
    mode: DefinitionPreview,
) {
    let rank = definition_rank(&code);
    let position = matches.partition_point(|(other, item)| {
        other
            .cmp(&rank)
            .then_with(|| compare_symbols(&item.symbol, &symbol))
            .is_le()
    });
    if position > limit {
        return;
    }
    let item = DefinitionMatch {
        symbol,
        declaration: code.is_declaration,
        signature: code.signature,
        source: preview::capture(mode, code.is_declaration, content),
    };
    matches.insert(position, (rank, item));
    matches.truncate(limit + 1);
}

struct SourceScan {
    root: PathBuf,
    visited: usize,
    bytes: Vec<u8>,
    incomplete: bool,
    modules: HashMap<PathBuf, HashSet<String>>,
}

impl SourceScan {
    fn read(&mut self, path: &Path) -> EngineResult<Option<Cow<'_, str>>> {
        if self.visited == MAX_FILES {
            self.incomplete = true;
            return Ok(None);
        }
        self.visited += 1;
        self.bytes.clear();
        std::fs::File::open(path)
            .and_then(|input| input.take(MAX_FILE_BYTES + 1).read_to_end(&mut self.bytes))
            .map_err(|error| EngineError::from_io(format!("reading {}", path.display()), &error))?;
        let text = if self.bytes.len() as u64 <= MAX_FILE_BYTES {
            decode_text(&self.bytes, true)
        } else {
            None
        };
        self.incomplete |= text.is_none();
        Ok(text)
    }

    fn is_match(
        &mut self,
        file: &Path,
        code: &CodeMetadata,
        (name, scope): &(String, Option<String>),
    ) -> EngineResult<bool> {
        if code.symbol_name.as_ref() != Some(name) {
            return Ok(false);
        }
        let Some(scope) = scope else {
            return Ok(true);
        };
        if matches_scope(code, scope) {
            return Ok(true);
        }
        let Some(module) = file_module(code, scope) else {
            return Ok(false);
        };
        self.matches_module(file, module)
    }

    fn matches_module(&mut self, file: &Path, module: &str) -> EngineResult<bool> {
        if module.is_empty() {
            return Ok(is_crate_root(file));
        }

        // Verify every component against the candidate before using it as a path.
        let mut base = if file.ends_with("mod.rs") {
            file.parent().expect("module parent").to_owned()
        } else {
            file.with_extension("")
        };
        for name in module.rsplit("::") {
            if base.file_name().is_none_or(|part| part != name) {
                return Ok(false);
            }
            base.pop();
        }
        let mut owners = [base.join("lib.rs"), base.join("main.rs")];
        let mut pending = String::new();
        for name in module.split("::") {
            base.push(name);
            if !pending.is_empty() {
                pending.push_str("::");
            }
            pending.push_str(name);
            // An inline parent keeps its children in the same declaring file.
            if self.declares(&owners[0], &pending)? || self.declares(&owners[1], &pending)? {
                pending.clear();
                owners = [base.with_extension("rs"), base.join("mod.rs")];
            }
        }
        Ok(pending.is_empty())
    }

    fn declares(&mut self, owner: &Path, module: &str) -> EngineResult<bool> {
        if let Some(names) = self.modules.get(owner) {
            return Ok(names.contains(module));
        }
        // A parent may not mention the target symbol or match its glob. Read
        // it only to verify ownership, within the same file and byte limits.
        let path = self.root.join(owner);
        let mut names = HashSet::new();
        let regular = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata.is_file(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                return Err(EngineError::from_io(
                    format!("reading {}", path.display()),
                    &e,
                ));
            }
        };
        if regular && let Some(text) = self.read(&path)? {
            names = rust_file_modules(&text)?;
        }
        let declared = names.contains(module);
        self.modules.insert(owner.to_owned(), names);
        Ok(declared)
    }
}

// Common names can match thousands of uses before their definition in path order.
// Hints change which files get parsed, never which entities qualify as definitions.
fn prioritize_candidates(
    files: &mut Vec<DefinitionCandidate>,
    (name, scope): &(String, Option<String>),
) {
    // Lexical results are ordered by path and position. Keep one hint per file.
    files.dedup_by(|later, first| {
        if later.relative_path != first.relative_path {
            return false;
        }
        if looks_like_declaration(&later.content, name) {
            std::mem::swap(first, later);
        }
        true
    });
    if files.len() <= MAX_FILES {
        return;
    }
    let normalize = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let symbol = normalize(name);
    let owner = scope
        .as_deref()
        .and_then(|s| s.rsplit("::").next())
        .map(normalize);
    files.sort_by_cached_key(|file| {
        let stem = file
            .relative_path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(normalize);
        let named = stem.is_some_and(|stem| stem == symbol || owner.as_ref() == Some(&stem));
        (!named, !looks_like_declaration(&file.content, name))
    });
}

fn looks_like_declaration(line: &str, name: &str) -> bool {
    let Some((before, after)) = line.split_once(name) else {
        return false;
    };
    matches!(
        before.split_whitespace().next_back(),
        Some(
            "class"
                | "struct"
                | "interface"
                | "enum"
                | "trait"
                | "type"
                | "fn"
                | "def"
                | "function"
                | "func"
                | "void"
        )
    ) || (before.ends_with(char::is_whitespace) && after.starts_with('(') && after.contains('{'))
}
