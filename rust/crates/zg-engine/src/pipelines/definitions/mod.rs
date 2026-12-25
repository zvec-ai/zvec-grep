//! Exact definition lookup with the same ranking rules for indexed and source matches.
mod indexed;
mod preview;
pub(crate) mod service;
mod unindexed;

#[cfg(test)]
mod tests;

use tokio_util::sync::CancellationToken;

use crate::{
    EngineError, EngineResult,
    domain::{CodeMetadata, Language, SymbolType},
    pipelines::symbols::lookup::lexical_scope,
};

fn check_cancelled(signal: Option<&CancellationToken>) -> EngineResult<()> {
    if signal.is_some_and(CancellationToken::is_cancelled) {
        return Err(EngineError::cancelled("definition lookup was cancelled"));
    }
    Ok(())
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum DefinitionRank {
    Definition,
    Implementation,
    Declaration,
}

fn definition_rank(code: &CodeMetadata) -> DefinitionRank {
    if code.is_declaration {
        return DefinitionRank::Declaration;
    }
    // Graph-free indexes classify both structs and impl blocks as Class and
    // leave declares_type unset. The indexed signature retains the impl keyword.
    if code.language == Some(Language::Rust)
        && code.symbol_type == Some(SymbolType::Class)
        && !code.declares_type
        && code.signature.as_deref().is_some_and(|signature| {
            signature
                .split(|c: char| c.is_whitespace() || c == '<')
                .any(|word| word == "impl")
        })
    {
        return DefinitionRank::Implementation;
    }
    DefinitionRank::Definition
}

// Only fall back from Type::method to a namespace-qualified C++ function.
// Absolute queries and explicit namespace paths must match in full.
fn matches_relative_cpp(code: &CodeMetadata, symbol: &str) -> bool {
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

fn matches_scope(code: &CodeMetadata, scope: &str) -> bool {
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
