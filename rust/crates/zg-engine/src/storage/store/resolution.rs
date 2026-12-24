//! Per-operation resolver access; no store lock escapes these methods.
//!
//! The indexing service must recover unfinished files and retain its workspace
//! write lock from the first reference/candidate read through the last writeback.
//! Individual calls do not protect a resolution from intervening file updates.
//!
//! Entity names, ownership and paths are read from zvec, the canonical store;
//! graph.sqlite holds edges alone. One sweep reads them into
//! [`ResolutionSnapshot`] instead of maintaining duplicate SQLite tables, and
//! answers every writeback visibility check from that same snapshot: the
//! caller's workspace write lock freezes visibility for the whole sweep, so
//! re-reading endpoints from zvec per page would only repeat the snapshot.

use std::collections::{HashMap, HashSet};

use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::{IndexStore, StoreState, graph_disabled, graph_error};
use crate::{
    EngineError, EngineResult,
    domain::{
        FileFormat, FileId, FileIndexStatus, FileRecord, GraphEdgeKind, SymbolType, Visibility,
        formats_for_path,
    },
    storage::{
        graph::{
            DeclaredBinding, EntityRecord, ImportReference, NameIndexEntry, PendingRefPage,
            Resolution, ResolutionStats, parse_file_endpoint,
        },
        types::ResolutionCandidate,
    },
};

/// Resolver-facing state of one workspace instant, read from zvec.
///
/// A sweep builds this once and answers every name, ownership, path and
/// import-scope question from memory, so all of its rules reason over one
/// consistent view. Visibility keeps its contract: a name whose candidates
/// include an unfinished file stays hidden rather than resolving against a
/// partial snapshot.
#[derive(Default)]
pub(crate) struct ResolutionSnapshot {
    names: HashMap<String, Vec<NameIndexEntry>>,
    /// Names with any hidden candidate. The workspace writer freezes file
    /// visibility for this snapshot; checking every candidate on every lookup
    /// makes common names cost references × definitions instead of one check.
    hidden_names: HashSet<String>,
    records: HashMap<String, EntityRecord>,
    /// Owning file of every entity, metadata-bearing or not: writeback
    /// visibility must answer for any endpoint, not only named symbols.
    owners: HashMap<String, u32>,
    /// Package declared by each Java file (`""` for default package when
    /// recorded), used for cross-package accessibility checks.
    file_packages: HashMap<u32, String>,
    conditional_entities: HashSet<String>,
    paths: PathIndex,
    /// File-level module imports (`f{file_id}` targets).
    imports: HashMap<u32, Vec<u32>>,
    /// Entity-level imports (e.g. Java `import` / `import static`, Rust `use`),
    /// kept distinct so importing one entity does not expose unrelated siblings
    /// in the same file.
    imported_entities: HashMap<u32, Vec<String>>,
}

impl ResolutionSnapshot {
    pub(crate) fn is_conditional(&self, entity_id: &str) -> bool {
        self.conditional_entities.contains(entity_id)
    }

    /// Name-index hits for `name`, or `None` while any same-named entity's
    /// file is not currently Indexed. A hidden definition could change
    /// uniqueness, so the resolver defers instead of resolving. Bodyless
    /// C/C++ declarations stay in the set: which candidate they name depends
    /// on the reference's language, which only the resolver knows.
    pub(crate) fn lookup_candidates(&self, name: &str) -> Option<&[NameIndexEntry]> {
        let Some(candidates) = self.names.get(name) else {
            return Some(&[]);
        };
        (!self.hidden_names.contains(name)).then_some(candidates.as_slice())
    }

    /// Possible namespace declarations, including hidden candidates: namespace
    /// prefixes can block outer lookup but cannot by themselves prove a target.
    pub(crate) fn namespace_candidates(&self) -> impl Iterator<Item = &NameIndexEntry> {
        self.names
            .values()
            .flatten()
            .filter(|entry| entry.symbol_type == Some(SymbolType::Module))
    }

    /// The name-index record of one entity, when it has a symbol name.
    pub(crate) fn entity_record(&self, entity_id: &str) -> Option<&EntityRecord> {
        self.records.get(entity_id)
    }

    /// The workspace-relative path of one Indexed file, forward slashes on
    /// every platform. Hidden files have no path: their specifiers must not
    /// anchor imports.
    pub(crate) fn file_path(&self, file_id: u32) -> Option<&str> {
        self.paths
            .indexed_by_id
            .get(&file_id)
            .map(|file| file.path.as_str())
    }

    /// All formats the indexed file's name can represent (including shared headers).
    pub(crate) fn file_formats(&self, file_id: u32) -> Option<&[FileFormat]> {
        self.paths
            .indexed_by_id
            .get(&file_id)
            .map(|file| file.formats.as_slice())
    }

    /// Every Indexed file's `(file_id, relative_path)` in this snapshot.
    pub(crate) fn indexed_paths(&self) -> impl Iterator<Item = (u32, &str)> {
        self.paths
            .indexed_by_id
            .iter()
            .map(|(&id, path)| (id, path.path.as_str()))
    }

    /// The Indexed file owning `relative_path`, or `None` when absent or hidden.
    pub(crate) fn file_id_by_path(&self, path: &str) -> Option<u32> {
        self.paths.indexed_by_path.get(path).copied()
    }

    /// Whether the workspace snapshot contains a module rooted at `name`:
    /// a file matching one of the dot-prefixed `extensions`, or any path
    /// inside a directory named `name`. Files that are not yet Indexed count:
    /// an unfinished local module must not be classified as external.
    pub(crate) fn path_has_module(&self, name: &str, extensions: &[&str]) -> bool {
        if extensions
            .iter()
            .any(|extension| self.paths.known.contains(&format!("{name}{extension}")))
        {
            return true;
        }
        let directory = format!("{name}/");
        self.paths
            .known
            .iter()
            .any(|path| path.starts_with(&directory))
    }

    /// Package declared by a Java file (`""` for the default package), or
    /// `None` for non-Java files and legacy indexes lacking package metadata.
    pub(crate) fn file_package(&self, file_id: u32) -> Option<&str> {
        self.file_packages.get(&file_id).map(String::as_str)
    }

    /// Files whose resolved file-level module imports one Indexed file points
    /// at, deduplicated.
    pub(crate) fn imported_file_ids(&self, file_id: u32) -> &[u32] {
        if !self.paths.indexed.contains(&file_id) {
            return &[];
        }
        self.imports.get(&file_id).map_or(&[], Vec::as_slice)
    }

    /// Entity IDs whose resolved entity-level imports one Indexed file names,
    /// deduplicated.
    pub(crate) fn imported_entity_ids(&self, file_id: u32) -> &[String] {
        if !self.paths.indexed.contains(&file_id) {
            return &[];
        }
        self.imported_entities
            .get(&file_id)
            .map_or(&[], Vec::as_slice)
    }

    /// The Indexed file owning one endpoint, or `None` when the endpoint is
    /// absent or its file is hidden. File endpoints use only the canonical
    /// `f{file_id}` spelling, including files without entities, matching the
    /// zvec-backed visibility check this answers from the snapshot.
    pub(crate) fn visible_file_id(&self, endpoint: &str) -> Option<u32> {
        if let Some(file_id) = parse_file_endpoint(endpoint) {
            // Canonical spelling rejects leading zeros the parse would fold
            // away (`f01` is an entity ID, not file 1).
            let digits = &endpoint[1..];
            if digits == "0" || !digits.starts_with('0') {
                return self.paths.indexed.contains(&file_id).then_some(file_id);
            }
        }
        self.owners
            .get(endpoint)
            .copied()
            .filter(|file_id| self.paths.indexed.contains(file_id))
    }

