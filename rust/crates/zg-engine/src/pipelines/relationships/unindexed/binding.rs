//! Evidence for calls left pending by the file-local partition.
//! A single name hit is never enough: the call must identify its owner or module.
use super::{Definition, Direction, File, Id, MacroTimeline, Query};
use crate::{
    EngineResult,
    domain::{CodeMetadata, FileFormat, GraphEdgeKind, Language, PreprocessorKind, SymbolType},
    extraction::{PendingNameRef, ResolvedNameEdge},
    pipelines::indexing::graph_resolver::{
        import_bound_names, join_specifier, path_variants, python_alias_pairs,
        python_relative_base, rust_alias_pairs, ts_alias_pairs,
    },
    pipelines::indexing::preprocessor::Include,
    storage::parameter_evidence,
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

fn function(def: &Definition) -> bool {
    def.code.symbol_type == Some(SymbolType::Function)
        && !def.code.is_conditional
        && !def.code.is_declaration
        && def.code.overwritten_by.is_none()
}

fn conditional(file: &File, line: usize) -> bool {
    let mut depth = 0usize;
    for directive in file.graph.directives.iter().filter(|d| d.line <= line) {
        match directive.kind {
            PreprocessorKind::If | PreprocessorKind::Ifdef | PreprocessorKind::Ifndef => depth += 1,
            PreprocessorKind::Endif => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depth > 0
}

pub(super) fn is_header(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|s| s.to_str()),
        Some("h" | "H" | "hh" | "hpp" | "hxx" | "h++" | "inl")
    )
}

/// Resolve includes against the whole walk. A header without the name can
/// shadow another header or include one that defines a macro.
fn includes<'a>(
    query: &Query,
    file: &File,
    paths: &HashMap<&std::ffi::OsStr, Vec<&'a Path>>,
    mut ambiguous: impl FnMut(usize, &Path),
) -> EngineResult<Vec<(usize, &'a Path)>> {
    let mut links = Vec::new();
    let Some(dir) = file.path.parent().and_then(Path::to_str) else {
        return Ok(links);
    };
    let dir = dir.replace('\\', "/");
    for import in &file.imports {
        let spec = &import.ref_name;
        let angle = spec.strip_prefix('<').and_then(|s| s.strip_suffix('>'));
        let suffix = if let Some(angle) = angle {
            angle
        } else if spec.starts_with("./") || spec.starts_with("../") {
            spec.strip_prefix("./").unwrap_or(spec)
        } else {
            continue;
        };
        let suffix = Path::new(suffix);
        let Some(matches) = suffix.file_name().and_then(|name| paths.get(name)) else {
            continue;
        };
        if angle.is_none() {
            let Some(local) = join_specifier(&dir, spec) else {
                continue;
            };
            if let Some(&local) = matches.iter().find(|p| **p == Path::new(&local)) {
                links.push((import.line, local));
                continue;
            }
            if query.scan.is_file(Path::new(&local))? {
                continue;
            }
        }
        if is_header(suffix)
            && suffix
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            let candidates = matches
                .iter()
                .copied()
                .filter(|path| path.ends_with(suffix));
            if angle.is_none_or(|s| s.contains('/'))
                && let Some(unique) = exactly_one(candidates.clone())
            {
                links.push((import.line, unique));
            } else {
                // Bare system includes and ambiguous suffixes prove no binding.
                for path in candidates {
                    ambiguous(import.line, path);
                }
            }
        }
    }
    Ok(links)
}

fn defined_macros(file: &File) -> impl Iterator<Item = &String> {
    file.graph
        .directives
        .iter()
        .filter(|d| d.kind == PreprocessorKind::Define)
        .filter_map(|d| d.name.as_ref())
}

fn watched_macros(file: &File, macros: &HashSet<String>, calls: bool) -> HashSet<String> {
    file.graph
        .resolved
        .iter()
        .filter(|e| calls && e.ref_kind == GraphEdgeKind::Calls)
        .map(|e| &e.ref_name)
        .chain(
            file.graph
                .pending
                .iter()
                .filter(|c| calls && c.ref_kind == GraphEdgeKind::Calls)
                .map(|c| &c.ref_name),
        )
        .chain(
            file.definitions
                .iter()
                .flatten()
                .filter(|d| d.code.symbol_type == Some(SymbolType::Function))
                .filter_map(|d| d.code.symbol_name.as_ref()),
        )
        .filter(|name| macros.contains(*name))
        .cloned()
        .collect()
}

