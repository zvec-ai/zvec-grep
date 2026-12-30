//! In-memory workspace facts used for one cross-file resolution sweep.

use std::collections::{HashMap, HashSet};

use super::{
    CodeMetadata, FileFormat, FileId, FileRecord, MemberAlias, SymbolType, formats_for_path,
};

/// Resolver-facing state of one workspace instant.
///
/// A sweep builds this once and answers every name, ownership, path and
/// import-scope question from memory, so all of its rules reason over one
/// consistent view. Visibility keeps its contract: a name whose candidates
/// include an unfinished file stays hidden rather than resolving against a
/// partial snapshot.
#[derive(Default)]
pub struct ResolutionSnapshot {
    names: HashMap<String, Vec<NameIndexEntry>>,
    /// Names with any hidden candidate. The workspace writer freezes file
    /// visibility for this snapshot; checking every candidate on every lookup
    /// makes common names cost references × definitions instead of one check.
    hidden_names: HashSet<String>,
    records: HashMap<String, EntityRecord>,
    /// Owning file of every entity, metadata-bearing or not: writeback
    /// visibility must answer for any endpoint, not only named symbols.
    owners: HashMap<String, u32>,
    conditional_entities: HashSet<String>,
    paths: PathIndex,
    imports: HashMap<u32, Vec<u32>>,
}

impl ResolutionSnapshot {
    #[must_use]
    pub fn new(
        paths: PathIndex,
        symbols: SymbolIndex,
        resolved_imports: Vec<(u32, String)>,
    ) -> Self {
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
        let imports = import_scopes(resolved_imports, &symbols.owners, &paths.indexed);
        Self {
            names: symbols.names,
            hidden_names,
            records: symbols.records,
            owners: symbols.owners,
            conditional_entities: symbols.conditional_entities,
            paths,
            imports,
        }
    }

    /// Replaces resolved import scopes from updated `resolved` import edges
    /// without rebuilding the symbol or path projections.
    pub fn refresh_imports(&mut self, resolved_imports: Vec<(u32, String)>) {
        self.imports = import_scopes(resolved_imports, &self.owners, &self.paths.indexed);
    }

    #[must_use]
    pub fn is_conditional(&self, entity_id: &str) -> bool {
        self.conditional_entities.contains(entity_id)
    }

    /// Name-index hits for `name`, or `None` while any same-named entity's
    /// file is not currently Indexed. A hidden definition could change
    /// uniqueness, so the resolver defers instead of resolving. Bodyless
    /// C/C++ declarations stay in the set: which candidate they name depends
    /// on the reference's language, which only the resolver knows.
    #[must_use]
    pub fn lookup_candidates(&self, name: &str) -> Option<&[NameIndexEntry]> {
        let Some(candidates) = self.names.get(name) else {
            return Some(&[]);
        };
        (!self.hidden_names.contains(name)).then_some(candidates.as_slice())
    }

    /// Possible namespace declarations, including hidden candidates: namespace
    /// prefixes can block outer lookup but cannot by themselves prove a target.
    pub fn namespace_candidates(&self) -> impl Iterator<Item = &NameIndexEntry> {
        self.names
            .values()
            .flatten()
            .filter(|entry| entry.symbol_type == Some(SymbolType::Module))
    }

    /// The name-index record of one entity, when it has a symbol name.
    #[must_use]
    pub fn entity_record(&self, entity_id: &str) -> Option<&EntityRecord> {
        self.records.get(entity_id)
    }

    /// The workspace-relative path of one Indexed file, forward slashes on
    /// every platform. Hidden files have no path: their specifiers must not
    /// anchor imports.
    #[must_use]
    pub fn file_path(&self, file_id: u32) -> Option<&str> {
        self.paths
            .indexed_by_id
            .get(&file_id)
            .map(|file| file.path.as_str())
    }

    /// All formats the indexed file's name can represent (including shared headers).
    #[must_use]
    pub fn file_formats(&self, file_id: u32) -> Option<&[FileFormat]> {
        self.paths
            .indexed_by_id
            .get(&file_id)
            .map(|file| file.formats.as_slice())
    }

    /// Every Indexed file's `(file_id, relative_path)` in this snapshot.
    pub fn indexed_paths(&self) -> impl Iterator<Item = (u32, &str)> {
        self.paths
            .indexed_by_id
            .iter()
            .map(|(&id, path)| (id, path.path.as_str()))
    }

    /// The Indexed file owning `relative_path`, or `None` when absent or hidden.
    #[must_use]
    pub fn file_id_by_path(&self, path: &str) -> Option<u32> {
        self.paths.indexed_by_path.get(path).copied()
    }