    /// Whether the workspace holds a Python module of this name anywhere: a
    /// `name.py` at any depth, or a package directory named `name`. A module
    /// root the path rules do not know (a `pyproject` extra path) still counts,
    /// so this answers "does the name exist at all", not "can it be imported".
    pub(crate) fn has_python_module(&self, name: &str) -> bool {
        let file = format!("/{name}.py");
        let package = format!("/{name}/");
        self.paths.known.iter().any(|path| {
            path == &file[1..]
                || path.ends_with(&file)
                || path == &package[1..]
                || path.contains(&package)
        })
    }

    /// Whether any known workspace path sits at `base` or under it: the file
    /// itself with any extension, or a directory tree rooted there.
    pub(crate) fn has_path_under(&self, base: &str) -> bool {
        let directory = format!("{base}/");
        self.paths.known.iter().any(|path| {
            path == base
                || path.starts_with(&directory)
                // `./helper` names `helper.ts` as much as `helper/index.ts`.
                || path.rsplit_once('.').is_some_and(|(stem, _)| stem == base)
        })
    }
}

/// Path spellings of every file snapshot, partitioned by publication state.
#[derive(Default)]
struct PathIndex {
    /// IDs of files that finished indexing.
    indexed: HashSet<u32>,
    /// Path of every Indexed file, by ID.
    indexed_by_id: HashMap<u32, IndexedPath>,
    /// ID of every Indexed file, by path.
    indexed_by_path: HashMap<String, u32>,
    /// Path of every file snapshot, including unfinished ones.
    known: HashSet<String>,
}

struct IndexedPath {
    path: String,
    /// File formats of each candidate's file, read once per file instead of
    /// re-parsing the path for every reference that names the same symbol.
    formats: Vec<FileFormat>,
}

impl PathIndex {
    fn read(state: &StoreState) -> EngineResult<Self> {
        let mut index = Self::default();
        for file in state.files.list()? {
            let path = file
                .relative_path()
                .as_path()
                .to_string_lossy()
                .replace('\\', "/");
            if file.index_status().is_indexed() {
                let id = file.id().get();
                index.indexed.insert(id);
                index.indexed_by_id.insert(
                    id,
                    IndexedPath {
                        path: path.clone(),
                        formats: formats_for_path(std::path::Path::new(&path)),
                    },
                );
                index.indexed_by_path.insert(path.clone(), id);
            }
            index.known.insert(path);
        }
        Ok(index)
    }
}

/// The workspace name index: named entities by name, one record by ID, and
/// every metadata-bearing entity's owning file.
#[derive(Default)]
struct SymbolIndex {
    names: HashMap<String, Vec<NameIndexEntry>>,
    records: HashMap<String, EntityRecord>,
    owners: HashMap<String, u32>,
    file_packages: HashMap<u32, String>,
    conditional_entities: HashSet<String>,
}

impl SymbolIndex {
    fn read(state: &StoreState, signal: Option<&CancellationToken>) -> EngineResult<Self> {
        let mut index = Self::default();
        let mut java_parser: Option<tree_sitter::Parser> = None;
        for (entity_id, file_id, metadata) in state.entities.list_symbol_projection(signal)? {
            index.owners.insert(entity_id.clone(), file_id.get());
            // Unnamed entities cannot be referenced by name, so they stay out
            // of both views, matching the file graph's name index. Entities
            // without code metadata keep their ownership entry above.
            let Some(metadata) = metadata else {
                continue;
            };
            if metadata.is_conditional {
                index.conditional_entities.insert(entity_id.clone());
            }
            if let Some(package) = metadata.package.as_ref() {
                index
                    .file_packages
                    .entry(file_id.get())
                    .or_insert_with(|| package.clone());
            }
            let Some(ref name) = metadata.symbol_name else {
                continue;
            };
            let qualified_name = match &metadata.scope {
                Some(scope) => format!("{scope}::{name}"),
                None => name.clone(),
            };
            let arity = metadata.arity.and_then(|arity| u32::try_from(arity).ok());
            let entry = build_name_index_entry(
                &entity_id,
                file_id.get(),
                name,
                &qualified_name,
                arity,
                &metadata,
                &mut java_parser,
            );
            // An `export { local as exported }` clause publishes this
            // declaration under another name without the declaration spelling
            // it, so the index answers that name too: a call or import written
            // through it reaches this one entity.
            for exported in &metadata.exported_as {
                index
                    .names
                    .entry(exported.clone())
                    .or_default()
                    .push(NameIndexEntry {
                        is_exported: true,
                        ..entry.clone()
                    });
            }
            index.names.entry(name.clone()).or_default().push(entry);
            index.records.insert(
                entity_id.clone(),
                EntityRecord {
                    entity_id,
                    name: name.clone(),
                    qualified_name,
                    is_exported: metadata.is_exported,
                    arity,
                    is_declaration: metadata.is_declaration,
                },
            );
        }
        // Candidate order stays stable. The set stays whole, bodyless
        // declarations included: preferring a definition needs the reference's
        // language, and this index is shared by every language. The resolver
        // applies that preference per reference, after its language gate, over
        // candidates spelling the same qualified name.
        for candidates in index.names.values_mut() {
            candidates.sort_by(|left, right| left.entity_id.cmp(&right.entity_id));
        }
        Ok(index)
    }
}

/// Builds one in-memory [`NameIndexEntry`] from projected entity code metadata.
fn build_name_index_entry(
    entity_id: &str,
    file_id: u32,
    name: &str,
    qualified_name: &str,
    arity: Option<u32>,
    metadata: &crate::domain::CodeMetadata,
    java_parser: &mut Option<tree_sitter::Parser>,
) -> NameIndexEntry {
    let signature = metadata.signature.as_deref();
    let is_java = metadata
        .language
        .is_some_and(|language| language.as_str() == "java");
    let is_csharp = metadata
        .language
        .is_some_and(|language| language.as_str() == "csharp");
    NameIndexEntry {
        entity_id: entity_id.to_owned(),
        file_id,
        qualified_name: qualified_name.to_owned(),
        symbol_type: metadata.symbol_type,
        is_exported: metadata.is_exported,
        arity,
        is_declaration: metadata.is_declaration,
        is_constructor: (is_java
            && signature.is_some_and(|signature| java_constructor_signature(signature, name)))
            || (is_csharp
                && metadata.symbol_type == Some(SymbolType::Function)
                && signature
                    .is_some_and(|signature| csharp_constructor_signature(signature, name))),
        is_csharp_struct: is_csharp
            && metadata.declares_type
            && signature.is_some_and(csharp_struct_signature),
        is_partial: is_csharp
            && metadata.declares_type
            && signature.is_some_and(csharp_partial_signature),
        csharp_generic_arity: signature.filter(|_| is_csharp).and_then(|signature| {
            csharp_declared_generic_arity(
                signature,
                name,
                metadata.declares_type,
                metadata.symbol_type,
            )
        }),
        csharp_variable_arity: if is_csharp && arity.is_some() {
            signature.and_then(csharp_variable_arity)
        } else {
            None
        },
        java_varargs_min_arity: if is_java && arity.is_some() {
            signature.and_then(|signature| java_varargs_min_arity(signature, java_parser))
        } else {
            None
        },
        is_static: is_java && signature.is_some_and(java_is_static_signature),
        java_visibility: signature.filter(|_| is_java).map(java_signature_visibility),
        parameters: parameter_evidence(signature),
        package: metadata.package.clone(),
        has_internal_linkage: metadata.has_internal_linkage,
        declares_type: metadata.declares_type,
        alias_of: metadata.alias_of.clone(),
        object_members: metadata.object_members.clone(),
        overwritten_by: metadata.overwritten_by.clone(),
    }
}

/// The parameter list a signature states, normalized for comparison: the
/// function declarator's own parentheses, one uniform spelling for whitespace
/// and for the spacing around `*` and `&`, and each parameter's type only.
///
/// A trailing qualifier's parentheses — `noexcept(true)`, `throw(...)`,
/// `requires(...)` — are not the parameter list, and a list this function
/// cannot place returns `None`, so an entity without that evidence never
/// stands in for one that has it.
fn parameter_evidence(signature: Option<&str>) -> Option<String> {
    let signature = signature?;
    let (start, end) = outer_parameter_group(signature)?;
    let mut parameters = Vec::new();
    let mut depth = 0usize;
    let mut begin = start;
    for (offset, character) in signature[start..end].char_indices() {
        match character {
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parameters.push(normalize_parameter(&signature[begin..start + offset]));
                begin = start + offset + character.len_utf8();
            }
            _ => {}
        }
    }
    parameters.push(normalize_parameter(&signature[begin..end]));
    Some(parameters.join(","))
}

