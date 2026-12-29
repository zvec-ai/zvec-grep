use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;
use zg_engine::{
    EngineError, ZvecGrep,
    api::{
        context::{
            ContextOptions, ContextResult,
            options::{ContextRoute, ContextRouteMode, RefreshPolicy},
        },
        index::{
            IndexOptions,
            options::EmbeddingModelSpec,
            progress::{IndexProgressPhase, IndexProgressReporter},
        },
    },
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Gate {
    entered: Semaphore,
    release: Semaphore,
}
impl Gate {
    fn new() -> Self {
        Self {
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        }
    }
    async fn block(&self) {
        self.entered.add_permits(1);
        self.release.acquire().await.expect("release gate").forget();
    }
    async fn wait(&self) {
        // Parallel fixtures contend during native initialization; this is not a latency assertion.
        tokio::time::timeout(Duration::from_secs(30), self.entered.acquire())
            .await
            .expect("operation reaches embedding gate")
            .expect("gate")
            .forget();
    }
}

struct Fixture {
    root: TempDir,
    engine: Arc<ZvecGrep>,
    endpoint: String,
    index_gate: Arc<Gate>,
    query_gate: Arc<Gate>,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().expect("workspace");
        std::fs::write(
            root.path().join("anchor.txt"),
            "orchard anchor documentation",
        )
        .expect("anchor");
        std::fs::write(root.path().join("changing.txt"), "original documentation").expect("source");
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("embedding server");
        let endpoint = format!(
            "http://{}/embeddings",
            listener.local_addr().expect("address")
        );
        let index_gate = Arc::new(Gate::new());
        let query_gate = Arc::new(Gate::new());
        let server = tokio::spawn({
            let index_gate = index_gate.clone();
            let query_gate = query_gate.clone();
            async move {
                let mut handlers = JoinSet::new();
                loop {
                    tokio::select! {
                        connection = listener.accept() => {
                            let (stream, _) = connection.expect("connection");
                            let index_gate = index_gate.clone();
                            let query_gate = query_gate.clone();
                            handlers.spawn(async move { respond(stream, &index_gate, &query_gate).await });
                        }
                        _ = handlers.join_next(), if !handlers.is_empty() => {}
                    }
                }
            }
        });
        let engine = Arc::new(ZvecGrep::new());
        engine.enable_read_session_cache().expect("read cache");
        engine
            .index(IndexOptions {
                root: Some(root.path().to_path_buf()),
                embedding: Some(EmbeddingModelSpec {
                    reference: "qwen/text-embedding-v4".into(),
                    revision: None,
                    cache_dir: None,
                    endpoint: None,
                    device: zg_engine::api::index::options::Device::Cpu,
                }),
                endpoint: Some(endpoint.clone()),
                api_key: Some("local-test-key".into()),
                allow_remote: true,
                ..IndexOptions::default()
            })
            .await
            .expect("initial index");
        Self {
            root,
            engine,
            endpoint,
            index_gate,
            query_gate,
            server,
        }
    }

    fn query(&self, policy: RefreshPolicy) -> ContextOptions {
        let mut opts = ContextOptions {
            root: Some(self.root.path().to_path_buf()),
            auto_update: false,
            refresh: Some(policy),
            allow_remote: true,
            api_key: Some("local-test-key".into()),
            ..ContextOptions::default()
        };
        if policy == RefreshPolicy::Off {
            opts.routes = vec![ContextRoute {
                mode: ContextRouteMode::Fts,
                query: "orchard".into(),
            }];
        } else {
            // Pure FTS runs strictly offline (v2.2 §7.3 / S01 / T25); refresh Wait/Background
            // concurrency paths are exercised with a hybrid query that includes a vector route.
            opts.query = Some("orchard".into());
        }
        opts
    }

    fn vector_query(&self, policy: RefreshPolicy) -> ContextOptions {
        ContextOptions {
            query: None,
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Vector,
                query: "orchard".into(),
            }],
            ..self.query(policy)
        }
    }

    async fn wait_for_query(&self, reading: &mut JoinHandle<Result<ContextResult, EngineError>>) {
        tokio::select! {
            () = self.query_gate.wait() => {},
            result = reading => panic!("query completed before embedding gate: {result:?}"),
        }
    }

    async fn start_update(
        &self,
        rebuild: bool,
    ) -> JoinHandle<Result<zg_engine::api::index::IndexResult, EngineError>> {
        std::fs::write(
            self.root.path().join("changing.txt"),
            "hold-index vineyard documentation",
        )
        .expect("changed source");
        let options = IndexOptions {
            root: Some(self.root.path().to_path_buf()),
            rebuild,
            api_key: Some("local-test-key".into()),
            allow_remote: true,
            ..IndexOptions::default()
        };
        let engine = self.engine.clone();
        let mut update = tokio::spawn(async move { engine.index(options).await });
        tokio::select! {
            () = self.index_gate.wait() => {},
            result = &mut update => panic!("index completed before gate: {result:?}"),
        }
        update
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        self.engine.close();
    }
}

