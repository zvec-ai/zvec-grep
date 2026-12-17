//! Backend contract shared by the model runtime and embedding implementations.

use std::{borrow::Cow, collections::HashSet, fmt, sync::Arc};

use crate::domain::Content;
use crate::domain::model::{EmbeddingModelInfo, EmbeddingPurpose, EmbeddingResult, ModelProgress};
use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::ModelError;

pub(crate) fn input_text(input: &[Content]) -> Result<Cow<'_, str>, ModelError> {
    match input {
        [] => Err(ModelError::invalid_argument(
            "Embedding input requires at least one content item",
        )),
        [Content::Text(text) | Content::Code(text)] => Ok(Cow::Borrowed(text)),
        contents => {
            let mut combined = String::new();
            for (index, content) in contents.iter().enumerate() {
                let (Content::Text(text) | Content::Code(text)) = content else {
                    return Err(ModelError::unsupported(
                        "Text embedding requires text content",
                    ));
                };
                if index > 0 {
                    combined.push('\n');
                }
                combined.push_str(text);
            }
            Ok(Cow::Owned(combined))
        }
    }
}

/// Observes model preparation together with the operation's effective concurrency.
#[derive(Clone)]
pub(crate) struct ModelProgressReporter(Arc<dyn Fn(ModelProgress, usize) + Send + Sync + 'static>);

impl ModelProgressReporter {
    pub(crate) fn new(reporter: impl Fn(ModelProgress, usize) + Send + Sync + 'static) -> Self {
        Self(Arc::new(reporter))
    }

    pub(in crate::models) fn report(&self, progress: ModelProgress, concurrency: usize) {
        (self.0)(progress, concurrency);
    }
}

#[derive(Clone, Default)]
pub struct EmbeddingOptions {
    pub purpose: EmbeddingPurpose,
    pub signal: Option<CancellationToken>,
    pub on_progress: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
    /// Runtime-owned execution budget. Backends use this to size their
    /// per-request local inference resources within their configured pools.
    pub(crate) execution_concurrency: usize,
    /// Identifies one runtime operation so shared pools limit its native work
    /// independently of other clients. Cloned batch options retain this scope.
    pub(crate) execution_scope: Option<Arc<()>>,
    /// Keeps runtime admission and native resources alive until queued/native
    /// work has settled, even if the caller drops its future.
    pub(crate) execution_lease: Option<Arc<dyn Send + Sync>>,
    /// Standard W3C trace headers propagated by remote embedding backends.
    pub(crate) trace_headers: Option<EmbeddingTraceHeaders>,
}

#[derive(Clone, Default)]
pub(crate) struct EmbeddingPrepareOptions {
    pub(crate) signal: Option<CancellationToken>,
    pub(crate) on_progress: Option<Arc<dyn Fn(ModelProgress) + Send + Sync>>,
    pub(crate) execution_lease: Option<Arc<dyn Send + Sync>>,
}

pub(crate) fn same_execution_scope(first: Option<&Arc<()>>, second: Option<&Arc<()>>) -> bool {
    match (first, second) {
        (Some(first), Some(second)) => Arc::ptr_eq(first, second),
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct EmbeddingTraceHeaders {
    pub(crate) traceparent: String,
    pub(crate) tracestate: Option<String>,
    pub(crate) baggage: Option<String>,
}

impl fmt::Debug for EmbeddingOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EmbeddingOptions")
            .field("purpose", &self.purpose)
            .field("has_signal", &self.signal.is_some())
            .field("has_progress_callback", &self.on_progress.is_some())
            .field("execution_concurrency", &self.execution_concurrency)
            .field("has_execution_scope", &self.execution_scope.is_some())
            .field("has_execution_lease", &self.execution_lease.is_some())
            .field("has_trace_headers", &self.trace_headers.is_some())
            .finish()
    }
}

/// Backend defaults used by runtime admission and the indexing scheduler.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EmbeddingConcurrencyDefaults {
    pub initial: usize,
    pub maximum: usize,
}

