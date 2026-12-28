//! Facade: model metadata, connection settings, and the HTTP embedding
//! descriptor live in the `zg-code` crate, shared with zg-lite.

pub use zg_code::domain::model::Device;

pub(crate) use zg_code::domain::model::{
    EmbeddingMetric, EmbeddingModelInfo, EmbeddingPurpose, EmbeddingResult, EncryptedApiKey,
    HttpAuth, HttpEmbeddingConfig, HttpHeaders, ModelConfig, ModelInfo, ModelProgress,
};
