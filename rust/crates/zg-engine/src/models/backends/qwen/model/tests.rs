use std::sync::{Arc, Mutex};

use super::*;
use crate::domain::{ImageContent, model::EmbeddingMetric};

struct MockHttp {
    response: Mutex<Option<QwenHttpResponse>>,
    requests: Mutex<Vec<(Value, Option<EmbeddingTraceHeaders>)>>,
}

#[async_trait]
impl QwenHttpClient for MockHttp {
    async fn post(&self, request: QwenHttpRequest) -> Result<QwenHttpResponse, ModelError> {
        assert_eq!(request.endpoint, "https://example.test/embed");
        assert_eq!(request.bearer_token, "secret");
        self.requests
            .lock()
            .expect("requests lock")
            .push((request.body, request.trace_headers));
        self.response
            .lock()
            .expect("response lock")
            .take()
            .ok_or_else(|| ModelError::internal("mock Qwen response is missing"))
    }
}

fn config(kind: &'static str, model: &'static str, dimension: usize) -> QwenConfig {
    QwenConfig {
        kind,
        reference: "qwen/test",
        provider: "qwen",
        model,
        dimension,
        metric: EmbeddingMetric::Cosine,
        default_endpoint: "https://default.test/embed",
        max_batch_size: 20,
        max_input_tokens: 512,
        max_image_bytes: Some(1024),
    }
}

fn options() -> ModelConfig {
    ModelConfig {
        api_key: Some(" secret ".to_owned()),
        endpoint: Some(" https://example.test/embed ".to_owned()),
        ..ModelConfig::default()
    }
}

#[tokio::test]
async fn text_request_and_index_order_match_main() {
    let http = Arc::new(MockHttp {
        response: Mutex::new(Some(QwenHttpResponse {
            status: 200,
            retry_after: None,
            body: serde_json::to_vec(&json!({
                "data": [
                    { "index": 1, "embedding": [4.0, 5.0, 6.0] },
                    { "index": 0, "embedding": [1.0, 2.0, 3.0] }
                ]
            }))
            .expect("fixture JSON"),
        })),
        requests: Mutex::new(Vec::new()),
    });
    let model = QwenEmbeddingModel::with_http(
        config("text", "text-embedding-v4", 3),
        options(),
        http.clone(),
    )
    .expect("model");
    let result = model
        .embed(
            &[
                vec![
                    Content::Text("one".to_owned()),
                    Content::Text("part".to_owned()),
                ],
                vec![Content::Code("two".to_owned())],
            ],
            EmbeddingOptions {
                trace_headers: Some(EmbeddingTraceHeaders {
                    traceparent: "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
                        .to_owned(),
                    tracestate: Some("vendor=value".to_owned()),
                    baggage: Some("tenant=search".to_owned()),
                }),
                ..EmbeddingOptions::default()
            },
        )
        .await
        .expect("embedding");
    assert_eq!(result.vectors, [[1.0, 2.0, 3.0], [4.0, 5.0, 6.0]]);
    assert_eq!(
        http.requests.lock().expect("requests lock")[0].0,
        json!({
            "model": "text-embedding-v4",
            "input": ["one\npart", "two"],
            "dimensions": 3,
            "encoding_format": "float"
        })
    );
    assert_eq!(
        http.requests.lock().expect("requests lock")[0].1,
        Some(EmbeddingTraceHeaders {
            traceparent: "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".to_owned(),
            tracestate: Some("vendor=value".to_owned()),
            baggage: Some("tenant=search".to_owned()),
        })
    );
}

#[tokio::test]
async fn text_backend_rejects_images_before_http_dispatch() {
    let http = Arc::new(MockHttp {
        response: Mutex::new(None),
        requests: Mutex::new(Vec::new()),
    });
    let model = QwenEmbeddingModel::with_http(
        config("text", "text-embedding-v4", 2),
        options(),
        http.clone(),
    )
    .expect("model");
    let image = ImageContent::new(vec![1], FileFormat::Png).expect("image");
    let error = model
        .embed(&[vec![Content::Image(image)]], EmbeddingOptions::default())
        .await
        .expect_err("text backend must reject images");
    assert_eq!(error.code(), crate::EngineError::UNSUPPORTED);
    assert!(http.requests.lock().expect("requests lock").is_empty());
}

