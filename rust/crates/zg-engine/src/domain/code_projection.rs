use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::{EngineError, EngineResult};

/// A chunk in projected text, with ordered byte spans in the complete entity.
/// Adjacent spans have exactly one synthetic newline between them. Synthetic
/// newlines at the edges of a chunk are trimmed before storing its bounds.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CodeProjection {
    pub chunk: Range<usize>,
    pub spans: Vec<Range<usize>>,
}

impl CodeProjection {
    pub(crate) fn validate(&self, source: &str) -> EngineResult<()> {
        let mut length = self.spans.len().saturating_sub(1);
        let mut previous = 0;
        for span in &self.spans {
            if span.is_empty() || span.start < previous || source.get(span.clone()).is_none() {
                return Err(EngineError::invalid_argument(
                    "invalid projected source span",
                ));
            }
            length += span.len();
            previous = span.end;
        }
        if self.chunk.is_empty() || self.chunk.len() != length {
            return Err(EngineError::invalid_argument(
                "invalid projected chunk length",
            ));
        }
        Ok(())
    }

    pub(crate) fn text(&self, source: &str) -> String {
        let mut text = String::with_capacity(self.chunk.len());
        for span in &self.spans {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&source[span.clone()]);
        }
        text
    }
}