/// The span between the parentheses of the function declarator's parameter
/// list: `void f(int)` and `int g() const` both name their parameter list
/// there, `void operator()(int)` skips the operator's own empty pair, and
/// `void f(int) noexcept(true)` does not mistake the qualifier's parentheses
/// for the parameters.
///
/// The last group that a declarator can own wins, so a function-pointer
/// parameter or a template argument in the prefix cannot shadow it; a
/// signature whose only groups are qualifiers yields `None`, leaving the
/// declaration unpaired rather than guessed.
fn outer_parameter_group(signature: &str) -> Option<(usize, usize)> {
    let mut group = None;
    let mut depth = 0usize;
    let mut start = 0usize;
    for (offset, character) in signature.char_indices() {
        match character {
            '(' => {
                if depth == 0 {
                    start = offset;
                }
                depth += 1;
            }
            ')' if depth > 0 => {
                depth -= 1;
                if depth == 0
                    && declares_parameters(&signature[..start], &signature[start + 1..offset])
                {
                    group = Some((start + 1, offset));
                }
            }
            _ => {}
        }
    }
    group
}

/// Whether a C# type signature carries the `partial` modifier before its type
/// keyword (`class`, `struct`, `interface`, `record`).
fn csharp_partial_signature(signature: &str) -> bool {
    let mut bracket_depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut token = String::new();
    for ch in signature.chars().chain(std::iter::once(' ')) {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' && bracket_depth > 0 {
            in_string = true;
            continue;
        }
        if ch == '[' {
            bracket_depth += 1;
            continue;
        }
        if ch == ']' {
            bracket_depth = bracket_depth.saturating_sub(1);
            continue;
        }
        if bracket_depth > 0 {
            continue;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' {
            token.push(ch);
            continue;
        }
        if !token.is_empty() {
            if token == "partial" {
                return true;
            }
            if matches!(token.as_str(), "class" | "struct" | "interface" | "record") {
                return false;
            }
            token.clear();
        }
    }
    false
}

/// Skips leading whitespace and C# `[...]` attribute lists from `slice`.
fn skip_csharp_attributes(mut slice: &str) -> &str {
    loop {
        slice = slice.trim_start();
        if !slice.starts_with('[') {
            return slice;
        }
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        let mut end = None;
        for (offset, ch) in slice.char_indices() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }
            match ch {
                '"' => in_string = true,
                '[' => depth += 1,
                ']' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = Some(offset + ch.len_utf8());
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            return slice;
        };
        slice = &slice[end..];
    }
}

/// Whether a C# signature declares an instance constructor for `name`: optional
/// attributes and constructor modifiers followed directly by `name(...)` with
/// no return type. Immune to `: base(...)` / `: this(...)` initializers and
/// distinct from methods named after their enclosing class (`Item Item()`).
fn csharp_constructor_signature(signature: &str, name: &str) -> bool {
    let mut rest = skip_csharp_attributes(signature);
    loop {
        rest = rest.trim_start();
        if let Some(after) = [
            "public",
            "private",
            "protected",
            "internal",
            "unsafe",
            "extern",
            "partial",
        ]
        .into_iter()
        .find_map(|modifier| rest.strip_prefix(modifier))
        .filter(|after| after.is_empty() || after.starts_with(char::is_whitespace))
        {
            rest = after;
            continue;
        }
        break;
    }
    let rest = rest.strip_prefix('@').unwrap_or(rest);
    let Some(after_name) = rest.strip_prefix(name) else {
        return false;
    };
    after_name.trim_start().starts_with('(')
}

/// Counts top-level comma-separated items inside `<...>` starting at the
/// opening `<` of `slice`.
fn count_angle_items(slice: &str) -> Option<u32> {
    if !slice.starts_with('<') {
        return None;
    }
    let mut depth = 0usize;
    let mut commas = 0u32;
    let mut saw_content = false;
    for ch in slice.chars() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return saw_content.then_some(commas + 1);
                }
            }
            ',' if depth == 1 => commas += 1,
            c if depth == 1 && !c.is_whitespace() => saw_content = true,
            _ => {}
        }
    }
    None
}

/// Derives the generic type-parameter arity of a C# type declaration from its
/// signature (`class Cache` → `Some(0)`, `class Cache<T, U>` → `Some(2)`).
fn csharp_type_generic_arity(signature: &str, name: &str) -> Option<u32> {
    let slice = skip_csharp_attributes(signature);
    let mut depth = 0usize;
    let mut offset = 0usize;
    let bytes = slice.as_bytes();
    while offset < bytes.len() {
        let ch = slice[offset..].chars().next()?;
        match ch {
            '<' | '(' | '[' => {
                depth += 1;
                offset += ch.len_utf8();
            }
            '>' | ')' | ']' => {
                depth = depth.saturating_sub(1);
                offset += ch.len_utf8();
            }
            ':' | '{' if depth == 0 => break,
            c if depth == 0 && (c == '@' || c == '_' || c.is_alphabetic()) => {
                let start = offset;
                offset += c.len_utf8();
                while offset < bytes.len() {
                    let next = slice[offset..].chars().next()?;
                    if next == '_' || next.is_alphanumeric() {
                        offset += next.len_utf8();
                    } else {
                        break;
                    }
                }
                let token = &slice[start..offset];
                let normalized = token.strip_prefix('@').unwrap_or(token);
                if normalized == name {
                    let after = slice[offset..].trim_start();
                    if after.starts_with('<') {
                        return count_angle_items(after);
                    }
                    if after.is_empty()
                        || after.starts_with(['(', ':', '{', ';', '='])
                        || after.starts_with("where")
                    {
                        return Some(0);
                    }
                }
            }
            _ => offset += ch.len_utf8(),
        }
    }
    Some(0)
}

/// Locates the `(start_inside, end_inside)` byte span of a C# callable's
/// parameter list, stopping before `where`, `:`, `=>`, `{`, `;` so constructor
/// initializers (`: base(...)`) and constraints (`where T : new()`) are skipped
/// while tuple return types (`(int a, int b) Foo<T>(int x)`) still select the
/// final parameter list before the body.
fn csharp_parameter_span(signature: &str) -> Option<(usize, usize)> {
    let trimmed = skip_csharp_attributes(signature);
    let base = signature.len() - trimmed.len();
    let mut angle_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut paren_start = 0usize;
    let mut in_string = false;
    let mut in_char = false;
    let mut escaped = false;
    let mut last_group = None;
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = trimmed[i..].chars().next()?;
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if in_char {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_char = false;
            }
            i += ch.len_utf8();
            continue;
        }
        let top = angle_depth == 0 && bracket_depth == 0 && paren_depth == 0;
        if top {
            if ch == '{'
                || ch == ';'
                || (ch == ':'
                    && bytes.get(i + 1) != Some(&b':')
                    && i.checked_sub(1).and_then(|prev| bytes.get(prev)) != Some(&b':'))
            {
                break;
            }
            if trimmed[i..].starts_with("=>") {
                break;
            }
            if trimmed[i..].starts_with("where")
                && (i == 0
                    || trimmed[..i]
                        .chars()
                        .next_back()
                        .is_some_and(|prev| !prev.is_alphanumeric() && prev != '_'))
                && trimmed[i + 5..]
                    .chars()
                    .next()
                    .is_none_or(|next| !next.is_alphanumeric() && next != '_')
            {
                break;
            }
        }
        match ch {
            '"' => in_string = true,
            '\'' => in_char = true,
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            '<' if paren_depth == 0 && bracket_depth == 0 => angle_depth += 1,
            '>' if paren_depth == 0 && bracket_depth == 0 => {
                angle_depth = angle_depth.saturating_sub(1);
            }
            '(' if angle_depth == 0 && bracket_depth == 0 => {
                if paren_depth == 0 {
                    paren_start = i;
                }
                paren_depth += 1;
            }
            ')' if angle_depth == 0 && bracket_depth == 0 && paren_depth > 0 => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    last_group = Some((base + paren_start + 1, base + i));
                }
            }
            _ => {}
        }
        i += ch.len_utf8();
    }
    last_group
}