impl Default for EmbeddingConcurrencyDefaults {
    fn default() -> Self {
        Self {
            initial: 1,
            maximum: 1,
        }
    }
}

/// A cumulative, backend-neutral snapshot of one cached model runtime.
///
/// Durations are summed observations, not a disjoint wall-time breakdown.
/// Counters include warmup; benchmark consumers subtract snapshots.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct ModelExecutionStats {
    pub(crate) actual_provider: &'static str,
    pub(crate) session_count: usize,
    /// Process-global ORT intra-op configuration, shared by all model pools.
    /// This is not multiplied by `session_count` or a process-wide thread count.
    pub(crate) global_intra_threads: usize,
    pub(crate) session_initializations: u64,
    pub(crate) prepared_batches: u64,
    pub(crate) pool_fallbacks: u64,
    pub(crate) native_runs: u64,
    pub(crate) native_rows: u64,
    pub(crate) padded_tokens: u64,
    pub(crate) max_native_batch_rows: usize,
    pub(crate) max_padded_tokens: usize,
    pub(crate) preparation_ns: u64,
    pub(crate) inference_ns: u64,
    pub(crate) postprocessing_ns: u64,
    /// Per request: backend submission through native start, including CPU
    /// preparation, compute scheduling and native-slot waiting.
    /// Excludes runtime/backend admission and overlaps `preparation_ns`.
    pub(crate) backend_to_native_ns: u64,
    pub(crate) native_inflight_peak: usize,
}

/// Optional, tokenizer-aware limits for document indexing. Query and direct
/// embedding calls retain the model's advertised context window.
pub(crate) trait IndexChunker: Send + Sync {
    /// Maximum rows times longest row, including metadata and special tokens.
    fn max_padded_tokens(&self) -> usize;

    /// Returns overlapping ranges into the original UTF-8 text and the token
    /// count of each complete model input. Requires a prepared model.
    fn split(
        &self,
        prefix: &str,
        text: &str,
        signal: Option<&CancellationToken>,
    ) -> Result<Vec<(std::ops::Range<usize>, usize)>, ModelError>;
}

#[async_trait]
pub trait EmbeddingModel: Send + Sync {
    fn info(&self) -> &EmbeddingModelInfo;

    fn index_chunker(&self) -> Option<&dyn IndexChunker> {
        None
    }

    fn concurrency_defaults(&self) -> EmbeddingConcurrencyDefaults {
        EmbeddingConcurrencyDefaults::default()
    }

    fn execution_concurrency(&self, requested: usize) -> usize {
        requested.max(1)
    }

    /// Requests admitted for execution and bounded preparation/prefetch. This
    /// need not equal the backend's native execution budget.
    fn admission_concurrency(&self, execution: usize) -> usize {
        execution.max(1)
    }

    fn execution_stats(&self) -> Option<ModelExecutionStats> {
        None
    }

    /// Loads shared local resources before an operation dispatches embedding work.
    /// Remote and already-ready models may keep the default no-op implementation.
    async fn prepare(&self, _options: EmbeddingPrepareOptions) -> Result<(), ModelError> {
        Ok(())
    }

    /// Embeds a batch of inputs, producing one vector per inner content list.
    /// Content items within an input are ordered and jointly represented by that vector.
    /// Every item must have a declared content kind and satisfy the backend's input limits.
    async fn embed(
        &self,
        inputs: &[Vec<Content>],
        options: EmbeddingOptions,
    ) -> Result<EmbeddingResult, ModelError>;
}