async fn respond(
    mut stream: TcpStream,
    index_gate: &Gate,
    query_gate: &Gate,
) -> std::io::Result<()> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    let (body_start, body_length) = loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(end) = bytes.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .expect("content length")
                .trim()
                .parse::<usize>()
                .expect("length");
            break (end + 4, length);
        }
    };
    while bytes.len() < body_start + body_length {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    let request: Value = serde_json::from_slice(&bytes[body_start..body_start + body_length])?;
    let inputs = request["input"].as_array().expect("text inputs");
    for (text, gate) in [("hold-index", index_gate), ("hold-query", query_gate)] {
        if inputs
            .iter()
            .any(|input| input.as_str().expect("text").contains(text))
        {
            gate.block().await;
        }
    }
    let dimension =
        usize::try_from(request["dimensions"].as_u64().expect("dimensions")).expect("dimension");
    let mut vector = vec![0.0_f32; dimension];
    vector[0] = 1.0;
    let body = serde_json::to_vec(
        &json!({"data": inputs.iter().enumerate().map(|(index, _)| json!({"index": index, "embedding": vector})).collect::<Vec<_>>() }),
    )?;
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&body).await
}

#[tokio::test]
async fn fts_queries_borrow_writer_without_credentials_but_wait_does_not() -> TestResult {
    let fixture = Fixture::new().await;
    let update = fixture.start_update(false).await;
    std::fs::remove_file(fixture.root.path().join(".zvec-grep/credentials.key"))?;
    // Pure FTS with RefreshPolicy::Off borrows an active writer without credentials.
    let mut fts_off = fixture.query(RefreshPolicy::Off);
    fts_off.inspect_index_status = true;
    fts_off.api_key = None;
    fts_off.allow_remote = false;
    fts_off.lock_timeout_ms = Some(100);
    let result =
        tokio::time::timeout(Duration::from_secs(2), fixture.engine.context(fts_off)).await??;
    assert_eq!(result.items[0].relative_path, PathBuf::from("anchor.txt"));
    assert_eq!(
        result.indexing.as_ref().map(|status| (
            status.state.as_str(),
            status.completed,
            status.total,
        )),
        Some(("running", Some(1), Some(2)))
    );
    assert!(!update.is_finished());

    // Pure FTS with explicit Background/Wait is rejected offline with INVALID_ARGUMENT (S01 / T25).
    for conflict in [RefreshPolicy::Background, RefreshPolicy::Wait] {
        let mut fts_conflict = fixture.query(RefreshPolicy::Off);
        fts_conflict.refresh = Some(conflict);
        let err = fixture
            .engine
            .context(fts_conflict)
            .await
            .expect_err("pure FTS must reject explicit refresh");
        assert_eq!(err.code(), EngineError::INVALID_ARGUMENT);
    }

    // Hybrid query with RefreshPolicy::Background borrows the active writer.
    let mut bg = fixture.query(RefreshPolicy::Background);
    bg.lock_timeout_ms = Some(100);
    let result = tokio::time::timeout(Duration::from_secs(2), fixture.engine.context(bg)).await??;
    assert_eq!(result.items[0].relative_path, PathBuf::from("anchor.txt"));
    assert_eq!(result.indexing, None);
    assert!(!update.is_finished());

    let mut query = fixture.query(RefreshPolicy::Wait);
    query.lock_timeout_ms = Some(20);
    let error = fixture
        .engine
        .context(query)
        .await
        .expect_err("wait cannot borrow a partial writer");
    assert_eq!(error.code(), EngineError::RESOURCE_BUSY);
    assert!(error.to_string().contains("timed out"));
    fixture.index_gate.release.add_permits(1);
    update.await??;
    let mut query = fixture.query(RefreshPolicy::Wait);
    query.query = Some("vineyard".into());
    let result = fixture.engine.context(query).await?;
    assert_eq!(result.items[0].relative_path, PathBuf::from("changing.txt"));
    Ok(())
}

