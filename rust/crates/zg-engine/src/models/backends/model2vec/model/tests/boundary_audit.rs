//! Local CPU audit: copy the three pinned `Model2Vec` caches into an isolated
//! `ZVEC_GREP_MODEL_CACHE`, then run `cargo +1.98.0 test -p zg-engine
//! model2vec_local_boundary_audit --lib -- --ignored --nocapture`.
//! No download is needed: artifacts must exist and match the catalog hashes.
//!
//! Token counts are audit observations, not fields of `EmbeddingResult`. The
//! public result's `truncated` indices and actual vectors are checked separately.
//! The pinned Potion Code model card describes static embeddings without a
//! positional limit; 1024 is this application's fragment budget, retained from catalog
//! change f247f7d (which deliberately replaced the earlier 8192 setting).
//! <https://huggingface.co/minishlab/potion-code-16M-v2/blob/e9d2a44ca6a05ac6685f3b23709ea57eb7352d5b/README.md>
use super::*;
use model2vec_rs::model::StaticModel;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokenizers::Tokenizer;

#[tokio::test]
#[ignore = "requires an isolated local cache of all three pinned Model2Vec models; CPU only"]
async fn model2vec_local_boundary_audit() {
    let cache = std::env::var_os("ZVEC_GREP_MODEL_CACHE")
        .map(std::path::PathBuf::from)
        .expect("isolated local cache");
    let mut passed = true;
    for reference in [
        "local/potion-code-16m-v2",
        "local/potion-retrieval-32m",
        "local/potion-multilingual-128m",
    ] {
        let entry = crate::models::catalog::get_embedding_model_catalog_entry(reference)
            .and_then(crate::models::catalog::EmbeddingCatalogEntry::model2vec_config)
            .expect("Model2Vec catalog entry");
        let root = cache
            .join("model2vec")
            .join(entry.download.hugging_face.repo.replace('/', "--"))
            .join(entry.download.hugging_face.revision);
        let artifacts = verify_local_artifacts(&root, entry).await;
        let tokenizer_path = root.join("tokenizer/tokenizer.json");
        let mut original = Tokenizer::from_file(&tokenizer_path).expect("artifact tokenizer");
        let embedded_truncation = original.get_truncation().cloned();
        let serialized_length = original
            .encode("hello ".repeat(1025), false)
            .expect("serialized behavior")
            .len();
        original
            .with_truncation(None)
            .expect("unlimited reference tokenizer");
        let hello = original
            .encode("hello", false)
            .expect("one token")
            .get_ids()
            .to_vec();
        let tail = original
            .encode("world", false)
            .expect("one distinct token")
            .get_ids()
            .to_vec();
        assert_eq!(hello.len(), 1);
        assert_eq!(tail.len(), 1);
        assert_ne!(hello, tail);
        let model = Model2VecEmbeddingModel::new(
            entry,
            ModelConfig {
                cache_dir: Some(cache.clone()),
                ..Default::default()
            },
            crate::models::runtime::ModelComputeRuntime::shared(),
        );
        assert_upstream_loader_parity(&model, &root, &tokenizer_path, entry).await;
        let limit = model
            .info()
            .max_input_tokens()
            .expect("declared token limit");
        let mut observations = Vec::new();
        for purpose in [EmbeddingPurpose::Document, EmbeddingPurpose::Query] {
            for target in [513, limit - 1, limit, limit + 1] {
                let (matches, observation) =
                    audit_boundary(&model, &original, (hello[0], tail[0]), purpose, target).await;
                passed &= matches;
                observations.push(observation);
            }
            let suffix_changes_vector = suffix_changes_vector(&model, purpose).await;
            passed &= suffix_changes_vector;
            observations.push(json!({"purpose":format!("{purpose:?}"),"suffix_513_to_1024_changes_vector":suffix_changes_vector}));
        }
        println!(
            "MODEL2VEC_BOUNDARY_AUDIT={}",
            json!({"model":reference,"revision":entry.revision,"limit":limit,"embedded_truncation":embedded_truncation,"serialized_tokenizer_length_for_1025":serialized_length,"artifacts":artifacts,"observations":observations})
        );
    }
    assert!(
        passed,
        "all model2vec length contracts and suffix vectors must match"
    );
}

