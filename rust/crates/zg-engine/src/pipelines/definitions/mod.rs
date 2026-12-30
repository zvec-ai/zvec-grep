//! Exact definition lookup with the same ranking rules for indexed and source matches.
mod indexed;
pub(crate) mod service;
mod unindexed;

#[cfg(test)]
mod tests;

use tokio_util::sync::CancellationToken;

use zg_code::find::{definition_rank, matches_relative_cpp, matches_scope, preview};

use crate::{EngineError, EngineResult};

fn check_cancelled(signal: Option<&CancellationToken>) -> EngineResult<()> {
    if signal.is_some_and(CancellationToken::is_cancelled) {
        return Err(EngineError::cancelled("definition lookup was cancelled"));
    }
    Ok(())
}
