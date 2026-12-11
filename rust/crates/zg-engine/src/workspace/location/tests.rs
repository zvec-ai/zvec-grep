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
    check_missing_storage_drop_reuse_race(&home).await;
    check_missing_storage_drop_reappear_race(&home).await;
    check_missing_storage_drop_retry_rejects_relocation(&home).await;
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
    let error = publish(&root, &layout, &options, false, &wait, || {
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
    // Changing to another location after a retained registration must fail fast at preflight.
    let mut relocate = IndexOptions {
        root: Some(root.clone()),
        index_dir: Some(home.join("relocate-without-drop")),
        ..Default::default()
    };
    let error = prepare_index(&mut relocate).expect_err("relocation requires drop");
    assert!(
        error.message().contains("Drop the existing index"),
        "{error}"
    );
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

async fn check_missing_storage_drop_reuse_race(home: &Path) {
    let config_lock_path = home.join(".zvec-grep/locks/config");
    let engine = crate::ZvecGrep::new();

    let first_root = home.join("drop-race-first");
    let second_root = home.join("drop-race-second");
    fs::create_dir(&first_root).expect("first root");
    fs::create_dir(&second_root).expect("second root");
    let first_root = resolve_directory(Some(&first_root)).expect("canonical first");
    let second_root = resolve_directory(Some(&second_root)).expect("canonical second");
    let shared_storage = first_root
        .parent()
        .expect("parent")
        .join("drop-race-shared");
    let staged_second = first_root
        .parent()
        .expect("parent")
        .join("drop-race-second-staged");

    engine
        .index(IndexOptions {
            root: Some(first_root.clone()),
            index_dir: Some(shared_storage.clone()),
            ..Default::default()
        })
        .await
        .expect("index first");
    engine
        .index(IndexOptions {
            root: Some(second_root.clone()),
            index_dir: Some(staged_second.clone()),
            ..Default::default()
        })
        .await
        .expect("index second");
    fs::remove_dir_all(&shared_storage).expect("remove first storage");

    let config_guard = crate::workspace::lock::try_acquire_file_lock(
        &config_lock_path,
        crate::workspace::lock::LockMode::Exclusive,
        "test.drop-race-reuse",
    )
    .expect("lock config");
    let drop_target = first_root.clone();
    let drop_task = tokio::spawn(async move {
        crate::ZvecGrep::new()
            .drop_index(crate::api::info::InfoOptions {
                root: Some(drop_target),
                ..Default::default()
            })
            .await
    });
    // Everything up to the first config lock acquisition is synchronous.
    tokio::task::yield_now().await;
    assert!(
        !drop_task.is_finished(),
        "stale drop must be waiting on config lock"
    );

    // Simulate another drop unregistering first_root and second_root reusing the path.
    let expected_manifest = fs::read(staged_second.join("manifest.json")).expect("second manifest");
    fs::rename(&staged_second, &shared_storage).expect("reuse storage for second");
    fs::write(shared_storage.join("credentials.key"), b"second-key").expect("second key");
    let mut config = crate::config::read().expect("read config");
    let entries = config["workspaceStorage"]
        .as_object_mut()
        .expect("workspaceStorage");
    entries.remove(first_root.to_str().expect("first root str"));
    entries.insert(
        second_root.to_str().expect("second root str").to_owned(),
        json!(shared_storage.to_str().expect("shared str")),
    );
    fs::write(
        home.join(".zvec-grep/config.json"),
        serde_json::to_vec_pretty(&config).expect("serialize config"),
    )
    .expect("write config");
    drop(config_guard);

    let err = drop_task
        .await
        .expect("join stale drop")
        .expect_err("stale drop must fail after ownership change");
    assert_eq!(err.code(), EngineError::RESOURCE_BUSY);
    assert_eq!(
        fs::read(shared_storage.join("manifest.json")).expect("reused manifest"),
        expected_manifest,
        "reused workspace manifest must remain intact"
    );
    assert!(
        shared_storage.join("index").is_dir(),
        "reused workspace index must remain intact"
    );
    assert_eq!(
        fs::read(shared_storage.join("credentials.key")).expect("reused key"),
        b"second-key",
        "reused workspace credentials key must remain intact"
    );
    assert_eq!(
        storage_dir(&second_root).expect("second mapping"),
        shared_storage,
        "second mapping must remain intact"
    );
}

async fn check_missing_storage_drop_reappear_race(home: &Path) {
    let config_lock_path = home.join(".zvec-grep/locks/config");
    let engine = crate::ZvecGrep::new();

    let owner_root = home.join("drop-race-reappear");
    fs::create_dir(&owner_root).expect("owner root");
    let owner_root = resolve_directory(Some(&owner_root)).expect("canonical owner");
    let storage = owner_root
        .parent()
        .expect("parent")
        .join("drop-race-reappear-storage");
    let parked = owner_root
        .parent()
        .expect("parent")
        .join("drop-race-reappear-parked");
    engine
        .index(IndexOptions {
            root: Some(owner_root.clone()),
            index_dir: Some(storage.clone()),
            ..Default::default()
        })
        .await
        .expect("index owner");
    fs::rename(&storage, &parked).expect("hide storage");

    let config_guard = crate::workspace::lock::try_acquire_file_lock(
        &config_lock_path,
        crate::workspace::lock::LockMode::Exclusive,
        "test.drop-race-reappear",
    )
    .expect("lock config");
    let drop_target = owner_root.clone();
    let drop_task = tokio::spawn(async move {
        crate::ZvecGrep::new()
            .drop_index(crate::api::info::InfoOptions {
                root: Some(drop_target),
                ..Default::default()
            })
            .await
    });
    tokio::task::yield_now().await;
    assert!(
        !drop_task.is_finished(),
        "reappear drop must be waiting on config lock"
    );

    fs::rename(&parked, &storage).expect("restore storage");
    let layout = WorkspaceLayout::at(storage.clone()).expect("layout");
    let reader_guard = crate::workspace::lock::try_acquire_file_lock(
        layout.workspace_lock_path(),
        crate::workspace::lock::LockMode::Shared,
        "test.active-reader",
    )
    .expect("lock restored storage for reader");
    drop(config_guard);

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !drop_task.is_finished(),
        "reappeared storage must wait for storage-local write lock"
    );
    assert!(
        storage.join("manifest.json").is_file(),
        "drop must not delete data while a reader holds the local lock"
    );
    assert!(
        is_registered(&owner_root).expect("owner still registered"),
        "mapping must remain intact until locked cleanup finishes"
    );
    drop(reader_guard);

    let result = drop_task
        .await
        .expect("join reappear drop")
        .expect("locked retry drop succeeds");
    assert!(result.removed);
    assert!(result.removed_data);
    assert!(result.removed_mapping);
    assert!(!storage.join("manifest.json").exists());
    assert!(!storage.join("index").exists());
    assert!(!is_registered(&owner_root).expect("owner unregistered"));
}

async fn check_missing_storage_drop_retry_rejects_relocation(home: &Path) {
    let config_lock_path = home.join(".zvec-grep/locks/config");
    let engine = crate::ZvecGrep::new();

    let owner_root = home.join("drop-race-relocate");
    fs::create_dir(&owner_root).expect("owner root");
    let owner_root = resolve_directory(Some(&owner_root)).expect("canonical owner");
    let parent = owner_root.parent().expect("parent");
    let old_storage = parent.join("drop-race-relocate-old");
    let parked_old = parent.join("drop-race-relocate-parked");
    let new_storage = parent.join("drop-race-relocate-new");

    engine
        .index(IndexOptions {
            root: Some(owner_root.clone()),
            index_dir: Some(old_storage.clone()),
            ..Default::default()
        })
        .await
        .expect("index old target");
    // Prepare a second valid storage directory to serve as the relocation target.
    fs::create_dir_all(new_storage.join("index")).expect("new storage dir");
    let expected_new_manifest = fs::read(old_storage.join("manifest.json")).expect("manifest");
    fs::write(new_storage.join("manifest.json"), &expected_new_manifest).expect("new manifest");
    fs::rename(&old_storage, &parked_old).expect("hide old storage");

    let config_guard = crate::workspace::lock::try_acquire_file_lock(
        &config_lock_path,
        crate::workspace::lock::LockMode::Exclusive,
        "test.drop-race-relocate",
    )
    .expect("lock config");
    let drop_target = owner_root.clone();
    let drop_task = tokio::spawn(async move {
        crate::ZvecGrep::new()
            .drop_index(crate::api::info::InfoOptions {
                root: Some(drop_target),
                ..Default::default()
            })
            .await
    });
    tokio::task::yield_now().await;
    assert!(!drop_task.is_finished(), "drop must wait on config lock");

    // Restore old_storage and hold its local lock so the StorageReappeared retry parks on it.
    fs::rename(&parked_old, &old_storage).expect("restore old storage");
    let old_layout = WorkspaceLayout::at(old_storage.clone()).expect("old layout");
    let reader_guard = crate::workspace::lock::try_acquire_file_lock(
        old_layout.workspace_lock_path(),
        crate::workspace::lock::LockMode::Shared,
        "test.relocate-reader",
    )
    .expect("lock old storage");
    drop(config_guard);

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !drop_task.is_finished(),
        "retrying drop must wait on original storage lock"
    );

    // Relocate owner_root to new_storage before releasing old_storage's lock.
    let mut config = crate::config::read().expect("read config");
    config["workspaceStorage"]
        .as_object_mut()
        .expect("workspaceStorage")
        .insert(
            owner_root.to_str().expect("owner str").to_owned(),
            json!(new_storage.to_str().expect("new str")),
        );
    fs::write(
        home.join(".zvec-grep/config.json"),
        serde_json::to_vec_pretty(&config).expect("serialize config"),
    )
    .expect("write relocated config");
    drop(reader_guard);

    let err = drop_task
        .await
        .expect("join relocate drop")
        .expect_err("retrying drop must reject relocation instead of deleting new target");
    assert_eq!(err.code(), EngineError::RESOURCE_BUSY);
    assert_eq!(
        fs::read(new_storage.join("manifest.json")).expect("new manifest preserved"),
        expected_new_manifest
    );
    assert!(new_storage.join("index").is_dir());
    assert!(old_storage.join("manifest.json").is_file());
    assert_eq!(
        storage_dir(&owner_root).expect("relocated mapping preserved"),
        new_storage
    );
}
