use super::*;

#[tokio::test]
async fn preparation_does_not_register_storage_and_rejects_stale_background_targets() {
    const CHILD: &str = "ZG_TEST_STORAGE_LOCATION_HOME";
    let Some(home) = std::env::var_os(CHILD) else {
        let home = tempfile::tempdir().expect("home");
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "workspace::location::tests::preparation_does_not_register_storage_and_rejects_stale_background_targets", "--nocapture"])
            .env(CHILD, home.path()).env("HOME", home.path()).env("USERPROFILE", home.path())
            .output().expect("isolated process");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    let home = PathBuf::from(home);
    let root = home.join("source");
    fs::create_dir(&root).expect("source");
    let root = resolve_directory(Some(&root)).expect("root");
    for target in [home.join("first"), home.join("second")] {
        let mut options = IndexOptions {
            root: Some(root.clone()),
            index_dir: Some(target.clone()),
            ..IndexOptions::default()
        };
        prepare_index(&mut options).expect("prepare independent build");
        assert!(options.expected_index_dir.is_some());
        assert!(!target.exists());
        assert!(!is_registered(&root).expect("mapping"));
    }
    let mut stale = IndexOptions {
        root: Some(root.clone()),
        expected_index_dir: Some(home.join("removed")),
        ..IndexOptions::default()
    };
    assert_eq!(
        prepare_index(&mut stale)
            .expect_err("stale background target")
            .code(),
        EngineError::RESOURCE_BUSY
    );
    check_pending_consent(&home).await;
    check_publication_recovery(&home).await;
}

async fn check_pending_consent(home: &Path) {
    let consent_root = home.join("remote-source");
    fs::create_dir(&consent_root).expect("remote source");
    let storage = home.join("cache/remote/storage");
    let mut options = IndexOptions {
        root: Some(consent_root.clone()),
        index_dir: Some(storage.clone()),
        embedding: Some(crate::api::index::options::EmbeddingModelSpec {
            reference: "qwen/text-embedding-v4".into(),
            revision: None,
            cache_dir: None,
            endpoint: Some("https://provider.test/embeddings".into()),
            device: crate::domain::model::Device::Auto,
        }),
        ..IndexOptions::default()
    };
    let consent = crate::authorization::index_authorization(&options)
        .expect("preflight")
        .expect("consent required");
    assert!(prepare_index(&mut options).is_err());
    assert!(!storage.exists());
    crate::authorization::grant_index(&consent).expect("grant in candidate storage");
    assert!(storage.join("authorization.json").is_file());
    prepare_index(&mut options).expect("prepare consented location");
    assert!(
        !is_registered(&resolve_directory(Some(&consent_root)).expect("root"))
            .expect("mapping remains unpublished")
    );
    assert!(
        crate::authorization::index_authorization(&options)
            .expect("saved grant")
            .is_none()
    );
    assert!(!consent_root.join(".zvec-grep").exists());
    options.runtime_api_key = Some("test-key".into());
    crate::ZvecGrep::new()
        .index(options)
        .await
        .expect("execute with persisted candidate grant");
    assert!(storage.join("manifest.json").is_file());
    assert!(!consent_root.join(".zvec-grep").exists());
}

async fn check_publication_recovery(home: &Path) {
    let root = home.join("publication-source");
    fs::create_dir(&root).expect("source");
    let root = resolve_directory(Some(&root)).expect("root");
    let target = root.parent().expect("parent").join("publication-storage");
    fs::create_dir(&target).expect("storage");
    let layout = WorkspaceLayout::at(target.clone()).expect("layout");
    let mut options = IndexOptions {
        root: Some(root.clone()),
        index_dir: Some(target.clone()),
        ..Default::default()
    };
    prepare_index(&mut options).expect("prepare");
    let wait = LockWait::new(None, None).expect("wait");
    let error = publish(&root, &layout, &options, &wait, || {
        assert_eq!(
            storage_dir(&root).expect("registration precedes publication"),
            target
        );
        Err(EngineError::storage_failure("injected publication failure"))
    })
    .await
    .expect_err("injected failure");
    assert!(error.message().contains("injected"));
    assert_eq!(storage_dir(&root).expect("recoverable target"), target);
    assert!(!layout.has_manifest().expect("manifest"));
    let engine = crate::ZvecGrep::new();
    engine
        .index(IndexOptions {
            root: Some(root.clone()),
            ..Default::default()
        })
        .await
        .expect("retry registered target");
    assert!(layout.has_manifest().expect("published"));
    prepare_index(&mut options).expect("queue explicit existing target");
    assert!(options.index_dir.is_none());
    let before_drop = crate::config::read().expect("registered snapshot");
    engine
        .drop_index(crate::api::info::InfoOptions {
            root: Some(root.clone()),
            ..Default::default()
        })
        .await
        .expect("drop");
    assert_eq!(
        prepare_index(&mut options)
            .expect_err("queued target must not revive registration")
            .code(),
        EngineError::RESOURCE_BUSY
    );
    assert!(!is_registered(&root).expect("removed mapping"));
    let mut interrupted_preparation = IndexOptions {
        root: Some(root),
        index_dir: Some(target),
        ..Default::default()
    };
    assert_eq!(
        prepare_index_from_config(&mut interrupted_preparation, &before_drop)
            .expect_err("drop during preparation must not restore registration intent")
            .code(),
        EngineError::RESOURCE_BUSY
    );
    assert!(interrupted_preparation.index_dir.is_none());
}
