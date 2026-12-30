use crate::{EngineError, EngineResult};

use serde::{Deserialize, Serialize};

/// A path glob using ripgrep's command-line glob semantics.
/// Paths are matched relative to a caller-supplied root.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GlobRule {
    /// A leading `!` excludes matching paths.
    pub pattern: String,
    #[serde(default)]
    pub case_insensitive: bool,
}

impl From<String> for GlobRule {
    fn from(pattern: String) -> Self {
        Self {
            pattern,
            case_insensitive: false,
        }
    }
}

impl From<&str> for GlobRule {
    fn from(pattern: &str) -> Self {
        pattern.to_owned().into()
    }
}

/// At most this many glob rules per query.
const MAX_GLOB_RULES: usize = 1_024;
/// At most this many bytes in one glob pattern.
const MAX_GLOB_BYTES: usize = 4_096;
/// At most this many glob bytes per query in total.
const MAX_TOTAL_GLOB_BYTES: usize = 1_048_576;

/// Rejects glob rules the pattern compiler silently treats as no-ops.
///
/// An empty pattern or a lone `!` filters nothing instead of failing the
/// query, so callers must validate before compiling. The full engine's file
/// selection and the standalone binary share this rule set.
///
/// # Errors
/// Returns an invalid-argument error for a no-op or overlong pattern, or for
/// a rule count or total size over the limit.
pub fn validate_globs(rules: &[GlobRule]) -> EngineResult<()> {
    if rules.len() > MAX_GLOB_RULES
        || rules.iter().map(|rule| rule.pattern.len()).sum::<usize>() > MAX_TOTAL_GLOB_BYTES
    {
        return Err(EngineError::invalid_argument(
            "glob rules exceed the rule count or total pattern size limit",
        ));
    }
    for rule in rules {
        if rule.pattern.is_empty() || rule.pattern == "!" || rule.pattern.len() > MAX_GLOB_BYTES {
            return Err(EngineError::invalid_argument(format!(
                "invalid glob {:?}: expected a non-empty pattern of at most {MAX_GLOB_BYTES} bytes",
                rule.pattern
            )));
        }
    }
    Ok(())
}