#[tokio::test]
async fn mismatched_models_and_rebuilds_wait_instead_of_borrowing() -> TestResult {
    let fixture = Fixture::new().await;
    let update = fixture.start_update(false).await;
    for (api_key, endpoint) in [
        (Some("different-key".into()), None),
        (None, Some("http://127.0.0.1:9/embeddings".into())),
    ] {
        let mut query = fixture.vector_query(RefreshPolicy::Off);
        if api_key.is_some() {
            query.api_key = api_key;
        }
        query.endpoint = endpoint;
        query.lock_timeout_ms = Some(20);
        let error = fixture
            .engine
            .context(query)
            .await
            .expect_err("model configuration must match");
        assert_eq!(error.code(), EngineError::RESOURCE_BUSY);
        assert!(error.to_string().contains("timed out"));
    }
    // Changing a local artifact directory does not change a remote client.
    let mut query = fixture.vector_query(RefreshPolicy::Off);
    query.model_cache = Some(fixture.root.path().join("different-cache"));
    query.lock_timeout_ms = Some(100);
    assert!(!fixture.engine.context(query).await?.items.is_empty());
    assert!(!update.is_finished());
    fixture.index_gate.release.add_permits(1);
    update.await??;
    let update = fixture.start_update(true).await;
    let mut query = fixture.query(RefreshPolicy::Background);
    query.lock_timeout_ms = Some(20);
    assert_eq!(
        fixture
            .engine
            .context(query)
            .await
            .expect_err("unpublished generation is private")
            .code(),
        EngineError::RESOURCE_BUSY
    );
    fixture.index_gate.release.add_permits(1);
    update.await??;
    Ok(())
}

#[tokio::test]
async fn waiting_image_search_checks_the_published_index_after_writer_admission() -> TestResult {
    use zg_engine::{api::context::options::CollectionKind, authorization::preflight_query};

    let fixture = Fixture::new().await;
    let update = fixture.start_update(true).await;
    let mut query = fixture.vector_query(RefreshPolicy::Wait);
    query.target_kinds = vec![CollectionKind::Image];
    query.allow_remote = false;
    query.lock_timeout_ms = Some(0);
    assert_eq!(
        preflight_query(query.clone())
            .await
            .expect_err("consent waits for rebuild")
            .code(),
        EngineError::RESOURCE_BUSY
    );
    assert_eq!(
        fixture
            .engine
            .context(query.clone())
            .await
            .expect_err("search waits for rebuild")
            .code(),
        EngineError::RESOURCE_BUSY
    );
    fixture.index_gate.release.add_permits(1);
    update.await??;
    // This rebuild kept the text-only model. Do not upload pending changes
    // on behalf of an unsupported search.
    std::fs::write(fixture.root.path().join("new.txt"), "fresh text")?;
    query.lock_timeout_ms = None;
    assert_eq!(
        preflight_query(query.clone())
            .await
            .expect_err("no image target")
            .code(),
        EngineError::UNSUPPORTED
    );
    assert_eq!(
        fixture
            .engine
            .context(query)
            .await
            .expect_err("invalid before refresh")
            .code(),
        EngineError::UNSUPPORTED
    );
    Ok(())
}

