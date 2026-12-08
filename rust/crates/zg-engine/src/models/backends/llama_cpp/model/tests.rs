use super::*;
use crate::models::catalog::{EmbeddingCatalogEntry, get_embedding_model_catalog_entry};

#[cfg(feature = "cuda")]
mod cuda_shutdown;
mod embeddinggemma2;
mod qwen;

pub(super) fn test_resources(contexts: usize) -> Arc<LlamaResources> {
    crate::models::runtime::llama_config::LlamaSettings {
        server_contexts: contexts,
        threads: Some(2),
        hardware_threads: 16,
    }
    .resources(contexts)
}

fn init_llama_test_logs() {
    // Correctness runs retain native offload and resolved budget evidence.
    // This is deliberately separate from the production micro-benchmark.
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,zg_engine=debug")
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init();
}

#[test]
fn cpu_model_parameters_exclude_gpu_devices_and_layers() {
    let _registry = lock_backend_registry();
    let params = cpu_model_params().expect("CPU model parameters");
    assert_eq!(params.n_gpu_layers(), 0);
    assert!(params.devices().is_empty());
}

#[test]
fn cancelled_model_preparation_is_rejected() {
    let signal = CancellationToken::new();
    signal.cancel();
    assert!(check_cancelled(Some(&signal)).is_err());
}

#[test]
fn only_gpu_backend_failures_trigger_cpu_fallback() {
    let backend_failure = ModelError::internal("native backend failed").native_backend();
    assert!(should_fallback_to_cpu(true, &backend_failure));
    assert!(!should_fallback_to_cpu(false, &backend_failure));
    for error in [
        ModelError::cancelled("operation cancelled"),
        ModelError::internal("tokenizer failure"),
        ModelError::internal("context worker stopped"),
        ModelError::invalid_argument("invalid input"),
        ModelError::unsupported("unsupported input"),
        ModelError::storage_failure("model storage unavailable"),
    ] {
        assert!(!should_fallback_to_cpu(true, &error), "{error:?}");
    }
}

#[tokio::test]
async fn nul_input_is_rejected_without_loading_or_replacing_the_runtime() {
    let cache = tempfile::tempdir().expect("isolated cache");
    let model = LlamaCppEmbeddingModel::new(
        entry("local/embeddinggemma-300m"),
        ModelConfig {
            cache_dir: Some(cache.path().to_owned()),
            device: Some(Device::Metal),
            ..ModelConfig::default()
        },
        ModelComputeRuntime::for_test(2),
        test_resources(8),
    );
    for concurrency in [1, 8] {
        let error = model
            .embed(
                &[vec![Content::Text("invalid\0input".to_owned())]],
                EmbeddingOptions {
                    execution_concurrency: concurrency,
                    ..EmbeddingOptions::default()
                },
            )
            .await
            .expect_err("invalid input");
        assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
        assert!(!should_fallback_to_cpu(true, &error));
        assert!(model.state.lock().await.is_none());
        assert_eq!(std::fs::read_dir(cache.path()).expect("cache").count(), 0);
    }
}

#[test]
fn worker_responses_preserve_failure_codes_and_metadata() {
    for error in [
        ModelError::cancelled("cancelled after native inference"),
        ModelError::invalid_argument("invalid sequence length"),
    ] {
        let error = error
            .with_cause("fixture failure")
            .wrap("embedding failed", Some("model=fixture".to_owned()));
        let expected_code = error.code();
        let expected_context = error.context().map(str::to_owned);
        let expected_cause = error.cause().map(str::to_owned);
        let expected_fail_fast = error.should_fail_fast();
        let (sender, receiver) = mpsc::sync_channel::<LlamaWorkerResponse>(1);
        sender.send(Err(error)).expect("worker response");
        let delivered = receiver
            .recv()
            .expect("received worker response")
            .expect_err("structured worker failure");
        assert_eq!(delivered.code(), expected_code);
        assert_eq!(delivered.context(), expected_context.as_deref());
        assert_eq!(delivered.cause(), expected_cause.as_deref());
        assert_eq!(delivered.should_fail_fast(), expected_fail_fast);
        assert!(!should_fallback_to_cpu(true, &delivered));
    }
}

#[test]
fn cancellation_after_native_completion_does_not_request_cpu_fallback() {
    let input = PreparedLlamaInput {
        index: 0,
        tokens: vec![LlamaToken::new(7); 32],
    };
    let signal = CancellationToken::new();
    let mut calls = 0;
    let error = infer_single_sequence(&input, Some(&signal), |_| {
        calls += 1;
        signal.cancel();
        Ok(vec![1.0])
    })
    .expect_err("cancellation after inference must propagate");
    assert_eq!(calls, 1);
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
    assert!(error.should_fail_fast());
    assert!(!should_fallback_to_cpu(true, &error));
}

#[test]
fn single_sequence_inference_preserves_the_input_and_result_identity() {
    let input = PreparedLlamaInput {
        index: 7,
        tokens: vec![LlamaToken::new(3); 513],
    };
    let result = infer_single_sequence(&input, None, |tokens| {
        assert_eq!(tokens, input.tokens);
        Ok(vec![0.25, 0.75])
    })
    .expect("one input");
    assert_eq!(result, (7, vec![0.25, 0.75]));
}

