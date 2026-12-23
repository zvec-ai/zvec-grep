use super::*;

#[test]
fn maps_devices_to_native_rust_execution_providers() {
    let default = if cfg!(all(
        feature = "cuda",
        any(target_os = "linux", target_os = "windows"),
        target_arch = "x86_64"
    )) {
        TransformersExecutionProvider::Cuda
    } else {
        TransformersExecutionProvider::Cpu
    };
    assert_eq!(resolve_execution_provider(None), default);
    #[cfg(target_os = "windows")]
    assert_eq!(
        resolve_execution_provider(Some(Device::Auto)),
        if cfg!(feature = "cuda") {
            TransformersExecutionProvider::Cuda
        } else {
            TransformersExecutionProvider::DirectMl
        }
    );
    assert_eq!(
        resolve_execution_provider(Some(Device::Cpu)),
        TransformersExecutionProvider::Cpu
    );
    #[cfg(target_os = "macos")]
    {
        assert_eq!(
            resolve_execution_provider(Some(Device::Metal)),
            TransformersExecutionProvider::Cpu
        );
        assert_eq!(
            resolve_execution_provider(Some(Device::Auto)),
            TransformersExecutionProvider::Cpu
        );
    }
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        resolve_execution_provider(Some(Device::Metal)),
        TransformersExecutionProvider::CoreMl
    );
    assert_eq!(
        resolve_execution_provider(Some(Device::Vulkan)),
        TransformersExecutionProvider::WebGpu
    );
    assert_eq!(
        resolve_execution_provider(Some(Device::Cuda)),
        TransformersExecutionProvider::Cuda
    );
}

use crate::domain::model::EmbeddingMetric;

fn entry(pooling: &'static str, normalize: bool) -> TransformersConfig {
    let download =
        crate::models::catalog::get_embedding_model_catalog_entry("local/multilingual-e5-small")
            .and_then(crate::models::catalog::EmbeddingCatalogEntry::transformers_config)
            .expect("fixture download metadata")
            .download;
    TransformersConfig {
        reference: "local/test-transformer",
        provider: "local",
        model: "test-transformer",
        repo: "test/model-ONNX",
        revision: "0123456789abcdef",
        download,
        dtype: "q8",
        add_special_tokens: true,
        dimension: 3,
        metric: EmbeddingMetric::Cosine,
        pooling,
        normalize,
        query_prefix: Some("query: "),
        document_prefix: Some("passage: "),
        max_input_tokens: 2,
        max_index_tokens: None,
        max_batch_size: 4,
    }
}

fn tokenizer_fixture(unknown_token: &str) -> Tokenizer {
    let bytes = serde_json::to_vec(&serde_json::json!({
        "type": "WordPiece",
        "unk_token": unknown_token,
        "continuing_subword_prefix": "##",
        "max_input_chars_per_word": 100,
        "vocab": {"[PAD]": 0, "[UNK]": 1, "[CLS]": 2, "[SEP]": 3, "hello": 4, "world": 5}
    }))
    .expect("fixture model JSON");
    let model = tokenizers::models::wordpiece::WordPiece::from_bytes(bytes)
        .expect("fixture WordPiece model");
    let mut tokenizer = Tokenizer::new(model);
    tokenizer.with_pre_tokenizer(Some(
        tokenizers::pre_tokenizers::whitespace::WhitespaceSplit,
    ));
    tokenizer.with_post_processor(Some(tokenizers::processors::bert::BertProcessing::new(
        ("[SEP]".to_owned(), 3),
        ("[CLS]".to_owned(), 2),
    )));
    tokenizer
}

fn tokenization_entry() -> TransformersConfig {
    TransformersConfig {
        max_input_tokens: 4,
        ..entry("mean", true)
    }
}

#[test]
fn index_limit_comes_from_configuration_and_preserves_the_context_and_batch_size() {
    let create = |config| {
        TransformersEmbeddingModel::new(config, None, None, ModelComputeRuntime::shared(), 1)
    };
    let mut config = tokenization_entry();
    assert!(create(config).index_chunker().is_none());
    config.max_index_tokens = Some(3);
    let model = create(config);
    assert_eq!(model.index_chunker().expect("configured").max_tokens(), 3);
    assert_eq!(model.info().max_input_tokens(), Some(4));
    assert_eq!(model.info().model().max_batch_size(), 4);
}

