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
    pipelines::symbols::lookup::{matches_relative_cpp, matches_scope},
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