pub(crate) fn validate_inputs(
    info: &EmbeddingModelInfo,
    inputs: &[Vec<Content>],
) -> Result<(), ModelError> {
    if inputs.is_empty() {
        return Err(ModelError::new(
            crate::EngineError::INVALID_ARGUMENT,
            "Embedding requires at least one input",
            None,
        ));
    }
    if inputs.len() > info.model().max_batch_size() {
        return Err(ModelError::new(
            crate::EngineError::INVALID_ARGUMENT,
            "Embedding batch size exceeds model limit",
            Some(format!(
                "model={} batchSize={} maxBatchSize={}",
                info.model().reference(),
                inputs.len(),
                info.model().max_batch_size()
            )),
        ));
    }

    for (index, input) in inputs.iter().enumerate() {
        validate_input(info, index, input)?;
    }
    Ok(())
}

fn validate_input(
    info: &EmbeddingModelInfo,
    index: usize,
    input: &[Content],
) -> Result<(), ModelError> {
    if input.is_empty() {
        return Err(ModelError::new(
            crate::EngineError::INVALID_ARGUMENT,
            "Embedding input requires at least one content item",
            Some(format!(
                "model={} inputIndex={index}",
                info.model().reference()
            )),
        ));
    }
    for (part_index, content) in input.iter().enumerate() {
        if !info.model().supports_content(content.kind()) {
            return Err(ModelError::new(
                crate::EngineError::UNSUPPORTED,
                "Embedding model does not support content",
                Some(format!(
                    "model={} inputIndex={index} partIndex={part_index} contentKind={:?}",
                    info.model().reference(),
                    content.kind()
                )),
            ));
        }

        match content {
            Content::Text(text) | Content::Code(text) if text.trim().is_empty() => {
                return Err(ModelError::new(
                    crate::EngineError::INVALID_ARGUMENT,
                    "Embedding text content must not be empty",
                    Some(format!(
                        "model={} inputIndex={index} partIndex={part_index}",
                        info.model().reference()
                    )),
                ));
            }
            Content::Image(image)
                if info
                    .max_image_bytes()
                    .is_some_and(|maximum| image.data().len() > maximum) =>
            {
                let maximum = info.max_image_bytes().unwrap_or_default();
                return Err(ModelError::new(
                    crate::EngineError::INVALID_ARGUMENT,
                    "Embedding image content exceeds model limit",
                    Some(format!(
                        "model={} inputIndex={index} partIndex={part_index} imageBytes={} maxImageBytes={maximum}",
                        info.model().reference(),
                        image.data().len()
                    )),
                ));
            }
            Content::Text(_) | Content::Code(_) | Content::Image(_) => {}
        }
    }
    Ok(())
}

