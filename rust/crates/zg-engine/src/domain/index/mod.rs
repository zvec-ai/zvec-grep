//! Persisted index state, configuration, and physical layout.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{EngineError, EngineResult};

use super::{
    ContentKind,
    model::{EmbeddingModelInfo, EncryptedApiKey, ModelConfig},
};

mod embedding;
mod fts;
mod layout;

pub use fts::{FtsConfig, FtsConfigUpdate};
pub(crate) use layout::IndexLayout;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "state",
    content = "descriptor",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum IndexState {
    Uninitialized,
    Disabled,
    Enabled(Box<IndexDescriptor>),
}

impl IndexState {
    pub(crate) fn descriptor(&self) -> Option<&IndexDescriptor> {
        match self {
            Self::Enabled(index) => Some(index),
            Self::Uninitialized | Self::Disabled => None,
        }
    }

    pub(crate) fn reset_runtime_settings(&mut self) {
        if let Self::Enabled(index) = self {
            for config in index.embedding_configs.values_mut() {
                config.device = None;
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IndexDescriptor {
    fts: FtsConfig,
    embedding_configs: BTreeMap<String, ModelConfig<EncryptedApiKey>>,
    embedding_routes: BTreeMap<ContentKind, EmbeddingModelInfo>,
    default_embedding_model: EmbeddingModelInfo,
    graph: bool,
    /// Published workspace-level expected Word derivation fingerprint (v2.2 §6.2 / D20).
    /// Read-only status checks compare per-file fingerprints against this published workspace
    /// expectation rather than the local query machine's runtime environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    word_derivation_fingerprint: Option<String>,
}

impl IndexDescriptor {
    pub(crate) fn new(
        fts: FtsConfig,
        embedding_configs: BTreeMap<String, ModelConfig<EncryptedApiKey>>,
        embedding_routes: BTreeMap<ContentKind, EmbeddingModelInfo>,
        default_embedding_model: EmbeddingModelInfo,
        graph: bool,
    ) -> EngineResult<Self> {
        fts.validate()?;
        let descriptor = Self {
            fts,
            embedding_configs,
            embedding_routes,
            default_embedding_model,
            graph,
            word_derivation_fingerprint: None,
        };
        descriptor.validate_embedding_config()?;
        Ok(descriptor)
    }

    pub(crate) fn fts(&self) -> FtsConfig {
        self.fts.clone()
    }

    pub(crate) fn embedding_config(
        &self,
        model_ref: &str,
    ) -> Option<&ModelConfig<EncryptedApiKey>> {
        self.embedding_configs.get(model_ref)
    }

    pub(crate) fn default_embedding_model(&self) -> &EmbeddingModelInfo {
        &self.default_embedding_model
    }

    pub(crate) fn embedding_routes(&self) -> &BTreeMap<ContentKind, EmbeddingModelInfo> {
        &self.embedding_routes
    }

    pub(crate) fn embedding_model_for(&self, kind: ContentKind) -> Option<&EmbeddingModelInfo> {
        if let Some(embedding) = self.embedding_routes.get(&kind) {
            return Some(embedding);
        }
        self.default_embedding_model
            .model()
            .supports_content(kind)
            .then_some(&self.default_embedding_model)
    }

    pub(crate) fn embeddings(&self) -> Vec<&EmbeddingModelInfo> {
        let mut models = BTreeMap::new();
        for embedding in self.configured_models() {
            models
                .entry(embedding.model().reference())
                .or_insert(embedding);
        }
        models.into_values().collect()
    }

    pub(crate) fn graph(&self) -> bool {
        self.graph
    }

    pub(crate) fn word_derivation_fingerprint(&self) -> Option<&str> {
        self.word_derivation_fingerprint.as_deref()
    }

    pub(crate) fn with_word_derivation_fingerprint(mut self, fingerprint: Option<String>) -> Self {
        self.word_derivation_fingerprint = fingerprint;
        self
    }

    #[cfg(test)]
    pub(crate) fn set_graph(&mut self, enabled: bool) {
        self.graph = enabled;
    }

    pub(crate) fn ensure_index_compatible(&self, requested: &Self) -> EngineResult<()> {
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
            word_derivation_fingerprint: Option<String>,
        }

        let fields = Fields::deserialize(deserializer)?;
        Self::new(
            fields.fts,
            fields.embedding_configs,
            fields.embedding_routes,
            fields.default_embedding_model,
            fields.graph,
        )
        .map(|desc| desc.with_word_derivation_fingerprint(fields.word_derivation_fingerprint))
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
        )
        .expect("descriptor")
    }

    #[test]
    fn resolves_each_kind_through_its_route_or_default() {
        let code = embedding("code", [Code]);
        let index = descriptor([(Code, code.clone())]);
        assert_eq!(index.embedding_model_for(Code), Some(&code));
        assert_eq!(
            index.embedding_model_for(Text),
            Some(index.default_embedding_model())
        );
        assert_eq!(index.embedding_model_for(Image), None);
    }

    #[test]
    fn routing_to_the_default_reuses_the_model_and_index() {
        let saved = descriptor([]);
        let default = saved.default_embedding_model();
        let routed = descriptor([(Text, default.clone())]);
        assert_eq!(routed.embeddings(), [default]);
        saved
            .ensure_index_compatible(&routed)
            .expect("same effective model");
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
        let requested = descriptor([(Text, embedding("other", [Text]))]);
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
            r#"{{"fts":{fts},"embeddingConfigs":{{}},"embeddingRoutes":{{}},"defaultEmbeddingModel":{model},"graph":false}}"#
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