fn header_map<'a>(
    paths: impl Iterator<Item = &'a PathBuf>,
) -> HashMap<&'a std::ffi::OsStr, Vec<&'a Path>> {
    let mut by_name: HashMap<_, Vec<&Path>> = HashMap::new();
    for path in paths {
        if let Some(name) = path.file_name() {
            by_name.entry(name).or_default().push(path);
        }
    }
    by_name
}

/// Only directly included declarations can establish an external binding.
/// Other headers still compete for names and can introduce indirect macros.
pub(super) fn load_direct_headers(
    query: &mut Query,
    paths: &[PathBuf],
    roots: &[Id],
    hits: &[PathBuf],
) -> EngineResult<()> {
    let by_name = header_map(paths.iter().chain(hits.iter().filter(|p| !is_header(p))));
    for root in roots {
        let links = includes(query, &query.files[root.file], &by_name, |_, _| {})?;
        query.load(
            links
                .iter()
                .map(|(_, p)| *p)
                .filter(|p| hits.binary_search_by(|hit| hit.as_path().cmp(p)).is_ok()),
        )?;
    }
    Ok(())
}

pub(super) fn link_headers(
    query: &mut Query,
    paths: &[PathBuf],
    roots: &[Id],
    direction: Direction,
) -> EngineResult<()> {
    if !query.files.iter().any(|f| !f.graph.directives.is_empty()) {
        return Ok(());
    }
    let extra: Vec<_> = query
        .files
        .iter()
        .filter(|f| !is_header(&f.path))
        .map(|f| f.path.clone())
        .collect();
    let by_name = header_map(paths.iter().chain(&extra));
    let macros: HashSet<_> = query
        .files
        .iter()
        .flat_map(defined_macros)
        .filter(|name| query.by_name.contains_key(*name))
        .cloned()
        .collect();
    let mut parsed: HashMap<_, _> = query
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.clone(), i))
        .collect();
    let mut linked = HashSet::new();
    let mut possible: HashMap<(usize, usize), HashSet<String>> = HashMap::new();
    for index in 0..query.files.len() {
        let file = &query.files[index];
        if file.graph.directives.is_empty() {
            continue;
        }
        let calls = direction == Direction::In || roots.iter().any(|r| r.file == index);
        let watched = watched_macros(file, &macros, calls);
        if watched.is_empty() && !calls {
            continue;
        }
        let mut todo = vec![index];
        while let Some(i) = todo.pop() {
            query.check()?;
            if !watched.is_empty() && !linked.insert(i) {
                continue;
            }
            let links = includes(query, &query.files[i], &by_name, |line, path| {
                // Only inspect name hits already loaded within the query budget.
                if let Some(&id) = parsed.get(path) {
                    for name in defined_macros(&query.files[id]).filter(|n| macros.contains(*n)) {
                        possible.entry((i, line)).or_default().insert(name.clone());
                    }
                }
            })?;
            // Follow non-matching intermediate headers only when a candidate
            // actually defines a macro with a call's spelling.
            if !watched.is_empty() {
                let start = query.files.len();
                query.load(links.iter().map(|(_, path)| *path))?;
                for j in start..query.files.len() {
                    parsed.insert(query.files[j].path.clone(), j);
                }
            }
            query.files[i].headers = links
                .iter()
                .filter_map(|(line, p)| Some((*line, *parsed.get(*p)?)))
                .collect();
            if !watched.is_empty() {
                todo.extend(query.files[i].headers.iter().map(|(_, j)| *j));
            }
        }

        let timeline = MacroTimeline::replay(
            index,
            watched,
            true,
            |i| Ok(query.files[i].graph.directives.clone()),
            |i, d| {
                query.files[i]
                    .headers
                    .iter()
                    .find(|(line, _)| *line == d.line)
                    .map(|(_, j)| Include::File(*j))
                    .or_else(|| possible.get(&(i, d.line)).map(Include::PossibleMacros))
            },
        )?;
        if let Some(timeline) = timeline {
            query.files[index].macros = timeline;
        } else {
            query.scan.incomplete = true;
        }
    }
    Ok(())
}