async fn assert_upstream_loader_parity(
    model: &Model2VecEmbeddingModel,
    root: &Path,
    tokenizer_path: &Path,
    entry: Model2VecConfig,
) {
    let samples = [
        "fn parse(x: u32) { x + 1 }",
        "中文分词与检索",
        "hello [PAD] world",
    ]
    .map(str::to_owned);
    let (backend, vectors) = {
        let upstream = StaticModel::from_bytes(
            tokio::fs::read(tokenizer_path)
                .await
                .expect("read tokenizer"),
            tokio::fs::read(root.join(entry.model_file))
                .await
                .expect("read weights"),
            b"{}",
            Some(entry.normalize),
        )
        .expect("upstream byte loader")
        .with_max_length(None);
        (upstream.tokenizer().backend(), upstream.encode(&samples))
    };
    model
        .prepare(EmbeddingPrepareOptions::default())
        .await
        .expect("prepare local CPU model");
    let loaded = model
        .ensure_loaded(None, None)
        .await
        .expect("prepared model");
    if entry.reference == "local/potion-code-16m-v2" {
        assert_eq!(
            backend,
            model2vec_rs::model::TokenizerBackend::GuardedWordPiece
        );
    }
    assert_eq!(loaded.tokenizer().backend(), backend, "{}", entry.reference);
    assert_eq!(loaded.encode(&samples), vectors, "{}", entry.reference);
}

async fn verify_local_artifacts(root: &Path, entry: Model2VecConfig) -> Vec<serde_json::Value> {
    let mut artifacts = Vec::new();
    for artifact in entry.download.artifacts {
        let path = root.join(if artifact.path == entry.tokenizer_file {
            "tokenizer/tokenizer.json"
        } else {
            artifact.path
        });
        let bytes = tokio::fs::read(&path)
            .await
            .expect("pinned local artifact must exist before prepare");
        let digest = hex::encode(Sha256::digest(&bytes));
        assert_eq!(digest, artifact.sha256);
        assert_eq!(
            u64::try_from(bytes.len()).expect("file length"),
            artifact.size
        );
        artifacts.push(json!({"path":path,"sha256":digest}));
    }
    artifacts
}

async fn audit_boundary(
    model: &Model2VecEmbeddingModel,
    original: &Tokenizer,
    tokens: (u32, u32),
    purpose: EmbeddingPurpose,
    target: usize,
) -> (bool, serde_json::Value) {
    let text = "hello ".repeat(512) + &"world ".repeat(target - 512);
    let expected_ids = [vec![tokens.0; 512], vec![tokens.1; target - 512]].concat();
    assert_eq!(
        original
            .encode(text.as_str(), false)
            .expect("independent full count")
            .get_ids(),
        expected_ids
    );
    let root = model
        .model_cache_dir
        .join("model2vec")
        .join(model.entry.repo.replace('/', "--"))
        .join(model.entry.revision);
    let weight_bytes = tokio::fs::read(root.join(model.entry.model_file))
        .await
        .expect("read weights");
    let table = super::super::super::safetensors::dense_embedding_table(
        &weight_bytes,
        model.entry.embedding_tensor,
        model.entry.dimension,
    )
    .expect("valid weights")
    .expect("dense Potion table");
    drop(weight_bytes);
    let mut expected = vec![0.0_f64; table.dimension];
    for id in expected_ids {
        let row = id as usize;
        assert!(row < table.rows);
        for (sum, weight) in expected
            .iter_mut()
            .zip(&table.values[row * table.dimension..])
        {
            *sum += f64::from(*weight);
        }
    }
    let norm = expected.iter().map(|x| x * x).sum::<f64>().sqrt();
    for v in &mut expected {
        *v /= norm;
    }
    let result = model
        .embed(
            &[vec![Content::Code(text)]],
            EmbeddingOptions {
                purpose,
                ..Default::default()
            },
        )
        .await
        .expect("boundary embedding");
    let vector_matches = result.vectors[0]
        .iter()
        .zip(&expected)
        .all(|(a, b)| (f64::from(*a) - b).abs() < 1e-5);
    let matches = result.truncated.is_empty() && vector_matches;
    (
        matches,
        json!({"purpose":format!("{purpose:?}"),"target":target,
        "truncated":result.truncated,"vector_matches":vector_matches,"passed":matches}),
    )
}

async fn suffix_changes_vector(model: &Model2VecEmbeddingModel, purpose: EmbeddingPurpose) -> bool {
    let base = model
        .embed(
            &[vec![Content::Text("hello ".repeat(512))]],
            EmbeddingOptions {
                purpose,
                ..Default::default()
            },
        )
        .await
        .expect("prefix vector");
    let extended = model
        .embed(
            &[vec![Content::Text(
                "hello ".repeat(512) + &"world ".repeat(512),
            )]],
            EmbeddingOptions {
                purpose,
                ..Default::default()
            },
        )
        .await
        .expect("suffix vector");
    base.vectors[0]
        .iter()
        .zip(&extended.vectors[0])
        .any(|(a, b)| (a - b).abs() > 1e-5)
}