/// Derives the generic type-parameter arity of a C# method/local function from
/// its signature (`void Parse()` → `Some(0)`, `T Parse<T>()` → `Some(1)`).
fn csharp_function_generic_arity(signature: &str) -> Option<u32> {
    let (param_start, _) = csharp_parameter_span(signature)?;
    let before = signature[..param_start.saturating_sub(1)].trim_end();
    if !before.ends_with('>') {
        return Some(0);
    }
    let mut depth = 0usize;
    let mut open = None;
    for (offset, ch) in before.char_indices().rev() {
        match ch {
            '>' => depth += 1,
            '<' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    open = Some(offset);
                    break;
                }
            }
            _ => {}
        }
    }
    count_angle_items(&before[open?..])
}

fn csharp_struct_signature(signature: &str) -> bool {
    let mut words = skip_csharp_attributes(signature)
        .split_whitespace()
        .skip_while(|word| !matches!(*word, "class" | "record" | "struct" | "interface" | "enum"));
    matches!(
        (words.next(), words.next()),
        (Some("struct"), _) | (Some("record"), Some("struct"))
    )
}

fn csharp_declared_generic_arity(
    signature: &str,
    name: &str,
    declares_type: bool,
    kind: Option<SymbolType>,
) -> Option<u32> {
    if declares_type {
        csharp_type_generic_arity(signature, name)
    } else if kind == Some(SymbolType::Function) {
        csharp_function_generic_arity(signature)
    } else {
        None
    }
}

/// Required count when a C# signature declares optional parameters or a
/// trailing `params` array at the top level of its parameter list.
fn csharp_variable_arity(signature: &str) -> Option<(u32, bool)> {
    let (start, end) = csharp_parameter_span(signature)?;
    let params = &signature[start..end];
    let mut depth = 0usize;
    let mut in_string = false;
    let mut in_char = false;
    let mut escaped = false;
    let mut prev_was_at = false;
    let mut position = 0;
    let mut required = None;
    let mut token = String::new();
    for ch in params.chars().chain(std::iter::once(' ')) {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if in_char {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_char = false;
            }
            continue;
        }
        if depth == 0 && (ch.is_alphanumeric() || ch == '_') {
            token.push(ch);
            continue;
        }
        if !token.is_empty() {
            if token == "params" && !prev_was_at {
                return Some((required.unwrap_or(position), true));
            }
            token.clear();
            prev_was_at = false;
        }
        match ch {
            '"' => in_string = true,
            '\'' => in_char = true,
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            '=' if depth == 0 => {
                required.get_or_insert(position);
            }
            ',' if depth == 0 => position += 1,
            '@' if depth == 0 => prev_was_at = true,
            _ => prev_was_at = false,
        }
    }
    required.map(|count| (count, false))
}

/// Scans top-level identifier tokens in a Java declaration header (before its
/// parameter list or initializer), invoking `visit` for each token outside
/// annotations, generic brackets, and string/char literals.
fn scan_java_header_tokens(signature: &str, mut visit: impl FnMut(&str) -> bool) -> bool {
    let header_end = outer_parameter_group(signature)
        .map(|(start, _)| start.saturating_sub(1))
        .or_else(|| signature.find('='))
        .unwrap_or(signature.len());
    let header = &signature[..header_end];
    let mut depth = 0usize;
    let mut in_string = false;
    let mut in_char = false;
    let mut escaped = false;
    let mut token = String::new();
    for ch in header.chars().chain(std::iter::once(' ')) {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if in_char {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_char = false;
            }
            continue;
        }
        if depth == 0 && (ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$')) {
            token.push(ch);
            continue;
        }
        if !token.is_empty() {
            if visit(&token) {
                return true;
            }
            token.clear();
        }
        match ch {
            '"' => in_string = true,
            '\'' => in_char = true,
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// Whether a Java declaration signature carries the top-level `static` modifier
/// before its parameter list or initializer.
fn java_is_static_signature(signature: &str) -> bool {
    signature.contains("static") && scan_java_header_tokens(signature, |token| token == "static")
}

/// Declared access level of a Java signature (`Internal` represents default
/// package-private access).
fn java_signature_visibility(signature: &str) -> Visibility {
    let mut visibility = Visibility::Internal;
    scan_java_header_tokens(signature, |token| match token {
        "public" => {
            visibility = Visibility::Public;
            true
        }
        "protected" => {
            visibility = Visibility::Protected;
            true
        }
        "private" => {
            visibility = Visibility::Private;
            true
        }
        _ => false,
    });
    visibility
}

/// Minimum argument count when a Java method or constructor signature declares
/// a trailing varargs (`spread_parameter`), parsed via tree-sitter-java only
/// when the parameter list contains `...`. Returns `None` for fixed-arity
/// declarations.
fn java_varargs_min_arity(signature: &str, parser: &mut Option<tree_sitter::Parser>) -> Option<u8> {
    let (start, end) = outer_parameter_group(signature)?;
    let params = &signature[start..end];
    if !params.contains("...") {
        return None;
    }
    let parser = parser.get_or_insert_with(|| {
        let mut java = tree_sitter::Parser::new();
        java.set_language(&tree_sitter_java::LANGUAGE.into())
            .expect("Java grammar");
        java
    });
    let wrapped = format!("class C {{ void m({params}) {{}} }}");
    let tree = parser.parse(&wrapped, None)?;
    if tree.root_node().has_error() {
        return None;
    }
    let mut root_cursor = tree.root_node().walk();
    let class_decl = tree
        .root_node()
        .named_children(&mut root_cursor)
        .find(|node| node.kind() == "class_declaration")?;
    let body = class_decl.child_by_field_name("body")?;
    let mut body_cursor = body.walk();
    let method = body
        .named_children(&mut body_cursor)
        .find(|node| node.kind() == "method_declaration")?;
    let formal_parameters = method.child_by_field_name("parameters")?;
    let mut fixed = 0_u8;
    let mut has_spread = false;
    let mut param_cursor = formal_parameters.walk();
    for child in formal_parameters.named_children(&mut param_cursor) {
        match child.kind() {
            "formal_parameter" => fixed = fixed.checked_add(1)?,
            "spread_parameter" => has_spread = true,
            _ => {}
        }
    }
    has_spread.then_some(fixed)
}

/// Constructors have no return type. Skip annotations, visibility and generic
/// parameters before the class name; `void X()` is a method, not X's constructor.
fn java_constructor_signature(signature: &str, name: &str) -> bool {
    let Some((start, _)) = outer_parameter_group(signature) else {
        return false;
    };
    let Some(mut prefix) = signature[..start - 1].trim().strip_suffix(name) else {
        return false;
    };
    loop {
        prefix = prefix.trim();
        if prefix.is_empty() {
            return true;
        }
        if let Some(rest) = ["public", "protected", "private"]
            .into_iter()
            .find_map(|modifier| prefix.strip_prefix(modifier))
            .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            prefix = rest;
            continue;
        }
        if let Some(annotation) = prefix.strip_prefix('@') {
            prefix = annotation
                .trim_start_matches(|c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '.'));
            if !prefix.starts_with('(') {
                continue;
            }
        }
        let (open, close) = match prefix.chars().next() {
            Some('(') => ('(', ')'),
            Some('<') => ('<', '>'),
            _ => return false,
        };
        let mut depth = 0usize;
        let end = prefix.char_indices().find_map(|(offset, c)| {
            if c == open {
                depth += 1;
            } else if c == close {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(offset + c.len_utf8());
                }
            }
            None
        });
        let Some(end) = end else { return false };
        prefix = &prefix[end..];
    }
}