fn compatible_arity(file: &File, ordinal: usize, def: &Definition, actual: Option<usize>) -> bool {
    if let Some(range) = file.facts.arities.get(&ordinal) {
        return range
            .as_ref()
            .zip(actual)
            .is_some_and(|(range, n)| range.contains(&n));
    }
    let code = &def.code;
    let mut expected = code.arity;
    // The syntax tree counts the C sentinel (void) as a parameter.
    if matches!(code.language, Some(Language::C | Language::Cpp))
        && expected == Some(1)
        && parameter_evidence(code.signature.as_deref()).as_deref() == Some("void")
    {
        expected = Some(0);
    }
    expected
        .zip(actual)
        .is_none_or(|(arity, actual)| arity == actual)
}

pub(super) fn macro_definition(file: &File, def: &Definition) -> bool {
    def.code
        .symbol_name
        .as_ref()
        .is_some_and(|name| file.macros.possibly_defined_at(name, def.symbol.start_line))
}

fn unresolved_call(query: &Query, file: &File, name: &str, line: usize) -> bool {
    query.incomplete_names.contains(name)
        || (!file.graph.directives.is_empty() && !file.macros.call_active(line))
        || file.macros.possibly_defined_at(name, line)
        || (query.scan.incomplete && file.imports.iter().any(|i| i.line <= line))
}

fn python_rebound(file: &File, def: &Definition) -> bool {
    if def.code.language != Some(Language::Python) || !scope(&def.code).is_empty() {
        return false;
    }
    def.code
        .symbol_name
        .as_deref()
        .is_some_and(|name| file.facts.python_rebound(name, def.symbol.start_line))
}

pub(super) fn local(query: &Query, file: &File, edge: &ResolvedNameEdge) -> bool {
    let (Some(owner), Some(target)) = (
        &file.definitions[edge.source_index],
        &file.definitions[edge.target_index],
    ) else {
        return false;
    };
    if python_rebound(file, target)
        || (matches!(
            owner.code.language,
            Some(
                Language::C
                    | Language::Cpp
                    | Language::Java
                    | Language::Python
                    | Language::TypeScript
            )
        ) && !compatible_arity(file, edge.target_index, target, edge.arity)
            && !file.facts.keyword_calls.contains(&(edge.line, edge.column)))
    {
        return false;
    }
    if matches!(owner.code.language, Some(Language::C | Language::Cpp))
        && (unresolved_call(query, file, &edge.ref_name, edge.line)
            || macro_definition(file, owner)
            || macro_definition(file, target)
            || conditional(file, target.symbol.start_line))
    {
        return false;
    }
    function(owner) && function(target)
}

pub(super) fn aliases(
    imports: &[PendingNameRef],
    formats: &[FileFormat],
) -> std::collections::HashMap<String, String> {
    imports
        .iter()
        .flat_map(|import| {
            let raw = import.raw_text.as_deref().unwrap_or_default();
            if formats.contains(&FileFormat::Python) && import.column == 0 {
                python_alias_pairs(raw)
            } else if formats.contains(&FileFormat::JavaScript)
                || formats.contains(&FileFormat::TypeScript)
            {
                ts_alias_pairs(raw)
            } else if formats.contains(&FileFormat::Rust) {
                rust_alias_pairs(raw)
            } else {
                vec![]
            }
        })
        .filter_map(|(local, name)| Some((local, name?)))
        .collect()
}

pub(super) fn imported_name<'a>(file: &'a File, call: &'a PendingNameRef) -> &'a str {
    if call.receiver_name.is_none()
        && let Some(name) = file.aliases.get(&call.ref_name)
    {
        return name;
    }
    &call.ref_name
}

fn exactly_one<T>(mut iter: impl Iterator<Item = T>) -> Option<T> {
    let first = iter.next()?;
    iter.next().is_none().then_some(first)
}