#[test]
fn shared_tokenizers_preserve_truncation_boundaries_and_batch_padding() {
    let entry = tokenization_entry();
    let tokenizers =
        prepare_tokenizers(tokenizer_fixture("[UNK]"), entry).expect("configured tokenizers");
    let prepared = prepare_batch(
        &tokenizers,
        &[
            String::new(),
            "hello".to_owned(),
            "hello world".to_owned(),
            "hello world hello".to_owned(),
            "unknown".to_owned(),
        ],
        entry,
    )
    .expect("mixed length inputs");
    assert_eq!(prepared.batch_size, 5);
    assert_eq!(prepared.sequence_length, 4);
    assert_eq!(
        prepared.input_ids,
        [2, 3, 0, 0, 2, 4, 3, 0, 2, 4, 5, 3, 2, 4, 5, 3, 2, 1, 3, 0]
    );
    assert_eq!(
        prepared.attention_mask,
        [1, 1, 0, 0, 1, 1, 1, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0]
    );
    assert_eq!(prepared.token_type_ids, vec![0; 20]);
    assert_eq!(prepared.position_ids, [0, 1, 2, 3].repeat(5));
    assert_eq!(prepared.truncated, [3]);

    let next = prepare_batch(&tokenizers, &["hello".to_owned()], entry)
        .expect("reuse with a shorter batch");
    assert_eq!(next.input_ids, [2, 4, 3]);
    assert_eq!(next.attention_mask, [1, 1, 1]);
    assert!(next.truncated.is_empty());
}

