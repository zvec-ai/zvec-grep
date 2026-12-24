//! Symbol input validation and workspace-relative source locations.
use super::native_path;
use crate::domain::GlobRule;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Maximum length of a symbol query in characters.
pub const MAX_SYMBOL_CHARS: usize = 1024;

pub(super) fn validate_symbol(symbol: &str, globs: &[GlobRule]) -> crate::EngineResult<()> {
    let symbol = symbol.trim();
    if symbol.is_empty() || symbol.chars().count() > MAX_SYMBOL_CHARS {
        return Err(crate::EngineError::invalid_argument(format!(
            "symbol must contain between 1 and {MAX_SYMBOL_CHARS} characters",
        )));
    }
    if symbol.ends_with("::") {
        return Err(crate::EngineError::invalid_argument(
            "expected a symbol name after '::', e.g. 'Foo::bar'",
        ));
    }
    crate::file_selection::GlobMatcher::new(Path::new(""), globs)?;
    Ok(())
}

/// A definition in workspace-relative source coordinates.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolDefinition {
    pub name: String,
    #[serde(with = "native_path")]
    pub file_path: PathBuf,
    pub start_line: usize,
    pub end_line: usize,
}