/// Whether the text before a parenthesis and its body spell a function
/// declarator's parameter list rather than a trailing qualifier.
///
/// A qualifier keyword never does. An empty body belongs to the function only
/// when the text before it ends with its name; `operator()`'s own pair does
/// not, which is what makes `operator()(int)` read one parameter.
fn declares_parameters(preceding: &str, body: &str) -> bool {
    let Some(word) = preceding.split_whitespace().last() else {
        return false;
    };
    if matches!(
        word,
        "noexcept"
            | "throw"
            | "requires"
            | "decltype"
            | "alignas"
            | "sizeof"
            | "if"
            | "for"
            | "while"
            | "switch"
            | "catch"
            | "static_assert"
            | "__attribute__"
            | "__declspec"
    ) {
        return false;
    }
    !body.trim().is_empty() || word != "operator"
}

/// One parameter without its default argument, without the name it
/// establishes, whitespace collapsed, and pointer/reference spacing made
/// uniform: `const char * value`, `const char* value` and `const char*` all
/// read `const char*`, and `int count = 0` reads `int`, because a header may
/// state a default or omit the name the definition carries.
fn normalize_parameter(parameter: &str) -> String {
    let parameter = parameter.split('=').next().unwrap_or(parameter);
    let collapsed = parameter.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut normalized = String::with_capacity(collapsed.len());
    let mut characters = collapsed.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            ' ' => {
                if normalized.ends_with(['*', '&']) {
                    // Keep the space that separates a pointer from the name
                    // it declares; drop the one before the `*` itself.
                    if characters
                        .peek()
                        .is_some_and(|next| next.is_alphanumeric() || *next == '_')
                    {
                        normalized.push(' ');
                    }
                } else if !normalized.is_empty() && !normalized.ends_with(' ') {
                    normalized.push(' ');
                }
            }
            '*' | '&' => {
                while normalized.ends_with(' ') {
                    normalized.pop();
                }
                normalized.push(character);
                // `char *value` glues the name to the pointer; the space that
                // a name cannot be read without is restored here so the name
                // stays separable on both spellings.
                if characters
                    .peek()
                    .is_some_and(|next| next.is_alphanumeric() || *next == '_')
                {
                    normalized.push(' ');
                }
            }
            _ => normalized.push(character),
        }
    }
    strip_parameter_name(normalized)
}

/// One parameter's type, with the declarator name it establishes removed:
/// `int value` reads `int`, `const char* path` reads `const char*`, and
/// `Token value` reads `Token`.
///
/// The trailing identifier comes off only when the prefix before it leaves no
/// room for the type. `unsigned long` and `struct Foo` keep every word, because
/// reading `long` or `Foo` as a name would merge two different parameters.
/// `const Foo` keeps its own too: a qualifier leaves the type open, so `Foo` is
/// the type of an unnamed parameter, and reading it as a name would merge
/// `const Foo` with `const Bar`.
fn strip_parameter_name(parameter: String) -> String {
    let Some((head, tail)) = parameter.rsplit_once(' ') else {
        return parameter;
    };
    if !is_parameter_name(tail) || leaves_type_open(head) {
        return parameter;
    }
    head.to_owned()
}

/// Whether the token before a trailing identifier leaves the type open, which
/// makes that identifier part of the type rather than the parameter's name.
///
/// A cv qualifier or an elaborated type specifier cannot be followed by a name
/// without a type in between, so `const Foo` and `struct Foo` are complete
/// unnamed types and `const Bar` beside them names a different one. A language
/// that spells `name: Type` puts its name first, so the trailing word there is
/// the type. Every other prefix establishes a name, including a bare type:
/// `int count`, `const char* path`, `Token value` and `uint32_t input` all name
/// their parameter, and the unnamed `Token` keeps its single word so the two
/// spellings still pair.
fn leaves_type_open(prefix: &str) -> bool {
    let last = prefix.rsplit(' ').next().unwrap_or(prefix);
    last.ends_with(':')
        || matches!(
            last,
            "const" | "volatile" | "struct" | "class" | "enum" | "union" | "typename"
        )
}

/// Whether a token can be a parameter's name rather than part of its type.
fn is_parameter_name(token: &str) -> bool {
    let mut characters = token.chars();
    characters
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_')
        && characters.all(|character| character.is_alphanumeric() || character == '_')
        && !matches!(
            token,
            "auto"
                | "bool"
                | "char"
                | "char8_t"
                | "char16_t"
                | "char32_t"
                | "class"
                | "const"
                | "double"
                | "enum"
                | "float"
                | "int"
                | "long"
                | "register"
                | "restrict"
                | "short"
                | "signed"
                | "size_t"
                | "struct"
                | "typename"
                | "union"
                | "unsigned"
                | "void"
                | "volatile"
                | "wchar_t"
        )
}

struct ImportScopes {
    files: HashMap<u32, Vec<u32>>,
    entities: HashMap<u32, Vec<String>>,
}

