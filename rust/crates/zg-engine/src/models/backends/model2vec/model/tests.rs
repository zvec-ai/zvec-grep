use std::{
    path::Path,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use tempfile::TempDir;

use crate::domain::{Content, model::EmbeddingMetric};
use crate::{
    domain::model::{EmbeddingPurpose, ModelConfig, ModelProgress},
    models::{
        artifacts::ArtifactDownloadProgress,
        catalog::Model2VecConfig,
        spi::{EmbeddingModel, EmbeddingOptions, EmbeddingPrepareOptions},
    },
};

use super::{
    Model2VecDependencies, Model2VecEmbeddingModel, Model2VecResolvedArtifacts,
    ModelDownloadProgressReporter,
};

mod boundary_audit;
mod tokenization;

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn embeds_fixture_and_reuses_loaded_assets() {
    let root = TempDir::new().expect("temporary directory should be created");
    let dependencies = Arc::new(FixtureDependencies::default());
    let model = Model2VecEmbeddingModel::with_dependencies(
        fixture_entry(),
        ModelConfig {
            cache_dir: Some(root.path().to_path_buf()),
            ..ModelConfig::default()
        },
        dependencies.clone(),
        crate::models::runtime::ModelComputeRuntime::shared(),
    );
    assert_eq!(model.concurrency_defaults().initial, 2);

    let progress = Arc::new(StdMutex::new(Vec::new()));
    let captured = Arc::clone(&progress);
    model
        .prepare(EmbeddingPrepareOptions {
            on_progress: Some(Arc::new(move |event| {
                captured
                    .lock()
                    .expect("progress lock should not be poisoned")
                    .push(event);
            })),
            ..EmbeddingPrepareOptions::default()
        })
        .await
        .expect("fixture model should prepare");
    let result = model
        .embed(
            &[
                vec![Content::Text("both tokens".to_owned())],
                vec![Content::Text("unknown-only".to_owned())],
                vec![Content::Code("third token".to_owned())],
            ],
            EmbeddingOptions {
                purpose: EmbeddingPurpose::Query,
                ..EmbeddingOptions::default()
            },
        )
        .await
        .expect("fixture inputs should embed");

    assert!(result.truncated.is_empty());
    assert!((result.vectors[0][0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1.0e-7);
    assert!((result.vectors[0][1] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1.0e-7);
    assert!(result.vectors[0][2].abs() <= f32::EPSILON);
    assert_eq!(result.vectors[1], [0.0, 0.0, 0.0]);
    assert_eq!(result.vectors[2], [0.0, 0.0, 1.0]);
    assert_eq!(
        *progress
            .lock()
            .expect("progress lock should not be poisoned"),
        [
            ModelProgress::Preparing {
                model_ref: "local/test-potion".to_owned(),
            },
            ModelProgress::Downloading {
                model_ref: "local/test-potion".to_owned(),
                downloaded_bytes: Some(4),
                total_bytes: Some(16),
            },
            ModelProgress::Downloading {
                model_ref: "local/test-potion".to_owned(),
                downloaded_bytes: Some(8),
                total_bytes: Some(16),
            },
            ModelProgress::Ready {
                model_ref: "local/test-potion".to_owned(),
            },
        ]
    );
    assert_eq!(dependencies.downloads.load(Ordering::Relaxed), 2);

    model
        .embed(
            &[vec![Content::Text("cached".to_owned())]],
            EmbeddingOptions::default(),
        )
        .await
        .expect("loaded model should be reused");
    assert_eq!(dependencies.downloads.load(Ordering::Relaxed), 2);

    let loaded = {
        let state = model.state.lock().await;
        Arc::downgrade(state.loaded.as_ref().expect("loaded model"))
    };
    drop(model);
    assert!(
        loaded.upgrade().is_none(),
        "dropping the model releases its loaded resources"
    );
}

#[tokio::test]
async fn concurrent_embeddings_share_one_lazy_loaded_runtime() {
    let root = TempDir::new().expect("temporary directory should be created");
    let dependencies = Arc::new(FixtureDependencies::default());
    let model = Model2VecEmbeddingModel::with_dependencies(
        fixture_entry(),
        ModelConfig {
            cache_dir: Some(root.path().to_path_buf()),
            ..ModelConfig::default()
        },
        dependencies.clone(),
        crate::models::runtime::ModelComputeRuntime::shared(),
    );
    let first = [vec![Content::Text("first".to_owned())]];
    let second = [vec![Content::Text("second".to_owned())]];

    let (first_result, second_result) = tokio::join!(
        model.embed(&first, EmbeddingOptions::default()),
        model.embed(&second, EmbeddingOptions::default()),
    );

    assert_eq!(
        first_result
            .expect("first concurrent embedding should complete")
            .vectors
            .len(),
        1
    );
    assert_eq!(
        second_result
            .expect("second concurrent embedding should complete")
            .vectors
            .len(),
        1
    );
    assert_eq!(dependencies.downloads.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn encodes_beyond_fragment_budget_and_validates_inputs() {
    let root = TempDir::new().expect("temporary directory should be created");
    let dependencies = Arc::new(FixtureDependencies::default());
    let mut entry = fixture_entry();
    entry.max_input_tokens = 2;
    let model = Model2VecEmbeddingModel::with_dependencies(
        entry,
        ModelConfig {
            cache_dir: Some(root.path().to_path_buf()),
            ..ModelConfig::default()
        },
        dependencies,
        crate::models::runtime::ModelComputeRuntime::shared(),
    );
    let result = model
        .embed(
            &[vec![Content::Text("both third tokens".to_owned())]],
            EmbeddingOptions::default(),
        )
        .await
        .expect("full fragment should embed");
    assert!(result.truncated.is_empty());
    assert!(result.vectors[0].iter().all(|value| *value > 0.0));

    let empty = model
        .embed(&[], EmbeddingOptions::default())
        .await
        .expect_err("empty batch must fail");
    assert_eq!(empty.code(), crate::EngineError::INVALID_ARGUMENT);
    let blank = model
        .embed(
            &[vec![Content::Text("  ".to_owned())]],
            EmbeddingOptions::default(),
        )
        .await
        .expect_err("blank text must fail");
    assert_eq!(blank.code(), crate::EngineError::INVALID_ARGUMENT);
}

#[tokio::test]
async fn excludes_cached_artifacts_from_download_progress_like_typescript() {
    let root = TempDir::new().expect("temporary directory should be created");
    let tokenizer_path = root
        .path()
        .join("model2vec")
        .join("test--potion")
        .join("0123456789abcdef")
        .join("tokenizer")
        .join("tokenizer.json");
    tokio::fs::create_dir_all(
        tokenizer_path
            .parent()
            .expect("tokenizer path should have a parent"),
    )
    .await
    .expect("tokenizer cache directory should be created");
    tokio::fs::write(&tokenizer_path, tokenization::tokenizer_bytes(None, false))
        .await
        .expect("cached tokenizer should be written");

    let dependencies = Arc::new(FixtureDependencies::default());
    let model = Model2VecEmbeddingModel::with_dependencies(
        fixture_entry(),
        ModelConfig {
            cache_dir: Some(root.path().to_path_buf()),
            ..ModelConfig::default()
        },
        dependencies.clone(),
        crate::models::runtime::ModelComputeRuntime::shared(),
    );
    let progress = Arc::new(StdMutex::new(Vec::new()));
    let captured = Arc::clone(&progress);

    model
        .embed(
            &[vec![Content::Text("cached tokenizer".to_owned())]],
            EmbeddingOptions {
                on_progress: Some(Arc::new(move |event| {
                    captured
                        .lock()
                        .expect("progress lock should not be poisoned")
                        .push(event);
                })),
                ..EmbeddingOptions::default()
            },
        )
        .await
        .expect("cached tokenizer fixture should embed");

    assert_eq!(dependencies.downloads.load(Ordering::Relaxed), 1);
    assert_eq!(
        *progress
            .lock()
            .expect("progress lock should not be poisoned"),
        [
            ModelProgress::Preparing {
                model_ref: "local/test-potion".to_owned(),
            },
            ModelProgress::Downloading {
                model_ref: "local/test-potion".to_owned(),
                downloaded_bytes: Some(4),
                total_bytes: Some(8),
            },
            ModelProgress::Ready {
                model_ref: "local/test-potion".to_owned(),
            },
        ]
    );
}

#[tokio::test]
async fn rejects_vocab_larger_than_the_weight_table() {
    let root = TempDir::new().expect("temporary directory should be created");
    let dependencies = Arc::new(FixtureDependencies {
        invalid_vocab: true,
        ..Default::default()
    });
    let model = Model2VecEmbeddingModel::with_dependencies(
        fixture_entry(),
        ModelConfig {
            cache_dir: Some(root.path().to_path_buf()),
            ..ModelConfig::default()
        },
        dependencies,
        crate::models::runtime::ModelComputeRuntime::shared(),
    );

    let error = model
        .embed(
            &[vec![Content::Text("invalid token".to_owned())]],
            EmbeddingOptions::default(),
        )
        .await
        .expect_err("out-of-range token id should fail");

    assert_eq!(error.code(), crate::EngineError::STORAGE_FAILURE);
}

#[tokio::test]
async fn rejects_cancelled_embeddings_without_corrupting_the_loaded_runtime() {
    let root = TempDir::new().expect("temporary directory should be created");
    let dependencies = Arc::new(FixtureDependencies::default());
    let model = Model2VecEmbeddingModel::with_dependencies(
        fixture_entry(),
        ModelConfig {
            cache_dir: Some(root.path().to_path_buf()),
            ..ModelConfig::default()
        },
        dependencies.clone(),
        crate::models::runtime::ModelComputeRuntime::shared(),
    );
    let signal = tokio_util::sync::CancellationToken::new();
    signal.cancel();

    let error = model
        .embed(
            &[vec![Content::Code("cancelled".to_owned())]],
            EmbeddingOptions {
                signal: Some(signal),
                ..EmbeddingOptions::default()
            },
        )
        .await
        .expect_err("cancelled embedding should fail");

    assert_eq!(error.code(), crate::EngineError::CANCELLED);
    assert!(
        error.to_string().contains("cancelled")
            || error
                .cause()
                .is_some_and(|cause| cause.contains("cancelled"))
    );
    model
        .embed(
            &[vec![Content::Code("after cancellation".to_owned())]],
            EmbeddingOptions::default(),
        )
        .await
        .expect("cancellation should not poison the shared runtime");
    assert_eq!(dependencies.downloads.load(Ordering::Relaxed), 2);
}

fn fixture_entry() -> Model2VecConfig {
    let download =
        crate::models::catalog::get_embedding_model_catalog_entry("local/potion-code-16m-v2")
            .and_then(crate::models::catalog::EmbeddingCatalogEntry::model2vec_config)
            .expect("fixture download metadata")
            .download;
    Model2VecConfig {
        reference: "local/test-potion",
        provider: "local",
        model: "test-potion",
        repo: "test/potion",
        revision: "0123456789abcdef",
        download,
        model_file: "model.safetensors",
        embedding_tensor: "embeddings",
        tokenizer_file: "tokenizer.json",
        dimension: 3,
        metric: EmbeddingMetric::Cosine,
        normalize: true,
        max_input_tokens: 512,
        max_batch_size: 32,
        default_concurrency: 2,
        query_prefix: Some("query: "),
        document_prefix: Some("passage: "),
    }
}

#[derive(Default)]
struct FixtureDependencies {
    downloads: AtomicUsize,
    invalid_vocab: bool,
}

#[async_trait]
impl Model2VecDependencies for FixtureDependencies {
    async fn resolve_artifacts(
        &self,
        entry: Model2VecConfig,
        model_cache_dir: &Path,
        reporter: &ModelDownloadProgressReporter,
        signal: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Model2VecResolvedArtifacts, crate::models::spi::ModelError> {
        if signal.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Err(crate::models::spi::ModelError::cancelled(
                "fixture download cancelled",
            ));
        }
        let directory = model_cache_dir
            .join("model2vec")
            .join(entry.repo.replace('/', "--"))
            .join(entry.revision);
        let model_path = directory.join(entry.model_file);
        let tokenizer_path = directory.join("tokenizer/tokenizer.json");
        let missing = [
            (!model_path.is_file()).then_some((entry.model_file.to_owned(), 8)),
            (!tokenizer_path.is_file()).then_some((entry.tokenizer_file.to_owned(), 8)),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        reporter.set_download_plan(missing.clone());
        for (artifact, total) in missing {
            self.downloads.fetch_add(1, Ordering::Relaxed);
            reporter.report(
                &artifact,
                ArtifactDownloadProgress {
                    downloaded_bytes: 4,
                    total_bytes: Some(total),
                },
            );
            let destination = if artifact == entry.model_file {
                &model_path
            } else {
                &tokenizer_path
            };
            tokio::fs::create_dir_all(destination.parent().expect("fixture parent"))
                .await
                .map_err(|error| crate::models::spi::ModelError::internal(error.to_string()))?;
            let bytes = if artifact == entry.model_file {
                tokenization::weights()
            } else {
                tokenization::tokenizer_bytes(None, self.invalid_vocab)
            };
            tokio::fs::write(destination, bytes)
                .await
                .map_err(|error| crate::models::spi::ModelError::internal(error.to_string()))?;
        }
        Ok(Model2VecResolvedArtifacts {
            model_path,
            tokenizer_path,
        })
    }
}
