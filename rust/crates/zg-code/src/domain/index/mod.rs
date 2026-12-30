//! Published index kinds, content index descriptors, and the persisted index
//! lifecycle state shared by the engine and zg-lite.

mod embedding;
mod state;

pub use state::{IndexDescriptor, IndexState};

use crate::domain::ContentKind;
use crate::domain::model::EmbeddingModelInfo;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionKind {
    Text,
    Image,
}

/// Controls whether workspace image files are indexed. Query images are independent.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageIndexing {
    /// Create an image collection when the default or an explicit image model supports it.
    #[default]
    Auto,
    /// Require a suitable model without choosing a second model implicitly.
    Enabled,
    /// Skip image files even when the default model accepts them.
    Disabled,
}

impl CollectionKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
        }
    }
}

impl From<ContentKind> for CollectionKind {
    fn from(kind: ContentKind) -> Self {
        match kind {
            ContentKind::Text | ContentKind::Code => Self::Text,
            ContentKind::Image => Self::Image,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContentIndex {
    pub kind: CollectionKind,
    pub embedding: EmbeddingModelInfo,
}

impl ContentIndex {
    #[must_use]
    pub fn text(embedding: EmbeddingModelInfo) -> Self {
        Self {
            kind: CollectionKind::Text,
            embedding,
        }
    }
}
