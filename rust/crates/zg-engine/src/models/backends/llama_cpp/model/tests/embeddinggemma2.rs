use super::*;

const REFERENCE: &str = "local/embeddinggemma-2";

#[tokio::test]
async fn cancelled_embeddinggemma2_preparation_does_not_acquire_artifacts() {
    let cache = tempfile::tempdir().expect("isolated cache");
    let model = LlamaCppEmbeddingModel::new(
        entry(REFERENCE),
        Some(cache.path().to_owned()),
        Some(Device::Cpu),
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
        Some(cache),
        Some(device),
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

fn solid_png(width: u32, height: u32, rgb: [u8; 3]) -> crate::domain::ImageContent {
    let image = image::RgbImage::from_pixel(width, height, image::Rgb(rgb));
    let mut bytes = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut bytes, image::ImageFormat::Png)
        .expect("encode PNG");
    crate::domain::ImageContent::new(bytes.into_inner(), crate::domain::FileFormat::Png)
        .expect("valid image")
}

#[test]
fn vision_applies_exif_orientation_to_local_pixels() {
    use crate::domain::{FileFormat, ImageContent};
    use image::{
        ImageEncoder,
        codecs::{jpeg::JpegEncoder, webp::WebPEncoder},
    };

    fn encode(mut encoder: impl ImageEncoder, exif: &[u8]) {
        encoder.set_exif_metadata(exif.to_vec()).expect("EXIF");
        encoder
            .write_image(&[100; 32 * 20 * 3], 32, 20, image::ExtendedColorType::Rgb8)
            .expect("photo");
    }

    // Little-endian TIFF with a single Orientation tag (6 = rotate 90° clockwise).
    let exif = b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
    for format in [FileFormat::Jpeg, FileFormat::Webp] {
        let mut bytes = Vec::new();
        if format == FileFormat::Jpeg {
            encode(JpegEncoder::new(&mut bytes), exif);
        } else {
            encode(WebPEncoder::new_lossless(&mut bytes), exif);
        }
        let input = ImageContent::new(bytes, format).expect("image");
        assert_eq!(
            vision::prepare_rgb(&input)
                .expect("oriented RGB")
                .dimensions(),
            (20, 32)
        );
    }
}

#[test]
fn vision_decodes_rgb_without_modifying_originals_and_bounds_extreme_shapes() {
    for (source, expected) in [
        ((16, 12), (16, 12)),
        ((16_384, 1), (16_384, 64)),
        ((1, 16_384), (64, 16_384)),
    ] {
        let image = solid_png(source.0, source.1, [11, 22, 33]);
        let rgb = vision::prepare_rgb(&image).expect("decode");
        assert_eq!(rgb.dimensions(), expected);
        assert_eq!(rgb.get_pixel(0, 0).0, [11, 22, 33]);
        assert_eq!(
            image::load_from_memory(image.data())
                .expect("original")
                .width(),
            source.0
        );
    }
    let corrupt = crate::domain::ImageContent::new(vec![1], crate::domain::FileFormat::Png)
        .expect("non-empty");
    let error = vision::prepare_rgb(&corrupt).expect_err("invalid PNG");
    assert_eq!(error.code(), crate::EngineError::INVALID_ARGUMENT);
    assert!(!error.should_fail_fast());
}

#[tokio::test]
async fn cancelled_image_batch_never_acquires_either_weight() {
    let cache = tempfile::tempdir().expect("cache");
    let model = LlamaCppEmbeddingModel::new(
        entry(REFERENCE),
        Some(cache.path().to_owned()),
        Some(Device::Cpu),
        ModelComputeRuntime::for_test(1),
        test_resources(1),
    );
    let signal = CancellationToken::new();
    signal.cancel();
    let error = model
        .embed(
            &[vec![Content::Image(solid_png(32, 32, [255, 0, 0]))]],
            EmbeddingOptions {
                signal: Some(signal),
                ..Default::default()
            },
        )
        .await
        .expect_err("cancelled");
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
    assert!(model.state.lock().await.is_none());
    assert_eq!(std::fs::read_dir(cache.path()).expect("cache").count(), 0);
}

#[tokio::test]
#[ignore = "requires ZVEC_GREP_TEST_MODEL_CACHE with both pinned EmbeddingGemma 2 Q8_0 GGUF files"]
async fn cached_embeddinggemma2_shares_text_weights_and_retrieves_images() {
    let cache = PathBuf::from(env::var_os("ZVEC_GREP_TEST_MODEL_CACHE").expect("model cache"));
    let config = entry(REFERENCE);
    assert!(cache.join(config.cache_file).is_file());
    assert!(
        cache
            .join(config.projector.expect("projector").cache_file)
            .is_file()
    );
    let model = LlamaCppEmbeddingModel::new(
        config,
        Some(cache),
        Some(Device::Cpu),
        ModelComputeRuntime::shared(),
        test_resources(1),
    );
    let loaded = model
        .ensure_loaded(None, None, None)
        .await
        .expect("text model");
    let text = vec![Content::Text("a solid red square".into())];
    let query = EmbeddingOptions {
        purpose: EmbeddingPurpose::Query,
        ..Default::default()
    };
    let reference = model
        .embed(std::slice::from_ref(&text), query.clone())
        .await
        .expect("text query");
    assert!(loaded.vision.lock().await.is_none());
    let red = vec![Content::Image(solid_png(224, 224, [255, 0, 0]))];
    let blue = vec![Content::Image(solid_png(224, 224, [0, 0, 255]))];
    let batch = model
        .embed(&[blue, text, red.clone()], query)
        .await
        .expect("mixed inputs");
    assert!(loaded.vision.lock().await.is_some());
    assert!(batch.truncated.is_empty());
    assert_embedding_close(&batch.vectors[1], &reference.vectors[0]);
    let dot = |idx: usize| {
        batch.vectors[1]
            .iter()
            .zip(&batch.vectors[idx])
            .map(|(x, y)| x * y)
            .sum::<f32>()
    };
    assert!(dot(2) > dot(0), "red query should prefer red over blue");
    let again = model
        .embed(&[red], EmbeddingOptions::default())
        .await
        .expect("reused vision");
    assert_embedding_close(&batch.vectors[2], &again.vectors[0]);
    assert!(Arc::ptr_eq(
        &loaded,
        model.state.lock().await.as_ref().expect("model")
    ));
}