fn scope(code: &CodeMetadata) -> &str {
    code.scope.as_deref().unwrap_or_default()
}

fn typed_receiver<'a>(file: &'a File, call: &PendingNameRef, name: &str) -> Option<&'a str> {
    exactly_one(file.graph.pending.iter().filter(|r| {
        r.ref_kind == GraphEdgeKind::Declares
            && r.owner_index == call.owner_index
            && r.ref_name == name
            && (r.line, r.column) <= (call.line, call.column)
            && r.bound_until.is_none_or(|end| call.line <= end)
            && r.scope_end.is_none_or(|end| (call.line, call.column) < end)
    }))?
    .bound_type
    .as_deref()
}

fn unrelated_scope(file: &File, import: usize, line: usize) -> bool {
    file.definitions.iter().flatten().any(|def| {
        let lines = def.symbol.start_line..=def.symbol.end_line;
        matches!(
            def.code.symbol_type,
            Some(SymbolType::Function | SymbolType::Class)
        ) && lines.contains(&import)
            && !lines.contains(&line)
    })
}

fn module_path(file: &File, lang: Language, call: &PendingNameRef) -> Option<String> {
    let receiver = call.receiver_name.as_deref();
    let local = receiver.unwrap_or(&call.ref_name);
    let binds_local = |raw: &str| {
        import_bound_names(lang.as_str(), raw)
            .iter()
            .any(|s| s == local)
    };
    // Indented imports may rebind a module name or be captured by a closure.
    // Ignore a conflicting import only when confined to an unrelated scope.
    if lang == Language::Python
        && file.imports.iter().any(|import| {
            import.column != 0
                && binds_local(import.raw_text.as_deref().unwrap_or_default())
                && !unrelated_scope(file, import.line, call.line)
        })
    {
        return None;
    }
    let import = exactly_one(file.imports.iter().filter(|import| {
        let raw = import.raw_text.as_deref().unwrap_or_default().trim();
        let namespace = match lang {
            Language::Python => raw.starts_with("import ") && !raw.contains(','),
            _ => raw.starts_with("import * as "),
        };
        if lang == Language::Python
            && (import.column != 0
                || import.line > call.line
                || (!namespace && !raw.starts_with("from ")))
        {
            return false;
        }
        if lang != Language::Python && !namespace {
            // A default import can share a statement with named imports.
            let Some((_, named)) = raw.split_once('{') else {
                return false;
            };
            return receiver.is_none()
                && !raw.starts_with("import type ")
                && (named.split_once('}').is_some_and(|(names, _)| {
                    names.split(',').any(|entry| entry.trim() == local)
                }) || ts_alias_pairs(raw)
                    .iter()
                    .any(|(alias, original)| alias == local && original.is_some()));
        }
        receiver.is_some() == namespace && binds_local(raw)
    }))?;
    let path = &import.ref_name;
    let parent = file.path.parent()?.to_str()?.replace('\\', "/");
    if lang == Language::Python {
        if file.facts.python_rebound(local, import.line) {
            return None;
        }
        if path.starts_with('.') {
            python_relative_base(&parent, path)
        } else {
            Some(path.replace('.', "/"))
        }
    } else if path.starts_with("./") || path.starts_with("../") {
        join_specifier(&parent, path)
    } else {
        None
    }
}

enum Binding {
    File(PathBuf, String),
    Java(String, String),
    Go(PathBuf, String, String),
    External(String, String),
}

impl Binding {
    fn accepts(&self, file: &File, def: &Definition) -> bool {
        match self {
            Self::File(path, owner) => file.path == *path && scope(&def.code) == owner,
            Self::Java(package, class) => {
                def.code.package.as_ref() == Some(package) && scope(&def.code) == class
            }
            Self::Go(dir, package, owner) => {
                file.path.parent() == Some(dir)
                    && file.graph.go_package.as_ref() == Some(package)
                    && scope(&def.code) == owner
            }
            Self::External(owner, params) => {
                scope(&def.code) == owner
                    && !def.code.is_declaration
                    && !def.code.has_internal_linkage
                    && parameter_evidence(def.code.signature.as_deref()).as_ref() == Some(params)
            }
        }
    }
}

