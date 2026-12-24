//! Exact symbol selection, candidate loading and source coordinates.
use super::{rust_modules::RustModules, storage::SymbolStorage};
use crate::{
    EngineError, EngineResult,
    api::symbols::SymbolDefinition,
    domain::{CodeMetadata, EntityId, EntityMetadata, FileRecord, Language, Range, SymbolType},
    pipelines::indexed_search::path_filter::resolve_glob_filter,
    storage::{
        ReadView,
        types::{StorageSearchFilter, StoredEntity},
    },
};
use std::{
    collections::{HashMap, HashSet},
    ops::ControlFlow,
    path::Path,
};

pub(crate) fn split_symbol(symbol: &str) -> (String, Option<String>) {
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

pub(crate) fn dotted_symbol(symbol: &str, name: &str) -> Option<(String, Option<String>)> {
    name.rsplit_once('.')
        .filter(|(scope, name)| !scope.is_empty() && !name.is_empty())
        .map(|_| split_symbol(&symbol.replace('.', "::")))
}

pub(crate) fn select_exact<T>(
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

pub(crate) fn compare_symbols(a: &SymbolDefinition, b: &SymbolDefinition) -> std::cmp::Ordering {
    a.file_path
        .cmp(&b.file_path)
        .then_with(|| a.start_line.cmp(&b.start_line))
        .then_with(|| a.name.cmp(&b.name))
}

pub(crate) fn symbol_filter(
    storage: &impl SymbolStorage,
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

pub(crate) fn lexical_scope(code: &CodeMetadata) -> String {
    code.scope.as_deref().unwrap_or("").replace('.', "::")
}

pub(crate) fn visit_symbols(
    storage: &ReadView<'_>,
    name: &str,
    scope: Option<&str>,
    filter: Option<&StorageSearchFilter>,
    check_cancelled: impl Fn() -> EngineResult<()>,
    matches_scope: impl Fn(&CodeMetadata, &str) -> bool,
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
        check_cancelled()?;
        let mut owners: HashMap<_, _> = storage
            .fetch_code_metadata(batch)?
            .into_iter()
            .filter_map(|(id, (file_id, metadata))| {
                if metadata.symbol_name.as_deref() != Some(name) {
                    return None;
                }
                let module = scope.filter(|scope| !matches_scope(&metadata, scope));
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

pub(crate) fn load_symbols(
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

pub(crate) fn describe(stored: &StoredEntity) -> Option<SymbolDefinition> {
    let Some(EntityMetadata::Code(metadata)) = stored.entity.metadata() else {
        return None;
    };
    describe_symbol(
        metadata,
        stored.file.relative_path().as_path(),
        &stored.entity.source_range(),
    )
}

pub(crate) fn describe_symbol(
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

// Only fall back from Type::method to a namespace-qualified C++ function.
// Absolute queries and explicit namespace paths must match in full.
pub(crate) fn matches_relative_cpp(code: &CodeMetadata, symbol: &str) -> bool {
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

pub(crate) fn matches_scope(code: &CodeMetadata, scope: &str) -> bool {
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