pub(crate) fn validate_result(
    info: &EmbeddingModelInfo,
    input_count: usize,
    result: &EmbeddingResult,
) -> Result<(), ModelError> {
    if result.vectors.len() != input_count {
        return Err(ModelError::new(
            crate::EngineError::INTERNAL,
            "Embedding model returned the wrong number of vectors",
            Some(format!(
                "model={} inputCount={input_count} vectorCount={}",
                info.model().reference(),
                result.vectors.len()
            )),
        ));
    }
    for (vector_index, vector) in result.vectors.iter().enumerate() {
        if vector.len() != info.dimension() {
            return Err(ModelError::new(
                crate::EngineError::INTERNAL,
                "Embedding model returned a vector with the wrong dimension",
                Some(format!(
                    "model={} vectorIndex={vector_index} expectedDimension={} actualDimension={}",
                    info.model().reference(),
                    info.dimension(),
                    vector.len()
                )),
            )
            .shared());
        }
        if let Some(value_index) = vector.iter().position(|value| !value.is_finite()) {
            return Err(ModelError::new(
                crate::EngineError::INTERNAL,
                "Embedding model returned a non-finite vector value",
                Some(format!(
                    "model={} vectorIndex={vector_index} valueIndex={value_index}",
                    info.model().reference()
                )),
            ));
        }
    }

    let mut seen = HashSet::new();
    for &index in &result.truncated {
        if index >= input_count || !seen.insert(index) {
            return Err(ModelError::new(
                crate::EngineError::INTERNAL,
                "Embedding model returned an invalid truncated input index",
                Some(format!(
                    "model={} index={index} inputCount={input_count}",
                    info.model().reference()
                )),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::domain::{
        Content, ContentKind, FileFormat, ImageContent,
        model::{EmbeddingMetric, ModelInfo},
    };

    use super::*;

    #[test]
    fn validates_all_representable_input_failures_from_the_typescript_base_class() {
        let info = fixture_info();

        assert_error_code(
            validate_inputs(&info, &[]),
            crate::EngineError::INVALID_ARGUMENT,
        );
        assert_error_code(
            validate_inputs(
                &info,
                &[
                    vec![Content::Text("one".to_owned())],
                    vec![Content::Text("two".to_owned())],
                    vec![Content::Text("three".to_owned())],
                ],
            ),
            crate::EngineError::INVALID_ARGUMENT,
        );
        assert_error_code(
            validate_inputs(&info, &[vec![Content::Text("  ".to_owned())]]),
            crate::EngineError::INVALID_ARGUMENT,
        );
        assert_error_code(
            validate_inputs(&info, &[vec![Content::Code("  ".to_owned())]]),
            crate::EngineError::INVALID_ARGUMENT,
        );
        assert_error_code(
            validate_inputs(&info, &[Vec::new()]),
            crate::EngineError::INVALID_ARGUMENT,
        );
        assert_eq!(
            ImageContent::new(Vec::new(), FileFormat::Png)
                .expect_err("empty image must be rejected before embedding")
                .code(),
            crate::EngineError::INVALID_ARGUMENT,
        );
        assert_error_code(
            validate_inputs(
                &info,
                &[vec![Content::Image(
                    ImageContent::new(vec![1, 2, 3, 4], FileFormat::Png).expect("image"),
                )]],
            ),
            crate::EngineError::INVALID_ARGUMENT,
        );

        let text_only = EmbeddingModelInfo::new(
            ModelInfo::new("test", "text", [ContentKind::Text], 2).expect("text model"),
            info.dimension(),
            info.metric(),
            info.max_input_tokens(),
            info.max_image_bytes(),
        )
        .expect("text embedding model");
        assert_error_code(
            validate_inputs(
                &text_only,
                &[vec![Content::Image(
                    ImageContent::new(vec![1], FileFormat::Png).expect("image"),
                )]],
            ),
            crate::EngineError::UNSUPPORTED,
        );
    }

    #[test]
    fn preserves_input_boundaries_when_combining_text_parts() {
        let info = fixture_info();
        let info = EmbeddingModelInfo::new(
            ModelInfo::new(
                info.model().provider(),
                info.model().name(),
                info.model().content_kinds().iter().copied(),
                1,
            )
            .expect("single-input model"),
            info.dimension(),
            info.metric(),
            info.max_input_tokens(),
            info.max_image_bytes(),
        )
        .expect("embedding model");
        let input = vec![
            Content::Text("first".to_owned()),
            Content::Text("second".to_owned()),
            Content::Text("third".to_owned()),
        ];
        validate_inputs(&info, std::slice::from_ref(&input)).expect("one input");
        assert_eq!(input_text(&input).expect("text"), "first\nsecond\nthird");
        assert!(matches!(
            input_text(&[Content::Text("one".into())]).expect("text"),
            Cow::Borrowed("one")
        ));
        let image = ImageContent::new(vec![1], FileFormat::Png).expect("image");
        let mixed = vec![Content::Text("first".to_owned()), Content::Image(image)];
        assert_eq!(
            input_text(&mixed).expect_err("non-text part").code(),
            crate::EngineError::UNSUPPORTED,
        );
    }

    #[test]
    fn code_uses_text_input_without_losing_part_boundaries() {
        let input = [Content::Code("fn example() {}".into())];
        validate_inputs(&fixture_info(), &[input.to_vec()]).expect("code input");
        assert!(matches!(
            input_text(&input).expect("code text"),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            input_text(&[Content::Text("description".into()), input[0].clone()])
                .expect("mixed text and code"),
            "description\nfn example() {}",
        );
        let info = fixture_info();
        let text_only = EmbeddingModelInfo::new(
            ModelInfo::new("test", "text", [ContentKind::Text], 2).expect("text model"),
            info.dimension(),
            info.metric(),
            info.max_input_tokens(),
            info.max_image_bytes(),
        )
        .expect("text embedding model");
        assert_error_code(
            validate_inputs(&text_only, &[input.to_vec()]),
            crate::EngineError::UNSUPPORTED,
        );
    }

    #[test]
    fn combined_inputs_validate_each_content_kind_and_keep_batch_boundaries() {
        let info = fixture_info();
        let info = EmbeddingModelInfo::new(
            ModelInfo::new("test", "vision", [ContentKind::Text, ContentKind::Image], 2)
                .expect("vision model"),
            info.dimension(),
            info.metric(),
            info.max_input_tokens(),
            info.max_image_bytes(),
        )
        .expect("vision embedding model");
        let text = Content::Text("description".into());
        let image = Content::Image(ImageContent::new(vec![1], FileFormat::Png).expect("image"));
        validate_inputs(&info, &[vec![text.clone()], vec![image.clone()]])
            .expect("two independent inputs");
        let info = EmbeddingModelInfo::new(
            ModelInfo::new(
                info.model().provider(),
                info.model().name(),
                info.model().content_kinds().iter().copied(),
                1,
            )
            .expect("single-input model"),
            info.dimension(),
            info.metric(),
            info.max_input_tokens(),
            info.max_image_bytes(),
        )
        .expect("vision embedding model");
        validate_inputs(&info, &[vec![text.clone(), image.clone(), text.clone()]])
            .expect("one input with three parts");
        assert_error_code(
            validate_inputs(&info, &[vec![text.clone()], vec![image]]),
            crate::EngineError::INVALID_ARGUMENT,
        );
        let error = validate_inputs(
            &info,
            &[vec![text, Content::Code("fn example() {}".into())]],
        )
        .expect_err("every part must have a supported kind");
        assert_eq!(error.code(), crate::EngineError::UNSUPPORTED);
        assert!(
            error
                .context()
                .is_some_and(|context| context.contains("partIndex=1"))
        );
    }

    #[test]
    fn validates_all_representable_provider_output_failures() {
        let info = fixture_info();

        assert_error_code(
            validate_result(
                &info,
                1,
                &EmbeddingResult {
                    vectors: Vec::new(),
                    truncated: Vec::new(),
                },
            ),
            crate::EngineError::INTERNAL,
        );
        assert_error_code(
            validate_result(
                &info,
                1,
                &EmbeddingResult {
                    vectors: vec![vec![1.0]],
                    truncated: Vec::new(),
                },
            ),
            crate::EngineError::INTERNAL,
        );
        assert_error_code(
            validate_result(
                &info,
                1,
                &EmbeddingResult {
                    vectors: vec![vec![1.0, f32::NAN]],
                    truncated: Vec::new(),
                },
            ),
            crate::EngineError::INTERNAL,
        );
        for truncated in [vec![1], vec![0, 0]] {
            assert_error_code(
                validate_result(
                    &info,
                    1,
                    &EmbeddingResult {
                        vectors: vec![vec![1.0, 0.0]],
                        truncated,
                    },
                ),
                crate::EngineError::INTERNAL,
            );
        }
    }

    fn fixture_info() -> EmbeddingModelInfo {
        EmbeddingModelInfo::new(
            ModelInfo::new(
                "test",
                "stub",
                [ContentKind::Text, ContentKind::Code, ContentKind::Image],
                2,
            )
            .expect("fixture model identity"),
            2,
            EmbeddingMetric::Cosine,
            None,
            Some(3),
        )
        .expect("fixture embedding model")
    }

    fn assert_error_code(result: Result<(), ModelError>, expected: &'static str) {
        assert_eq!(
            result
                .expect_err("validation should reject the fixture")
                .code(),
            expected
        );
    }
}