fn cpp_binding(query: &Query, file: &File, call: &PendingNameRef) -> Option<Binding> {
    if query.scan.incomplete {
        return None;
    }
    let owner = match call.receiver_name.as_deref() {
        Some(receiver) if call.raw_text.as_deref()?.contains("::") => receiver,
        Some(receiver) => typed_receiver(file, call, receiver)?,
        None => "",
    };
    // A forward declaration and its definition in this translation unit
    // appear as two entities. Only the matching body can own the call.
    let same = || {
        file.definitions.iter().flatten().filter(|d| {
            d.code.symbol_name.as_ref() == Some(&call.ref_name) && scope(&d.code) == owner
        })
    };
    if same().any(|d| !d.code.is_declaration) {
        let body = exactly_one(same().filter(|d| function(d)))?;
        let params = parameter_evidence(body.code.signature.as_deref())?;
        if same().any(|d| {
            macro_definition(file, d)
                || parameter_evidence(d.code.signature.as_deref()).as_ref() != Some(&params)
        }) {
            return None;
        }
        return Some(Binding::File(file.path.clone(), owner.into()));
    }
    let mut declaration = None;
    for &(line, index) in &file.headers {
        if line > call.line {
            continue;
        }
        for def in query.files[index].definitions.iter().flatten().filter(|d| {
            d.code.symbol_name.as_ref() == Some(&call.ref_name)
                && scope(&d.code) == owner
                && file
                    .macros
                    .declaration_active(line, d.symbol.start_line, &call.ref_name)
        }) {
            if !def.code.is_declaration || def.code.has_internal_linkage || declaration.is_some() {
                return None;
            }
            declaration = Some(parameter_evidence(def.code.signature.as_deref())?);
        }
    }
    Some(Binding::External(owner.to_owned(), declaration?))
}

fn java_binding(
    query: &Query,
    file: &File,
    owner: &Definition,
    call: &PendingNameRef,
    name: &str,
) -> Option<Binding> {
    let recv = call.receiver_name.as_deref().unwrap_or_default();
    let class = if let Some(local) = typed_receiver(file, call, recv) {
        local
    } else if let Some(field) = file
        .facts
        .java_fields
        .get(scope(&owner.code))
        .and_then(|fields| fields.get(recv))
    {
        field.as_deref()?
    } else {
        recv
    };
    if class.is_empty() {
        if let Some(import) = exactly_one(file.imports.iter().filter(|i| {
            i.raw_text
                .as_deref()
                .is_some_and(|s| s.starts_with("import static "))
                && i.ref_name.rsplit('.').next() == Some(name)
        })) {
            let (package, owner) = import.ref_name.rsplit_once('.')?.0.rsplit_once('.')?;
            return Some(Binding::Java(package.into(), owner.into()));
        }
        return Some(Binding::File(
            file.path.clone(),
            scope(&owner.code).to_owned(),
        ));
    }
    if query.scan.incomplete {
        return None;
    }
    let mut packages = file
        .imports
        .iter()
        .filter_map(|i| i.ref_name.rsplit_once('.'))
        .filter_map(|(p, c)| (c == class).then_some(p));
    let package = packages.next().or(owner.code.package.as_deref())?;
    if packages.next().is_some() {
        return None;
    }
    Some(Binding::Java(package.into(), class.into()))
}