#[test]
fn concurrent_requests_share_tokenizers_without_changing_configuration() {
    let entry = tokenization_entry();
    let tokenizers =
        prepare_tokenizers(tokenizer_fixture("[UNK]"), entry).expect("configured tokenizers");
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        let handles = (0..4)
            .map(|index| {
                let tokenizers = &tokenizers;
                let barrier = &barrier;
                scope.spawn(move || {
                    let long = index % 2 == 0;
                    let text = if long { "hello world hello" } else { "world" };
                    barrier.wait();
                    for _ in 0..8 {
                        let result = prepare_batch(tokenizers, &[text.to_owned()], entry)
                            .expect("concurrent tokenization");
                        if long {
                            assert_eq!(result.input_ids, [2, 4, 5, 3]);
                            assert_eq!(result.truncated, [0]);
                        } else {
                            assert_eq!(result.input_ids, [2, 5, 3]);
                            assert!(result.truncated.is_empty());
                        }
                    }
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().expect("tokenization worker");
        }
    });
    assert!(tokenizers.probe.get_padding().is_none());
    assert_eq!(
        tokenizers
            .probe
            .get_truncation()
            .expect("probe limit")
            .max_length,
        5
    );
    assert_eq!(
        tokenizers
            .inputs
            .get_truncation()
            .expect("input limit")
            .max_length,
        4
    );
    assert!(tokenizers.inputs.get_padding().is_none());
}

#[test]
fn tokenization_failure_does_not_poison_shared_tokenizers() {
    let entry = tokenization_entry();
    let tokenizers =
        prepare_tokenizers(tokenizer_fixture("[MISSING]"), entry).expect("configured tokenizers");
    let error = prepare_batch(&tokenizers, &["unknown".to_owned()], entry)
        .err()
        .expect("unknown token missing from vocabulary");
    assert_eq!(error.code(), crate::EngineError::INTERNAL);
    assert!(
        error
            .to_string()
            .contains("Transformers tokenization failed")
    );
    let recovered = prepare_batch(&tokenizers, &["hello".to_owned()], entry)
        .expect("known tokens remain usable after failure");
    assert_eq!(recovered.input_ids, [2, 4, 3]);
    assert!(recovered.truncated.is_empty());
}

#[test]
fn mean_pooling_and_normalization_match_transformers_pipeline() {
    let values = [
        1.0, 0.0, 0.0, // first token
        0.0, 1.0, 0.0, // second token
        9.0, 9.0, 9.0, // padding
    ];
    let vectors =
        pool_output(&[1, 3, 3], &values, &[1, 1, 0], 1, 3, entry("mean", true)).expect("pooling");
    assert!((vectors[0][0] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
    assert!((vectors[0][1] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
    assert!(vectors[0][2].abs() < f32::EPSILON);
}

#[test]
fn cls_pooling_and_matrix_output_are_supported() {
    let cls = pool_output(
        &[1, 2, 3],
        &[1.0, 2.0, 3.0, 8.0, 8.0, 8.0],
        &[1, 1],
        1,
        2,
        entry("cls", false),
    )
    .expect("CLS pooling");
    assert_eq!(cls, [[1.0, 2.0, 3.0]]);
    let matrix = pool_output(&[1, 3], &[1.0, 2.0, 3.0], &[1], 1, 1, entry("mean", false))
        .expect("matrix output");
    assert_eq!(matrix, [[1.0, 2.0, 3.0]]);
}

#[test]
fn prefixes_and_catalog_info_match_main() {
    let model = TransformersEmbeddingModel::new(
        entry("mean", true),
        None,
        None,
        crate::models::runtime::ModelComputeRuntime::shared(),
        1,
    );
    assert_eq!(model.info().max_input_tokens(), Some(2));
    assert_eq!(
        onnx_artifact(entry("mean", true)).expect("q8"),
        "onnx/model_quantized.onnx"
    );
}

#[test]
fn static_batches_omit_special_tokens_and_handle_empty_and_truncated_text() {
    let entry = TransformersConfig {
        add_special_tokens: false,
        ..tokenization_entry()
    };
    let tokenizers = prepare_tokenizers(tokenizer_fixture("[UNK]"), entry).expect("tokenizers");
    let batch = prepare_batch(
        &tokenizers,
        &[
            String::new(),
            "hello world".to_owned(),
            "hello world hello world hello".to_owned(),
        ],
        entry,
    )
    .expect("batch");
    assert_eq!(batch.input_ids, [0, 0, 0, 0, 4, 5, 0, 0, 4, 5, 4, 5]);
    assert_eq!(batch.attention_mask, [0, 0, 0, 0, 1, 1, 0, 0, 1, 1, 1, 1]);
    assert_eq!(batch.truncated, [2]);
    let empty =
        prepare_batch(&tokenizers, &[String::new(), String::new()], entry).expect("empty text");
    assert_eq!(empty.sequence_length, 1);
    assert_eq!(empty.input_ids, [0, 0]);
    assert_eq!(empty.attention_mask, [0, 0]);
}

#[test]
fn normalizes_pooled_sentence_vectors_and_rejects_wrong_dimensions() {
    let mut entry = entry("mean", true);
    entry.dimension = 256;
    let mut data = vec![0.0; 256];
    data[0] = 3.0;
    data[1] = 4.0;
    let vectors = pool_output(&[1, 256], &data, &[1], 1, 1, entry).expect("pooled output");
    assert_eq!(&vectors[0][..2], &[0.6, 0.8]);
    assert!(pool_output(&[1, 128], &data, &[1], 1, 1, entry).is_err());
}

#[tokio::test]
async fn cancelled_initial_load_preserves_cancellation_code() {
    let cache = tempfile::tempdir().expect("model cache");
    let model = TransformersEmbeddingModel::new(
        entry("mean", true),
        Some(cache.path().to_owned()),
        None,
        crate::models::runtime::ModelComputeRuntime::shared(),
        1,
    );
    let signal = CancellationToken::new();
    signal.cancel();
    let error = model
        .embed(
            &[vec![Content::Text("cancel before loading".to_owned())]],
            EmbeddingOptions {
                signal: Some(signal),
                ..EmbeddingOptions::default()
            },
        )
        .await
        .expect_err("cancelled load");

    assert_eq!(error.code(), crate::EngineError::CANCELLED);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with a pinned ONNX model"]
async fn cached_minilm_runs_real_onnx_inference() {
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache");
    let entry = crate::models::catalog::get_embedding_model_catalog_entry("local/all-minilm-l6-v2")
        .and_then(crate::models::catalog::EmbeddingCatalogEntry::transformers_config)
        .expect("catalog entry");
    let model = TransformersEmbeddingModel::new(
        entry,
        Some(cache),
        Some(Device::Cpu),
        crate::models::runtime::ModelComputeRuntime::shared(),
        1,
    );
    let loaded = model
        .ensure_loaded(None, None, None)
        .await
        .expect("download and load cached ONNX model");
    let prepared = prepare_batch(
        &loaded.tokenizers,
        &[
            "find authentication middleware".to_owned(),
            "parse a configuration file".to_owned(),
        ],
        entry,
    )
    .expect("tokenize main oracle inputs");
    assert_eq!(
        prepared.input_ids,
        [
            101, 2424, 27280, 2690, 8059, 102, 0, 101, 11968, 3366, 1037, 9563, 5371, 102,
        ]
    );
    assert_eq!(
        prepared.attention_mask,
        [1, 1, 1, 1, 1, 1, 0, 1, 1, 1, 1, 1, 1, 1]
    );
    assert!(prepared.token_type_ids.iter().all(|&value| value == 0));
    let result = model
        .embed(
            &[
                vec![Content::Text("find authentication middleware".to_owned())],
                vec![Content::Text("parse a configuration file".to_owned())],
            ],
            EmbeddingOptions::default(),
        )
        .await
        .expect("real ONNX embedding");
    assert_eq!(result.vectors.len(), 2);
    assert!(result.vectors.iter().all(|vector| vector.len() == 384));
    let main_first_values = [
        [
            -0.082_118_884,
            0.026_001_254,
            -0.016_771_38,
            -0.107_571_7,
            0.079_822_97,
            -0.018_354_345,
            0.035_343_368,
            0.006_443_004_6,
            -0.010_101_517,
            0.013_123_883,
            0.013_252_53,
            -0.035_912_04,
        ],
        [
            0.027_389_433,
            0.040_037_83,
            -0.059_505_902,
            -0.038_954_25,
            -0.012_910_471,
            -0.016_948_676,
            0.027_840_037,
            0.076_388_21,
            -0.106_726_564,
            -0.027_350_506,
            0.054_113_51,
            0.034_919_977,
        ],
    ];
    for (index, vector) in result.vectors.iter().enumerate() {
        let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-4);
        for (offset, (&actual, &expected)) in
            vector.iter().zip(&main_first_values[index]).enumerate()
        {
            assert!(
                (actual - expected).abs() < 5e-3,
                "vector={index} offset={offset} actual={actual} expected={expected}"
            );
        }
    }
    assert!(result.truncated.is_empty());

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = model
        .embed(
            &[vec![Content::Text("cancel after loading".to_owned())]],
            EmbeddingOptions {
                signal: Some(cancelled),
                ..EmbeddingOptions::default()
            },
        )
        .await
        .expect_err("cancelled inference on a loaded model");
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
    let recovered = model
        .embed(
            &[
                vec![Content::Text("find authentication middleware".to_owned())],
                vec![Content::Text("parse a configuration file".to_owned())],
            ],
            EmbeddingOptions::default(),
        )
        .await
        .expect("shared tokenizers remain usable after cancellation");
    for (&actual, &expected) in recovered.vectors[0].iter().zip(&result.vectors[0]) {
        assert!((actual - expected).abs() < 1e-5);
    }

    assert_eq!(loaded.sessions.stats().session_initializations, 1);
    assert!(loaded.sessions.largest_batch() <= entry.max_batch_size);
    let inputs = [vec![Content::Text(
        "concurrent requests share one session".into(),
    )]];
    let results = futures_util::future::join_all(
        (0..4).map(|_| model.embed(&inputs, EmbeddingOptions::default())),
    )
    .await;
    assert!(results.into_iter().all(|result| result.is_ok()));
    assert_eq!(loaded.sessions.stats().session_initializations, 1);
    for budget in [4, 1] {
        model
            .embed(
                &inputs,
                EmbeddingOptions {
                    purpose: EmbeddingPurpose::Document,
                    execution_concurrency: budget,
                    ..EmbeddingOptions::default()
                },
            )
            .await
            .expect("request concurrency changes within the existing pool");
        let configuration = loaded.sessions.stats().session_initializations;
        assert_eq!(
            configuration, 1,
            "changing request C must not recreate sessions"
        );
        model
            .embed(
                &inputs,
                EmbeddingOptions {
                    purpose: EmbeddingPurpose::Query,
                    ..EmbeddingOptions::default()
                },
            )
            .await
            .expect("query reuses configured session");
        assert_eq!(
            loaded.sessions.stats().session_initializations,
            configuration
        );
    }
}

fn assert_pool_vectors(result: &EmbeddingResult, reference: &EmbeddingResult, dimension: usize) {
    assert_eq!(result.truncated, reference.truncated);
    assert_eq!(result.vectors.len(), reference.vectors.len());
    for (actual, expected) in result.vectors.iter().zip(&reference.vectors) {
        assert_eq!(actual.len(), dimension);
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(a, b)| a.is_finite() && (a - b).abs() <= 1e-5)
        );
    }
}

fn pool_fixture_model(
    entry: TransformersConfig,
    cache: &Path,
    device: Device,
    sessions: usize,
) -> TransformersEmbeddingModel {
    TransformersEmbeddingModel::new(
        entry,
        Some(cache.to_path_buf()),
        Some(device),
        crate::models::runtime::ModelComputeRuntime::shared(),
        sessions,
    )
}

async fn assert_request_batches_are_preserved(
    model: &TransformersEmbeddingModel,
    inputs: &[Vec<Content>],
    reference: &EmbeddingResult,
    entry: TransformersConfig,
) {
    let loaded = Arc::clone(lock_std_mutex(&model.state).as_ref().expect("prepared"));
    let sessions = loaded.sessions.stats().session_count;
    for rows in [1, 2, 4] {
        let before = loaded.sessions.stats();
        let expected = EmbeddingResult {
            vectors: reference.vectors[..rows].to_vec(),
            truncated: reference
                .truncated
                .iter()
                .copied()
                .filter(|&i| i < rows)
                .collect(),
        };
        let results = futures_util::future::join_all((0..8).map(|_| {
            model.embed(
                &inputs[..rows],
                EmbeddingOptions {
                    execution_concurrency: sessions,
                    ..EmbeddingOptions::default()
                },
            )
        }))
        .await;
        for result in results {
            assert_pool_vectors(
                &result.expect("unchanged request batch"),
                &expected,
                entry.dimension,
            );
        }
        let after = loaded.sessions.stats();
        assert_eq!(after.native_runs - before.native_runs, 8);
        assert_eq!(after.native_rows - before.native_rows, 8 * rows as u64);
    }
}

#[tokio::test]
#[ignore = "requires pinned MiniLM cache; set ZG_MODEL_BENCH_DEVICE=cuda for a CUDA build/device"]
async fn cached_minilm_fixed_session_pool_matches_single_session() {
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at pinned models");
    let device = if env::var("ZG_MODEL_BENCH_DEVICE").is_ok_and(|v| v == "cuda") {
        Device::Cuda
    } else {
        Device::Cpu
    };
    let entry = crate::models::catalog::get_embedding_model_catalog_entry("local/all-minilm-l6-v2")
        .and_then(crate::models::catalog::EmbeddingCatalogEntry::transformers_config)
        .expect("MiniLM");
    let inputs = [
        "find authentication middleware".to_owned(),
        "parse a configuration file".to_owned(),
        "embedding token ".repeat(120),
        "long truncation boundary ".repeat(150),
    ]
    .map(|text| vec![Content::Text(text)]);
    let reference_model = pool_fixture_model(entry, &cache, device, 1);
    let reference = reference_model
        .embed(
            &inputs,
            EmbeddingOptions {
                execution_concurrency: 1,
                ..EmbeddingOptions::default()
            },
        )
        .await
        .expect("single-session reference");
    drop(reference_model);
    for sessions in [1, 2, 4] {
        let model = pool_fixture_model(entry, &cache, device, sessions);
        model
            .prepare(EmbeddingPrepareOptions::default())
            .await
            .expect("eager fixed-size pool");
        let loaded = Arc::clone(lock_std_mutex(&model.state).as_ref().expect("prepared"));
        assert_eq!(loaded.sessions.stats().session_count, sessions);
        assert_eq!(
            loaded.sessions.provider(),
            resolve_execution_provider(Some(device)),
            "unexpected CPU fallback"
        );
        for requested in [1, 8, 1, 16, 1] {
            let budget = model.execution_concurrency(requested);
            let results = futures_util::future::join_all((0..8).map(|_| {
                model.embed(
                    &inputs,
                    EmbeddingOptions {
                        execution_concurrency: budget,
                        ..EmbeddingOptions::default()
                    },
                )
            }))
            .await;
            for result in results {
                assert_pool_vectors(
                    &result.expect("pooled inference"),
                    &reference,
                    entry.dimension,
                );
            }
            let stats = loaded.sessions.stats();
            assert_eq!(stats.session_count, sessions);
            assert_eq!(
                stats.global_intra_threads,
                crate::models::runtime::ort_config::thread_budget()
            );
            assert_eq!(stats.session_initializations, sessions as u64);
            assert_eq!(stats.pool_fallbacks, 0);
        }
        assert_request_batches_are_preserved(&model, &inputs, &reference, entry).await;
        let signal = CancellationToken::new();
        signal.cancel();
        assert_eq!(
            model
                .embed(
                    &inputs,
                    EmbeddingOptions {
                        signal: Some(signal),
                        ..EmbeddingOptions::default()
                    }
                )
                .await
                .expect_err("cancelled request")
                .code(),
            crate::EngineError::CANCELLED
        );
        assert_eq!(loaded.sessions.stats().session_count, sessions);
    }
}

#[cfg(all(target_os = "linux", feature = "cuda"))]
#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with a pinned ONNX model"]
async fn cached_minilm_uses_cuda() {
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache");
    let entry = crate::models::catalog::get_embedding_model_catalog_entry("local/all-minilm-l6-v2")
        .and_then(crate::models::catalog::EmbeddingCatalogEntry::transformers_config)
        .expect("catalog entry");
    let model = TransformersEmbeddingModel::new(
        entry,
        Some(cache),
        None,
        crate::models::runtime::ModelComputeRuntime::shared(),
        1,
    );
    let result = model
        .embed(
            &[vec![Content::Text("find relevant code".to_owned())]],
            EmbeddingOptions::default(),
        )
        .await
        .expect("CUDA ONNX inference");

    assert_eq!(result.vectors[0].len(), entry.dimension);
    assert!(result.vectors[0].iter().all(|value| value.is_finite()));
    let loaded = Arc::clone(lock_std_mutex(&model.state).as_ref().expect("loaded model"));
    let provider = loaded.sessions.provider();
    assert_eq!(
        provider,
        TransformersExecutionProvider::Cuda,
        "CUDA request unexpectedly fell back to CPU"
    );
    let inputs = (0..4)
        .map(|i| {
            vec![Content::Text(format!(
                "find relevant code for token cache {i}"
            ))]
        })
        .collect::<Vec<_>>();
    let reference = model
        .embed(&inputs, EmbeddingOptions::default())
        .await
        .expect("reference batch");
    for _ in 0..4 {
        let results = futures_util::future::join_all((0..4).map(|_| {
            model.embed(
                &inputs,
                EmbeddingOptions {
                    execution_concurrency: 2,
                    ..EmbeddingOptions::default()
                },
            )
        }))
        .await;
        for result in results {
            let result = result.expect("independent CUDA batch");
            for (actual, expected) in result.vectors.iter().zip(&reference.vectors) {
                assert!(
                    actual
                        .iter()
                        .zip(expected)
                        .all(|(a, b)| (a - b).abs() < 1e-5)
                );
            }
        }
    }
    assert_eq!(
        loaded.sessions.provider(),
        TransformersExecutionProvider::Cuda
    );
    assert_eq!(loaded.sessions.stats().session_initializations, 1);
    assert!((1..=2).contains(&loaded.sessions.stats().session_count));
    assert!(loaded.sessions.largest_batch() <= entry.max_batch_size);
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with a pinned ONNX model"]
async fn cached_minilm_routes_metal_to_cpu_with_warning() {
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache");
    let entry = crate::models::catalog::get_embedding_model_catalog_entry("local/all-minilm-l6-v2")
        .and_then(crate::models::catalog::EmbeddingCatalogEntry::transformers_config)
        .expect("catalog entry");
    let warnings = Arc::new(StdMutex::new(Vec::new()));
    let captured = Arc::clone(&warnings);
    let model = TransformersEmbeddingModel::new(
        entry,
        Some(cache),
        Some(Device::Metal),
        crate::models::runtime::ModelComputeRuntime::shared(),
        1,
    );
    let result = model
        .embed(
            &[vec![Content::Text("find relevant code".to_owned())]],
            EmbeddingOptions {
                on_progress: Some(Arc::new(move |progress| {
                    if let ModelProgress::Warning { message, .. } = progress {
                        lock_std_mutex(&captured).push(message);
                    }
                })),
                ..EmbeddingOptions::default()
            },
        )
        .await
        .expect("ORT CPU inference");
    assert_eq!(result.vectors[0].len(), entry.dimension);
    let loaded = lock_std_mutex(&model.state);
    let provider = loaded
        .as_ref()
        .map(|loaded| loaded.sessions.provider())
        .expect("loaded model");
    assert_eq!(provider, TransformersExecutionProvider::Cpu);
    let warnings = lock_std_mutex(&warnings);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("using ORT CPU instead"));
}