    /// Whether the workspace snapshot contains a module rooted at `name`:
    /// a file matching one of the dot-prefixed `extensions`, or any path
    /// inside a directory named `name`. Files that are not yet Indexed count:
    /// an unfinished local module must not be classified as external.
    #[must_use]
    pub fn path_has_module(&self, name: &str, extensions: &[&str]) -> bool {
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

    /// Files whose resolved imports one Indexed file points at, deduplicated.
    pub fn imported_file_ids(&self, file_id: u32) -> &[u32] {
        if !self.paths.indexed.contains(&file_id) {
            return &[];
        }
        self.imports.get(&file_id).map_or(&[], Vec::as_slice)
    }

    /// The Indexed file owning one endpoint, or `None` when the endpoint is
    /// absent or its file is hidden. File endpoints use only the canonical
    /// `f{file_id}` spelling, including files without entities, matching the
    /// zvec-backed visibility check this answers from the snapshot.
    #[must_use]
    pub fn visible_file_id(&self, endpoint: &str) -> Option<u32> {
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
    #[must_use]
    pub fn has_python_module(&self, name: &str) -> bool {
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
    #[must_use]
    pub fn has_path_under(&self, base: &str) -> bool {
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
pub struct PathIndex {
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
    #[must_use]
    pub fn from_files(files: Vec<FileRecord>) -> Self {
        let mut index = Self::default();
        for file in files {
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
        index
    }
}

/// One workspace name-index hit for a symbol name.
// Each flag is one extracted fact a resolver rule reads on its own.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a separate extracted fact read by a different rule"
)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NameIndexEntry {
    pub entity_id: String,
    pub file_id: u32,
    pub qualified_name: String,
    /// What the entity declares. Read through a qualified name's owner: a
    /// class scope holds members, while any other scope holds lexical
    /// bindings that shadow an import of the same name.
    pub symbol_type: Option<SymbolType>,
    pub is_exported: bool,
    pub arity: Option<u32>,
    /// Pure declaration without a body (C/C++ prototypes).
    pub is_declaration: bool,
    /// Java constructor signature, distinct from a method named after its class.
    /// Derived for the in-memory snapshot; no extra persisted field.
    pub is_constructor: bool,
    /// C# `partial` type declaration, distinct from unrelated same-named types
    /// in other files. Derived for the in-memory snapshot; no extra persisted
    /// field.
    pub is_partial: bool,
    pub is_csharp_struct: bool,
    /// C# generic type-parameter count (`class C` → `Some(0)`, `class C<T>` →
    /// `Some(1)`, `void Parse<T>()` → `Some(1)`). Derived for the in-memory
    /// snapshot; `None` for other languages.
    pub csharp_generic_arity: Option<u32>,
    /// Required parameter count and whether a trailing C# `params` accepts
    /// additional arguments. Absent for fixed-arity declarations.
    pub csharp_variable_arity: Option<(u32, bool)>,
    /// The parameter list the declared signature states, whitespace and
    /// pointer/reference spacing normalized; `None` when the signature carries
    /// no parameter list. An equal count can describe a different C++ overload,
    /// so this is the evidence that pairs a declaration with its definition.
    pub parameters: Option<String>,
    /// The Java `package` the declaring file states, empty for the default
    /// package; `None` for other languages and for indexes written before the
    /// field existed. A Java name carries no package, so import binding reads
    /// the package from here rather than from the name.
    pub package: Option<String>,
    /// Whether the declaring C/C++ entity has internal linkage (unnamed
    /// namespace or file-scope `static`), so only its own translation unit can
    /// address it by name.
    pub has_internal_linkage: bool,
    /// Whether this entity introduces a type's name rather than carrying it
    /// over from the type it belongs to (`impl Target`, a Rust `impl` block).
    pub declares_type: bool,
    /// Name this entity is another spelling of, when its initializer is a bare
    /// name (`export const dispatch = send`). A call bound to this entity
    /// reaches the aliased one, so import binding follows the link instead of
    /// settling on the alias.
    pub alias_of: Option<String>,
    /// Properties this entity's object literal initializer binds
    /// (`{ run: right }`), a later property replacing an earlier one of its
    /// key. A member call on the entity reaches the value its key last named.
    pub object_members: Vec<MemberAlias>,
    /// Value a later property of the same key replaces this declaration with.
    pub overwritten_by: Option<String>,
}

/// Name-index record for one entity. Entities without a symbol name are
/// omitted; `name` shares the namespace with the pending-ref `name_tail`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EntityRecord {
    pub entity_id: String,
    pub name: String,
    pub qualified_name: String,
    pub is_exported: bool,
    pub arity: Option<u32>,
    pub is_declaration: bool,
}

/// The workspace name index: named entities by name, one record by ID, and
/// every metadata-bearing entity's owning file.
#[derive(Default)]
pub struct SymbolIndex {
    names: HashMap<String, Vec<NameIndexEntry>>,
    records: HashMap<String, EntityRecord>,
    owners: HashMap<String, u32>,
    conditional_entities: HashSet<String>,
}

impl SymbolIndex {
    pub fn from_projection(projection: Vec<(String, FileId, Option<CodeMetadata>)>) -> Self {
        let mut index = Self::default();
        for (entity_id, file_id, metadata) in projection {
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
            let Some(name) = metadata.symbol_name else {
                continue;
            };
            let qualified_name = match &metadata.scope {
                Some(scope) => format!("{scope}::{name}"),
                None => name.clone(),
            };
            let arity = metadata.arity.and_then(|arity| u32::try_from(arity).ok());
            let signature = metadata.signature.as_deref();
            let is_csharp = metadata
                .language
                .is_some_and(|language| language.as_str() == "csharp");
            let entry = NameIndexEntry {
                entity_id: entity_id.clone(),
                file_id: file_id.get(),
                qualified_name: qualified_name.clone(),
                symbol_type: metadata.symbol_type,
                is_exported: metadata.is_exported,
                arity,
                is_declaration: metadata.is_declaration,
                is_constructor: (metadata
                    .language
                    .is_some_and(|language| language.as_str() == "java")
                    && signature
                        .is_some_and(|signature| java_constructor_signature(signature, &name)))
                    || (is_csharp
                        && metadata.symbol_type == Some(SymbolType::Function)
                        && signature.is_some_and(|signature| {
                            csharp_constructor_signature(signature, &name)
                        })),
                is_csharp_struct: is_csharp
                    && metadata.declares_type
                    && signature.is_some_and(csharp_struct_signature),
                is_partial: is_csharp
                    && metadata.declares_type
                    && signature.is_some_and(csharp_partial_signature),
                csharp_generic_arity: signature.filter(|_| is_csharp).and_then(|signature| {
                    csharp_declared_generic_arity(
                        signature,
                        &name,
                        metadata.declares_type,
                        metadata.symbol_type,
                    )
                }),
                csharp_variable_arity: if is_csharp && arity.is_some() {
                    metadata
                        .signature
                        .as_deref()
                        .and_then(csharp_variable_arity)
                } else {
                    None
                },
                parameters: parameter_evidence(signature),
                package: metadata.package.clone(),
                has_internal_linkage: metadata.has_internal_linkage,
                declares_type: metadata.declares_type,
                alias_of: metadata.alias_of.clone(),
                object_members: metadata.object_members.clone(),
                overwritten_by: metadata.overwritten_by.clone(),
            };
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
                    name,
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
        index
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

/// A file endpoint `f{file_id}`. Entity IDs are long hex digests whose
/// digits-only tails of bounded length never collide with this shape.
fn parse_file_endpoint(target: &str) -> Option<u32> {
    let digits = target.strip_prefix('f')?;
    if digits.is_empty() || digits.len() > 10 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Files whose modules one file's resolved imports point at, deduplicated:
/// `f{file_id}` endpoints from import-scoped resolution plus the owning files
/// of name-unique entity targets. This is the import scope that anchors
/// bare-name resolution.
fn import_scopes(
    resolved_imports: Vec<(u32, String)>,
    owners: &HashMap<String, u32>,
    indexed: &HashSet<u32>,
) -> HashMap<u32, Vec<u32>> {
    let mut scopes: HashMap<u32, Vec<u32>> = HashMap::new();
    for (file_id, target) in resolved_imports {
        let target = parse_file_endpoint(&target).or_else(|| owners.get(&target).copied());
        let Some(target) = target.filter(|target| indexed.contains(target)) else {
            continue;
        };
        let targets = scopes.entry(file_id).or_default();
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    scopes
}

#[cfg(test)]
mod endpoint_visibility_tests {
    use super::{CodeMetadata, FileId, FileRecord, PathIndex, ResolutionSnapshot, SymbolIndex};
    use crate::domain::{FileIndexStatus, FileSnapshot, SourcePath};

    #[test]
    fn snapshot_keeps_hidden_candidates_out_of_name_and_import_resolution() {
        let file = |id, path: &str| {
            FileRecord::new(
                FileId::new(id),
                SourcePath::new(path).expect("relative path"),
                FileSnapshot {
                    size_bytes: 1,
                    modified_epoch_ms: None,
                    content_hash: Some("hash".into()),
                },
                FileIndexStatus::Indexed {
                    indexed_epoch_ms: 1,
                    entity_count: 1,
                },
            )
            .expect("indexed file")
        };
        let paths = PathIndex::from_files(vec![file(1, "main.ts"), file(2, "lib.ts")]);
        let metadata = CodeMetadata {
            symbol_name: Some("run".into()),
            exported_as: vec!["start".into()],
            ..CodeMetadata::default()
        };
        let symbols = SymbolIndex::from_projection(vec![
            ("visible".into(), FileId::new(2), Some(metadata.clone())),
            ("hidden".into(), FileId::new(3), Some(metadata)),
            ("other".into(), FileId::new(1), None),
        ]);
        let snapshot = ResolutionSnapshot::new(
            paths,
            symbols,
            vec![
                (1, "visible".into()),
                (1, "f2".into()),
                (1, "hidden".into()),
            ],
        );

        assert_eq!(snapshot.lookup_candidates("run"), None);
        assert_eq!(snapshot.lookup_candidates("start"), None);
        assert_eq!(snapshot.imported_file_ids(1), &[2]);
        assert_eq!(snapshot.visible_file_id("other"), Some(1));
    }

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
}
