use super::*;
use serde_json::json;

pub(super) fn tokenizer_bytes(direction: Option<&str>, invalid: bool) -> Vec<u8> {
    let mut vocab = json!({"[UNK]": 0, "both": 1, "tokens": 2, "third": 3});
    if invalid {
        vocab["invalid"] = json!(4);
    }
    serde_json::to_vec(&json!({
        "version":"1.0", "truncation":direction.map(|d| json!({"direction":d, "max_length":512,
            "strategy":"LongestFirst", "stride":0})), "padding":null, "added_tokens":[],
        "normalizer":null, "pre_tokenizer":{"type":"WhitespaceSplit"}, "post_processor":null,
        "decoder":null, "model":{"type":"WordPiece","unk_token":"[UNK]","continuing_subword_prefix":"##",
            "max_input_chars_per_word":100,"vocab":vocab}
    })).expect("fixture tokenizer")
}

pub(super) fn weights() -> Vec<u8> {
    let mut header = serde_json::to_vec(&json!({"embeddings":{"dtype":"F32","shape":[4,3],
        "data_offsets":[0,48]}}))
    .expect("tensor header");
    header.resize(header.len().next_multiple_of(8), b' ');
    let mut bytes = u64::try_from(header.len())
        .expect("small fixture header")
        .to_le_bytes()
        .to_vec();
    bytes.extend(header);
    for value in [0_f32, 0., 0., 1., 0., 0., 0., 1., 0., 0., 0., 1.] {
        bytes.extend(value.to_le_bytes());
    }
    bytes
}

#[tokio::test]
async fn model_uses_full_input_despite_serialized_truncation() {
    for direction in ["Left", "Right"] {
        let root = TempDir::new().expect("fixture cache");
        let entry = fixture_entry();
        let cache = root
            .path()
            .join("model2vec/test--potion/0123456789abcdef/tokenizer");
        tokio::fs::create_dir_all(&cache)
            .await
            .expect("create tokenizer directory");
        let path = cache.join("tokenizer.json");
        tokio::fs::write(&path, b"{invalid")
            .await
            .expect("write invalid tokenizer");
        let model = Model2VecEmbeddingModel::with_dependencies(
            entry,
            ModelConfig {
                cache_dir: Some(root.path().to_owned()),
                ..Default::default()
            },
            Arc::new(FixtureDependencies::default()),
            crate::models::runtime::ModelComputeRuntime::shared(),
        );
        assert!(
            model
                .prepare(EmbeddingPrepareOptions::default())
                .await
                .is_err()
        );
        tokio::fs::write(&path, tokenizer_bytes(Some(direction), false))
            .await
            .expect("repair tokenizer");
        for purpose in [EmbeddingPurpose::Query, EmbeddingPurpose::Document] {
            let input = "both ".repeat(1024) + "missing third";
            let result = model
                .embed(
                    &[vec![Content::Text(input)]],
                    EmbeddingOptions {
                        purpose,
                        ..Default::default()
                    },
                )
                .await
                .expect("encode full fixture");
            assert!(result.truncated.is_empty());
            assert!(result.vectors[0][0] > 0.99);
            assert!(result.vectors[0][2] > 0.0);
        }
    }
}