#[test]
fn cancelled_single_sequence_never_starts_native_inference() {
    let signal = CancellationToken::new();
    signal.cancel();
    let input = PreparedLlamaInput {
        index: 0,
        tokens: vec![LlamaToken::new(3)],
    };
    let error = infer_single_sequence(&input, Some(&signal), |_| panic!("must not infer"))
        .expect_err("cancelled");
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
}

#[test]
fn single_sequence_native_failure_preserves_its_error_and_allows_retry() {
    let input = PreparedLlamaInput {
        index: 2,
        tokens: vec![LlamaToken::new(3)],
    };
    let error = infer_single_sequence(&input, None, |_| {
        Err(ModelError::invalid_argument("invalid native tokens").with_cause("fixture"))
    })
    .expect_err("native failure");
    assert_eq!(error.cause(), Some("fixture"));
    assert!(!should_fallback_to_cpu(true, &error));
    assert_eq!(
        infer_single_sequence(&input, None, |_| Ok(vec![1.0])).expect("retry"),
        (2, vec![1.0])
    );
}

#[test]
fn cuda_release_defaults_to_automatic_device_selection() {
    let expected = if cfg!(all(
        feature = "cuda",
        any(target_os = "linux", target_os = "windows"),
        target_arch = "x86_64"
    )) {
        Some(Device::Auto)
    } else {
        None
    };
    assert_eq!(resolve_device(None), expected);
    assert_eq!(resolve_device(Some(Device::Cpu)), Some(Device::Cpu));
}

fn entry(reference: &str) -> LlamaCppConfig {
    get_embedding_model_catalog_entry(reference)
        .and_then(EmbeddingCatalogEntry::llama_cpp_config)
        .expect("llama.cpp catalog entry")
}

#[test]
fn qwen3_keeps_its_index_chunk_target_within_the_full_encoder_window() {
    let model = LlamaCppEmbeddingModel::new(
        entry("local/qwen3-embedding-0.6b"),
        ModelConfig::default(),
        ModelComputeRuntime::for_test(1),
        test_resources(1),
    );
    assert_eq!(model.info().max_input_tokens(), Some(32_768));
    assert_eq!(model.info().chunk_target_tokens(), Some(8_192));
}

#[test]
fn formats_embeddinggemma_and_qwen_inputs_like_main() {
    assert_eq!(
        format_text("hello", EmbeddingPurpose::Query, "embeddinggemma"),
        "task: search result | query: hello"
    );
    assert_eq!(
        format_text("hello", EmbeddingPurpose::Document, "embeddinggemma"),
        "title: none | text: hello"
    );
    assert_eq!(
        format_text("hello", EmbeddingPurpose::Query, "qwen3"),
        "Instruct: Retrieve relevant documents for the given query\nQuery: hello"
    );
    assert_eq!(
        format_text("hello", EmbeddingPurpose::Document, "qwen3"),
        "hello"
    );
}

#[test]
fn pins_main_compatible_sources_and_cache_name() {
    let entry = entry("local/embeddinggemma-300m");
    assert_eq!(
        entry.download.hugging_face.revision,
        "0f741b5a6585bd53aeb15cd1372c56f2a0f65e12"
    );
    assert_eq!(
        entry.cache_file,
        "hf_ggml-org_embeddinggemma-300M-Q8_0.gguf"
    );
}

#[test]
fn native_parameters_use_fixed_threads_per_context() {
    for count in [1, 2, 4, 8, 24] {
        let budget =
            LlamaExecutionBudget::resolve(LlamaExecutionBackend::Cpu, count, &test_resources(8));
        assert_eq!(budget.threads, 2);
        assert_eq!(budget.contexts, count.min(8));
        let params = llama_context_params(
            "gemma-embedding",
            LlamaContextProfile {
                context_size: 2_048,
                batch_capacity: 128,
                micro_batch_capacity: 128,
                threads: budget.threads,
            },
        );
        assert_eq!(params.n_threads(), 2);
        assert_eq!(params.n_threads_batch(), 2);
        assert_eq!(params.n_batch(), 128);
        assert_eq!(params.n_seq_max(), 1);
    }
}

#[test]
fn context_batch_capacity_tracks_tokens_instead_of_full_context() {
    assert_eq!(llama_batch_capacity(7, 2_048).expect("capacity"), 32);
    assert_eq!(llama_batch_capacity(65, 2_048).expect("capacity"), 128);
    assert_eq!(llama_batch_capacity(2_048, 2_048).expect("capacity"), 2_048);
}

#[test]
fn context_profile_requires_matching_fixed_threads() {
    let current = LlamaContextProfile {
        context_size: 8_192,
        batch_capacity: 8_192,
        micro_batch_capacity: 256,
        threads: 1,
    };
    for threads in [1, 2, 4, 8] {
        let desired = LlamaContextProfile { threads, ..current };
        assert_eq!(current.can_reuse_for(desired), threads == 1);
        assert_eq!(desired.can_reuse_for(current), threads == 1);
    }
}

