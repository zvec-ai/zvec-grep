//! Match Rust file modules from declarations without changing stored lexical scopes.

use std::path::Path;

use crate::domain::{CodeMetadata, Language};

#[must_use]
pub fn is_crate_root(file: &Path) -> bool {
    matches!(
        file.file_name().and_then(|n| n.to_str()),
        Some("lib.rs" | "main.rs")
    )
}

#[must_use]
pub fn file_module<'a>(metadata: &CodeMetadata, scope: &'a str) -> Option<&'a str> {
    if metadata.language != Some(Language::Rust) || scope.is_empty() {
        return None;
    }
    let scope = if scope == "crate" {
        ""
    } else {
        scope.strip_prefix("crate::").unwrap_or(scope)
    };
    enclosing_module(scope, metadata.scope.as_deref().unwrap_or(""))
}

#[must_use]
pub fn enclosing_module<'a>(scope: &'a str, lexical_scope: &str) -> Option<&'a str> {
    if lexical_scope.is_empty() {
        Some(scope)
    } else if scope == lexical_scope {
        Some("")
    } else {
        scope.strip_suffix(lexical_scope)?.strip_suffix("::")
    }
}