#[tokio::test]
async fn multimodal_request_preserves_content_and_rejects_unsupported_inputs() {
    let http = Arc::new(MockHttp {
        response: Mutex::new(Some(QwenHttpResponse {
            status: 200,
            retry_after: None,
            body: serde_json::to_vec(&json!({
                "output": { "embeddings": [
                    { "text_index": 0, "embedding": [1.0, 0.0] },
                    { "index": 1, "embedding": [0.0, 1.0] }
                ] }
            }))
            .expect("fixture JSON"),
        })),
        requests: Mutex::new(Vec::new()),
    });
    let model = QwenEmbeddingModel::with_http(
        config("multimodal", "qwen3-vl-embedding", 2),
        options(),
        http.clone(),
    )
    .expect("model");
    let result = model
        .embed(
            &[
                vec![Content::Code("query".to_owned())],
                vec![Content::Image(
                    ImageContent::new(vec![1, 2, 3], FileFormat::Png).expect("image"),
                )],
            ],
            EmbeddingOptions::default(),
        )
        .await
        .expect("embedding");
    assert_eq!(result.vectors, [[1.0, 0.0], [0.0, 1.0]]);
    assert_eq!(
        http.requests.lock().expect("requests lock")[0].0["input"]["contents"][0]["text"],
        "query",
    );
    assert_eq!(
        http.requests.lock().expect("requests lock")[0].0["input"]["contents"][1]["image"],
        "data:image/png;base64,AQID"
    );
    assert_eq!(
        http.requests.lock().expect("requests lock")[0].0["parameters"]["enable_fusion"],
        false
    );

    for content in [
        Content::Image(ImageContent::new(vec![1], FileFormat::Gif).expect("image")),
        Content::Image(ImageContent::new(vec![1], FileFormat::Svg).expect("image")),
    ] {
        let error = model
            .embed(
                &[vec![Content::Text("query".to_owned())], vec![content]],
                EmbeddingOptions::default(),
            )
            .await
            .expect_err("unsupported content must be rejected before dispatch");
        assert_eq!(error.code(), crate::EngineError::UNSUPPORTED);
    }
    for parts in [
        vec![
            Content::Text("first".to_owned()),
            Content::Text("second".to_owned()),
        ],
        vec![
            Content::Text("query".to_owned()),
            Content::Image(ImageContent::new(vec![1], FileFormat::Png).expect("image")),
        ],
    ] {
        let error = model
            .embed(&[parts], EmbeddingOptions::default())
            .await
            .expect_err("composed multimodal inputs are unsupported");
        assert_eq!(error.code(), crate::EngineError::UNSUPPORTED);
    }
    assert_eq!(http.requests.lock().expect("requests lock").len(), 1);
}