#[tokio::test]
async fn queries_wait_while_rebuild_repairs_invalid_metadata() -> TestResult {
    let fixture = Fixture::new().await;
    let manifest_path = fixture.root.path().join(".zvec-grep/manifest.json");
    let mut previous: Value = serde_json::from_slice(&std::fs::read(&manifest_path)?)?;
    previous["indexVersion"] = json!(1);
    for invalid in [serde_json::to_vec(&previous)?, b"{".to_vec()] {
        std::fs::write(&manifest_path, invalid)?;
        std::fs::write(
            fixture.root.path().join("changing.txt"),
            "hold-index vineyard documentation",
        )?;
        let options = IndexOptions {
            root: Some(fixture.root.path().to_path_buf()),
            rebuild: true,
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: zg_engine::api::index::options::Device::Cpu,
            }),
            endpoint: Some(fixture.endpoint.clone()),
            api_key: Some("local-test-key".into()),
            allow_remote: true,
            ..IndexOptions::default()
        };
        let mut update = tokio::spawn({
            let engine = fixture.engine.clone();
            async move { engine.index(options).await }
        });
        tokio::select! {
            () = fixture.index_gate.wait() => {},
            result = &mut update => panic!("rebuild completed before gate: {result:?}"),
        }
        for policy in [RefreshPolicy::Off, RefreshPolicy::Background] {
            let mut query = fixture.query(policy);
            query.lock_timeout_ms = Some(20);
            let error = fixture
                .engine
                .context(query)
                .await
                .expect_err("wait for rebuild");
            assert_eq!(error.code(), EngineError::RESOURCE_BUSY);
            assert!(error.message().contains("timed out"));
        }
        fixture.index_gate.release.add_permits(1);
        update.await??;
        assert!(
            !fixture
                .engine
                .context(fixture.query(RefreshPolicy::Off))
                .await?
                .items
                .is_empty()
        );
    }
    Ok(())
}

#[tokio::test]
async fn query_admission_gets_a_fresh_timeout_after_refresh() -> TestResult {
    let fixture = Fixture::new().await;
    std::fs::write(
        fixture.root.path().join("changing.txt"),
        "hold-index vineyard documentation",
    )?;
    let completed = Arc::new(Semaphore::new(0));
    let mut query = fixture.query(RefreshPolicy::Wait);
    query.lock_timeout_ms = Some(500);
    query.on_progress = Some(IndexProgressReporter::new({
        let completed = completed.clone();
        move |progress| {
            if progress.phase == IndexProgressPhase::Done {
                completed.add_permits(1);
            }
        }
    }));
    let mut reading = tokio::spawn({
        let engine = fixture.engine.clone();
        async move { engine.context(query).await }
    });
    tokio::select! {
        () = fixture.index_gate.wait() => {},
        result = &mut reading => panic!("refresh completed before gate: {result:?}"),
    }
    let intent = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.root.path().join(".zvec-grep/locks/write-intent"))?;
    intent.try_lock_shared()?;
    tokio::time::sleep(Duration::from_millis(600)).await;
    fixture.index_gate.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(30), completed.acquire())
        .await??
        .forget();
    assert!(
        !reading.is_finished(),
        "query waits instead of reusing the expired refresh budget"
    );
    drop(intent);
    let result = tokio::time::timeout(Duration::from_secs(5), reading).await???;
    assert!(!result.items.is_empty());
    Ok(())
}

#[tokio::test]
async fn cancelling_a_waiting_query_releases_its_admission() -> TestResult {
    let fixture = Fixture::new().await;
    let update = fixture.start_update(false).await;
    let signal = CancellationToken::new();
    let mut query = fixture.query(RefreshPolicy::Wait);
    query.signal = Some(signal.clone());
    let waiting = tokio::spawn({
        let engine = fixture.engine.clone();
        async move { engine.context(query).await }
    });
    tokio::task::yield_now().await;
    signal.cancel();
    assert_eq!(
        waiting.await?.expect_err("cancel query").code(),
        EngineError::CANCELLED
    );
    fixture.index_gate.release.add_permits(1);
    update.await??;
    fixture
        .engine
        .context(fixture.query(RefreshPolicy::Off))
        .await?;
    Ok(())
}

