//! Evidence for calls left pending by the file-local partition.
//! A single name hit is never enough: the call must identify its owner or module.
use super::{Definition, File, Id, Query};
use crate::{
    EngineResult,
    domain::{CodeMetadata, FileFormat, GraphEdgeKind, Language, PreprocessorKind, SymbolType},
    extraction::{PendingNameRef, ResolvedNameEdge},
    pipelines::indexing::graph_resolver::{
        import_bound_names, join_specifier, path_variants, python_alias_pairs,
        python_relative_base, rust_alias_pairs, ts_alias_pairs,
    },
    storage::parameter_evidence,
};
use std::path::{Path, PathBuf};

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

fn macro_at(file: &File, name: &str, line: usize) -> bool {
    file.graph.directives.iter().any(|d| {
        d.line <= line && d.kind == PreprocessorKind::Define && d.name.as_deref() == Some(name)
    })
}

fn headers<'a>(query: &'a Query, file: &'a File, line: usize) -> impl Iterator<Item = &'a File> {
    file.imports
        .iter()
        .filter(move |i| {
            i.line <= line && (i.ref_name.starts_with("./") || i.ref_name.starts_with("../"))
        })
        .filter_map(move |i| {
            let dir = file.path.parent()?.to_str()?.replace('\\', "/");
            let path = join_specifier(&dir, &i.ref_name)?;
            query.files.iter().find(|f| f.path == Path::new(&path))
        })
}

fn compatible_arity(code: &CodeMetadata, actual: Option<usize>) -> bool {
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

fn macro_call(query: &Query, file: &File, name: &str, line: usize) -> bool {
    macro_at(file, name, line) || headers(query, file, line).any(|h| macro_at(h, name, usize::MAX))
}

pub(super) fn local(query: &Query, file: &File, edge: &ResolvedNameEdge) -> bool {
    let (Some(owner), Some(target)) = (
        &file.definitions[edge.source_index],
        &file.definitions[edge.target_index],
    ) else {
        return false;
    };
    if matches!(owner.code.language, Some(Language::C | Language::Cpp))
        && (!compatible_arity(&target.code, edge.arity)
            || macro_call(query, file, &edge.ref_name, edge.line)
            || conditional(file, edge.line)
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
            if formats.contains(&FileFormat::Python) {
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

fn module_path(file: &File, lang: Language, call: &PendingNameRef) -> Option<String> {
    let receiver = call.receiver_name.as_deref();
    let local = receiver.unwrap_or(&call.ref_name);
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
        if lang != Language::Python
            && !namespace
            && (!raw.contains('{') || raw.starts_with("import type "))
        {
            return false;
        }
        receiver.is_some() == namespace
            && import_bound_names(lang.as_str(), raw)
                .iter()
                .any(|s| s == local)
    }))?;
    let path = &import.ref_name;
    let parent = file.path.parent()?.to_str()?.replace('\\', "/");
    if lang == Language::Python {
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
    if query.scan.incomplete
        || macro_call(query, file, &call.ref_name, call.line)
        || conditional(file, call.line)
    {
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
        if same().any(|d| parameter_evidence(d.code.signature.as_deref()).as_ref() != Some(&params))
        {
            return None;
        }
        return Some(Binding::File(file.path.clone(), owner.into()));
    }
    let mut declaration = None;
    for header in headers(query, file, call.line) {
        for def in header.definitions.iter().flatten().filter(|d| {
            d.code.symbol_name.as_ref() == Some(&call.ref_name) && scope(&d.code) == owner
        }) {
            if !def.code.is_declaration || def.code.has_internal_linkage || declaration.is_some() {
                return None;
            }
            declaration = Some(parameter_evidence(def.code.signature.as_deref())?);
        }
    }
    Some(Binding::External(owner.to_owned(), declaration?))
}

fn binding(
    query: &Query,
    file: &File,
    owner: &Definition,
    call: &PendingNameRef,
    name: &str,
) -> Option<Binding> {
    let lang = owner.code.language?;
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
        Language::Java => {
            let recv = receiver.unwrap_or_default();
            let class = typed_receiver(file, call, recv).unwrap_or(recv);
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
                return local(scope(&owner.code));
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
    if !function(owner) {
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
        if !function(def) || conditional(candidate, def.symbol.start_line) || found.is_some() {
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
    let target = found?;
    compatible_arity(&query.def(target).code, call.arity).then_some(target)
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
