use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{EngineError, EngineResult};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FtsConfig {
    pub tokenizer: String,
    pub filters: Vec<String>,
    #[serde(default)]
    pub extra_params: Map<String, Value>,
}

impl Default for FtsConfig {
    fn default() -> Self {
        Self {
            tokenizer: "standard".into(),
            filters: vec!["lowercase".into()],
            extra_params: Map::new(),
        }
    }
}

impl FtsConfig {
    #[must_use]
    pub fn has_code_filter(&self) -> bool {
        self.filters.iter().any(|filter| filter == "code")
    }

    /// Split identifiers before lowercase or stemming can erase case boundaries.
    pub fn prepend_code_filter(&mut self) {
        self.filters.insert(0, "code".into());
    }

    #[must_use]
    pub fn jieba_lowercase() -> Self {
        Self {
            tokenizer: "jieba".into(),
            filters: vec!["lowercase".into()],
            extra_params: Map::new(),
        }
    }

    /// Checks the tokenizer and filter names.
    ///
    /// # Errors
    /// Returns an error if a name is blank or contains a null byte.
    pub fn validate(&self) -> EngineResult<()> {
        Self::validate_names(std::iter::once(&self.tokenizer).chain(&self.filters))
    }

    fn validate_names<'a>(names: impl Iterator<Item = &'a String>) -> EngineResult<()> {
        for name in names {
            if name.trim().is_empty() || name.contains('\0') {
                return Err(EngineError::invalid_argument(
                    "FTS tokenizer and filter names must be nonempty strings without null bytes",
                ));
            }
        }
        Ok(())
    }

    /// # Errors
    pub fn from_defaults_json(bytes: &[u8]) -> serde_json::Result<Self> {
        let fields: FtsConfigFields = serde_json::from_slice(bytes)?;
        fields
            .apply(&Self::default())
            .map_err(serde::de::Error::custom)
    }

    /// # Errors
    pub fn ensure_index_compatible(&self, requested: &Self) -> EngineResult<()> {
        let message = if self.tokenizer != requested.tokenizer {
            format!(
                "FTS tokenizer would change from {:?} to {:?}",
                self.tokenizer, requested.tokenizer
            )
        } else if self.filters != requested.filters {
            format!(
                "FTS filters would change from {:?} to {:?}",
                self.filters, requested.filters
            )
        } else if self.extra_params != requested.extra_params {
            "FTS extraParams would change".to_owned()
        } else {
            return Ok(());
        };
        Err(EngineError::invalid_argument(message))
    }
}

/// At least one field is supplied. Omitted fields retain their base value.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "FtsConfigFields")]
pub struct FtsConfigUpdate(FtsConfigFields);

impl FtsConfigUpdate {
    /// # Errors
    /// Returns an error if no field is supplied or an analyzer name is malformed.
    pub fn new(
        tokenizer: Option<String>,
        filters: Option<Vec<String>>,
        extra_params: Option<Map<String, Value>>,
    ) -> EngineResult<Self> {
        if tokenizer.is_none() && filters.is_none() && extra_params.is_none() {
            return Err(EngineError::invalid_argument(
                "at least one FTS option is required",
            ));
        }
        FtsConfig::validate_names(tokenizer.iter().chain(filters.iter().flatten()))?;
        Ok(Self(FtsConfigFields {
            tokenizer,
            filters,
            extra_params,
        }))
    }

    #[must_use]
    pub fn specifies_filters(&self) -> bool {
        self.0.filters.is_some()
    }

    /// Applies explicit overrides without merging filter lists or parameter objects.
    /// # Errors
    /// Returns an error if an inherited tokenizer or filter name is malformed.
    pub fn apply(&self, base: &FtsConfig) -> EngineResult<FtsConfig> {
        self.0.apply(base)
    }
}

impl TryFrom<FtsConfigFields> for FtsConfigUpdate {
    type Error = EngineError;

    fn try_from(fields: FtsConfigFields) -> EngineResult<Self> {
        Self::new(fields.tokenizer, fields.filters, fields.extra_params)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FtsConfigFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tokenizer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    filters: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    extra_params: Option<Map<String, Value>>,
}

impl FtsConfigFields {
    fn apply(&self, base: &FtsConfig) -> EngineResult<FtsConfig> {
        let config = FtsConfig {
            tokenizer: self
                .tokenizer
                .clone()
                .unwrap_or_else(|| base.tokenizer.clone()),
            filters: self.filters.clone().unwrap_or_else(|| base.filters.clone()),
            extra_params: self
                .extra_params
                .clone()
                .unwrap_or_else(|| base.extra_params.clone()),
        };
        config.validate()?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compatibility_error_names_the_changed_fts_field() {
        let saved = FtsConfig::default();
        for (field, value, expected) in [
            (
                "tokenizer",
                json!("jieba"),
                r#"FTS tokenizer would change from "standard" to "jieba""#,
            ),
            (
                "filters",
                json!([]),
                r#"FTS filters would change from ["lowercase"] to []"#,
            ),
            (
                "extraParams",
                json!({"max_token_length": 100}),
                "FTS extraParams would change",
            ),
        ] {
            let mut requested = serde_json::to_value(&saved).expect("FTS config");
            requested[field] = value;
            let requested = serde_json::from_value(requested).expect("changed FTS config");
            let error = saved.ensure_index_compatible(&requested).expect_err(field);
            assert_eq!(error.message(), expected);
        }
    }

    #[test]
    fn fts_updates_replace_lists_and_objects_and_preserve_omitted_fields() {
        let base: FtsConfig = serde_json::from_value(json!({
            "tokenizer": "standard", "filters": ["lowercase", "stemmer"],
            "extraParams": {"stemmer_lang": "russian", "max_token_length": 100}
        }))
        .expect("base config");
        let patch: FtsConfigUpdate = serde_json::from_value(json!({
            "filters": [], "extraParams": {}
        }))
        .expect("explicit empty values");
        let config = patch.apply(&base).expect("clear filters and parameters");
        assert_eq!(config.tokenizer, "standard");
        assert!(config.filters.is_empty());
        assert!(config.extra_params.is_empty());
        let patch: FtsConfigUpdate = serde_json::from_value(json!({
            "extraParams": {"stemmer_lang": "english"}
        }))
        .expect("replace object");
        assert_eq!(patch.apply(&base).expect("replace").extra_params.len(), 1);
    }

    #[test]
    fn checked_update_rejects_missing_fields_and_invalid_names() {
        assert!(FtsConfigUpdate::new(None, None, None).is_err());
        assert!(FtsConfigUpdate::new(Some(" ".into()), None, None).is_err());
        assert!(
            serde_json::from_value::<FtsConfigUpdate>(json!({"filters": ["bad\u{0}name"]}))
                .is_err()
        );
    }

    #[test]
    fn fts_configuration_preserves_native_names_and_parameters() {
        let value = json!({
            "tokenizer": "another-tokenizer", "filters": ["another-filter"],
            "extraParams": {"another-option": {"values": [1, 2]}}
        });
        let update: FtsConfigUpdate = serde_json::from_value(value.clone()).expect("update");
        let config = update.apply(&FtsConfig::default()).expect("pass through");
        assert_eq!(serde_json::to_value(config).expect("encode"), value);
    }
}