#[test]
fn context_profile_requires_recreation_for_each_capacity_growth() {
    let current = LlamaContextProfile {
        context_size: 512,
        batch_capacity: 256,
        micro_batch_capacity: 128,
        threads: 1,
    };
    for desired in [
        LlamaContextProfile {
            context_size: 1_024,
            ..current
        },
        LlamaContextProfile {
            batch_capacity: 512,
            ..current
        },
        LlamaContextProfile {
            micro_batch_capacity: 256,
            ..current
        },
    ] {
        assert!(!current.can_reuse_for(desired), "desired={desired:?}");
    }
}

#[test]
fn qwen_context_reuses_larger_batch_capacity_for_short_queries() {
    let current = LlamaContextProfile {
        context_size: 8_192,
        batch_capacity: 8_192,
        micro_batch_capacity: 2_048,
        threads: 1,
    };
    let query = LlamaContextProfile {
        context_size: 256,
        batch_capacity: 128,
        micro_batch_capacity: 128,
        threads: 1,
    };
    assert!(current.can_reuse_for(query));
    let at_micro_batch_limit = LlamaContextProfile {
        batch_capacity: 256,
        micro_batch_capacity: 256,
        ..query
    };
    assert!(current.can_reuse_for(at_micro_batch_limit));
}

#[test]
fn qwen_context_recreates_when_long_inputs_need_a_lower_micro_batch_budget() {
    let current = LlamaContextProfile {
        context_size: 8_192,
        batch_capacity: 8_192,
        micro_batch_capacity: 2_048,
        threads: 1,
    };
    for batch_capacity in [512, 8_192] {
        let reduced = LlamaContextProfile {
            context_size: batch_capacity,
            batch_capacity,
            micro_batch_capacity: 256,
            threads: 1,
        };
        assert!(!current.can_reuse_for(reduced));
        assert!(reduced.can_reuse_for(reduced));
    }
}

#[test]
fn gemma_context_reuses_capacity_when_the_whole_batch_fits_the_lower_tier() {
    let current = LlamaContextProfile {
        context_size: 2_048,
        batch_capacity: 1_024,
        micro_batch_capacity: 1_024,
        threads: 1,
    };
    let reduced = LlamaContextProfile {
        batch_capacity: 128,
        micro_batch_capacity: 128,
        ..current
    };
    assert!(current.can_reuse_for(reduced));
}

#[test]
fn embeddinggemma_micro_batch_covers_long_inputs_without_changing_qwen() {
    for (architecture, context) in [("gemma-embedding", 2_048), ("gemma-embedding2", 8_192)] {
        for tokens in [1, 32, 255, 256, 257, 1_024, 2_048, context as usize] {
            let batch = llama_batch_capacity(tokens, context).expect("batch capacity");
            let gemma = llama_micro_batch_capacity(architecture, batch);
            assert_eq!(gemma, batch);
            assert!(usize::try_from(gemma).expect("micro batch") >= tokens);
            assert_eq!(llama_micro_batch_capacity("qwen3", batch), batch.min(256));
            let params = llama_context_params(
                architecture,
                LlamaContextProfile {
                    context_size: context,
                    batch_capacity: batch,
                    micro_batch_capacity: gemma,
                    threads: 1,
                },
            );
            assert!(params.kv_unified());
            assert_eq!(params.n_ubatch(), batch);
        }
    }
}

#[test]
fn fixed_capacity_caps_requests_on_cpu_and_gpu() {
    for device in [Device::Cpu, Device::Metal, Device::Cuda] {
        let model = LlamaCppEmbeddingModel::new(
            entry("local/embeddinggemma-300m"),
            ModelConfig {
                device: Some(device),
                ..ModelConfig::default()
            },
            ModelComputeRuntime::shared(),
            test_resources(8),
        );
        assert_eq!(model.concurrency_defaults().initial, 1);
        for requested in [1, 2, 4, 8, 24] {
            assert_eq!(model.execution_concurrency(requested), requested.min(8));
        }
    }
}