/// File-level (`f{file_id}`) and entity-level resolved imports of each file,
/// deduplicated. Keeping entity targets separate prevents an entity import
/// (such as Java `import p.B;` or Rust `use crate::b::Foo;`) from exposing
/// unrelated definitions in `B`'s file during bare-name resolution.
fn import_scopes(
    state: &StoreState,
    owners: &HashMap<String, u32>,
    indexed: &HashSet<u32>,
) -> EngineResult<ImportScopes> {
    let mut files: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut entities: HashMap<u32, Vec<String>> = HashMap::new();
    for (file_id, target) in graph(state)?.resolved_imports().map_err(graph_error)? {
        if let Some(target_file) = parse_file_endpoint(&target) {
            if !indexed.contains(&target_file) {
                continue;
            }
            let targets = files.entry(file_id).or_default();
            if !targets.contains(&target_file) {
                targets.push(target_file);
            }
        } else if owners
            .get(&target)
            .is_some_and(|owner_file| indexed.contains(owner_file))
        {
            let targets = entities.entry(file_id).or_default();
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }
    Ok(ImportScopes { files, entities })
}

impl IndexStore {
    /// One consistent read of every resolver input that lives outside the
    /// graph. Build it once per sweep; writeback revalidates visibility
    /// against this same snapshot. The entity projection dominates the read
    /// and honors `signal`, so a pass cancelled while the snapshot builds
    /// returns the cancellation instead of filling an index it will discard.
    pub(crate) fn resolution_snapshot(
        &self,
        signal: Option<&CancellationToken>,
    ) -> EngineResult<ResolutionSnapshot> {
        self.read(|state| {
            let paths = PathIndex::read(state)?;
            let symbols = SymbolIndex::read(state, signal)?;
            let hidden_names = symbols
                .names
                .iter()
                .filter(|(_, candidates)| {
                    candidates
                        .iter()
                        .any(|candidate| !paths.indexed.contains(&candidate.file_id))
                })
                .map(|(name, _)| name.clone())
                .collect();
            let scopes = import_scopes(state, &symbols.owners, &paths.indexed)?;
            Ok(ResolutionSnapshot {
                names: symbols.names,
                hidden_names,
                records: symbols.records,
                owners: symbols.owners,
                file_packages: symbols.file_packages,
                conditional_entities: symbols.conditional_entities,
                paths,
                imports: scopes.files,
                imported_entities: scopes.entities,
            })
        })
    }

    /// Refreshes `snapshot.imports` and `snapshot.imported_entities` from
    /// committed `resolved` import edges without re-reading canonical symbols
    /// from zvec. Called after Phase 1 resolves pending `imports` so Phase 2
    /// (inheritance) and Phase 3 (calls) observe newly bound file and entity
    /// import scopes in the same sweep.
    pub(crate) fn refresh_snapshot_imports(
        &self,
        snapshot: &mut ResolutionSnapshot,
    ) -> EngineResult<()> {
        let scopes =
            self.read(|state| import_scopes(state, &snapshot.owners, &snapshot.paths.indexed))?;
        snapshot.imports = scopes.files;
        snapshot.imported_entities = scopes.entities;
        Ok(())
    }

    /// Read one bounded page of pending refs of `kind`, hiding refs whose
    /// source file is not Indexed.
    pub(crate) fn list_pending_refs_by_kind(
        &self,
        kind: GraphEdgeKind,
        limit: usize,
        cursor: i64,
        snapshot: &ResolutionSnapshot,
    ) -> EngineResult<PendingRefPage> {
        self.write(|state| {
            let mut page = state
                .graph
                .as_ref()
                .map_err(|_| graph_disabled())?
                .list_pending_refs_by_kind(kind, limit, cursor)
                .map_err(graph_error)?;
            page.refs
                .retain(|r| snapshot.visible_file_id(&r.reference.owner_id) == Some(r.file_id));
            Ok(page)
        })
    }

    /// Read one bounded page of pending refs outside the dependency phases
    /// (`imports`, `extends`, `implements`), hiding refs whose source file is
    /// not Indexed.
    pub(crate) fn list_pending_refs_excluding_dependency_kinds(
        &self,
        limit: usize,
        cursor: i64,
        snapshot: &ResolutionSnapshot,
    ) -> EngineResult<PendingRefPage> {
        self.write(|state| {
            let mut page = state
                .graph
                .as_ref()
                .map_err(|_| graph_disabled())?
                .list_pending_refs_excluding_dependency_kinds(limit, cursor)
                .map_err(graph_error)?;
            page.refs
                .retain(|r| snapshot.visible_file_id(&r.reference.owner_id) == Some(r.file_id));
            Ok(page)
        })
    }

    /// Read one bounded page, hiding refs whose source file is not Indexed.
    /// A filtered-out page may be empty while `next_cursor` still advances.
    /// Visibility is answered from the sweep's snapshot: the caller's
    /// workspace write lock keeps it current for the whole pass.
    /// Requires writable storage and the outer workspace write lock.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn list_pending_refs(
        &self,
        limit: usize,
        cursor: i64,
        snapshot: &ResolutionSnapshot,
    ) -> EngineResult<PendingRefPage> {
        self.write(|state| {
            let mut page = state
                .graph
                .as_ref()
                .map_err(|_| graph_disabled())?
                .list_pending_refs(limit, cursor)
                .map_err(graph_error)?;
            page.refs
                .retain(|r| snapshot.visible_file_id(&r.reference.owner_id) == Some(r.file_id));
            Ok(page)
        })
    }

    /// Return every visible exact-name definition, deduplicated across fragments/models.
    /// The resolver selects scope, language and other constraints from metadata.
    /// No search-result cap may be used to infer uniqueness.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn find_resolution_candidates(
        &self,
        name: &str,
    ) -> EngineResult<Vec<ResolutionCandidate>> {
        if name.trim().is_empty() {
            return Err(EngineError::invalid_argument(
                "reference name must not be empty",
            ));
        }
        self.read(|state| {
            let ids = state.fragments.find_symbol_entity_ids(name, None)?;
            let mut result = Vec::new();
            for batch in ids.chunks(128) {
                let mut metadata = state.entities.fetch_code_metadata(batch)?;
                let file_ids = metadata
                    .values()
                    .map(|(file_id, _)| *file_id)
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>();
                let files = state.files.fetch(&file_ids)?;
                for id in batch {
                    if let Some((file_id, metadata)) = metadata.remove(id)
                        && metadata.symbol_name.as_deref() == Some(name)
                        && let Some(file) = files.get(&file_id)
                        && file.index_status().is_indexed()
                    {
                        result.push(ResolutionCandidate {
                            entity_id: id.clone(),
                            file: file.clone(),
                            metadata,
                        });
                    }
                }
            }
            Ok(result)
        })
    }

    /// Recheck current pending rows and both endpoints before one atomic graph writeback.
    /// This catches missing/hidden endpoints, not changes to name uniqueness: callers
    /// must retain the outer workspace write lock throughout lookup and computation,
    /// which also keeps the snapshot's visibility answers current.
    pub(crate) fn apply_resolutions(
        &self,
        resolutions: &[Resolution],
        snapshot: &ResolutionSnapshot,
    ) -> EngineResult<ResolutionStats> {
        self.write(|state| {
            let ids = resolutions.iter().map(|r| r.ref_id).collect::<Vec<_>>();
            let refs = state
                .graph
                .as_ref()
                .map_err(|_| graph_disabled())?
                .get_pending_refs(&ids)
                .map_err(graph_error)?;
            let eligible = refs
                .iter()
                .filter(|r| snapshot.visible_file_id(&r.reference.owner_id) == Some(r.file_id))
                .map(|r| r.id)
                .collect::<HashSet<_>>();
            let valid = resolutions
                .iter()
                .filter(|r| {
                    eligible.contains(&r.ref_id) && snapshot.visible_file_id(&r.target_id).is_some()
                })
                .cloned()
                .collect::<Vec<_>>();
            let mut stats = state
                .graph
                .as_mut()
                .map_err(|_| graph_disabled())?
                .apply_resolutions(&valid)
                .map_err(graph_error)?;
            stats.stale += resolutions.len() - valid.len();
            Ok(stats)
        })
    }

    /// Import statements of one Indexed file, pending or resolved.
    pub(crate) fn import_references(&self, file_id: u32) -> EngineResult<Vec<ImportReference>> {
        self.read(|state| {
            if !is_indexed(state, file_id)? {
                return Ok(Vec::new());
            }
            graph(state)?
                .import_references(file_id)
                .map_err(graph_error)
        })
    }

    /// The preprocessor directives of one Indexed file, in source order.
    pub(crate) fn preprocessor_directives(
        &self,
        file_id: u32,
    ) -> EngineResult<Vec<crate::domain::PreprocessorDirective>> {
        self.read(|state| {
            if !is_indexed(state, file_id)? {
                return Ok(Vec::new());
            }
            graph(state)?
                .preprocessor_directives(file_id)
                .map_err(graph_error)
        })
    }

    /// Names of the bare calls one file still leaves pending, the watch set of
    /// the macro replay.
    pub(crate) fn pending_call_names(&self, file_id: u32) -> EngineResult<Vec<String>> {
        self.read(|state| {
            if !is_indexed(state, file_id)? {
                return Ok(Vec::new());
            }
            graph(state)?
                .pending_call_names(file_id)
                .map_err(graph_error)
        })
    }

    /// Type bindings one entity declares, the resolver's receiver evidence.
    pub(crate) fn declared_bindings(&self, owner_id: &str) -> EngineResult<Vec<DeclaredBinding>> {
        self.read(|state| {
            graph(state)?
                .declared_bindings(owner_id)
                .map_err(graph_error)
        })
    }

    /// Inheritance evidence of one class entity: the base entity IDs whose
    /// extends/implements edges have resolved, plus the base names still
    /// pending. The resolver merges both views against its snapshot, so a
    /// pending base name binds only when it is workspace-unique there.
    pub(crate) fn inheritance_bases(
        &self,
        entity_id: &str,
    ) -> EngineResult<(Vec<String>, Vec<String>)> {
        self.read(|state| {
            graph(state)?
                .inheritance_bases(entity_id)
                .map_err(graph_error)
        })
    }

    /// Direct parent entity containing `entity_id` via a `contains` edge.
    pub(crate) fn containing_entity(&self, entity_id: &str) -> EngineResult<Option<String>> {
        self.read(|state| {
            graph(state)?
                .containing_entity(entity_id)
                .map_err(graph_error)
        })
    }

    /// Reads one resolver-owned state entry persisted across sweeps.
    pub(crate) fn resolver_state(&self, key: &str) -> EngineResult<Option<String>> {
        self.read(|state| graph(state)?.resolver_state(key).map_err(graph_error))
    }

    /// Returns whether a full resolution sweep has completed since the most
    /// recent graph mutation, canonical file-store change, or requeue.
    pub(crate) fn has_completed_sweep(
        &self,
        cached_files_digest: Option<&str>,
        signal: Option<&CancellationToken>,
    ) -> EngineResult<bool> {
        self.read(|state| {
            let Ok(graph) = state.graph.as_ref() else {
                return Ok(true);
            };
            let computed;
            let files_digest = if let Some(digest) = cached_files_digest {
                digest
            } else {
                computed = files_watermark_digest(&state.files.list()?, signal)?;
                computed.as_str()
            };
            graph
                .has_completed_sweep_with_files_digest(files_digest)
                .map_err(graph_error)
        })
    }

    /// Persists that a full resolution sweep finished for the current graph
    /// and canonical file-store state, atomically updating or clearing one
    /// companion resolver-state entry.
    pub(crate) fn mark_sweep_complete_with_state(
        &self,
        companion: Option<(&str, Option<&str>)>,
        signal: Option<&CancellationToken>,
    ) -> EngineResult<()> {
        self.write(|state| {
            let files_digest = files_watermark_digest(&state.files.list()?, signal)?;
            let Ok(graph) = state.graph.as_mut() else {
                return Ok(());
            };
            graph
                .mark_sweep_complete_with_state(&files_digest, companion)
                .map_err(graph_error)
        })
    }

    /// Removes the sweep-completion marker so an interrupted sweep always
    /// resumes on the next pass.
    pub(crate) fn clear_sweep_complete(&self) -> EngineResult<()> {
        self.write(|state| {
            let Ok(graph) = state.graph.as_mut() else {
                return Ok(());
            };
            graph.clear_sweep_complete().map_err(graph_error)
        })
    }

    /// Atomically updates a language layout fingerprint, invalidates
    /// `sweep_complete`, and optionally requeues resolved/failed references for
    /// `language`.
    pub(crate) fn update_language_layout_state(
        &self,
        language: &str,
        key: &str,
        value: &str,
        requeue_language: bool,
    ) -> EngineResult<usize> {
        self.write(|state| {
            state
                .graph
                .as_mut()
                .map_err(|_| graph_disabled())?
                .update_language_layout_state(language, key, value, requeue_language)
                .map_err(graph_error)
        })
    }

    /// Deletes one resolver-owned state entry.
    pub(crate) fn delete_resolver_state(&self, key: &str) -> EngineResult<()> {
        self.write(|state| {
            state
                .graph
                .as_mut()
                .map_err(|_| graph_disabled())?
                .delete_resolver_state(key)
                .map_err(graph_error)
        })
    }
}