fn binding(
    query: &Query,
    file: &File,
    owner: &Definition,
    call: &PendingNameRef,
    name: &str,
) -> Option<Binding> {
    let lang = owner.code.language?;
    if matches!(lang, Language::C | Language::Cpp)
        && unresolved_call(query, file, &call.ref_name, call.line)
    {
        return None;
    }
    let receiver = call.receiver_name.as_deref();
    let local = |scope: &str| Some(Binding::File(file.path.clone(), scope.to_owned()));
    if matches!(
        (lang, receiver),
        (Language::Python | Language::Rust, Some("self"))
            | (
                Language::Java
                    | Language::TypeScript
                    | Language::JavaScript
                    | Language::Cpp
                    | Language::CSharp,
                Some("this")
            )
    ) && !scope(&owner.code).is_empty()
    {
        if lang == Language::Python
            && file.graph.pending.iter().any(|r| {
                r.ref_kind == GraphEdgeKind::Declares
                    && r.owner_index == call.owner_index
                    && r.ref_name == "self"
                    && (r.line, r.column) <= (call.line, call.column)
            })
        {
            return None;
        }
        if lang == Language::Python
            && !owner
                .code
                .signature
                .as_deref()
                .and_then(|sig| sig.split_once('('))
                .is_some_and(|(_, args)| {
                    args.split([',', ')', ':'])
                        .next()
                        .is_some_and(|arg| arg.trim() == "self")
                })
        {
            return None;
        }
        return local(scope(&owner.code));
    }
    if call.shadowed
        && !receiver.is_some_and(|r| {
            matches!(lang, Language::Java | Language::Cpp | Language::Go)
                && typed_receiver(file, call, r).is_some()
        })
    {
        return None;
    }
    if receiver.is_none()
        && file.graph.pending.iter().any(|r| {
            r.ref_kind == GraphEdgeKind::Declares
                && r.owner_index == call.owner_index
                && r.ref_name == call.ref_name
        })
    {
        return None;
    }
    match lang {
        Language::Rust => rust_binding(query, file, call, name),
        Language::Java => java_binding(query, file, owner, call, name),
        Language::Go => go_binding(query, file, call, name),
        Language::C | Language::Cpp => cpp_binding(query, file, call),
        _ => None,
    }
}

pub(super) fn resolve(
    query: &Query,
    caller: Id,
    call: &PendingNameRef,
    name: &str,
) -> EngineResult<Option<Id>> {
    let owner = query.def(caller);
    if !function(owner) || macro_definition(&query.files[caller.file], owner) {
        return Ok(None);
    }
    let file = &query.files[caller.file];
    let Some(lang) = owner.code.language else {
        return Ok(None);
    };
    let proof = if let Some(proof) = binding(query, file, owner, call, name) {
        proof
    } else if matches!(
        lang,
        Language::Python | Language::JavaScript | Language::TypeScript
    ) && !call.shadowed
        && !file.graph.pending.iter().any(|r| {
            r.ref_kind == GraphEdgeKind::Declares
                && r.owner_index == call.owner_index
                && r.ref_name == call.receiver_name.as_deref().unwrap_or(&call.ref_name)
        })
    {
        let Some(base) = module_path(file, lang, call) else {
            return Ok(None);
        };
        let Some(path) = module_file(query, &base, lang)? else {
            return Ok(None);
        };
        Binding::File(path, String::new())
    } else {
        return Ok(None);
    };
    Ok(resolve_target(query, caller, call, name, lang, &proof))
}

