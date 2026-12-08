use crate::domain::Content;
use std::{
    env,
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use model2vec_rs::model::StaticModel;
use model2vec_tokenizers::Tokenizer;

use super::safetensors::dense_embedding_table;
use tokio::{fs, sync::Mutex};
use tokio_util::sync::CancellationToken;

use crate::{
    domain::model::{
        EmbeddingModelInfo, EmbeddingPurpose, EmbeddingResult, ModelConfig, ModelInfo,
        ModelProgress,
    },
    models::{
        artifacts::{
            ArtifactHttpClient, ArtifactSource, LocalModelBackend, ModelDownloadProgressReporter,
            ResolveArtifacts, default_model_cache, resolve_model_artifacts,
        },
        catalog::Model2VecConfig,
        runtime::ModelComputeRuntime,
        spi::{
            EmbeddingConcurrencyDefaults, EmbeddingModel, EmbeddingOptions,
            EmbeddingPrepareOptions, ModelError, input_text, validate_inputs, validate_result,
        },
    },
};

pub(crate) struct Model2VecEmbeddingModel {
    entry: Model2VecConfig,
    info: EmbeddingModelInfo,
    model_cache_dir: PathBuf,
    compute_runtime: ModelComputeRuntime,
    dependencies: Arc<dyn Model2VecDependencies>,
    state: Mutex<ModelState>,
}

#[derive(Default)]
struct ModelState {
    loaded: Option<Arc<StaticModel>>,
}

impl Model2VecEmbeddingModel {
    pub(crate) fn new(
        entry: Model2VecConfig,
        options: ModelConfig,
        compute_runtime: ModelComputeRuntime,
    ) -> Self {
        Self::with_dependencies(
            entry,
            options,
            Arc::new(DefaultModel2VecDependencies::new()),
            compute_runtime,
        )
    }

    fn with_dependencies(
        entry: Model2VecConfig,
        options: ModelConfig,
        dependencies: Arc<dyn Model2VecDependencies>,
        compute_runtime: ModelComputeRuntime,
    ) -> Self {
        let model_cache_dir = options
            .cache_dir
            .or_else(|| env::var_os("ZVEC_GREP_MODEL_CACHE").map(PathBuf::from))
            .unwrap_or_else(|| default_model_cache(LocalModelBackend::Model2Vec));
        Self {
            entry,
            info: EmbeddingModelInfo::new(
                ModelInfo::new(
                    entry.provider.to_owned(),
                    entry.model.to_owned(),
                    [
                        crate::domain::ContentKind::Text,
                        crate::domain::ContentKind::Code,
                    ],
                    entry.max_batch_size,
                )
                .expect("valid model metadata"),
                entry.dimension,
                entry.metric,
                Some(entry.max_input_tokens),
                None,
            )
            .expect("valid embedding metadata"),
            model_cache_dir,
            compute_runtime,
            dependencies,
            state: Mutex::new(ModelState::default()),
        }
    }

    async fn ensure_loaded(
        &self,
        on_progress: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
        signal: Option<&CancellationToken>,
    ) -> Result<Arc<StaticModel>, ModelError> {
        let mut state = self.state.lock().await;
        if let Some(loaded) = &state.loaded {
            return Ok(Arc::clone(loaded));
        }
        let loaded = Arc::new(self.load_model(on_progress, signal).await?);
        state.loaded = Some(Arc::clone(&loaded));
        Ok(loaded)
    }

    async fn load_model(
        &self,
        on_progress: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
        signal: Option<&CancellationToken>,
    ) -> Result<StaticModel, ModelError> {
        let reporter = ModelDownloadProgressReporter::new(
            self.entry.reference,
            on_progress,
            self.entry
                .download
                .artifacts
                .iter()
                .map(|artifact| artifact.path.to_owned()),
        );
        reporter.start();
        let resolved = self
            .dependencies
            .resolve_artifacts(self.entry, &self.model_cache_dir, &reporter, signal)
            .await?;
        let (tokenizer, weights) = tokio::try_join!(
            fs::read(resolved.tokenizer_path),
            fs::read(resolved.model_path)
        )
        .map_err(|error| {
            ModelError::storage_failure("Unable to read Model2Vec artifacts").with_cause(error)
        })?;
        check_cancelled(signal)?;
        let entry = self.entry;
        let model = self
            .compute_runtime
            .run(move || {
                if entry.embedding_tensor != "embeddings" {
                    return Err(ModelError::storage_failure(
                        "Unsupported Model2Vec tensor name",
                    ));
                }
                let model = if let Some(table) =
                    dense_embedding_table(&weights, entry.embedding_tensor, entry.dimension)?
                {
                    // Release the serialized matrix before constructing the tokenizer.
                    drop(weights);
                    let tokenizer = Tokenizer::from_bytes(tokenizer).map_err(|error| {
                        ModelError::storage_failure("Invalid Model2Vec tokenizer").with_cause(error)
                    })?;
                    StaticModel::from_owned(
                        tokenizer,
                        table.values,
                        table.rows,
                        table.dimension,
                        entry.normalize,
                        None,
                        None,
                    )
                } else {
                    StaticModel::from_bytes(tokenizer, weights, b"{}", Some(entry.normalize))
                }
                .map_err(|error| {
                    ModelError::storage_failure("Invalid Model2Vec artifacts").with_cause(error)
                })?;
                if model.dim() != entry.dimension {
                    return Err(ModelError::storage_failure(
                        "Unexpected Model2Vec embedding dimension",
                    ));
                }
                // Indexing uses the catalog budget when forming fragments. Encode the entire fragment.
                Ok(model.with_max_length(None))
            })
            .await??;
        check_cancelled(signal)?;
        reporter.finish();
        Ok(model)
    }
}

#[async_trait]
impl EmbeddingModel for Model2VecEmbeddingModel {
    fn info(&self) -> &EmbeddingModelInfo {
        &self.info
    }

    fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
        EmbeddingConcurrencyDefaults {
            initial: self.entry.default_concurrency.max(1),
            maximum: self.entry.default_concurrency.max(1),
        }
    }

    async fn prepare(&self, options: EmbeddingPrepareOptions) -> Result<(), ModelError> {
        self.ensure_loaded(options.on_progress, options.signal.as_ref())
            .await
            .map(|_| ())
            .map_err(ModelError::shared)
    }

    async fn embed(
        &self,
        inputs: &[Vec<Content>],
        options: EmbeddingOptions,
    ) -> Result<EmbeddingResult, ModelError> {
        validate_inputs(&self.info, inputs)?;
        let loaded = self
            .ensure_loaded(options.on_progress, options.signal.as_ref())
            .await?;
        let purpose = options.purpose;
        let prefix = match purpose {
            EmbeddingPurpose::Document => self.entry.document_prefix,
            EmbeddingPurpose::Query => self.entry.query_prefix,
        };
        let texts = inputs
            .iter()
            .map(|input| {
                let text = input_text(input)?;
                Ok(match prefix {
                    Some(prefix) => format!("{prefix}{text}"),
                    None => text.into_owned(),
                })
            })
            .collect::<Result<Vec<_>, ModelError>>()?;
        let signal = options.signal;
        let computation = self
            .compute_runtime
            .run(move || {
                check_cancelled(signal.as_ref())?;
                // The upstream tokenizer can panic on an invalid runtime encoding.
                let vectors = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    loaded.encode(&texts)
                }))
                .map_err(|_| ModelError::internal("Model2Vec tokenization failed"))?;
                check_cancelled(signal.as_ref())?;
                Ok::<_, ModelError>(EmbeddingResult {
                    vectors,
                    truncated: Vec::new(),
                })
            })
            .await?;
        let result = computation.map_err(|cause| {
            cause.wrap(
                "Model2Vec embedding failed",
                Some(format!(
                    "model={} repo={}",
                    self.entry.reference, self.entry.repo
                )),
            )
        })?;
        validate_result(&self.info, inputs.len(), &result)?;
        Ok(result)
    }
}

