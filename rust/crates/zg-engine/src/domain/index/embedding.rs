//! Validation and compatibility checks for an index's embedding configuration.

use crate::domain::{
    ContentKind,
    model::{EmbeddingModelInfo, EncryptedApiKey, HttpAuth, ModelConfig},
};
use crate::{EngineError, EngineResult};

use super::{ImageIndexing, IndexDescriptor};

impl IndexDescriptor {
    pub(super) fn configured_models(&self) -> impl Iterator<Item = &EmbeddingModelInfo> {
        self.default_embedding_model
            .iter()
            .chain(self.embedding_routes.values())
    }

    pub(super) fn validate_embedding_config(&self) -> EngineResult<()> {
        match self.image_indexing {
            ImageIndexing::Enabled if self.embedding_model_for(ContentKind::Image).is_none() => {
                return Err(EngineError::invalid_argument(
                    "image indexing requires an image-capable model",
                ));
            }
            ImageIndexing::Disabled if self.embedding_routes.contains_key(&ContentKind::Image) => {
                return Err(EngineError::invalid_argument(
                    "disabled image indexing cannot have an image model override",
                ));
            }
            _ => {}
        }
        for (kind, embedding) in &self.embedding_routes {
            if *kind == ContentKind::Code {
                return Err(EngineError::invalid_argument(
                    "text and code share the text embedding model",
                ));
            }
            if !embedding.model().supports_content(*kind) {
                return Err(EngineError::invalid_argument(format!(
                    "embedding route for {} refers to model {}, which does not support this content kind",
                    kind.as_str(),
                    embedding.model().reference(),
                )));
            }
            for other in self.configured_models() {
                if embedding.model().reference() == other.model().reference() && embedding != other
                {
                    return Err(EngineError::invalid_argument(format!(
                        "conflicting configurations for embedding model {}",
                        embedding.model().reference(),
                    )));
                }
            }
        }
        for reference in self.embedding_configs.keys() {
            if !self
                .configured_models()
                .any(|model| model.model().reference() == *reference)
            {
                return Err(EngineError::invalid_argument(format!(
                    "inconsistent index metadata: configuration exists for model {reference}, but the model is not referenced by defaultEmbeddingModel or embeddingRoutes"
                )));
            }
        }
        for model in self.configured_models() {
            let reference = model.model().reference();
            if model.model().provider() == "http" {
                let config = self.embedding_config(&reference).ok_or_else(|| {
                    EngineError::invalid_argument(
                        "HTTP model descriptor is missing from index metadata",
                    )
                })?;
                let http = config.http.as_ref().ok_or_else(|| {
                    EngineError::invalid_argument(
                        "HTTP model descriptor is missing from index metadata",
                    )
                })?;
                if http.auth == HttpAuth::None && config.api_key.is_some() {
                    return Err(EngineError::invalid_argument(
                        "HTTP model with auth none cannot store an API key",
                    ));
                }
                let configured = http.model_info(&reference)?;
                configured.ensure_index_compatible(model)?;
                if configured.model().content_kinds() != model.model().content_kinds() {
                    return Err(EngineError::invalid_argument(
                        "HTTP model content kinds differ from the saved descriptor",
                    ));
                }
                let endpoint = config.endpoint.as_deref().ok_or_else(|| {
                    EngineError::invalid_argument(
                        "HTTP model endpoint is missing from index metadata",
                    )
                })?;
                crate::authorization::canonical_remote_endpoint(&reference, endpoint)?;
            } else if self
                .embedding_config(&reference)
                .is_some_and(|config| config.http.is_some())
            {
                return Err(EngineError::invalid_argument(
                    "HTTP descriptor requires an http model reference",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn ensure_embeddings_compatible(&self, requested: &Self) -> EngineResult<()> {
        for kind in ContentKind::ALL {
            let saved = self.embedding_model_for(kind);
            let requested_model = requested.embedding_model_for(kind);
            let kind = kind.as_str();
            match (saved, requested_model) {
                (Some(saved), Some(model)) => {
                    saved.ensure_index_compatible(model).map_err(|error| {
                        EngineError::invalid_argument(format!("for {kind} content, {error}"))
                    })?;
                }
                (None, Some(_)) => {
                    return Err(EngineError::invalid_argument(format!(
                        "the request would add embeddings for {kind} content"
                    )));
                }
                (Some(_), None) => {
                    return Err(EngineError::invalid_argument(format!(
                        "the request would remove embeddings for {kind} content"
                    )));
                }
                (None, None) => {}
            }
        }
        self.ensure_http_models_compatible(requested)
    }

    fn ensure_http_models_compatible(&self, other: &Self) -> EngineResult<()> {
        for model in self
            .embeddings()
            .into_iter()
            .filter(|model| model.model().provider() == "http")
        {
            let reference = model.model().reference();
            let saved = self
                .embedding_config(&reference)
                .expect("validated HTTP configuration");
            let requested = other.embedding_config(&reference).ok_or_else(|| {
                EngineError::invalid_argument(format!(
                    "Requested embedding configuration is missing for {reference}. Rebuild the index"
                ))
            })?;
            let requested_http = requested.http.as_ref().ok_or_else(|| {
                EngineError::invalid_argument(format!(
                    "Requested HTTP embedding definition is missing for {reference}. Rebuild the index"
                ))
            })?;
            saved
                .http
                .as_ref()
                .expect("validated HTTP descriptor")
                .ensure_index_compatible(requested_http, &reference)?;
            let canonical = |config: &ModelConfig<EncryptedApiKey>| {
                crate::authorization::canonical_remote_endpoint(
                    &reference,
                    config.endpoint.as_deref().unwrap_or_default(),
                )
            };
            if canonical(saved)? != canonical(requested)? {
                return Err(EngineError::invalid_argument(format!(
                    "Changing the HTTP embedding endpoint for {reference} requires an index rebuild"
                )));
            }
        }
        Ok(())
    }
}
