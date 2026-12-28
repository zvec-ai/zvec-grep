//! Persisted index state and the descriptor used to build an enabled index.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    EngineError, EngineResult,
    domain::{
        CollectionKind, ContentIndex, ContentKind, FtsConfig, ImageIndexing,
        model::{EmbeddingModelInfo, EncryptedApiKey, ModelConfig},
    },
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "state",
    content = "descriptor",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum IndexState {
    Uninitialized,
    Disabled,
    Enabled(Box<IndexDescriptor>),
}

impl IndexState {
    #[must_use]
    pub fn descriptor(&self) -> Option<&IndexDescriptor> {
        match self {
            Self::Enabled(index) => Some(index),
            Self::Uninitialized | Self::Disabled => None,
        }
    }

    pub fn reset_runtime_settings(&mut self) {
        if let Self::Enabled(index) = self {
            for config in index.embedding_configs.values_mut() {
                config.device = None;
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexDescriptor {
    pub(super) fts: FtsConfig,
    pub(super) embedding_configs: BTreeMap<String, ModelConfig<EncryptedApiKey>>,
    pub(super) embedding_routes: BTreeMap<ContentKind, EmbeddingModelInfo>,
    pub(super) default_embedding_model: EmbeddingModelInfo,
    pub(super) graph: bool,
    pub(super) image_indexing: ImageIndexing,
}

impl IndexDescriptor {
    /// Create an index descriptor, validating the stored settings.
    ///
    /// # Errors
    /// Returns an error when the FTS or embedding settings are invalid.
    pub fn new(
        fts: FtsConfig,
        embedding_configs: BTreeMap<String, ModelConfig<EncryptedApiKey>>,
        embedding_routes: BTreeMap<ContentKind, EmbeddingModelInfo>,
        default_embedding_model: EmbeddingModelInfo,
        graph: bool,
        image_indexing: ImageIndexing,
    ) -> EngineResult<Self> {
        fts.validate()?;
        let descriptor = Self {
            fts,
            embedding_configs,
            embedding_routes,
            default_embedding_model,
            graph,
            image_indexing,
        };
        descriptor.validate_embedding_config()?;
        Ok(descriptor)
    }

    #[must_use]
    pub fn fts(&self) -> FtsConfig {
        self.fts.clone()
    }

    #[must_use]
    pub fn fts_tokenizer(&self) -> &str {
        &self.fts.tokenizer
    }

    #[must_use]
    pub fn embedding_configs(&self) -> &BTreeMap<String, ModelConfig<EncryptedApiKey>> {
        &self.embedding_configs
    }

    #[must_use]
    pub fn embedding_config(&self, model_ref: &str) -> Option<&ModelConfig<EncryptedApiKey>> {
        self.embedding_configs.get(model_ref)
    }

    #[must_use]
    pub fn default_embedding_model(&self) -> &EmbeddingModelInfo {
        &self.default_embedding_model
    }

    #[must_use]
    pub fn embedding_routes(&self) -> &BTreeMap<ContentKind, EmbeddingModelInfo> {
        &self.embedding_routes
    }

    #[must_use]
    pub fn text_embedding_model(&self) -> &EmbeddingModelInfo {
        self.embedding_routes
            .get(&ContentKind::Text)
            .unwrap_or(&self.default_embedding_model)
    }

    #[must_use]
    pub fn image_indexing(&self) -> ImageIndexing {
        self.image_indexing
    }

    #[must_use]
    pub fn embedding_model_for(&self, kind: ContentKind) -> Option<&EmbeddingModelInfo> {
        let model = match kind {
            ContentKind::Text | ContentKind::Code => self.text_embedding_model(),
            ContentKind::Image if self.image_indexing == ImageIndexing::Disabled => return None,
            ContentKind::Image => self
                .embedding_routes
                .get(&kind)
                .unwrap_or(&self.default_embedding_model),
        };
        model.model().supports_content(kind).then_some(model)
    }

    #[must_use]
    pub fn content_indexes(&self) -> Vec<ContentIndex> {
        let mut indexes = vec![ContentIndex::text(self.text_embedding_model().clone())];
        if let Some(embedding) = self.embedding_model_for(ContentKind::Image) {
            indexes.push(ContentIndex {
                kind: CollectionKind::Image,
                embedding: embedding.clone(),
            });
        }
        indexes
    }

    #[must_use]
    pub fn embeddings(&self) -> Vec<&EmbeddingModelInfo> {
        let mut models = BTreeMap::new();
        for embedding in std::iter::once(self.text_embedding_model())
            .chain(self.embedding_model_for(ContentKind::Image))
        {
            models
                .entry(embedding.model().reference())
                .or_insert(embedding);
        }
        models.into_values().collect()
    }

    #[must_use]
    pub fn graph(&self) -> bool {
        self.graph
    }

    pub fn set_graph(&mut self, enabled: bool) {
        self.graph = enabled;
    }

    /// Check that the index built from `requested` settings can be reused.
    ///
    /// # Errors
    /// Returns an error describing the first incompatible setting.
    pub fn ensure_index_compatible(&self, requested: &Self) -> EngineResult<()> {
        self.fts.ensure_index_compatible(&requested.fts)?;
        self.ensure_embeddings_compatible(requested)?;
        if self.graph != requested.graph {
            let state = |enabled| if enabled { "enabled" } else { "disabled" };
            return Err(EngineError::invalid_argument(format!(
                "graph indexing would change from {} to {}",
                state(self.graph),
                state(requested.graph),
            )));
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for IndexDescriptor {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Fields {
            fts: FtsConfig,
            #[serde(default, deserialize_with = "deserialize_embedding_map")]
            embedding_configs: BTreeMap<String, ModelConfig<EncryptedApiKey>>,
            #[serde(default, deserialize_with = "deserialize_embedding_map")]
            embedding_routes: BTreeMap<ContentKind, EmbeddingModelInfo>,
            default_embedding_model: EmbeddingModelInfo,
            graph: bool,
            #[serde(default)]
            image_indexing: ImageIndexing,
        }

        let fields = Fields::deserialize(deserializer)?;
        Self::new(
            fields.fts,
            fields.embedding_configs,
            fields.embedding_routes,
            fields.default_embedding_model,
            fields.graph,
            fields.image_indexing,
        )
        .map_err(serde::de::Error::custom)
    }
}

fn deserialize_embedding_map<'de, D, K, V>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
where
    D: serde::Deserializer<'de>,
    K: Deserialize<'de> + Ord,
    V: Deserialize<'de>,
{
    // Invalid manifest values can include credentials. Keep them out of diagnostics.
    serde_with::rust::maps_duplicate_key_is_error::deserialize(deserializer)
        .map_err(|_| serde::de::Error::custom("invalid or duplicate embedding map entry"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::model::{EmbeddingMetric, ModelInfo};
    use ContentKind::{Code, Image, Text};
    use serde_json::{from_str, from_value, json, to_string, to_value};

    fn embedding(name: &str, kinds: impl IntoIterator<Item = ContentKind>) -> EmbeddingModelInfo {
        let model = ModelInfo::new("local", name, kinds, 8).expect("model");
        EmbeddingModelInfo::new(model, 8, EmbeddingMetric::Cosine, Some(128), None)
            .expect("embedding")
    }

    fn descriptor(
        routes: impl IntoIterator<Item = (ContentKind, EmbeddingModelInfo)>,
    ) -> IndexDescriptor {
        IndexDescriptor::new(
            FtsConfig::default(),
            BTreeMap::new(),
            routes.into_iter().collect(),
            embedding("test", [Text, Code]),
            false,
            crate::domain::ImageIndexing::Auto,
        )
        .expect("descriptor")
    }

    #[test]
    fn collections_inherit_capabilities_and_compare_effective_models() {
        let mut index = descriptor([]);
        index.default_embedding_model = embedding("vision", [Text, Code, Image]);
        assert_eq!(index.content_indexes().len(), 2);
        assert_eq!(index.embeddings().len(), 1);
        let mut pinned = index.clone();
        for kind in [Text, Image] {
            pinned
                .embedding_routes
                .insert(kind, index.default_embedding_model.clone());
        }
        pinned.validate_embedding_config().expect("valid overrides");
        pinned.default_embedding_model = embedding("unused", [Text, Code]);
        index
            .ensure_index_compatible(&pinned)
            .expect("unchanged models");
        assert_eq!(pinned.embeddings().len(), 1);
        assert_eq!(
            pinned.embedding_model_for(Code),
            index.embedding_model_for(Text)
        );

        pinned.embedding_routes.remove(&Image);
        assert_eq!(pinned.content_indexes().len(), 1);
        assert_eq!(
            pinned.embedding_model_for(Code),
            index.embedding_model_for(Text)
        );
        assert!(index.ensure_index_compatible(&pinned).is_err());
        index
            .embedding_routes
            .insert(Code, index.default_embedding_model.clone());
        assert!(index.validate_embedding_config().is_err());
    }

    #[test]
    fn image_indexing_policy_survives_reopen_and_validates_effective_routes() {
        let mut saved = to_value(descriptor([])).expect("descriptor");
        saved["imageIndexing"] = json!("enabled");
        assert!(from_value::<IndexDescriptor>(saved.clone()).is_err());
        saved["defaultEmbeddingModel"] = json!(embedding("vision", [Text, Code, Image]));
        let enabled = from_value::<IndexDescriptor>(saved.clone()).expect("enabled");
        assert_eq!(enabled.image_indexing(), ImageIndexing::Enabled);
        saved["imageIndexing"] = json!("disabled");
        let disabled = from_value::<IndexDescriptor>(saved.clone()).expect("disabled");
        assert_eq!(disabled.image_indexing(), ImageIndexing::Disabled);
        assert_eq!(disabled.content_indexes().len(), 1);
        assert!(enabled.ensure_index_compatible(&disabled).is_err());
        assert_eq!(to_value(&disabled).expect("saved"), saved);
        saved["embeddingRoutes"]["image"] = saved["defaultEmbeddingModel"].clone();
        assert!(from_value::<IndexDescriptor>(saved).is_err());
    }

    #[test]
    fn changed_embedding_coverage_names_the_content_kind() {
        let saved = descriptor([]);
        let with_images = descriptor([(Image, embedding("vision", [Image]))]);
        for (before, after, change) in [
            (&saved, &with_images, "add"),
            (&with_images, &saved, "remove"),
        ] {
            let error = before
                .ensure_index_compatible(after)
                .expect_err("changed kinds");
            assert_eq!(
                error.message(),
                format!("the request would {change} embeddings for image content")
            );
        }
    }

    #[test]
    fn changed_embedding_route_names_the_kind_and_models() {
        let saved = descriptor([]);
        let mut requested = descriptor([]);
        requested.default_embedding_model = embedding("other", [Text, Code]);
        let error = saved
            .ensure_index_compatible(&requested)
            .expect_err("changed route");
        assert_eq!(
            error.message(),
            "for text content, embedding model would change from local/test to local/other"
        );
    }

    #[test]
    fn compatibility_identifies_fts_and_graph_changes() {
        let saved = descriptor([]);
        let mut jieba = saved.clone();
        jieba.fts = FtsConfig::jieba_lowercase();
        let mut graph = saved.clone();
        graph.set_graph(true);

        for (requested, setting) in [(jieba, "FTS tokenizer"), (graph, "graph indexing")] {
            let error = saved
                .ensure_index_compatible(&requested)
                .expect_err(setting);
            assert!(error.message().starts_with(setting), "{error}");
        }
    }

    #[test]
    fn index_state_rejects_missing_or_unexpected_fields() {
        for json in [
            r#"{"state":"enabled"}"#,
            r#"{"state":"disabled","descriptor":{}}"#,
            r#"{"state":"uninitialized","descriptor":{}}"#,
            r#"{"state":"disabled","unexpected":true}"#,
        ] {
            assert!(from_str::<IndexState>(json).is_err(), "{json}");
        }
    }

    #[test]
    fn serialized_descriptor_field_order() {
        let index = descriptor([]);
        let fts = to_string(&index.fts).expect("FTS JSON");
        let model = to_string(index.default_embedding_model()).expect("model JSON");
        let expected = format!(
            r#"{{"fts":{fts},"embeddingConfigs":{{}},"embeddingRoutes":{{}},"defaultEmbeddingModel":{model},"graph":false,"imageIndexing":"auto"}}"#
        );
        assert_eq!(to_string(&index).expect("descriptor JSON"), expected);
    }

    #[test]
    fn minimal_descriptor_uses_empty_embedding_maps() {
        let index = descriptor([]);
        let saved = json!({
            "fts": index.fts(),
            "defaultEmbeddingModel": index.default_embedding_model(),
            "graph": false
        });
        assert_eq!(
            from_value::<IndexDescriptor>(saved).expect("minimal descriptor"),
            index
        );
    }

    #[test]
    fn decoding_rejects_invalid_fts_settings() {
        let mut saved = to_value(descriptor([])).expect("descriptor JSON");
        saved["fts"]["tokenizer"] = json!("");
        let error = from_value::<IndexDescriptor>(saved).expect_err("empty tokenizer");
        assert!(error.to_string().contains("FTS tokenizer"));
    }

    #[test]
    fn duplicate_embedding_map_keys_are_rejected() {
        let index = descriptor([]);
        let json = to_string(&index).expect("descriptor JSON");
        let model = to_string(index.default_embedding_model()).expect("model JSON");
        for invalid in [
            json.replace(
                r#""embeddingRoutes":{}"#,
                &format!(r#""embeddingRoutes":{{"text":{model},"text":{model}}}"#),
            ),
            json.replace(
                r#""embeddingConfigs":{}"#,
                r#""embeddingConfigs":{"local/test":{},"local/test":{}}"#,
            ),
        ] {
            let error = from_str::<IndexDescriptor>(&invalid).expect_err("duplicate key");
            assert!(error.to_string().contains("duplicate embedding map entry"));
        }
    }

    #[test]
    fn malformed_embedding_entries_keep_credentials_out_of_errors() {
        for (field, invalid) in [
            ("embeddingRoutes", json!({"text": "private-token"})),
            (
                "embeddingConfigs",
                json!({"local/test": {"apiKey": "private-token"}}),
            ),
        ] {
            let mut encoded = to_value(descriptor([])).expect("descriptor JSON");
            encoded[field] = invalid;
            let error = from_value::<IndexDescriptor>(encoded).expect_err("invalid entry");
            assert!(!error.to_string().contains("private-token"));
        }
    }
}