#[async_trait]
trait Model2VecDependencies: Send + Sync {
    async fn resolve_artifacts(
        &self,
        entry: Model2VecConfig,
        model_cache_dir: &Path,
        reporter: &ModelDownloadProgressReporter,
        signal: Option<&CancellationToken>,
    ) -> Result<Model2VecResolvedArtifacts, ModelError>;
}

struct Model2VecResolvedArtifacts {
    model_path: PathBuf,
    tokenizer_path: PathBuf,
}

struct DefaultModel2VecDependencies {
    client: ArtifactHttpClient,
}

impl DefaultModel2VecDependencies {
    fn new() -> Self {
        Self {
            client: ArtifactHttpClient::new(),
        }
    }
}

#[async_trait]
impl Model2VecDependencies for DefaultModel2VecDependencies {
    async fn resolve_artifacts(
        &self,
        entry: Model2VecConfig,
        model_cache_dir: &Path,
        reporter: &ModelDownloadProgressReporter,
        signal: Option<&CancellationToken>,
    ) -> Result<Model2VecResolvedArtifacts, ModelError> {
        let local_model = file_name(entry.model_file)?;
        let hugging_face = model_cache_dir
            .join("model2vec")
            .join(entry.download.hugging_face.repo.replace('/', "--"))
            .join(entry.download.hugging_face.revision);
        let sources = std::iter::once(
            ArtifactSource::hugging_face(entry.download.hugging_face, hugging_face)
                .with_local_path(entry.model_file, local_model)
                .with_local_path(entry.tokenizer_file, "tokenizer/tokenizer.json"),
        )
        .chain(
            entry
                .download
                .fallback_source(model_cache_dir, "model2vec")
                .map(|source| {
                    source
                        .with_local_path(entry.model_file, local_model)
                        .with_local_path(entry.tokenizer_file, "tokenizer/tokenizer.json")
                }),
        )
        .collect();
        let resolved = resolve_model_artifacts(
            &self.client,
            ResolveArtifacts {
                model: entry.reference,
                sources,
                artifacts: entry.download.artifacts,
                reporter,
                signal,
            },
        )
        .await?;
        Ok(Model2VecResolvedArtifacts {
            model_path: resolved
                .paths
                .get(entry.model_file)
                .cloned()
                .ok_or_else(|| {
                    ModelError::storage_failure("Resolved Model2Vec model artifact is missing")
                })?,
            tokenizer_path: resolved
                .paths
                .get(entry.tokenizer_file)
                .cloned()
                .ok_or_else(|| {
                    ModelError::storage_failure("Resolved Model2Vec tokenizer artifact is missing")
                })?,
        })
    }
}

fn check_cancelled(signal: Option<&CancellationToken>) -> Result<(), ModelError> {
    if signal.is_some_and(CancellationToken::is_cancelled) {
        return Err(ModelError::cancelled("Model2Vec embedding was cancelled"));
    }
    Ok(())
}

fn file_name(path: &str) -> Result<&str, ModelError> {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            ModelError::storage_failure(format!("Model artifact has no file name: {path}"))
        })
}

#[cfg(test)]
mod tests;