fn check_cancelled(signal: Option<&CancellationToken>) -> EngineResult<()> {
    if signal.is_some_and(CancellationToken::is_cancelled) {
        Err(EngineError::cancelled("indexing was cancelled"))
    } else {
        Ok(())
    }
}

/// Computes a deterministic SHA-256 digest over canonical file-store state
/// (file id, normalized path, indexing status, entity count, and content hash)
/// so an older binary replacing or clearing a file without emitting graph
/// edges or `zg_stale_names` still invalidates `sweep_complete`.
pub(crate) fn files_watermark_digest(
    files: &[FileRecord],
    signal: Option<&CancellationToken>,
) -> EngineResult<String> {
    check_cancelled(signal)?;
    let mut ordered: Vec<&FileRecord> = files.iter().collect();
    ordered.sort_by_key(|file| file.id().get());
    let mut hasher = Sha256::new();
    for file in ordered {
        check_cancelled(signal)?;
        hasher.update(file.id().get().to_le_bytes());
        let path = file
            .relative_path()
            .as_path()
            .to_string_lossy()
            .replace('\\', "/");
        hasher.update((path.len() as u64).to_le_bytes());
        hasher.update(path.as_bytes());
        let (status_tag, entity_count): (u8, u64) = match file.index_status() {
            FileIndexStatus::NotIndexed => (0, 0),
            FileIndexStatus::Indexed { entity_count, .. } => (1, *entity_count),
            FileIndexStatus::Skipped => (2, 0),
            FileIndexStatus::Deleting => (3, 0),
            FileIndexStatus::Failed { .. } => (4, 0),
        };
        hasher.update([status_tag]);
        hasher.update(entity_count.to_le_bytes());
        match file.snapshot().content_hash.as_deref() {
            Some(hash) => {
                hasher.update([1_u8]);
                hasher.update((hash.len() as u64).to_le_bytes());
                hasher.update(hash.as_bytes());
            }
            None => hasher.update([0_u8]),
        }
    }
    Ok(hex::encode(hasher.finalize()))
}

impl IndexStore {
    /// Terminate pending references whose specifier addresses no workspace
    /// module. Only visible rows change, so hidden files stay queued.
    pub(crate) fn apply_failures(
        &self,
        failures: &[i64],
        snapshot: &ResolutionSnapshot,
    ) -> EngineResult<usize> {
        self.write(|state| {
            let eligible = eligible_ref_ids(state, failures, snapshot)?;
            let valid = failures
                .iter()
                .filter(|id| eligible.contains(id))
                .copied()
                .collect::<Vec<_>>();
            state
                .graph
                .as_mut()
                .expect("writable graph")
                .apply_failures(&valid)
                .map_err(graph_error)
        })
    }

    /// Record ambiguity candidates for still-pending visible rows. Entries
    /// whose candidates are hidden are dropped: they describe a workspace the
    /// resolver could not see completely.
    pub(crate) fn record_candidates(
        &self,
        entries: &[(i64, Vec<String>)],
        snapshot: &ResolutionSnapshot,
    ) -> EngineResult<usize> {
        self.write(|state| {
            let ids = entries.iter().map(|(id, _)| *id).collect::<Vec<_>>();
            let eligible = eligible_ref_ids(state, &ids, snapshot)?;
            let valid = entries
                .iter()
                .filter(|(id, candidates)| {
                    eligible.contains(id)
                        && !candidates.is_empty()
                        && candidates
                            .iter()
                            .all(|id| snapshot.visible_file_id(id).is_some())
                })
                .map(|(id, candidates)| (*id, candidates.as_slice()))
                .collect::<Vec<_>>();
            state
                .graph
                .as_mut()
                .expect("writable graph")
                .record_candidates(&valid)
                .map_err(graph_error)
        })
    }
}

fn graph(state: &StoreState) -> EngineResult<&super::super::graph::SqliteGraphStorage> {
    state.graph.as_ref().map_err(|_| graph_disabled())
}

fn is_indexed(state: &StoreState, file_id: u32) -> EngineResult<bool> {
    let id = FileId::new(file_id);
    let mut files = state.files.fetch(&[id])?;
    Ok(files
        .remove(&id)
        .is_some_and(|file| file.index_status().is_indexed()))
}

/// Pending rows that still exist and whose owning file is Indexed.
fn eligible_ref_ids(
    state: &StoreState,
    ids: &[i64],
    snapshot: &ResolutionSnapshot,
) -> EngineResult<HashSet<i64>> {
    let refs = graph(state)?.get_pending_refs(ids).map_err(graph_error)?;
    Ok(refs
        .iter()
        .filter(|r| snapshot.visible_file_id(&r.reference.owner_id) == Some(r.file_id))
        .map(|r| r.id)
        .collect())
}

#[cfg(test)]
mod endpoint_visibility_tests {
    use super::ResolutionSnapshot;

    #[test]
    fn canonical_file_endpoints_do_not_require_entity_owners() {
        let mut snapshot = ResolutionSnapshot::default();
        snapshot.paths.indexed.extend([0, 1]);
        assert_eq!(snapshot.visible_file_id("f0"), Some(0));
        assert_eq!(snapshot.visible_file_id("f1"), Some(1));
        assert_eq!(snapshot.visible_file_id("f2"), None);
        assert_eq!(snapshot.visible_file_id("f00"), None);
        assert_eq!(snapshot.visible_file_id("f01"), None);
    }

