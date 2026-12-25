//! A fragment boundary must not turn part of a word into an FTS token.
//! Keep source ranges, previews and embeddings intact. Override only the FTS
//! body for split words and generated Word table separators.

use std::{borrow::Cow, collections::HashMap, ops::Range};

use unicode_segmentation::UnicodeSegmentation;

use crate::{
    EngineError, EngineResult,
    domain::{Content, Entity, FragmentId, Range as SourceRange, WordFieldOrigin},
    pipelines::document::{continuous_text, is_document},
};

pub(super) struct AlignedBody {
    pub start: usize,
    pub content: Content,
}

pub(super) fn aligned_bodies<'a, I>(
    mut entities: &'a [Entity<I>],
    tokenizer: &str,
) -> EngineResult<HashMap<&'a FragmentId, AlignedBody>> {
    let mut aligned = HashMap::new();
    while let Some((first, rest)) = entities.split_first() {
        entities = rest;
        let Content::Text(body) = first.content() else {
            continue;
        };
        let (text, spans) = if let Some(map) = first.word_source_map() {
            // Notes have independent offsets. Never concatenate adjacent Word entities.
            // Mask only generated separators, preserving UTF-8 byte coordinates for evidence.
            let mut text = Cow::Borrowed(body.as_str());
            for part in &map.parts {
                if part.origin == WordFieldOrigin::SyntheticSeparator {
                    text.to_mut()
                        .replace_range(part.range.clone(), &" ".repeat(part.range.len()));
                }
            }
            (text, Vec::new())
        } else if tokenizer != "ngram" && is_document(first) {
            continuous_text(first, body, rest)
        } else {
            continue;
        };
        if spans.is_empty()
            && matches!(text, Cow::Borrowed(_))
            && (first.fragments().len() == 1 || tokenizer == "ngram")
        {
            continue;
        }
        let (following, rest) = rest.split_at(spans.len());
        entities = rest;
        let group = std::iter::once((first, 0..body.len())).chain(following.iter().zip(spans));
        let mut fragments = Vec::new();
        for (entity, window) in group {
            for fragment in entity.fragments() {
                let span = match &fragment.range {
                    SourceRange::Full => window.clone(),
                    SourceRange::Byte(bytes) => {
                        let position = |offset| {
                            usize::try_from(offset)
                                .map(|n| window.start + n)
                                .map_err(|_| {
                                    EngineError::invalid_argument("invalid fragment offset")
                                })
                        };
                        position(bytes.start_offset())?..position(bytes.end_offset())?
                    }
                    _ => return Err(EngineError::internal("invalid document fragment")),
                };
                fragments.push((&fragment.id, span));
            }
        }
        let mut ranges = fragments
            .iter()
            .map(|(_, span)| span.clone())
            .collect::<Vec<_>>();
        if tokenizer == "whitespace" {
            // Punctuation such as the hyphen in red-blue is part of the token.
            let words = text.split_whitespace().map(|word| {
                let span = text.substr_range(word).expect("word is a source slice");
                (span.start, word)
            });
            align_words(words, &mut ranges);
        } else if tokenizer != "ngram" {
            // N-grams are local character sequences. Extending a fragment to a
            // whole word would move suffix matches outside its source range.
            align_words(text.unicode_word_indices(), &mut ranges);
        }
        for ((id, original), range) in fragments.into_iter().zip(ranges) {
            if original != range
                || (first.word_source_map().is_some() && body[original] != text[range.clone()])
            {
                aligned.insert(
                    id,
                    AlignedBody {
                        start: range.start,
                        content: Content::Text(text[range].to_owned()),
                    },
                );
            }
        }
    }
    Ok(aligned)
}

/// Sweep the original words and fragment edges together. Keep complete words
/// in overlapping fragments so a phrase spanning a cut can still be recalled.
/// If a word fits no fragment, index it once at the farthest-reaching fragment
/// that contains its start. Never manufacture a prefix or suffix in its place.
fn align_words<'a>(words: impl Iterator<Item = (usize, &'a str)>, ranges: &mut [Range<usize>]) {
    // Fragment order can restart inside a previous entity's last fragment.
    let mut starts: Vec<_> = ranges
        .iter()
        .enumerate()
        .map(|(i, r)| (r.start, i))
        .collect();
    let mut ends: Vec<_> = ranges.iter().enumerate().map(|(i, r)| (r.end, i)).collect();
    starts.sort_unstable();
    ends.sort_unstable();
    let mut starts = starts.into_iter().peekable();
    let mut ends = ends.into_iter().peekable();
    let mut farthest = (0, 0);
    for (start, word) in words {
        let end = start + word.len();
        while let Some((_, i)) = starts.next_if(|&(at, _)| at <= start) {
            farthest = farthest.max((ranges[i].end, i));
        }
        while let Some((at, i)) = ends.next_if(|&(at, _)| at < end) {
            if at > start && ranges[i].start <= start {
                ranges[i].end = if i == farthest.1 { end } else { start };
            }
        }
        while let Some((_, i)) = starts.next_if(|&(at, _)| at < end) {
            farthest = farthest.max((ranges[i].end, i));
            ranges[i].start = end.min(ranges[i].end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_preserves_shared_words_and_omits_artificial_tokens_at_both_edges() {
        let text = "unemployment rose across borders";
        let mut ranges = [0..23, 2..text.len()];
        align_words(text.unicode_word_indices(), &mut ranges);
        assert_eq!(&text[ranges[0].clone()], "unemployment rose ");
        assert_eq!(&text[ranges[1].clone()], " rose across borders");
    }

    #[test]
    fn words_longer_than_overlap_are_owned_once_even_with_nested_fragments() {
        let text = "中😀 café\u{301} international trade";
        let start = text.find("international").expect("word");
        let mut ranges = [0..start + 4, start + 2..start + 8, start + 1..text.len()];
        align_words(text.unicode_word_indices(), &mut ranges);
        assert_eq!(&text[ranges[0].clone()], "中😀 café\u{301} international");
        assert!(ranges[1].is_empty());
        assert_eq!(&text[ranges[2].clone()], " trade");
    }

    #[test]
    fn every_unicode_cut_preserves_exactly_the_original_word_positions() {
        let text = "税率 café\u{301} 😀 unemployment κόσμος 北京 42.5";
        let positions = |span: Range<usize>| {
            let base = span.start;
            text[span]
                .unicode_word_indices()
                .map(move |(offset, word)| (base + offset, word))
        };
        let expected = positions(0..text.len()).collect::<std::collections::BTreeSet<_>>();
        for (end, _) in text.char_indices().skip(1) {
            for (start, _) in text.char_indices().take_while(|&(i, _)| i <= end) {
                let mut ranges = [0..end, start..text.len()];
                align_words(text.unicode_word_indices(), &mut ranges);
                let actual = ranges
                    .into_iter()
                    .flat_map(positions)
                    .collect::<std::collections::BTreeSet<_>>();
                assert_eq!(actual, expected, "overlap {start}..{end}");
            }
        }
    }
}
