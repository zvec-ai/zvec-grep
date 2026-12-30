//! Exact symbol selection and source coordinates, without storage access.
use std::{cmp::Ordering, path::Path};

use super::symbols::SymbolDefinition;
use crate::{
    EngineError, EngineResult,
    domain::{CodeMetadata, GlobRule, Range, validate_globs},
};

/// Maximum length of a symbol query in characters.
pub const MAX_SYMBOL_CHARS: usize = 1024;

/// Validate a symbol and its ordered glob filters before selecting a query route.
///
/// # Errors
/// Returns an invalid-argument error for a malformed symbol or glob.
pub fn validate_symbol(symbol: &str, globs: &[GlobRule]) -> EngineResult<()> {
    let symbol = symbol.trim();
    if symbol.is_empty() || symbol.chars().count() > MAX_SYMBOL_CHARS {
        return Err(EngineError::invalid_argument(format!(
            "symbol must contain between 1 and {MAX_SYMBOL_CHARS} characters"
        )));
    }
    if symbol.ends_with("::") {
        return Err(EngineError::invalid_argument(
            "expected a symbol name after '::', e.g. 'Foo::bar'",
        ));
    }
    validate_globs(globs)?;
    zg_pattern::selection::compile_globs(
        Path::new(""),
        globs
            .iter()
            .map(|glob| (glob.pattern.as_str(), glob.case_insensitive)),
    )
    .map_err(|error| EngineError::invalid_argument(format!("invalid file glob: {error}")))?;
    Ok(())
}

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