    #[test]
    fn leading_zero_endpoints_use_entity_ownership_not_the_parsed_file() {
        let mut snapshot = ResolutionSnapshot::default();
        snapshot.paths.indexed.extend([1, 2]);
        assert_eq!(snapshot.visible_file_id("f01"), None);

        snapshot.owners.insert("f01".into(), 2);
        assert_eq!(snapshot.visible_file_id("f01"), Some(2));
        assert_eq!(snapshot.visible_file_id("f1"), Some(1));

        snapshot.paths.indexed.remove(&2);
        assert_eq!(snapshot.visible_file_id("f01"), None);
        assert_eq!(snapshot.visible_file_id("f1"), Some(1));
    }
}

#[cfg(test)]
mod parameter_evidence_tests {
    use super::parameter_evidence;

    fn evidence(signature: &str) -> String {
        parameter_evidence(Some(signature)).expect("signature states a parameter list")
    }

    #[test]
    fn trailing_qualifier_parentheses_are_not_the_parameter_list() {
        // `noexcept(true)` and `throw(...)` sit where a parameter list could
        // be; reading them would give two different overloads the same
        // parameters and let one stand in for the other.
        assert_eq!(
            evidence("void compute(const char*) noexcept(true);"),
            "const char*"
        );
        assert_eq!(evidence("void compute(int) noexcept(true) {}"), "int");
        assert_eq!(
            evidence("void compute(const char*) throw();"),
            "const char*"
        );
        assert_eq!(evidence("int f(int) requires (C<T>)"), "int");
        // An operator name's own empty pair precedes the parameters.
        assert_eq!(evidence("void operator()() const"), "");
        assert_eq!(evidence("void operator()(int) const"), "int");
    }

    #[test]
    fn pointer_and_reference_spacing_never_hides_the_type() {
        // A prototype may name the parameter or leave it out, and the
        // definition may spell the spacing differently; both sides must read
        // the same type.
        assert_eq!(
            evidence("void f(const char*);"),
            evidence("void f(const char* path);")
        );
        assert_eq!(
            evidence("void f(const char *);"),
            evidence("void f(const char *path);")
        );
        assert_eq!(
            evidence("void f(const char * value);"),
            evidence("void f(const char* value);")
        );
        assert_eq!(evidence("void f(char** argv);"), "char**");
        assert_eq!(
            evidence("void f(const std::string&);"),
            evidence("void f(const std::string& value);")
        );
        assert_eq!(evidence("void f(int count);"), evidence("void f(int n);"));
    }

    #[test]
    fn default_arguments_and_keywords_stay_distinct() {
        // A header states the default the definition cannot repeat.
        assert_eq!(evidence("void f(int count = 0);"), evidence("void f(int);"));
        // `unsigned` and `unsigned long`, or `struct Foo` and `Foo`, are
        // different types: the last word of each is a type, not a name.
        assert_eq!(evidence("void f(unsigned);"), "unsigned");
        assert_eq!(evidence("void f(unsigned long);"), "unsigned long");
        assert_eq!(evidence("void f(struct Foo);"), "struct Foo");
        assert_eq!(
            evidence("void f(unsigned)"),
            "unsigned",
            "no trailing name to strip"
        );
    }

    #[test]
    fn a_user_defined_type_still_yields_its_name() {
        // Two identifiers in a row make the last one the name, so an unnamed
        // `Token` pairs with the `Token value` a definition spells, and a
        // typedef name pairs two renamed parameters.
        assert_eq!(evidence("void consume(Token);"), "Token");
        assert_eq!(evidence("void consume(Token value) {}"), "Token");
        assert_eq!(evidence("void f(uint32_t input);"), "uint32_t");
        assert_eq!(evidence("void f(uint32_t value) {}"), "uint32_t");
        // The type stays whole where the prefix opens it, and a `name: Type`
        // spelling keeps its type at the end.
        assert_eq!(evidence("void f(const Foo);"), "const Foo");
        assert_eq!(evidence("void f(struct Foo);"), "struct Foo");
        assert_eq!(evidence("void f(a: i32);"), "a: i32");
    }

    #[test]
    fn a_qualifier_leaves_the_type_open() {
        // `const Foo` and `const Bar` are two complete types, not one type
        // followed by two parameter names: nothing before `Foo` completes a
        // type, so the qualifier's operand stays part of the parameter.
        assert_eq!(evidence("void f(const Foo);"), "const Foo");
        assert_eq!(evidence("void f(const Bar) {}"), "const Bar");
        assert_ne!(
            evidence("void f(const Foo);"),
            evidence("void f(const Bar) {}")
        );
        assert_eq!(evidence("void f(volatile Foo);"), "volatile Foo");
        // A completed type still yields its name: the pointer, the qualifier
        // after it, and the qualified name all end the type.
        assert_eq!(evidence("void f(const Foo* bar);"), "const Foo*");
        assert_eq!(evidence("void f(std::string s);"), "std::string");
        assert_eq!(evidence("void f(Foo<Bar> baz);"), "Foo<Bar>");
    }

    #[test]
    fn java_varargs_min_arity_extracts_required_prefix_count() {
        let mut parser = None;
        let check =
            |sig, p: &mut Option<tree_sitter::Parser>| super::java_varargs_min_arity(sig, p);
        assert_eq!(
            check("public static void work(String... xs)", &mut parser),
            Some(0)
        );
        assert_eq!(
            check("public static void work(int a, String... xs)", &mut parser),
            Some(1)
        );
        assert_eq!(
            check(
                "public static void work(int a, final java.util.List<String>... xs) throws Exception",
                &mut parser
            ),
            Some(1)
        );
        assert_eq!(
            check("public static void work(String[]... matrix)", &mut parser),
            Some(0)
        );
        assert_eq!(
            check("public Foo(int a, int b, String... xs)", &mut parser),
            Some(2)
        );
        assert_eq!(
            check(
                "public void work(App this, int a, String... xs)",
                &mut parser
            ),
            Some(1)
        );
        assert_eq!(check("public static void work(int a)", &mut parser), None);
        assert_eq!(
            check(
                r#"public static void work(@Desc("...") int a)"#,
                &mut parser
            ),
            None
        );
    }

    #[test]
    fn java_is_static_signature_distinguishes_modifier_from_names_and_literals() {
        assert!(super::java_is_static_signature(
            "public static void work(int i)"
        ));
        assert!(super::java_is_static_signature("static void work()"));
        assert!(super::java_is_static_signature(
            "private static final <T> List<T> work(T... xs)"
        ));
        assert!(super::java_is_static_signature("public static class Inner"));
        assert!(super::java_is_static_signature(
            r#"public static final String X = "a""#
        ));
        assert!(!super::java_is_static_signature("public void work()"));
        assert!(!super::java_is_static_signature(
            "public void staticHelper()"
        ));
        assert!(!super::java_is_static_signature(
            "public void work(int static_x)"
        ));
        assert!(!super::java_is_static_signature(
            r#"@Desc("static") public void work()"#
        ));
        assert!(!super::java_is_static_signature(
            r#"public final String X = "static""#
        ));
    }

    #[test]
    fn java_signature_visibility_reads_access_modifiers() {
        use crate::domain::Visibility;

        assert_eq!(
            super::java_signature_visibility("public static void work()"),
            Visibility::Public
        );
        assert_eq!(
            super::java_signature_visibility("protected static void work()"),
            Visibility::Protected
        );
        assert_eq!(
            super::java_signature_visibility("private static void work()"),
            Visibility::Private
        );
        assert_eq!(
            super::java_signature_visibility("static void work()"),
            Visibility::Internal
        );
        assert_eq!(
            super::java_signature_visibility(r#"@Desc("private") public void privateHelper()"#),
            Visibility::Public
        );
        assert_eq!(
            super::java_signature_visibility(r#"static final String X = "private""#),
            Visibility::Internal
        );
    }
}