fn module_file(query: &Query, base: &str, lang: Language) -> EngineResult<Option<PathBuf>> {
    // A package can shadow a matching file without mentioning the symbol.
    for candidate in path_variants(base, lang.as_str()) {
        let path = PathBuf::from(candidate);
        if !path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Ok(None);
        }
        if query.scan.is_file(&path)? {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn resolve_target(
    query: &Query,
    caller: Id,
    call: &PendingNameRef,
    name: &str,
    lang: Language,
    proof: &Binding,
) -> Option<Id> {
    let mut found = None;
    for &id in query.by_name.get(name)? {
        let candidate = &query.files[id.file];
        let def = query.def(id);
        if !proof.accepts(candidate, def) || def.code.is_declaration {
            continue;
        }
        let language = def.code.language?;
        if lang != language
            && !matches!(
                (lang, language),
                (
                    Language::TypeScript | Language::JavaScript,
                    Language::TypeScript | Language::JavaScript
                ) | (Language::C | Language::Cpp, Language::C | Language::Cpp)
            )
        {
            continue;
        }
        // An inherited overload may be a better type match even with the same arity.
        // Constructors are never inherited.
        if matches!(proof, Binding::Java(..))
            && !call
                .raw_text
                .as_deref()
                .is_some_and(|text| text.starts_with("new "))
            && call.arity != Some(0)
            && candidate.facts.java_inherits.contains(scope(&def.code))
        {
            return None;
        }
        if !compatible_arity(candidate, id.ordinal, def, call.arity) {
            if lang == Language::Java {
                continue;
            }
            return None;
        }
        if !function(def)
            || python_rebound(candidate, def)
            || macro_definition(candidate, def)
            || conditional(candidate, def.symbol.start_line)
            || found.is_some()
        {
            return None;
        }
        if id.file != caller.file
            && matches!(lang, Language::JavaScript | Language::TypeScript)
            && !def.code.is_exported
        {
            return None;
        }
        found = Some(id);
    }
    found
}

fn rust_binding(query: &Query, file: &File, call: &PendingNameRef, name: &str) -> Option<Binding> {
    let receiver = call.receiver_name.as_deref();
    let module = if let Some(receiver) = receiver {
        if !call.raw_text.as_deref()?.contains("::") {
            return None;
        }
        receiver
    } else {
        let import = exactly_one(file.imports.iter().filter(|i| {
            i.ref_name.rsplit_once("::").is_some_and(|(_, n)| n == name)
                && i.raw_text.as_deref().is_some_and(|raw| {
                    let spelling = raw.trim().trim_end_matches(';');
                    spelling
                        .rsplit_once(" as ")
                        .or_else(|| spelling.rsplit_once("::"))
                        .is_some_and(|(_, local)| local == call.ref_name)
                })
        }))?;
        import.ref_name.rsplit_once("::")?.0
    };
    if module.starts_with("crate::")
        && !crate::pipelines::symbols::rust_modules::is_crate_root(&file.path)
    {
        return None;
    }
    let module = module.strip_prefix("crate::").unwrap_or(module);
    if !file.rust_modules.contains(module) {
        return None;
    }
    let mut base = file.path.parent()?.to_owned();
    if !crate::pipelines::symbols::rust_modules::is_crate_root(&file.path)
        && !file.path.ends_with("mod.rs")
    {
        base.push(file.path.file_stem()?);
    }
    base.push(module.replace("::", "/"));
    let target = exactly_one(
        query
            .files
            .iter()
            .filter(|f| f.path == base.with_extension("rs") || f.path == base.join("mod.rs")),
    )?;
    Some(Binding::File(target.path.clone(), String::new()))
}

pub(super) fn go_directory(
    query: &Query,
    file: &File,
    call: &PendingNameRef,
    name: &str,
) -> Option<PathBuf> {
    let Binding::Go(dir, _, _) = go_binding(query, file, call, name)? else {
        return None;
    };
    Some(dir)
}

fn go_binding(query: &Query, file: &File, call: &PendingNameRef, name: &str) -> Option<Binding> {
    let parent = file.path.parent()?;
    let receiver = call.receiver_name.as_deref();
    let package = file.graph.go_package.as_ref()?;
    if call.shadowed && receiver.is_none() {
        return None;
    }
    let bound = receiver.and_then(|r| typed_receiver(file, call, r));
    let (recv, owner) = match bound {
        Some(ty) => ty.rsplit_once('.').unwrap_or(("", ty)),
        None => (receiver.unwrap_or_default(), ""),
    };
    if recv.is_empty() {
        return (!query.scan.incomplete)
            .then(|| Binding::Go(parent.to_owned(), package.clone(), owner.into()));
    }
    let import = exactly_one(file.imports.iter().filter(|i| {
        let alias = i
            .raw_text
            .as_deref()
            .unwrap_or_default()
            .split(['"', '\x60'])
            .next()
            .unwrap_or_default()
            .trim();
        if alias.is_empty() {
            i.ref_name.rsplit('/').next() == Some(recv)
        } else {
            alias == recv
        }
    }))?;
    let relative = import
        .ref_name
        .strip_prefix(query.go_module.as_ref()?.as_str())?
        .strip_prefix('/')?;
    if query.scan.incomplete || !name.starts_with(char::is_uppercase) {
        return None;
    }
    Some(Binding::Go(
        PathBuf::from(relative),
        relative.rsplit('/').next()?.into(),
        owner.into(),
    ))
}
