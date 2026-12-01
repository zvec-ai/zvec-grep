use super::*;

fn make_marker_unreadable(root: &Path, source_index: usize) -> PathBuf {
    let source = &sources(root, None)[source_index];
    let manifest = Manifest::new("local/test-model", source, ARTIFACTS).expect("manifest");
    // A directory cannot be read as a marker on any platform, even when tests
    // run as root. Exercise a real filesystem read error without chmod/ACLs.
    fs::create_dir_all(&manifest.marker_path).expect("unreadable marker");
    assert!(fs::read(&manifest.marker_path).is_err());
    manifest.marker_path
}

#[tokio::test]
async fn unreadable_mirror_cache_does_not_block_primary_download() {
    let root = tempfile::tempdir().expect("cache root");
    let marker = make_marker_unreadable(root.path(), 1);
    let server = TestServer::spawn(1, |_index, request, stream| {
        assert!(request.contains("/owner/model/resolve/hf-revision/"));
        respond(stream, 200, BYTES);
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let resolved = resolve(root.path(), Some(&server.base_url), &reporter(&events))
        .await
        .expect("primary download must not depend on mirror cache access");

    assert_eq!(server.finish(), 1);
    let destination = root.path().join("huggingface").join(ARTIFACTS[0].path);
    assert_eq!(resolved.paths[ARTIFACTS[0].path], destination);
    assert_eq!(fs::read(destination).expect("verified artifact"), BYTES);
    assert!(marker.is_dir(), "unused mirror cache must remain untouched");
    assert!(
        !events
            .lock()
            .expect("events")
            .iter()
            .any(|event| { matches!(event, ModelProgress::Warning { .. }) })
    );
    assert!(partial_files(root.path()).is_empty());
}

#[tokio::test]
async fn unreadable_mirror_cache_is_reported_when_fallback_is_needed() {
    let root = tempfile::tempdir().expect("cache root");
    let marker = make_marker_unreadable(root.path(), 1);
    let server = TestServer::spawn(1, |_index, request, stream| {
        assert!(request.contains("/owner/model/resolve/hf-revision/"));
        respond(stream, 503, b"");
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let error = resolve(root.path(), Some(&server.base_url), &reporter(&events))
        .await
        .expect_err("fallback cache error must still be reported");

    assert_eq!(server.finish(), 1);
    let message = error.to_string();
    assert!(message.contains("Hugging Face:"), "{message}");
    assert!(message.contains("503"), "{message}");
    assert!(message.contains("ModelScope:"), "{message}");
    assert!(message.contains("read completion marker"), "{message}");
    assert!(marker.is_dir());
    assert_eq!(
        events
            .lock()
            .expect("events")
            .iter()
            .filter(|event| { matches!(event, ModelProgress::Warning { .. }) })
            .count(),
        1
    );
    assert!(partial_files(root.path()).is_empty());
}

#[tokio::test]
async fn unreadable_primary_cache_remains_terminal() {
    let root = tempfile::tempdir().expect("cache root");
    make_marker_unreadable(root.path(), 0);
    let destination = root.path().join("modelscope").join(ARTIFACTS[0].path);
    fs::create_dir_all(destination.parent().expect("artifact parent")).expect("mirror cache");
    fs::write(destination, BYTES).expect("valid mirror artifact");
    let server = TestServer::spawn(0, |_index, _request, _stream| {
        panic!("primary filesystem errors must not trigger downloads");
    });
    let events = Arc::new(Mutex::new(Vec::new()));
    let error = resolve(root.path(), Some(&server.base_url), &reporter(&events))
        .await
        .expect_err("primary cache errors must remain terminal");

    assert_eq!(server.finish(), 0);
    assert!(error.to_string().contains("read completion marker"));
    assert!(error.to_string().contains("source=huggingface"));
    assert!(events.lock().expect("events").is_empty());
}

#[tokio::test]
async fn cancellation_on_fallback_takes_precedence_over_unreadable_mirror_cache() {
    let root = tempfile::tempdir().expect("cache root");
    make_marker_unreadable(root.path(), 1);
    let server = TestServer::spawn(1, |_index, request, stream| {
        assert!(request.contains("/owner/model/resolve/hf-revision/"));
        respond(stream, 503, b"");
    });
    let signal = CancellationToken::new();
    let cancel_on_fallback = signal.clone();
    let progress = ModelDownloadProgressReporter::new(
        "local/test-model",
        Some(Arc::new(move |event| {
            if matches!(event, ModelProgress::Warning { .. }) {
                cancel_on_fallback.cancel();
            }
        })),
        ARTIFACTS.iter().map(|artifact| artifact.path.to_owned()),
    );
    let error = resolve_model_artifacts(
        &ArtifactHttpClient::new(),
        ResolveArtifacts {
            model: "local/test-model",
            sources: sources(root.path(), Some(&server.base_url)),
            artifacts: ARTIFACTS,
            reporter: &progress,
            signal: Some(&signal),
        },
    )
    .await
    .expect_err("fallback cancellation must be preserved");

    assert_eq!(server.finish(), 1);
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
}
