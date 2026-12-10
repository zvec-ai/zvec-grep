use std::{path::PathBuf, sync::Arc};

use super::{
    bekko::BekkoEmbeddingModel, llama_cpp::LlamaCppEmbeddingModel,
    model2vec::Model2VecEmbeddingModel, qwen::QwenEmbeddingModel,
    transformers::TransformersEmbeddingModel,
};
use crate::domain::model::ModelConfig;
use crate::models::{
    catalog::{EmbeddingCatalogEntry, get_embedding_model_catalog_entry},
    runtime::{
        ModelComputeRuntime,
        llama_config::{LlamaResources, LlamaSettings},
    },
    spi::{EmbeddingModel, LayoutModel, LayoutModelConfig, ModelError},
};

pub(crate) fn create_layout_model(
    reference: &str,
    config: LayoutModelConfig,
    compute: ModelComputeRuntime,
) -> Result<Arc<dyn LayoutModel>, ModelError> {
    if reference != crate::models::catalog::layout::PP_S_REFERENCE {
        return Err(ModelError::new(
            crate::EngineError::NOT_FOUND,
            "Layout model is not in the catalog",
            None,
        ));
    }
    Ok(Arc::new(super::pp_doclayout::PpDocLayoutModel::new(
        config, compute,
    )))
}

/// Creates a catalog-backed embedding model.
///
/// `None` for `options` is the Rust equivalent of omitting the optional
/// TypeScript options object.
///
/// # Errors
///
/// Returns an error for unknown references or invalid backend options.
pub fn create_embedding_model(
    reference: &str,
    options: Option<ModelConfig>,
    cache_dir: Option<PathBuf>,
    compute_runtime: ModelComputeRuntime,
    session_count: usize,
    llama: Option<Arc<LlamaResources>>,
) -> Result<Arc<dyn EmbeddingModel>, ModelError> {
    let options = options.unwrap_or_default();
    if reference.starts_with("http/") {
        return Ok(Arc::new(super::http::HttpEmbeddingModel::new(
            reference, options,
        )?));
    }
    let entry = get_embedding_model_catalog_entry(reference).ok_or_else(|| {
        ModelError::new(
            crate::EngineError::NOT_FOUND,
            "Embedding model is not in the zvec-grep catalog",
            Some(format!("embedding={reference}")),
        )
    })?;
    match entry {
        EmbeddingCatalogEntry::Bekko(config) => Ok(Arc::new(BekkoEmbeddingModel::new(
            config,
            cache_dir,
            compute_runtime,
        ))),
        EmbeddingCatalogEntry::Model2Vec(config) => Ok(Arc::new(Model2VecEmbeddingModel::new(
            config,
            cache_dir,
            compute_runtime,
        ))),
        EmbeddingCatalogEntry::Qwen(config) => {
            Ok(Arc::new(QwenEmbeddingModel::new(config, options)?))
        }
        EmbeddingCatalogEntry::Transformers(config) => {
            Ok(Arc::new(TransformersEmbeddingModel::new(
                config,
                cache_dir,
                options.device,
                compute_runtime,
                session_count,
            )))
        }
        EmbeddingCatalogEntry::LlamaCpp(config) => Ok(Arc::new(LlamaCppEmbeddingModel::new(
            config,
            cache_dir,
            options.device,
            compute_runtime,
            llama.unwrap_or_else(|| LlamaSettings::capture().resources(1)),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::create_embedding_model;

    #[test]
    fn all_catalog_backends_produce_valid_model_info() {
        for entry in crate::models::catalog::list_embedding_models() {
            let options = matches!(entry, super::EmbeddingCatalogEntry::Qwen(_)).then(|| {
                super::ModelConfig {
                    api_key: Some("test".to_owned()),
                    endpoint: Some("https://models.example.test/embeddings".to_owned()),
                    ..super::ModelConfig::default()
                }
            });
            let model = create_embedding_model(
                entry.reference(),
                options,
                None,
                crate::models::runtime::ModelComputeRuntime::shared(),
                1,
                None,
            )
            .expect("catalog backend should construct without loading model assets");
            assert_eq!(model.info(), &entry.embedding_info());
            assert_eq!(model.info().model().reference(), entry.reference());
            assert_eq!(model.info().dimension(), entry.dimension());
        }

        let unknown = create_embedding_model(
            "missing",
            None,
            None,
            crate::models::runtime::ModelComputeRuntime::shared(),
            1,
            None,
        )
        .err()
        .expect("unknown model should fail catalog lookup");
        assert_eq!(unknown.code(), crate::EngineError::NOT_FOUND);
    }
}