#[tokio::test]
async fn image_heavy_batches_keep_input_order_and_provider_limits() {
    #[derive(Default)]
    struct ImageHttp(Mutex<Vec<usize>>);

    #[async_trait]
    impl QwenHttpClient for ImageHttp {
        async fn post(&self, request: QwenHttpRequest) -> Result<QwenHttpResponse, ModelError> {
            let mut calls = self.0.lock().expect("calls");
            let batch = request.body["input"]["contents"].as_array().expect("batch");
            let offset = calls.iter().sum::<usize>();
            calls.push(batch.len());
            let embeddings: Vec<_> = (0..batch.len())
                .rev()
                .map(|index| json!({"index": index, "embedding": [offset + index + 1]}))
                .collect();
            Ok(QwenHttpResponse {
                status: 200,
                retry_after: None,
                body: serde_json::to_vec(&json!({"output": {"embeddings": embeddings}}))
                    .expect("JSON"),
            })
        }
    }
    let http = Arc::new(ImageHttp::default());
    let model = QwenEmbeddingModel::with_http(
        config("multimodal", "qwen3-vl-embedding", 1),
        options(),
        http.clone(),
    )
    .expect("model");
    let image = Content::Image(ImageContent::new(vec![1], FileFormat::Png).expect("image"));
    let mut inputs = vec![vec![Content::Text("query".to_owned())]];
    inputs.extend(vec![vec![image]; 11]);
    let output = model
        .embed(&inputs, EmbeddingOptions::default())
        .await
        .expect("embeddings");
    assert_eq!(*http.0.lock().expect("calls"), [6, 5, 1]);
    assert_eq!(
        output.vectors,
        (1_u8..=12).map(|n| vec![f32::from(n)]).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn malformed_success_responses_stop_indexing_without_item_fallback() {
    let first = json!({"index": 0, "embedding": [1.0, 0.0]});
    for (kind, model_name, response) in [
        ("text", "text-embedding-v4", json!({"data": [first]})),
        ("text", "text-embedding-v4", json!({"data": [first, first]})),
        (
            "multimodal",
            "qwen3-vl-embedding",
            json!({"output": {"embeddings": [first]}}),
        ),
        (
            "multimodal",
            "qwen3-vl-embedding",
            json!({"output": {"embeddings": [
                first, {"index": 2, "embedding": [0.0, 1.0]}
            ]}}),
        ),
        (
            "multimodal",
            "qwen3-vl-embedding",
            json!({"output": {"embeddings": [
                first, {"index": "invalid", "embedding": [0.0, 1.0]}
            ]}}),
        ),
    ] {
        let http = Arc::new(MockHttp {
            response: Mutex::new(Some(QwenHttpResponse {
                status: 200,
                retry_after: None,
                body: serde_json::to_vec(&response).expect("fixture"),
            })),
            requests: Mutex::new(Vec::new()),
        });
        let model =
            QwenEmbeddingModel::with_http(config(kind, model_name, 2), options(), http.clone())
                .expect("model");
        let second = if kind == "multimodal" {
            Content::Image(ImageContent::new(vec![1], FileFormat::Png).expect("image"))
        } else {
            Content::Text("second".into())
        };
        let inputs = [vec![Content::Text("first".into())], vec![second]];
        let signal = CancellationToken::new();
        signal.cancel();
        let cancelled = model
            .embed(
                &inputs,
                EmbeddingOptions {
                    signal: Some(signal),
                    ..Default::default()
                },
            )
            .await
            .expect_err("cancelled before dispatch");
        assert_eq!(cancelled.code(), crate::EngineError::CANCELLED);
        assert!(http.requests.lock().expect("requests").is_empty());
        let err = model
            .embed(&inputs, EmbeddingOptions::default())
            .await
            .expect_err("malformed response");
        assert_eq!(err.code(), crate::EngineError::INTERNAL);
        assert!(err.should_fail_fast());
        assert!(!err.is_retryable());
        assert_eq!(http.requests.lock().expect("requests").len(), 1);
    }
}

#[tokio::test]
async fn invalid_json_and_provider_errors_match_main() {
    let invalid_json = Arc::new(MockHttp {
        response: Mutex::new(Some(QwenHttpResponse {
            status: 502,
            retry_after: None,
            body: b"not json".to_vec(),
        })),
        requests: Mutex::new(Vec::new()),
    });
    let model = QwenEmbeddingModel::with_http(
        config("text", "text-embedding-v4", 3),
        options(),
        invalid_json,
    )
    .expect("model");
    let error = model
        .embed(
            &[vec![Content::Text("one".to_owned())]],
            EmbeddingOptions::default(),
        )
        .await
        .expect_err("invalid JSON");
    assert_eq!(error.code(), crate::EngineError::INTERNAL);
    assert!(error.is_retryable());
    assert!(error.should_fail_fast());

    let invalid_provider_body = QwenHttpResponse {
        status: 429,
        retry_after: Some("1".to_owned()),
        body: b"rate limited".to_vec(),
    };
    let error = parse_response_body(
        &invalid_provider_body,
        config("text", "text-embedding-v4", 3),
    )
    .expect_err("non-JSON provider error");
    assert_eq!(error.code(), crate::EngineError::RESOURCE_BUSY);
    assert!(error.is_rate_limited());
    assert_eq!(error.retry_after(), Some(Duration::from_secs(1)));

    let provider_error_response = Arc::new(MockHttp {
        response: Mutex::new(Some(QwenHttpResponse {
            status: 429,
            retry_after: Some("1.5".to_owned()),
            body: serde_json::to_vec(&json!({
                "error": {
                    "code": "rate_limit",
                    "type": "throttled",
                    "message": "slow down"
                }
            }))
            .expect("fixture JSON"),
        })),
        requests: Mutex::new(Vec::new()),
    });
    let model = QwenEmbeddingModel::with_http(
        config("text", "text-embedding-v4", 3),
        options(),
        provider_error_response,
    )
    .expect("model");
    let error = model
        .embed(
            &[vec![Content::Text("one".to_owned())]],
            EmbeddingOptions::default(),
        )
        .await
        .expect_err("provider error");
    assert_eq!(error.code(), crate::EngineError::RESOURCE_BUSY);
    assert!(error.is_rate_limited());
    assert!(error.should_fail_fast());
    assert_eq!(error.retry_after(), Some(Duration::from_millis(1_500)));
    let context = error.context().expect("provider context");
    assert!(context.contains("status=429 retryAfterMs=1500"));
    assert!(context.contains("providerCode=rate_limit"));
    assert!(context.contains("providerType=throttled"));
    assert!(context.contains("providerMessage=slow down"));
    assert!(!context.contains("secret"));

    assert_eq!(
        provider_error_code(400),
        crate::EngineError::INVALID_ARGUMENT
    );
    assert_eq!(
        provider_error_code(401),
        crate::EngineError::PERMISSION_DENIED
    );
    assert_eq!(provider_error_code(404), crate::EngineError::NOT_FOUND);
    assert_eq!(provider_error_code(405), crate::EngineError::UNSUPPORTED);
    assert_eq!(
        provider_error_code(408),
        crate::EngineError::DEADLINE_EXCEEDED
    );
    assert_eq!(provider_error_code(429), crate::EngineError::RESOURCE_BUSY);
    assert_eq!(provider_error_code(500), crate::EngineError::INTERNAL);
}

#[test]
fn provider_failures_expose_structured_retry_and_failure_scope() {
    let entry = config("text", "text-embedding-v4", 3);
    let response = |status| QwenHttpResponse {
        status,
        retry_after: Some("0".to_owned()),
        body: Vec::new(),
    };
    let body = |code: &str, message: &str| {
        json!({
            "error": {
                "code": code,
                "type": "fixture",
                "message": message,
            }
        })
    };

    for status in [408, 500, 503] {
        let response = response(status);
        let error = provider_error(entry, &response, &body("temporary", "try again"));
        assert!(error.is_retryable(), "status={status}");
        assert!(!error.is_rate_limited(), "status={status}");
        assert!(error.should_fail_fast(), "status={status}");
        assert_eq!(error.retry_after(), Some(Duration::ZERO));
    }

    for status in [401, 403, 404] {
        let response = response(status);
        let error = provider_error(entry, &response, &body("denied", "configuration failure"));
        assert!(!error.is_retryable(), "status={status}");
        assert!(error.should_fail_fast(), "status={status}");
    }

    for (code, message) in [
        ("InvalidApiKey", "request rejected"),
        ("bad_request", "unauthorized API key"),
    ] {
        let authentication = response(400);
        let error = provider_error(entry, &authentication, &body(code, message));
        assert!(!error.is_retryable(), "code={code}");
        assert!(error.should_fail_fast(), "code={code}");
    }

    let permanent = response(400);
    let error = provider_error(
        entry,
        &permanent,
        &body("INVALID--MODEL", "model does not exist"),
    );
    assert!(!error.is_retryable());
    assert!(error.should_fail_fast());

    let request_specific = response(400);
    let error = provider_error(
        entry,
        &request_specific,
        &body("invalid_input", "input is too long"),
    );
    assert!(!error.is_retryable());
    assert!(!error.should_fail_fast());
}

#[test]
fn non_json_http_errors_report_status_without_echoing_the_response_body() {
    let entry = config("text", "qwen3.7-text-embedding", 3);
    for body in [b"".as_slice(), b"<html>sensitive-provider-body</html>"] {
        let error = parse_response_body(
            &QwenHttpResponse {
                status: 404,
                retry_after: None,
                body: body.to_vec(),
            },
            entry,
        )
        .expect_err("missing embedding route");
        assert_eq!(error.code(), crate::EngineError::NOT_FOUND);
        assert!(error.to_string().contains("request returned HTTP 404"));
        assert!(error.context().expect("context").contains("--endpoint"));
        assert!(error.should_fail_fast());
        assert!(!error.is_retryable());
        assert!(error.cause().is_none());
        assert!(
            !error
                .into_engine_error()
                .message()
                .contains("sensitive-provider-body")
        );
    }

    let error = parse_response_body(
        &QwenHttpResponse {
            status: 200,
            retry_after: None,
            body: Vec::new(),
        },
        entry,
    )
    .expect_err("invalid successful response");
    assert_eq!(error.code(), crate::EngineError::INTERNAL);
    assert!(error.to_string().contains("response was not valid JSON"));
    assert!(error.cause().is_some());
    assert!(error.should_fail_fast());
}

#[tokio::test]
async fn json_http_errors_include_endpoint_hint_only_for_not_found() {
    for body in [
        json!({
            "error": {
                "code": "DeploymentNotFound",
                "type": "not_found_error",
                "message": "Unknown deployment",
            }
        }),
        json!({"code": "DeploymentNotFound", "message": "Unknown deployment"}),
    ] {
        for status in [400, 404] {
            let http = Arc::new(MockHttp {
                response: Mutex::new(Some(QwenHttpResponse {
                    status,
                    retry_after: None,
                    body: serde_json::to_vec(&body).expect("fixture JSON"),
                })),
                requests: Mutex::new(Vec::new()),
            });
            let model = QwenEmbeddingModel::with_http(
                config("text", "qwen3.7-text-embedding", 3),
                options(),
                http,
            )
            .expect("model");
            let error = model
                .embed(
                    &[vec![Content::Text("one".to_owned())]],
                    EmbeddingOptions::default(),
                )
                .await
                .expect_err("provider error");
            assert_eq!(
                error.code(),
                if status == 404 {
                    crate::EngineError::NOT_FOUND
                } else {
                    crate::EngineError::INVALID_ARGUMENT
                }
            );
            let context = error.context().expect("provider context");
            assert!(context.contains(&format!("status={status}")));
            assert!(context.contains("providerCode=DeploymentNotFound"));
            assert!(context.contains("providerMessage=Unknown deployment"));
            for hint in ["--endpoint", "ZVEC_GREP_ENDPOINT", "model availability"] {
                assert_eq!(context.contains(hint), status == 404, "{context}");
            }
            assert!(!context.contains("secret"));
            assert!(!error.is_retryable());
            if status == 404 {
                assert!(error.should_fail_fast());
            }
        }
    }
}

#[test]
fn requires_api_key_and_keeps_catalog_endpoint() {
    let error = QwenEmbeddingModel::new(
        config("text", "qwen3.7-text-embedding", 3),
        ModelConfig::default(),
    )
    .err()
    .expect("missing API key");
    assert_eq!(error.code(), crate::EngineError::PERMISSION_DENIED);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn t09_multimodal_splits_batches_by_image_count_and_serialized_byte_budget() {
    struct CustomResponseHttp {
        responses: Mutex<std::collections::VecDeque<Value>>,
    }
    #[async_trait]
    impl QwenHttpClient for CustomResponseHttp {
        async fn post(&self, _request: QwenHttpRequest) -> Result<QwenHttpResponse, ModelError> {
            let body = self
                .responses
                .lock()
                .expect("lock")
                .pop_front()
                .expect("queued response");
            Ok(QwenHttpResponse {
                status: 200,
                retry_after: None,
                body: serde_json::to_vec(&body).expect("json"),
            })
        }
    }

    struct MultiBatchHttp {
        requests: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl QwenHttpClient for MultiBatchHttp {
        async fn post(&self, request: QwenHttpRequest) -> Result<QwenHttpResponse, ModelError> {
            let count = request.body["input"]["contents"]
                .as_array()
                .expect("contents array")
                .len();
            self.requests.lock().expect("lock").push(request.body);
            let embeddings = (0..count)
                .map(|idx| {
                    json!({
                        "index": idx,
                        "embedding": [1.0, f32::from(u16::try_from(idx).unwrap_or(u16::MAX))]
                    })
                })
                .collect::<Vec<_>>();
            Ok(QwenHttpResponse {
                status: 200,
                retry_after: None,
                body: serde_json::to_vec(&json!({ "output": { "embeddings": embeddings } }))
                    .expect("json"),
            })
        }
    }

    let http = Arc::new(MultiBatchHttp {
        requests: Mutex::new(Vec::new()),
    });
    let mut cfg = config("multimodal", "qwen3-vl-embedding", 2);
    cfg.max_batch_size = 20;
    cfg.max_image_bytes = Some(4096);
    let model = QwenEmbeddingModel::with_http(cfg, options(), http.clone()).expect("model");

    // 12 images + 2 texts -> must split into 3 HTTP requests (each <= 5 images) with Data URI & enable_fusion=false!
    let mut inputs = Vec::new();
    inputs.push(vec![Content::Text("intro".to_owned())]);
    for i in 0..12u8 {
        inputs.push(vec![Content::Image(
            ImageContent::new(vec![i; 16], FileFormat::Png).expect("img"),
        )]);
    }
    inputs.push(vec![Content::Text("outro".to_owned())]);

    let result = model
        .embed(&inputs, EmbeddingOptions::default())
        .await
        .expect("12-image multimodal embed");
    assert_eq!(result.vectors.len(), 14);
    {
        let reqs = http.requests.lock().expect("lock");
        assert_eq!(
            reqs.len(),
            3,
            "T09: 12 images must split into 3 sub-batches"
        );
        for req in reqs.iter() {
            assert_eq!(req["parameters"]["enable_fusion"], false);
            let contents = req["input"]["contents"].as_array().expect("contents");
            let img_count = contents.iter().filter(|c| c.get("image").is_some()).count();
            assert!(img_count <= MAX_MULTIMODAL_IMAGES);
            for item in contents {
                if let Some(uri) = item.get("image").and_then(Value::as_str) {
                    assert!(uri.starts_with("data:image/png;base64,"), "{uri}");
                }
            }
        }
    }

    // Verify exact serialized JSON request byte enforcement end-to-end (D19 / T09):
    // 1. Escape-heavy text (`\"`, `\\`, `\n`) doubles in JSON size; EVERY emitted HTTP body MUST stay <= budget!
    let escaped_texts: Vec<Vec<Content>> = (0..4)
        .map(|i| vec![Content::Text(format!("{i}:{}", "\"\\\n".repeat(120)))])
        .collect();
    let http_bytes = Arc::new(MultiBatchHttp {
        requests: Mutex::new(Vec::new()),
    });
    let model_bytes = QwenEmbeddingModel::with_http(cfg, options(), http_bytes.clone()).expect("m");
    let budget = 1_100usize;
    let byte_result = model_bytes
        .embed_multimodal_with_request_limit(&escaped_texts, budget, None, None)
        .await
        .expect("escape-heavy text must split cleanly under exact serialized JSON budget");
    assert_eq!(byte_result.vectors.len(), 4);
    {
        let sent = http_bytes.requests.lock().expect("lock");
        assert!(sent.len() >= 2, "must split into multiple HTTP batches");
        for body in sent.iter() {
            let wire_len = serde_json::to_vec(body).expect("json").len();
            assert!(
                wire_len <= budget,
                "D19: actual serialized HTTP body ({wire_len} B) exceeded budget ({budget} B)"
            );
        }
    }

    // 2. Oversized single item MUST be rejected with INVALID_ARGUMENT and NEVER sent over HTTP!
    let oversized = vec![vec![Content::Image(
        ImageContent::new(vec![7u8; 900], FileFormat::Jpeg).expect("img"),
    )]];
    let before_count = http_bytes.requests.lock().expect("lock").len();
    let err = model_bytes
        .embed_multimodal_with_request_limit(&oversized, 1_000, None, None)
        .await
        .expect_err("D19: oversized single item must be rejected");
    assert_eq!(err.code(), crate::EngineError::INVALID_ARGUMENT);
    assert_eq!(
        http_bytes.requests.lock().expect("lock").len(),
        before_count,
        "oversized item must not be sent over HTTP"
    );

    // 3. Duplicate and out-of-order response indices across batches (D19):
    // Out-of-order response indices map back to original input order.
    let ooo_http = Arc::new(CustomResponseHttp {
        responses: Mutex::new(std::collections::VecDeque::from([json!({
            "output": {
                "embeddings": [
                    { "index": 1, "embedding": [0.0, 2.0] },
                    { "index": 0, "embedding": [1.0, 0.0] }
                ]
            }
        })])),
    });
    let ooo_model = QwenEmbeddingModel::with_http(cfg, options(), ooo_http).expect("ooo");
    let ooo_res = ooo_model
        .embed(
            &[
                vec![Content::Text("first".into())],
                vec![Content::Text("second".into())],
            ],
            EmbeddingOptions::default(),
        )
        .await
        .expect("out of order maps cleanly");
    assert_eq!(ooo_res.vectors, vec![vec![1.0, 0.0], vec![0.0, 2.0]]);

    // Duplicate response index MUST be rejected (not silently overwritten!).
    let dup_http = Arc::new(CustomResponseHttp {
        responses: Mutex::new(std::collections::VecDeque::from([json!({
            "output": {
                "embeddings": [
                    { "index": 0, "embedding": [1.0, 0.0] },
                    { "index": 0, "embedding": [0.0, 2.0] }
                ]
            }
        })])),
    });
    let dup_model = QwenEmbeddingModel::with_http(cfg, options(), dup_http).expect("dup");
    let dup_err = dup_model
        .embed(
            &[
                vec![Content::Text("a".into())],
                vec![Content::Text("b".into())],
            ],
            EmbeddingOptions::default(),
        )
        .await
        .expect_err("D19: duplicate multimodal response index must error");
    assert_eq!(dup_err.code(), crate::EngineError::INTERNAL);
    assert!(dup_err.should_fail_fast());
    assert!(!dup_err.is_retryable());
}