#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with embeddinggemma; compares batched and individual vectors"]
async fn cached_embeddinggemma_cpu_batches_preserve_vectors_and_context_limits() {
    embeddinggemma_batches_preserve_vectors_and_context_limits(Device::Cpu).await;
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires cached embeddinggemma and Metal; no CPU fallback"]
async fn cached_embeddinggemma_metal_batches_preserve_vectors_and_context_limits() {
    embeddinggemma_batches_preserve_vectors_and_context_limits(Device::Metal).await;
}

#[cfg(all(any(target_os = "linux", target_os = "windows"), feature = "cuda"))]
#[tokio::test]
#[ignore = "requires cached embeddinggemma and CUDA plugins; run in a fresh process; no CPU fallback"]
async fn cached_embeddinggemma_cuda_batches_preserve_vectors_and_context_limits() {
    embeddinggemma_batches_preserve_vectors_and_context_limits(Device::Cuda).await;
}

async fn embeddinggemma_batches_preserve_vectors_and_context_limits(device: Device) {
    init_llama_test_logs();
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache");
    let model = LlamaCppEmbeddingModel::new(
        entry("local/embeddinggemma-300m"),
        ModelConfig {
            cache_dir: Some(cache),
            device: Some(device),
            ..ModelConfig::default()
        },
        ModelComputeRuntime::shared(),
        test_resources(8),
    );
    let loaded = model
        .ensure_loaded(None, None, None)
        .await
        .expect("cached model");
    assert_eq!(loaded.gpu, device != Device::Cpu);
    assert_eq!(
        loaded.contexts.backend,
        match device {
            Device::Cpu => LlamaExecutionBackend::Cpu,
            Device::Cuda => LlamaExecutionBackend::Cuda,
            _ => LlamaExecutionBackend::OtherGpu,
        }
    );
    assert_context_worker_ownership(&loaded).await;
    let inputs = gemma_batch_fixture(&loaded.model);
    assert_eq!(inputs[4].tokens.len(), 2_048);
    let prepared = || PreparedLlamaBatch {
        inputs: inputs.clone(),
        truncated: vec![4],
    };
    let mut expected = Vec::new();
    for input in &inputs {
        let result = loaded
            .contexts
            .run(
                PreparedLlamaBatch {
                    inputs: vec![PreparedLlamaInput {
                        index: 0,
                        tokens: input.tokens.clone(),
                    }],
                    truncated: Vec::new(),
                },
                2_048,
                1,
                None,
                None,
            )
            .await
            .expect("individual inference");
        expected.push(result.vectors[0].clone());
    }
    assert_embedding_close(&expected[0], &expected[5]);
    if loaded.gpu {
        assert_gemma_sequence_isolation(&loaded, &inputs).await;
    }
    for concurrency in [1, 2, 4, 8] {
        let result = loaded
            .contexts
            .run(prepared(), 2_048, concurrency, None, None)
            .await
            .expect("batched inference");
        assert_eq!(result.truncated, [4]);
        for (index, (actual, expected)) in result.vectors.iter().zip(&expected).enumerate() {
            eprintln!("Gemma batch equivalence C={concurrency} input={index}");
            assert_embedding_close(actual, expected);
        }
        assert_eq!(result.vectors.len(), inputs.len());
        assert_gemma_context_limit(&loaded, &inputs, concurrency);

        // A larger sequence/token profile must remain safe for a later single query.
        let result = loaded
            .contexts
            .run(
                PreparedLlamaBatch {
                    inputs: vec![inputs[0].clone()],
                    truncated: Vec::new(),
                },
                2_048,
                concurrency,
                None,
                None,
            )
            .await
            .expect("reuse after batch");
        assert_embedding_close(&result.vectors[0], &expected[0]);
    }
    assert_gemma_batch_failure_recovery(&loaded, &inputs, &expected).await;
}

fn assert_gemma_context_limit(
    loaded: &LoadedLlamaModel,
    inputs: &[PreparedLlamaInput],
    concurrency: usize,
) {
    let state = lock_llama_mutex(&loaded.contexts.state);
    assert!(!state.workers.is_empty());
    assert!(
        state
            .workers
            .iter()
            .all(|worker| !worker.busy.load(Ordering::Acquire))
    );
    assert_eq!(state.workers.len(), concurrency.min(inputs.len()));
}

async fn assert_context_worker_ownership(loaded: &LoadedLlamaModel) {
    let operation = loaded.contexts.register_operation(1, None);
    let first = loaded
        .contexts
        .lease_worker(&operation, None)
        .await
        .expect("first lease");
    assert!(first.worker.busy.load(Ordering::Acquire));
    let signal = CancellationToken::new();
    signal.cancel();
    assert!(
        loaded
            .contexts
            .lease_worker(&operation, Some(&signal))
            .await
            .is_err()
    );
    assert!(first.worker.busy.load(Ordering::Acquire));
    let original = Arc::clone(&first.worker);
    drop(first);
    let next = loaded
        .contexts
        .lease_worker(&operation, None)
        .await
        .expect("released worker");
    assert!(Arc::ptr_eq(&original, &next.worker));
}

async fn assert_cpu_two_context_pool(
    loaded: &LoadedLlamaModel,
    inputs: &[PreparedLlamaInput],
    context_size: u32,
) {
    assert!(!loaded.gpu);
    let pool = LlamaContextPool::new(
        Arc::clone(&loaded.model),
        LlamaExecutionBackend::Cpu,
        test_resources(2),
    );
    let prepared = || PreparedLlamaBatch {
        inputs: inputs.to_vec(),
        truncated: Vec::new(),
    };
    for concurrency in [2, 4, 8] {
        // Compare with a single context using the same fixed CPU threads.
        let fresh = LlamaContextPool::new(
            Arc::clone(&loaded.model),
            LlamaExecutionBackend::Cpu,
            test_resources(1),
        );
        let expected = fresh
            .run(prepared(), context_size, concurrency / 2, None, None)
            .await
            .expect("same-T fresh CPU oracle");
        let result = pool
            .run(prepared(), context_size, concurrency, None, None)
            .await
            .expect("two-context CPU inference");
        assert_eq!(result.vectors.len(), inputs.len());
        for (actual, expected) in result.vectors.iter().zip(&expected.vectors) {
            assert_embedding_close(actual, expected);
        }
        {
            let operation = pool.register_operation(2, None);
            let first = pool
                .lease_worker(&operation, None)
                .await
                .expect("first context");
            let second = pool
                .lease_worker(&operation, None)
                .await
                .expect("second context");
            assert!(!Arc::ptr_eq(&first.worker, &second.worker));
            assert_eq!(lock_llama_mutex(&pool.state).workers.len(), 2);
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            assert!(
                pool.lease_worker(&operation, Some(&cancelled))
                    .await
                    .is_err()
            );
            assert!(first.worker.busy.load(Ordering::Acquire));
            assert!(second.worker.busy.load(Ordering::Acquire));
        }
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let error = pool
            .run(
                prepared(),
                context_size,
                concurrency,
                None,
                Some(&cancelled),
            )
            .await
            .expect_err("cancelled request");
        assert_eq!(error.code(), crate::EngineError::CANCELLED);
        let mut invalid = inputs[..2].to_vec();
        invalid[1].tokens = vec![LlamaToken::new(-1)];
        assert!(
            pool.run(
                PreparedLlamaBatch {
                    inputs: invalid,
                    truncated: Vec::new()
                },
                context_size,
                concurrency,
                None,
                None
            )
            .await
            .is_err()
        );
        assert!(
            lock_llama_mutex(&pool.state)
                .workers
                .iter()
                .all(|worker| !worker.busy.load(Ordering::Acquire))
        );
        let recovered = pool
            .run(prepared(), context_size, concurrency, None, None)
            .await
            .expect("recovery after cancellation and invalid tokens");
        for (actual, expected) in recovered.vectors.iter().zip(&expected.vectors) {
            assert_embedding_close(actual, expected);
        }
    }
}

#[tokio::test]
#[ignore = "requires cached embeddinggemma; CPU context limit 2 with requests C=2/4/8 and fixed-thread reference"]
async fn cached_embeddinggemma_cpu_two_contexts_preserve_vectors_and_recover() {
    init_llama_test_logs();
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("model cache");
    let model = LlamaCppEmbeddingModel::new(
        entry("local/embeddinggemma-300m"),
        ModelConfig {
            cache_dir: Some(cache),
            device: Some(Device::Cpu),
            ..ModelConfig::default()
        },
        ModelComputeRuntime::shared(),
        test_resources(8),
    );
    let loaded = model
        .ensure_loaded(None, None, None)
        .await
        .expect("cached CPU model");
    let inputs = gemma_batch_fixture(&loaded.model)
        .into_iter()
        .take(4)
        .collect::<Vec<_>>();
    assert_cpu_two_context_pool(&loaded, &inputs, 2_048).await;
}

fn gemma_batch_fixture(model: &LlamaModel) -> Vec<PreparedLlamaInput> {
    let texts = [
        "find authentication middleware".to_owned(),
        "parse configuration and handle errors".to_owned(),
        "sort vector search results".repeat(10),
        "long sequence of parser tokens ".repeat(100),
        "validate access permissions ".repeat(2_048),
        "find authentication middleware".to_owned(),
        "implement a cache eviction policy".repeat(20),
        "a separate document about image processing".to_owned(),
    ];
    texts
        .iter()
        .enumerate()
        .map(|(index, text)| {
            let mut tokens = model.vocab().tokenize(text.as_bytes(), true, true);
            tokens.truncate(2_048);
            PreparedLlamaInput { index, tokens }
        })
        .collect()
}

fn assert_embedding_close(actual: &[f32], expected: &[f32]) {
    assert!(!actual.is_empty());
    assert_eq!(actual.len(), expected.len());
    assert!(actual.iter().all(|value| value.is_finite()));
    let norm = expected.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
    let error = actual
        .iter()
        .zip(expected)
        .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
        .sum::<f64>();
    let relative_l2 = (error / norm).sqrt();
    let actual_norm = actual.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
    let dot = actual
        .iter()
        .zip(expected)
        .map(|(&a, &b)| f64::from(a) * f64::from(b))
        .sum::<f64>();
    let cosine = dot / (actual_norm * norm).sqrt();
    eprintln!("batch equivalence relative_l2={relative_l2:.8} cosine={cosine:.9}");
    // Allow small GPU rounding differences; verify sequence isolation separately.
    assert!(
        cosine > 0.99999 && relative_l2 < 0.005,
        "batched output changed: relative_l2={relative_l2} cosine={cosine}"
    );
}

async fn assert_gemma_sequence_isolation(loaded: &LoadedLlamaModel, inputs: &[PreparedLlamaInput]) {
    for target in [0, 6] {
        let mut pair = vec![inputs[target].clone(), inputs[1].clone()];
        pair[0].index = 0;
        pair[1].index = 1;
        let infer = async |inputs| {
            loaded
                .contexts
                .run(
                    PreparedLlamaBatch {
                        inputs,
                        truncated: Vec::new(),
                    },
                    2_048,
                    1,
                    None,
                    None,
                )
                .await
                .expect("sequence isolation inference")
                .vectors
        };
        let before = infer(pair.clone()).await;
        pair[1].tokens.reverse();
        let after = infer(pair).await;
        // Changing an unrelated sequence must not affect the target embedding.
        let difference = before[0]
            .iter()
            .zip(&after[0])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        eprintln!("sequence isolation max_absolute_difference={difference}");
        assert!(difference < 1e-5, "cross-sequence interference");
        assert_ne!(before[1], after[1]);
    }
}

async fn assert_gemma_batch_failure_recovery(
    loaded: &LoadedLlamaModel,
    inputs: &[PreparedLlamaInput],
    expected: &[Vec<f32>],
) {
    let prepared = || PreparedLlamaBatch {
        inputs: inputs.to_vec(),
        truncated: vec![4],
    };
    let signal = CancellationToken::new();
    signal.cancel();
    assert!(
        loaded
            .contexts
            .run(prepared(), 2_048, 3, None, Some(&signal))
            .await
            .is_err()
    );
    // Invalid native tokens return an error without poisoning the leased context.
    assert!(
        loaded
            .contexts
            .run(
                PreparedLlamaBatch {
                    inputs: vec![PreparedLlamaInput {
                        index: 0,
                        tokens: vec![LlamaToken::new(-1)]
                    }],
                    truncated: Vec::new(),
                },
                2_048,
                3,
                None,
                None
            )
            .await
            .is_err()
    );
    let result = loaded
        .contexts
        .run(prepared(), 2_048, 3, None, None)
        .await
        .expect("recover after failure");
    for (actual, expected) in result.vectors.iter().zip(expected) {
        assert_embedding_close(actual, expected);
    }
}

#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with the embeddinggemma GGUF; exercises up to 2048 tokens"]
async fn cached_embeddinggemma_cpu_handles_long_inputs_and_reuse() {
    embeddinggemma_handles_long_inputs_and_reuse(Device::Cpu).await;
}

#[cfg(all(any(target_os = "linux", target_os = "windows"), feature = "cuda"))]
#[tokio::test]
#[ignore = "requires cached embeddinggemma GGUF and a working NVIDIA GPU; run in a fresh process"]
async fn cached_embeddinggemma_cuda_handles_long_inputs_and_reuse() {
    tracing_subscriber::fmt()
        .with_env_filter("warn,zg_engine=debug,llama-cpp-2=info")
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init()
        .expect("CUDA long-input regression must retain native execution evidence");
    embeddinggemma_handles_long_inputs_and_reuse(Device::Cuda).await;
}

async fn embeddinggemma_handles_long_inputs_and_reuse(device: Device) {
    init_llama_test_logs();
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache");
    let model = LlamaCppEmbeddingModel::new(
        entry("local/embeddinggemma-300m"),
        ModelConfig {
            cache_dir: Some(cache),
            device: Some(device),
            ..ModelConfig::default()
        },
        ModelComputeRuntime::shared(),
        test_resources(8),
    );
    let loaded = model
        .ensure_loaded(None, None, None)
        .await
        .expect("cached model");
    assert_eq!(loaded.gpu, device != Device::Cpu);
    let tokens = loaded.model.vocab().tokenize(
        "authentication middleware ".repeat(2_048).as_bytes(),
        true,
        true,
    );
    assert!(tokens.len() >= 2_048);
    let prepared = |length| PreparedLlamaBatch {
        inputs: vec![PreparedLlamaInput {
            index: 0,
            tokens: tokens[..length].to_vec(),
        }],
        truncated: Vec::new(),
    };
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(
        loaded
            .contexts
            .run(prepared(257), 2_048, 4, None, Some(&cancelled))
            .await
            .is_err()
    );
    let mut first: Option<Vec<f32>> = None;
    // Cross the former 256-token limit, grow the same worker's context, and
    // finally reuse its larger context for the original short input.
    for length in [32, 256, 257, 1_024, 2_048, 32] {
        let result = loaded
            .contexts
            .run(prepared(length), 2_048, 4, None, None)
            .await
            .expect("full-sequence encoder inference");
        assert!(result.truncated.is_empty());
        assert_eq!(result.vectors.len(), 1);
        let vector = &result.vectors[0];
        assert_eq!(vector.len(), 768);
        assert!(vector.iter().all(|value| value.is_finite()));
        let norm = vector.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
        assert!(norm > 0.0);
        if length == 32 {
            if let Some(previous) = first.as_ref() {
                let dot = previous
                    .iter()
                    .zip(vector)
                    .map(|(&a, &b)| f64::from(a) * f64::from(b))
                    .sum::<f64>();
                let previous_norm = previous.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
                assert!(dot / (previous_norm * norm).sqrt() > 0.999);
            } else {
                first = Some(vector.clone());
            }
        }
    }
}

#[tokio::test]
async fn rejects_and_removes_invalid_gguf_files() {
    let directory = tempfile::tempdir().expect("temporary cache");
    let path = directory.path().join("bad.gguf");
    fs::write(&path, b"<!doctype html><title>failure</title>")
        .await
        .expect("fixture");
    let error = validate_gguf_file(&path, "hf:test/model.gguf")
        .await
        .expect_err("invalid GGUF must fail");
    assert_eq!(error.code(), crate::EngineError::STORAGE_FAILURE);
    assert!(!path.exists());
}

#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with the embeddinggemma GGUF"]
async fn cached_embeddinggemma_runs_real_llama_cpp_inference() {
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache");
    let model = LlamaCppEmbeddingModel::new(
        entry("local/embeddinggemma-300m"),
        ModelConfig {
            cache_dir: Some(cache),
            device: Some(Device::Cpu),
            ..ModelConfig::default()
        },
        crate::models::runtime::ModelComputeRuntime::shared(),
        test_resources(8),
    );
    let result = model
        .embed(
            &[
                vec![Content::Text("find authentication middleware".to_owned())],
                vec![Content::Text("parse a configuration file".to_owned())],
            ],
            EmbeddingOptions {
                purpose: EmbeddingPurpose::Query,
                ..EmbeddingOptions::default()
            },
        )
        .await
        .expect("real llama.cpp embedding");
    assert_eq!(result.vectors.len(), 2);
    assert!(result.vectors.iter().all(|vector| vector.len() == 768));
    // The Rust and Node bindings track different llama.cpp revisions, so
    // compare the raw-vector scale and representative coordinates with a
    // small cross-runtime tolerance instead of requiring bit equality.
    let main_first_values = [
        [
            -163.557_48,
            2.360_403_8,
            28.599_663,
            51.072_44,
            -36.060_03,
            -59.653_484,
            -53.783_993,
            -62.748_837,
            49.552_666,
            -7.057_061,
            11.277_911,
            -19.936_779,
        ],
        [
            -171.828_66,
            -21.072_908,
            -12.103_56,
            -41.734_7,
            13.669_633,
            20.436_523,
            -33.258_686,
            13.457_932,
            16.871_897,
            1.374_025,
            -40.426_422,
            -39.468_83,
        ],
    ];
    let main_norms = [1_060.960_9_f32, 1_086.006_5_f32];
    for (index, vector) in result.vectors.iter().enumerate() {
        let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
        assert!(
            (norm - main_norms[index]).abs() < 2.0,
            "vector={index} norm={norm} expected={}",
            main_norms[index]
        );
        for (offset, (&actual, &expected)) in
            vector.iter().zip(&main_first_values[index]).enumerate()
        {
            assert!(
                (actual - expected).abs() < 2.5,
                "vector={index} offset={offset} actual={actual} expected={expected}"
            );
        }
    }
    assert!(result.truncated.is_empty());
}

#[cfg(all(any(target_os = "linux", target_os = "windows"), feature = "cuda"))]
#[tokio::test]
#[ignore = "requires installed CUDA plugins, a working NVIDIA GPU and cached embeddinggemma GGUF; run in a fresh process"]
async fn cached_embeddinggemma_uses_cuda() {
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache");
    // CPU initialization must not consume the one-time optional GPU registration.
    // Keep the CPU model alive while loading the GPU model: no plugin unloading.
    let cpu = LlamaCppEmbeddingModel::new(
        entry("local/embeddinggemma-300m"),
        ModelConfig {
            cache_dir: Some(cache.clone()),
            device: Some(Device::Cpu),
            ..ModelConfig::default()
        },
        crate::models::runtime::ModelComputeRuntime::shared(),
        test_resources(8),
    );
    let result = cpu
        .embed(
            &[vec![Content::Text("find relevant code".to_owned())]],
            EmbeddingOptions::default(),
        )
        .await
        .expect("CPU inference before CUDA registration");
    assert_eq!(result.vectors[0].len(), 768);
    assert!(
        cpu.state
            .lock()
            .await
            .as_ref()
            .is_some_and(|loaded| !loaded.gpu)
    );
    let model = LlamaCppEmbeddingModel::new(
        entry("local/embeddinggemma-300m"),
        ModelConfig {
            cache_dir: Some(cache),
            device: Some(Device::Cuda),
            ..ModelConfig::default()
        },
        crate::models::runtime::ModelComputeRuntime::shared(),
        test_resources(8),
    );
    let result = model
        .embed(
            &[vec![Content::Text("find relevant code".to_owned())]],
            EmbeddingOptions::default(),
        )
        .await
        .expect("CUDA llama.cpp inference");

    assert_eq!(result.vectors[0].len(), 768);
    assert!(result.vectors[0].iter().all(|value| value.is_finite()));
    let loaded = model.state.lock().await;
    assert!(
        loaded.as_ref().is_some_and(|loaded| loaded.gpu),
        "CUDA request unexpectedly fell back to CPU"
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with the embeddinggemma GGUF"]
async fn cached_embeddinggemma_uses_metal_and_supports_concurrency() {
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache");
    let model = LlamaCppEmbeddingModel::new(
        entry("local/embeddinggemma-300m"),
        ModelConfig {
            cache_dir: Some(cache),
            device: Some(Device::Metal),
            ..ModelConfig::default()
        },
        crate::models::runtime::ModelComputeRuntime::shared(),
        test_resources(8),
    );
    let result = model
        .embed(
            &[vec![Content::Text("find relevant code".to_owned())]],
            EmbeddingOptions {
                execution_concurrency: 2,
                ..EmbeddingOptions::default()
            },
        )
        .await
        .expect("Metal llama.cpp inference");
    assert_eq!(result.vectors[0].len(), 768);
    let first_contents = [vec![Content::Text("authentication middleware".to_owned())]];
    let second_contents = [vec![Content::Text("configuration parser".to_owned())]];
    let first = model.embed(
        &first_contents,
        EmbeddingOptions {
            execution_concurrency: 2,
            ..EmbeddingOptions::default()
        },
    );
    let second = model.embed(
        &second_contents,
        EmbeddingOptions {
            execution_concurrency: 2,
            ..EmbeddingOptions::default()
        },
    );
    let (first, second) = tokio::join!(first, second);
    assert_eq!(
        first.expect("first concurrent embedding").vectors[0].len(),
        768
    );
    assert_eq!(
        second.expect("second concurrent embedding").vectors[0].len(),
        768
    );
    let loaded = model.state.lock().await;
    let using_gpu = loaded.as_ref().is_some_and(|loaded| loaded.gpu);
    assert!(using_gpu, "Metal request unexpectedly fell back to CPU");
}

#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with the Qwen3 embedding GGUF"]
async fn cached_qwen3_runs_real_llama_cpp_inference() {
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("ZVEC_GREP_TEST_MODEL_CACHE must point at the model cache");
    let model = LlamaCppEmbeddingModel::new(
        entry("local/qwen3-embedding-0.6b"),
        ModelConfig {
            cache_dir: Some(cache),
            device: Some(Device::Cpu),
            ..ModelConfig::default()
        },
        crate::models::runtime::ModelComputeRuntime::shared(),
        test_resources(8),
    );
    let result = model
        .embed(
            &[vec![Content::Text(
                "find authentication middleware".to_owned(),
            )]],
            EmbeddingOptions {
                purpose: EmbeddingPurpose::Query,
                ..EmbeddingOptions::default()
            },
        )
        .await
        .expect("real Qwen3 llama.cpp embedding");
    assert_eq!(result.vectors.len(), 1);
    assert_eq!(result.vectors[0].len(), 1_024);
    assert!(result.vectors[0].iter().all(|value| value.is_finite()));
    assert!(result.truncated.is_empty());
}

#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "requires cached Gemma/Qwen GGUFs and Metal; validates shared GPU state after invalid input"]
async fn cached_metal_invalid_input_preserves_shared_gpu_runtime() {
    invalid_input_preserves_shared_gpu_runtime(Device::Metal).await;
}

#[cfg(all(any(target_os = "linux", target_os = "windows"), feature = "cuda"))]
#[tokio::test]
#[ignore = "requires cached Gemma/Qwen GGUFs and CUDA; validates shared GPU state after invalid input"]
async fn cached_cuda_invalid_input_preserves_shared_gpu_runtime() {
    invalid_input_preserves_shared_gpu_runtime(Device::Cuda).await;
}

#[cfg(any(
    target_os = "macos",
    all(any(target_os = "linux", target_os = "windows"), feature = "cuda")
))]
async fn invalid_input_preserves_shared_gpu_runtime(device: Device) {
    init_llama_test_logs();
    let cache = env::var_os("ZVEC_GREP_TEST_MODEL_CACHE")
        .map(PathBuf::from)
        .expect("model cache");
    for reference in ["local/embeddinggemma-300m", "local/qwen3-embedding-0.6b"] {
        let model = LlamaCppEmbeddingModel::new(
            entry(reference),
            ModelConfig {
                cache_dir: Some(cache.clone()),
                device: Some(device),
                ..ModelConfig::default()
            },
            ModelComputeRuntime::for_test(2),
            test_resources(8),
        );
        let original = model
            .ensure_loaded(None, None, None)
            .await
            .expect("GPU model");
        assert!(original.gpu, "fixture must actually use GPU");
        let inputs = vec![vec![Content::Text("find authentication middleware".to_owned())]; 2];
        let mut expected: Option<Vec<f32>> = None;
        for concurrency in [1, 8, 1] {
            let error = model
                .embed(
                    &[vec![Content::Text("bad\0input".to_owned())]],
                    EmbeddingOptions {
                        execution_concurrency: concurrency,
                        ..EmbeddingOptions::default()
                    },
                )
                .await
                .expect_err("invalid input");
            assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            assert_eq!(
                model
                    .embed(
                        &inputs,
                        EmbeddingOptions {
                            execution_concurrency: concurrency,
                            signal: Some(cancelled),
                            ..EmbeddingOptions::default()
                        }
                    )
                    .await
                    .expect_err("cancelled input")
                    .code(),
                crate::EngineError::CANCELLED
            );
            let result = model
                .embed(
                    &inputs,
                    EmbeddingOptions {
                        execution_concurrency: concurrency,
                        ..EmbeddingOptions::default()
                    },
                )
                .await
                .expect("valid request after invalid input");
            let current = model.state.lock().await.clone().expect("cached runtime");
            assert!(current.gpu);
            assert!(
                Arc::ptr_eq(&original, &current),
                "input errors must not replace the shared GPU model"
            );
            if let Some(expected) = &expected {
                assert_embedding_close(&result.vectors[0], expected);
            }
            expected = Some(result.vectors[0].clone());
        }
    }
}