#[tokio::test]
async fn writer_finishing_or_aborting_keeps_borrowed_queries_alive() -> TestResult {
    for abort_writer in [false, true] {
        let fixture = Fixture::new().await;
        let update = fixture.start_update(false).await;
        let mut query = fixture.query(RefreshPolicy::Off);
        query.routes = vec![ContextRoute {
            mode: ContextRouteMode::Vector,
            query: "hold-query".into(),
        }];
        let mut reading = tokio::spawn({
            let engine = fixture.engine.clone();
            async move { engine.context(query).await }
        });
        fixture.wait_for_query(&mut reading).await;
        if abort_writer {
            update.abort();
        } else {
            fixture.index_gate.release.add_permits(1);
        }
        // A mismatched query cannot bypass the home lock held by the borrowed reader.
        let mut exclusive = fixture.query(RefreshPolicy::Wait);
        exclusive.lock_timeout_ms = Some(30);
        assert_eq!(
            fixture
                .engine
                .context(exclusive)
                .await
                .expect_err("borrower retains the home lock")
                .code(),
            EngineError::RESOURCE_BUSY
        );
        if !abort_writer {
            assert!(
                !update.is_finished(),
                "writer waits for borrowed queries before closing storage"
            );
        }
        fixture.query_gate.release.add_permits(1);
        assert!(!reading.await??.items.is_empty());
        if abort_writer {
            assert!(update.await.expect_err("writer aborted").is_cancelled());
        } else {
            update.await??;
        }
    }
    Ok(())
}

#[tokio::test]
async fn cancelling_a_borrower_unblocks_writer_retirement() -> TestResult {
    let fixture = Fixture::new().await;
    let update = fixture.start_update(false).await;
    let signal = CancellationToken::new();
    let mut query = fixture.query(RefreshPolicy::Off);
    query.signal = Some(signal.clone());
    query.routes = vec![ContextRoute {
        mode: ContextRouteMode::Vector,
        query: "hold-query".into(),
    }];
    let mut reading = tokio::spawn({
        let engine = fixture.engine.clone();
        async move { engine.context(query).await }
    });
    fixture.wait_for_query(&mut reading).await;
    fixture.index_gate.release.add_permits(1);
    signal.cancel();
    assert_eq!(
        reading.await?.expect_err("borrowed query cancelled").code(),
        EngineError::CANCELLED
    );
    tokio::time::timeout(Duration::from_secs(5), update).await???;
    fixture
        .engine
        .context(fixture.query(RefreshPolicy::Off))
        .await?;
    Ok(())
}

#[tokio::test]
async fn background_update_waits_for_live_query_and_blocks_later_reads() -> TestResult {
    let fixture = Fixture::new().await;
    let mut query = fixture.query(RefreshPolicy::Off);
    query.routes = vec![ContextRoute {
        mode: ContextRouteMode::Vector,
        query: "hold-query".into(),
    }];
    let mut reading = tokio::spawn({
        let engine = fixture.engine.clone();
        async move { engine.context(query).await }
    });
    fixture.wait_for_query(&mut reading).await;
    std::fs::write(
        fixture.root.path().join("changing.txt"),
        "hold-index vineyard documentation",
    )?;
    let update = tokio::spawn({
        let engine = fixture.engine.clone();
        let root = fixture.root.path().to_path_buf();
        async move {
            engine
                .index(IndexOptions {
                    root: Some(root),
                    allow_remote: true,
                    api_key: Some("local-test-key".into()),
                    ..IndexOptions::default()
                })
                .await
        }
    });
    let intent = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.root.path().join(".zvec-grep/locks/write-intent"))?;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if intent.try_lock().is_err() {
                break;
            }
            intent.unlock().expect("release admission probe");
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let mut late = fixture.query(RefreshPolicy::Off);
    late.lock_timeout_ms = Some(20);
    assert_eq!(
        fixture
            .engine
            .context(late)
            .await
            .expect_err("late query waits behind writer")
            .code(),
        EngineError::RESOURCE_BUSY
    );
    assert!(!update.is_finished());
    fixture.query_gate.release.add_permits(1);
    reading.await??;
    fixture.index_gate.wait().await;
    fixture
        .engine
        .context(fixture.query(RefreshPolicy::Background))
        .await?;
    fixture.index_gate.release.add_permits(1);
    update.await??;
    Ok(())
}
