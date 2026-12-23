use std::sync::Arc;

use image::{RgbImage, imageops};
use zg_llama_native::VisionContext;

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
                        VisionContext::new(model, &path, resources.cpu_threads, gpu).map_err(
                            |error| ModelError::internal(error).native_backend().shared(),
                        )?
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
                    .map_err(|error| ModelError::internal(error).native_backend())?;
                check_cancelled(signal.as_ref())?;
                Ok(vector)
            })
            .await?
    }
}

pub(super) fn prepare_rgb(image: &ImageContent) -> Result<RgbImage, ModelError> {
    let rgb = decode_image(image.data(), image.format())
        .map_err(|error| ModelError::invalid_argument(error.to_string()))?
        .into_rgb8();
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
