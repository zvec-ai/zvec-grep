use crate::domain::{
    ContentKind,
    model::{EmbeddingMetric, EmbeddingModelInfo, ModelInfo},
};
use crate::models::artifacts::{ArtifactConfig, ArtifactDownloadConfig};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EmbeddingCatalogEntry {
    LlamaCpp(LlamaCppConfig),
    Qwen(QwenConfig),
    Transformers(TransformersConfig),
    Model2Vec(Model2VecConfig),
    Bekko(BekkoConfig),
}

impl EmbeddingCatalogEntry {
    /// Describe the model's inputs and vector space without initializing its backend.
    pub(crate) fn embedding_info(self) -> EmbeddingModelInfo {
        let (provider, name, batch_size, dimension, metric, token_limit, image_limit) = match self {
            Self::LlamaCpp(entry) => (
                entry.provider,
                entry.model,
                entry.max_batch_size,
                entry.dimension,
                entry.metric,
                entry.context_size,
                entry
                    .projector
                    .map(|_| crate::utils::image::MAX_IMAGE_BYTES),
            ),
            Self::Qwen(entry) => (
                entry.provider,
                entry.model,
                entry.max_batch_size,
                entry.dimension,
                entry.metric,
                entry.max_input_tokens,
                entry.max_image_bytes,
            ),
            Self::Transformers(entry) => (
                entry.provider,
                entry.model,
                entry.max_batch_size,
                entry.dimension,
                entry.metric,
                entry.max_input_tokens,
                None,
            ),
            Self::Model2Vec(entry) => (
                entry.provider,
                entry.model,
                entry.max_batch_size,
                entry.dimension,
                entry.metric,
                entry.max_input_tokens,
                None,
            ),
            Self::Bekko(entry) => (
                entry.provider,
                entry.model,
                entry.max_batch_size,
                entry.dimension,
                entry.metric,
                entry.max_input_tokens,
                None,
            ),
        };
        let mut kinds = vec![ContentKind::Text, ContentKind::Code];
        if image_limit.is_some() {
            kinds.push(ContentKind::Image);
        }
        let model = ModelInfo::new(provider, name, kinds, batch_size).expect("valid catalog model");
        EmbeddingModelInfo::new(model, dimension, metric, Some(token_limit), image_limit)
            .expect("valid catalog embedding metadata")
    }

    #[cfg(test)]
    pub(crate) const fn backend(self) -> &'static str {
        match self {
            Self::LlamaCpp(_) => "llama-cpp",
            Self::Qwen(_) => "qwen",
            Self::Transformers(_) => "transformers",
            Self::Model2Vec(_) => "model2vec",
            Self::Bekko(_) => "bekko",
        }
    }

    pub(crate) const fn reference(self) -> &'static str {
        match self {
            Self::LlamaCpp(entry) => entry.reference,
            Self::Qwen(entry) => entry.reference,
            Self::Transformers(entry) => entry.reference,
            Self::Model2Vec(entry) => entry.reference,
            Self::Bekko(entry) => entry.reference,
        }
    }

    #[cfg(test)]
    pub(crate) const fn dimension(self) -> usize {
        match self {
            Self::LlamaCpp(entry) => entry.dimension,
            Self::Qwen(entry) => entry.dimension,
            Self::Transformers(entry) => entry.dimension,
            Self::Model2Vec(entry) => entry.dimension,
            Self::Bekko(entry) => entry.dimension,
        }
    }

    #[cfg(test)]
    pub(crate) const fn llama_cpp_config(self) -> Option<LlamaCppConfig> {
        if let Self::LlamaCpp(entry) = self {
            Some(entry)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) const fn transformers_config(self) -> Option<TransformersConfig> {
        if let Self::Transformers(entry) = self {
            Some(entry)
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) const fn model2vec_config(self) -> Option<Model2VecConfig> {
        if let Self::Model2Vec(entry) = self {
            Some(entry)
        } else {
            None
        }
    }
}

/// Pinned Bekko row-wise INT8 lookup + FP32 mean graph, evaluated directly on CPU.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BekkoConfig {
    pub(crate) reference: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) model: &'static str,
    pub(crate) download: &'static ArtifactDownloadConfig,
    pub(crate) model_file: &'static str,
    pub(crate) vocabulary_size: usize,
    pub(crate) dimension: usize,
    pub(crate) metric: EmbeddingMetric,
    pub(crate) max_input_tokens: usize,
    pub(crate) max_batch_size: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LlamaProjector {
    pub(crate) artifact: ArtifactConfig,
    pub(crate) cache_file: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LlamaCppConfig {
    pub(crate) projector: Option<&'static LlamaProjector>,
    pub(crate) reference: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) model: &'static str,
    pub(crate) uri: &'static str,
    pub(crate) cache_file: &'static str,
    pub(crate) download: &'static ArtifactDownloadConfig,
    pub(crate) dimension: usize,
    pub(crate) metric: EmbeddingMetric,
    pub(crate) format: &'static str,
    pub(crate) context_size: usize,
    pub(crate) max_batch_size: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct QwenConfig {
    pub(crate) kind: &'static str,
    pub(crate) reference: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) model: &'static str,
    pub(crate) dimension: usize,
    pub(crate) metric: EmbeddingMetric,
    pub(crate) default_endpoint: &'static str,
    pub(crate) max_batch_size: usize,
    pub(crate) max_input_tokens: usize,
    pub(crate) max_image_bytes: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TransformersConfig {
    pub(crate) reference: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) model: &'static str,
    pub(crate) repo: &'static str,
    pub(crate) revision: &'static str,
    pub(crate) download: &'static ArtifactDownloadConfig,
    pub(crate) dtype: &'static str,
    pub(crate) add_special_tokens: bool,
    pub(crate) dimension: usize,
    pub(crate) metric: EmbeddingMetric,
    pub(crate) pooling: &'static str,
    pub(crate) normalize: bool,
    pub(crate) query_prefix: Option<&'static str>,
    pub(crate) document_prefix: Option<&'static str>,
    pub(crate) max_input_tokens: usize,
    pub(crate) max_batch_size: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Model2VecConfig {
    pub(crate) reference: &'static str,
    pub(crate) provider: &'static str,
    pub(crate) model: &'static str,
    pub(crate) repo: &'static str,
    pub(crate) revision: &'static str,
    pub(crate) download: &'static ArtifactDownloadConfig,
    pub(crate) model_file: &'static str,
    pub(crate) embedding_tensor: &'static str,
    pub(crate) tokenizer_file: &'static str,
    pub(crate) dimension: usize,
    pub(crate) metric: EmbeddingMetric,
    pub(crate) normalize: bool,
    pub(crate) max_input_tokens: usize,
    pub(crate) max_batch_size: usize,
    pub(crate) default_concurrency: usize,
    pub(crate) query_prefix: Option<&'static str>,
    pub(crate) document_prefix: Option<&'static str>,
}
