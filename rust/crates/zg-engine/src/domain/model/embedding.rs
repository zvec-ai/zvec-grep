use super::ModelInfo;
use crate::{EngineError, EngineResult};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EmbeddingModelInfo {
    model: ModelInfo,
    dimension: usize,
    metric: EmbeddingMetric,
    max_input_tokens: Option<usize>,
    /// Explicit indexing target for models whose encoder has no fixed input limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    chunk_target_tokens: Option<usize>,
    max_image_bytes: Option<usize>,
}

impl EmbeddingModelInfo {
    pub(crate) fn new(
        model: ModelInfo,
        dimension: usize,
        metric: EmbeddingMetric,
        max_input_tokens: Option<usize>,
        max_image_bytes: Option<usize>,
    ) -> EngineResult<Self> {
        for (field, value) in [
            ("dimension", Some(dimension)),
            ("max_input_tokens", max_input_tokens),
            ("max_image_bytes", max_image_bytes),
        ] {
            if value == Some(0) {
                return Err(EngineError::invalid_argument(format!(
                    "embedding model {} {field} must be greater than zero",
                    model.reference(),
                )));
            }
        }
        Ok(Self {
            model,
            dimension,
            metric,
            max_input_tokens,
            chunk_target_tokens: None,
            max_image_bytes,
        })
    }

    pub(crate) fn model(&self) -> &ModelInfo {
        &self.model
    }

    pub(crate) fn dimension(&self) -> usize {
        self.dimension
    }

    pub(crate) fn metric(&self) -> EmbeddingMetric {
        self.metric
    }

    pub(crate) fn max_input_tokens(&self) -> Option<usize> {
        self.max_input_tokens
    }

    pub(crate) fn with_chunk_target_tokens(mut self, target: usize) -> EngineResult<Self> {
        if target == 0 {
            return Err(EngineError::invalid_argument(format!(
                "embedding model {} chunk_target_tokens must be greater than zero",
                self.model.reference()
            )));
        }
        self.chunk_target_tokens = Some(target);
        Ok(self)
    }

    /// Existing descriptors and bounded encoders use their input limit for chunking.
    pub(crate) fn chunk_target_tokens(&self) -> Option<usize> {
        self.chunk_target_tokens.or(self.max_input_tokens)
    }

    pub(crate) fn max_image_bytes(&self) -> Option<usize> {
        self.max_image_bytes
    }

    /// Check whether two embedding models use compatible embedding spaces.
    pub(crate) fn ensure_index_compatible(&self, other: &Self) -> EngineResult<()> {
        let reason = if self.model.provider() != other.model.provider()
            || self.model.name() != other.model.name()
        {
            "model references differ".to_owned()
        } else if self.dimension != other.dimension {
            format!(
                "dimensions differ ({} vs {})",
                self.dimension, other.dimension
            )
        } else if self.metric != other.metric {
            format!("metrics differ ({:?} vs {:?})", self.metric, other.metric)
        } else {
            return Ok(());
        };
        Err(EngineError::invalid_argument(format!(
            "embedding models {} and {} are incompatible: {reason}",
            self.model.reference(),
            other.model.reference(),
        )))
    }
}

impl<'de> Deserialize<'de> for EmbeddingModelInfo {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Fields {
            model: ModelInfo,
            dimension: usize,
            metric: EmbeddingMetric,
            max_input_tokens: Option<usize>,
            chunk_target_tokens: Option<usize>,
            max_image_bytes: Option<usize>,
        }

        let fields = Fields::deserialize(deserializer)?;
        let info = Self::new(
            fields.model,
            fields.dimension,
            fields.metric,
            fields.max_input_tokens,
            fields.max_image_bytes,
        )
        .map_err(serde::de::Error::custom)?;
        match fields.chunk_target_tokens {
            Some(target) => info
                .with_chunk_target_tokens(target)
                .map_err(serde::de::Error::custom),
            None => Ok(info),
        }
    }
}

/// Distance or similarity measure for embedding vectors.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EmbeddingMetric {
    Cosine,
    DotProduct,
    Euclidean,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EmbeddingPurpose {
    #[default]
    Document,
    Query,
}

/// Result of a batch embedding request.
#[derive(Clone, Debug, PartialEq)]
pub struct EmbeddingResult {
    /// One vector per input, in input order, each with the model's declared dimension.
    pub vectors: Vec<Vec<f32>>,
    /// Zero-based indices of inputs that were truncated before producing their vectors.
    pub truncated: Vec<usize>,
}
