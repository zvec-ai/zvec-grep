use std::sync::Arc;

use image::{RgbImage, imageops};
use zg_llama_native::{VisionContext, VisionError};

use super::{
    EmbeddingOptions, LlamaCppEmbeddingModel, LoadedLlamaModel, ModelError, check_cancelled,
    lock_backend_registry, pool,
};
use crate::{domain::ImageContent, utils::image::decode_image};

impl LlamaCppEmbeddingModel {
    pub(super) async fn embed_image(
        &self,
        loaded: &LoadedLlamaModel,
        image: &ImageContent,
        options: &EmbeddingOptions,
    ) -> Result<Vec<f32>, ModelError> {
        let projector = self.entry.projector.ok_or_else(|| {
            ModelError::unsupported("This llama.cpp model does not accept images")
        })?;
        let signal = options.signal.clone();
        // One projector per loaded model. Wait asynchronously before cloning
        // encoded bytes or allocating the RGB buffer, including on first use.
        let mut vision = tokio::select! {
            guard = Arc::clone(&loaded.vision).lock_owned() => guard,
            () = pool::cancelled(signal.as_ref()) => return Err(ModelError::cancelled("Image embedding cancelled")),
        };
        check_cancelled(signal.as_ref())?;
        let pending = if vision.is_none() {
            Some(
                self.resolve_gguf(
                    &projector.artifact,
                    projector.cache_file,
                    options.on_progress.clone(),
                    signal.as_ref(),
                )
                .await
                .map_err(ModelError::shared)?,
            )
        } else {
            None
        };
        let model = Arc::clone(&loaded.model);
        let gpu = loaded.gpu;
        let resources = Arc::clone(&self.resources);
        let image = image.clone();
        let lease = options.execution_lease.clone();
        self.compute_runtime
            .run_native(move || {
                let _lease = lease;
                let _slot = resources.acquire(signal.as_ref())?;
                if let Some((path, reporter)) = pending {
                    let context = {
                        let _registry = lock_backend_registry();
                        VisionContext::new(model, &path, resources.cpu_threads, gpu)
                            .map_err(|error| vision_error(error).shared())?
                    };
                    *vision = Some(context);
                    reporter.finish();
                }
                check_cancelled(signal.as_ref())?;
                let context = vision
                    .as_mut()
                    .ok_or_else(|| ModelError::internal("Missing vision context").shared())?;
                let rgb = prepare_rgb(&image)?;
                check_cancelled(signal.as_ref())?;
                let vector = context
                    .embed(&rgb, rgb.width(), rgb.height())
                    .map_err(vision_error)?;
                check_cancelled(signal.as_ref())?;
                Ok(vector)
            })
            .await?
    }
}

fn vision_error(error: VisionError) -> ModelError {
    match error {
        VisionError::Input(message) => ModelError::invalid_argument(message),
        VisionError::Internal(message) => ModelError::internal(message),
        VisionError::Backend(message) => ModelError::internal(message).native_backend(),
    }
}

pub(super) fn prepare_rgb(image: &ImageContent) -> Result<RgbImage, ModelError> {
    let (decoded, orientation) = decode_image(image.data(), image.format())
        .map_err(|error| ModelError::invalid_argument(error.to_string()))?;
    // Convert before rotating so the temporary buffer uses only three bytes per pixel.
    let mut oriented = image::DynamicImage::ImageRgb8(decoded.into_rgb8());
    oriented.apply_orientation(orientation);
    let rgb = oriented.into_rgb8();
    // mtmd rounds both sides up to at least one patch. For extremely thin
    // images that can exceed the token budget even after automatic scaling.
    let (width, height) = rgb.dimensions();
    let short = width.max(height).div_ceil(256);
    if width.min(height) >= short {
        return Ok(rgb);
    }
    Ok(imageops::resize(
        &rgb,
        width.max(short),
        height.max(short),
        imageops::FilterType::Nearest,
    ))
}

#[test]
fn only_vision_backend_failures_can_replace_the_gpu_model() {
    use super::should_fallback_to_cpu;

    let input = vision_error(VisionError::Input("preprocessing failed".into()));
    assert_eq!(input.code(), crate::EngineError::INVALID_ARGUMENT);
    assert!(!should_fallback_to_cpu(true, &input));
    let projector = vision_error(VisionError::Internal("invalid projector".into())).shared();
    assert!(!should_fallback_to_cpu(true, &projector));
    let inference = vision_error(VisionError::Backend("inference failed".into()));
    assert!(should_fallback_to_cpu(true, &inference));
    assert!(!should_fallback_to_cpu(false, &inference));
}
