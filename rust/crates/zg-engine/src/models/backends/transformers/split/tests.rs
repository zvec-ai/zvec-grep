use tokenizers::{
    Tokenizer, TruncationParams,
    models::bpe::{BPE, Vocab},
    pre_tokenizers::byte_level::ByteLevel,
    processors::roberta::RobertaProcessing,
};
use tokio_util::sync::CancellationToken;

use super::split_text;
use crate::EngineError;

// The merge ends inside the UTF-8 encoding of 'é' in "aé". A small probe
// exercises multiple overflow windows without needing model artifacts.
fn probe() -> Tokenizer {
    let mut alphabet = ByteLevel::alphabet().into_iter().collect::<Vec<_>>();
    alphabet.sort_unstable();
    let mut vocab = alphabet
        .into_iter()
        .zip(0_u32..)
        .map(|(ch, id)| (ch.to_string(), id))
        .collect::<Vocab>();
    vocab.insert("aÃ".into(), 256);
    let model = BPE::builder()
        .vocab_and_merges(vocab, vec![("a".into(), "Ã".into())])
        .build()
        .expect("fixture BPE");
    let mut tokenizer = Tokenizer::new(model);
    tokenizer.with_pre_tokenizer(Some(ByteLevel::default().add_prefix_space(false)));
    tokenizer.with_post_processor(Some(
        RobertaProcessing::new(("</s>".into(), 257), ("<s>".into(), 258)).add_prefix_space(false),
    ));
    tokenizer
        .with_truncation(Some(TruncationParams {
            max_length: 23,
            ..TruncationParams::default()
        }))
        .expect("fixture probe");
    tokenizer
}

#[test]
fn respects_exact_limit_and_stops_after_the_last_full_window() {
    let tokenizer = probe();
    for size in [0, 1, 20] {
        let pieces = split_text(&tokenizer, "", &"x".repeat(size), 22, true, None).expect("fits");
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0], 0..size);
    }
    let pieces = split_text(&tokenizer, "", &"x".repeat(37), 22, true, None).expect("two windows");
    assert_eq!(pieces, [0..20, 17..37]);
    let pieces = split_text(&tokenizer, "", &"x".repeat(22), 22, false, None)
        .expect("all tokens available without special tokens");
    assert_eq!(pieces.len(), 1);
    assert_eq!(pieces[0], 0..22);
}

#[test]
fn preserves_source_and_recounts_each_prefixed_slice_across_probe_overflow() {
    let tokenizer = probe();
    let prefix = "#\n";
    for text in [
        " \taée\u{301} 中😄\r\n ".repeat(24),
        "  ".repeat(48),
        "😃".repeat(32),
        "aé".repeat(40),
    ] {
        let pieces = split_text(&tokenizer, prefix, &text, 13, true, None).expect("split text");
        assert!(pieces.len() > 2);
        let mut covered = 0;
        for range in pieces {
            assert!(range.start <= covered && range.end > covered);
            let input = format!("{prefix}{}", &text[range.clone()]);
            let encoding = tokenizer.encode(input, true).expect("verify slice");
            assert!(encoding.get_overflowing().is_empty());
            assert!(encoding.len() <= 13);
            covered = range.end;
        }
        assert_eq!(covered, text.len());
    }
}

#[test]
fn rejects_impossible_budgets_and_honors_cancellation_without_changing_probe() {
    let tokenizer = probe();
    for (prefix, text, limit) in [("", "😀", 5), ("x\n", "y", 4)] {
        let error =
            split_text(&tokenizer, prefix, text, limit, true, None).expect_err("cannot fit");
        assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
    }
    let signal = CancellationToken::new();
    signal.cancel();
    let error = split_text(&tokenizer, "", "x", 6, true, Some(&signal)).expect_err("cancelled");
    assert_eq!(error.code(), EngineError::CANCELLED);
    let pieces = split_text(&tokenizer, "", "😀", 6, true, None).expect("still usable");
    assert_eq!(pieces.len(), 1);
    assert_eq!(pieces[0], 0..4);
}
