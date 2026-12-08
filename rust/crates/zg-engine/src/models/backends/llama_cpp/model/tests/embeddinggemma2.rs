use super::*;

const REFERENCE: &str = "local/embeddinggemma-2";

#[tokio::test]
async fn cancelled_embeddinggemma2_preparation_does_not_acquire_artifacts() {
    let cache = tempfile::tempdir().expect("isolated cache");
    let model = LlamaCppEmbeddingModel::new(
        entry(REFERENCE),
        ModelConfig {
            cache_dir: Some(cache.path().to_owned()),
            device: Some(Device::Cpu),
            ..ModelConfig::default()
        },
        ModelComputeRuntime::for_test(2),
        test_resources(2),
    );
    let signal = CancellationToken::new();
    signal.cancel();
    let error = model
        .prepare(EmbeddingPrepareOptions {
            signal: Some(signal),
            ..EmbeddingPrepareOptions::default()
        })
        .await
        .expect_err("cancelled preparation");
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
    assert!(model.state.lock().await.is_none());
    assert_eq!(std::fs::read_dir(cache.path()).expect("cache").count(), 0);
}

#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with pinned EmbeddingGemma 2 Q8_0; tests the 8192-token boundary"]
async fn cached_embeddinggemma2_cpu_preserves_vectors_and_context_limits() {
    check_model(Device::Cpu).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires cached EmbeddingGemma 2 and Metal; no CPU fallback; tests the 8192-token boundary"]
async fn cached_embeddinggemma2_metal_preserves_vectors_and_context_limits() {
    check_model(Device::Metal).await;
}

#[cfg(all(any(target_os = "linux", target_os = "windows"), feature = "cuda"))]
#[tokio::test]
#[ignore = "requires cached EmbeddingGemma 2 and CUDA plugins; run in a fresh process; no CPU fallback"]
async fn cached_embeddinggemma2_cuda_preserves_vectors_and_context_limits() {
    check_model(Device::Cuda).await;
}

async fn check_model(device: Device) {
    init_llama_test_logs();
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache");
    let config = entry(REFERENCE);
    let model = LlamaCppEmbeddingModel::new(
        config,
        ModelConfig {
            cache_dir: Some(cache),
            device: Some(device),
            ..ModelConfig::default()
        },
        ModelComputeRuntime::shared(),
        test_resources(4),
    );
    let loaded = model
        .ensure_loaded(None, None, None)
        .await
        .expect("cached model");
    assert_eq!(loaded.gpu, device != Device::Cpu);
    assert_eq!(
        loaded
            .model
            .meta_val_str("general.architecture")
            .expect("architecture"),
        "gemma-embedding2"
    );
    assert_eq!(
        loaded.contexts.backend,
        match device {
            Device::Cpu => LlamaExecutionBackend::Cpu,
            Device::Cuda => LlamaExecutionBackend::Cuda,
            _ => LlamaExecutionBackend::OtherGpu,
        }
    );

    check_api_vectors(&model).await;
    let current = model.state.lock().await;
    assert!(Arc::ptr_eq(
        current.as_ref().expect("loaded model"),
        &loaded
    ));
    drop(current);
    check_context_limits(&loaded, config).await;
}

async fn check_api_vectors(model: &LlamaCppEmbeddingModel) {
    // Exercise both task prefixes, context concurrency, and cancellation recovery
    // through the same embedding API used by production and the microbenchmark.
    let inputs = [
        vec![Content::Text("find authentication middleware".to_owned())],
        vec![Content::Text("configuration parsing ".repeat(160))],
    ];
    for purpose in [EmbeddingPurpose::Query, EmbeddingPurpose::Document] {
        let options = EmbeddingOptions {
            purpose,
            ..EmbeddingOptions::default()
        };
        let reference = model
            .embed(&inputs, options.clone())
            .await
            .expect("single context");
        let signal = CancellationToken::new();
        signal.cancel();
        let error = model
            .embed(
                &inputs,
                EmbeddingOptions {
                    signal: Some(signal),
                    ..options.clone()
                },
            )
            .await
            .expect_err("cancelled embedding");
        assert_eq!(error.code(), crate::EngineError::CANCELLED);
        let actual = model
            .embed(
                &inputs,
                EmbeddingOptions {
                    execution_concurrency: 4,
                    ..options
                },
            )
            .await
            .expect("recover with multiple contexts");
        assert!(actual.truncated.is_empty());
        assert_eq!(actual.vectors.len(), inputs.len());
        for (actual, expected) in actual.vectors.iter().zip(&reference.vectors) {
            assert_eq!(actual.len(), 768);
            assert!(actual.iter().all(|v| v.is_finite()));
            assert_embedding_close(actual, expected);
        }
    }
}

async fn check_context_limits(loaded: &LoadedLlamaModel, config: LlamaCppConfig) {
    // Test the physical micro-batch boundary and the advertised full context,
    // then reuse the grown context for the original short input.
    let tokens = loaded.model.vocab().tokenize(
        "authentication middleware ".repeat(8_192).as_bytes(),
        true,
        true,
    );
    assert!(tokens.len() > 8_192);
    let mut first: Option<Vec<f32>> = None;
    for length in [32, 257, 1_024, 8_192, 32] {
        let actual = loaded
            .contexts
            .run(
                PreparedLlamaBatch {
                    inputs: vec![PreparedLlamaInput {
                        index: 0,
                        tokens: tokens[..length].to_vec(),
                    }],
                    truncated: Vec::new(),
                },
                8_192,
                1,
                None,
                None,
            )
            .await
            .expect("whole-sequence encoder inference");
        let vector = &actual.vectors[0];
        assert_eq!(vector.len(), 768);
        assert!(vector.iter().all(|v| v.is_finite()));
        assert!(vector.iter().map(|v| v * v).sum::<f32>() > 0.0);
        if length == 32 {
            if let Some(expected) = &first {
                assert_embedding_close(vector, expected);
            } else {
                first = Some(vector.clone());
            }
        }
    }
    let (prepared, context) = prepare_texts(
        loaded,
        &[format_text(
            &"long document ".repeat(8_192),
            EmbeddingPurpose::Document,
            config.format,
        )],
        config,
        None,
    )
    .expect("truncate at the model's supported window");
    assert_eq!(context, 8_192);
    assert_eq!(prepared.truncated, [0]);
    assert!(prepared.inputs[0].tokens.len() <= 8_192);
}
