//! Split documents at source byte offsets before the inference tokenizer truncates.

use std::{borrow::Cow, iter, ops::Range};

use tokenizers::{Encoding, Tokenizer};
use tokio_util::sync::CancellationToken;

use crate::models::spi::ModelError;

/// Use the loaded, unpadded, right-truncating probe with zero stride. The prefix
/// is repeated for each input but is never part of the returned source ranges.
/// Token counts include the prefix and all special tokens.
pub(super) fn split_text(
    tokenizer: &Tokenizer,
    prefix: &str,
    text: &str,
    max_tokens: usize,
    add_special_tokens: bool,
    signal: Option<&CancellationToken>,
) -> Result<Vec<Range<usize>>, ModelError> {
    let check = || {
        if signal.is_some_and(CancellationToken::is_cancelled) {
            return Err(ModelError::cancelled("Document splitting was cancelled"));
        }
        Ok(())
    };
    let encode = |part: &str| {
        check()?;
        let input = if prefix.is_empty() {
            Cow::Borrowed(part)
        } else {
            Cow::Owned(format!("{prefix}{part}"))
        };
        let encoding = tokenizer
            .encode(input.as_ref(), add_special_tokens)
            .map_err(|error| {
                ModelError::internal("Document tokenization failed").with_cause(error)
            })?;
        check()?;
        Ok::<_, ModelError>(encoding)
    };
    let fits = |e: &Encoding| e.len() <= max_tokens && e.get_overflowing().is_empty();
    let full = encode(text)?;
    if fits(&full) {
        return Ok(iter::once(0..text.len()).collect());
    }
    let overhead = encode("")?;
    if !fits(&overhead) || overhead.len() == max_tokens {
        return Err(ModelError::invalid_argument(
            "Document prefix and special tokens leave no room for text",
        ));
    }
    let budget = max_tokens - overhead.len();
    let overlap = budget.saturating_mul(15) / 100;

    // Overflow offsets refer to the original input. Use ends only: byte BPE
    // can repeat an offset, and trimmed spaces can have an empty offset span.
    let ends = iter::once(&full)
        .chain(full.get_overflowing())
        .flat_map(Encoding::get_offsets)
        .filter(|&&(_, end)| end > prefix.len())
        .map(|&(_, end)| text.floor_char_boundary(end - prefix.len()))
        .collect::<Vec<_>>();
    let mut ranges = Vec::new();
    let (mut first, mut start, mut covered) = (0, 0, 0);
    while covered < text.len() {
        let remaining = &ends[first..];
        let next = text.ceil_char_boundary(covered + 1);
        let mut end = if remaining.len() <= budget {
            text.len()
        } else {
            remaining[budget - 1].max(next)
        };
        // A boundary can change BPE merges or cover only part of a multibyte
        // character's tokens. Recheck just this window, never the entire suffix.
        let mut backoff = 1;
        loop {
            let piece = encode(&text[start..end])?;
            if fits(&piece) {
                ranges.push(start..end);
                break;
            }
            if end > next {
                end = text
                    .floor_char_boundary(end.saturating_sub(backoff))
                    .max(next);
                backoff = backoff.saturating_mul(2);
            } else if start < covered {
                start = covered;
            } else {
                return Err(ModelError::invalid_argument(
                    "A document character exceeds the available token budget",
                ));
            }
        }
        if end == text.len() {
            break;
        }
        let used = remaining
            .iter()
            .take_while(|&&offset| offset <= end)
            .count();
        let advance = used.saturating_sub(overlap);
        start = if advance > 0 && remaining[advance - 1] > start {
            remaining[advance - 1]
        } else {
            end
        };
        first += remaining
            .iter()
            .take_while(|&&offset| offset <= start)
            .count();
        covered = end;
    }
    Ok(ranges)
}

#[cfg(test)]
mod tests;
