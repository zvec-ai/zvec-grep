//! Symbol input validation and workspace-relative source locations.
use std::path::Path;
use zg_code::domain::GlobRule;

/// Maximum length of a symbol query in characters.
pub const MAX_SYMBOL_CHARS: usize = 1024;

pub use zg_code::find::SymbolDefinition;

/// Validate a symbol query and its glob rules before storage is opened.
///
/// # Errors
/// Returns an invalid-argument error for an empty/overlong symbol, a trailing `::`,
/// or invalid glob rules.
pub fn validate_symbol(symbol: &str, globs: &[GlobRule]) -> zg_code::EngineResult<()> {
    let symbol = symbol.trim();
    if symbol.is_empty() || symbol.chars().count() > MAX_SYMBOL_CHARS {
        return Err(zg_code::EngineError::invalid_argument(format!(
            "symbol must contain between 1 and {MAX_SYMBOL_CHARS} characters",
        )));
    }
    if symbol.ends_with("::") {
        return Err(zg_code::EngineError::invalid_argument(
            "expected a symbol name after '::', e.g. 'Foo::bar'",
        ));
    }
    crate::query::glob::GlobMatcher::new(Path::new(""), globs)?;
    Ok(())
}
