//! Exact symbol selection and source coordinates, without storage access.
use std::{cmp::Ordering, path::Path};

use super::symbols::SymbolDefinition;
use crate::domain::{CodeMetadata, Range};

#[must_use]
pub fn split_symbol(symbol: &str) -> (String, Option<String>) {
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

#[must_use]
pub fn dotted_symbol(symbol: &str, name: &str) -> Option<(String, Option<String>)> {
    name.rsplit_once('.')
        .filter(|(scope, name)| !scope.is_empty() && !name.is_empty())
        .map(|_| split_symbol(&symbol.replace('.', "::")))
}

#[must_use]
pub fn compare_symbols(a: &SymbolDefinition, b: &SymbolDefinition) -> Ordering {
    a.file_path
        .cmp(&b.file_path)
        .then_with(|| a.start_line.cmp(&b.start_line))
        .then_with(|| a.name.cmp(&b.name))
}

#[must_use]
pub fn lexical_scope(code: &CodeMetadata) -> String {
    code.scope.as_deref().unwrap_or("").replace('.', "::")
}

#[must_use]
pub fn describe_symbol(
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
