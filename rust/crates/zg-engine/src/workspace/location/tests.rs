use super::*;

#[tokio::test]
async fn preparation_does_not_register_storage_and_rejects_stale_background_targets() {
    const CHILD: &str = "ZG_TEST_STORAGE_LOCATION_HOME";
    let Some(home) = std::env::var_os(CHILD) else {
        let home = tempfile::tempdir().expect("home");
        let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([
                "--exact",
                "workspace::location::tests::preparation_does_not_register_storage_and_rejects_stale_background_targets",
                "--nocapture",
            ])
            .env(CHILD, home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("USER", "location-test-user")
            .env("USERNAME", "location-test-user");
        for key in [
            "ZVEC_GREP_MODE",
            "ZVEC_GREP_EMBEDDING",
            "ZVEC_GREP_DEVICE",
            "ZVEC_GREP_API_KEY",
            "ZVEC_GREP_ENDPOINT",
            "ZVEC_GREP_MODEL_CACHE",
        ] {
            command.env_remove(key);
        }
        let output = command.output().expect("isolated process");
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
    check_home_orphaned_index_preserved(&home);
    check_pending_consent(&home).await;
    check_auth_file_validation_and_drop_locking(&home).await;
    check_publication_recovery(&home).await;
    check_missing_storage_drop_reuse_race(&home).await;
    check_missing_storage_drop_reappear_race(&home).await;
    check_missing_storage_drop_retry_rejects_relocation(&home).await;
}

fn check_home_orphaned_index_preserved(home: &Path) {
    let orphaned_index = home.join(".zvec-grep/index");
    fs::create_dir_all(&orphaned_index).expect("orphaned home index dir");
    let home_canonical = resolve_directory(Some(home)).expect("canonical home");
    let err = crate::workspace::find_nearest_workspace(&home_canonical)
        .expect_err("orphaned HOME index without centralized storage must not be masked");
    assert!(
        err.message().contains("without a manifest or build record"),
        "{err}"
    );
    fs::remove_dir_all(home.join(".zvec-grep")).expect("cleanup orphaned home dir");
}

fn check_destination_grant_requires_new_consent(
    home: &Path,
    options: &IndexOptions,
    target: &crate::authorization::IndexAuthorization,
) {
    let storage = home.join("old-grant");
    fs::create_dir(&storage).expect("old storage");
    fs::write(storage.join("authorization.lock"), b"").expect("authorization lock");
    let path = storage.join("authorization.json");
    let old = serde_json::json!([{
        "version": 1, "username": "location-test-user", "root": target.root,
        "scope": "workspace", "capability": "embedding",
        "model": target.model, "endpoint": target.endpoint,
    }])
    .to_string();
    fs::write(&path, &old).expect("old destination grant");
    assert!(is_storage_directory(&storage));
    assert!(!reusable_storage(home, &storage).expect("protected storage"));
    let options = IndexOptions {
        index_dir: Some(storage.clone()),
        ..options.clone()
    };
    let consent = crate::authorization::index_authorization(&options)
        .expect("preflight")
        .expect("previous destination needs new consent");
    crate::authorization::require_with_targets(
        &target.root,
        &target.model,
        &target.endpoint,
        false,
        &[],
        Some(&storage),
        false,
    )
    .expect_err("old destination cannot authorize requests");
    assert_eq!(fs::read_to_string(&path).expect("old consent"), old);
    crate::authorization::grant_index(&consent).expect_err("storage is not registered yet");
    assert_eq!(fs::read_to_string(&path).expect("unchanged consent"), old);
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
    let document = consent_root.join("note.txt");
    assert!(
        crate::authorization::index_authorizations(&options)
            .expect("empty workspace")
            .is_empty()
    );
    fs::write(&document, "pending text").expect("pending document");
    let consent = crate::authorization::index_authorization(&options)
        .expect("preflight")
        .expect("consent required");
    check_destination_grant_requires_new_consent(home, &options, &consent);
    let unregistered_err = prepare_index(&mut options).expect_err("unregistered consent error");
    let unregistered_help = unregistered_err.help().expect("unregistered consent help");
    assert!(
        unregistered_help.contains("--allow-remote")
            && !unregistered_help.contains("zg --auth grant"),
        "{unregistered_help}"
    );
    assert!(!storage.exists());
    options.authorized_remote.push(consent);
    options.save_workspace_grant = true;
    prepare_index(&mut options).expect("prepare consented location");
    assert!(
        !is_registered(&resolve_directory(Some(&consent_root)).expect("root"))
            .expect("mapping remains unpublished")
    );
    assert!(
        crate::authorization::index_authorization(&options)
            .expect("approval for this build")
            .is_none()
    );
    assert!(!storage.exists());
    assert!(!consent_root.join(".zvec-grep").exists());
    // Publish the registration without sending data to the example endpoint.
    fs::remove_file(&document).expect("remove pending document");
    options.runtime_api_key = Some("test-key".into());
    crate::ZvecGrep::new()
        .index(options)
        .await
        .expect("execute with approval");
    assert!(storage.join("manifest.json").is_file());
    assert!(storage.join("authorization.json").is_file());
    assert!(is_storage_directory(&storage));
    assert!(!reusable_storage(home, &storage).expect("protected workspace storage"));
    assert!(!consent_root.join(".zvec-grep").exists());

    // After registration, revoking consent and re-specifying --index-dir must emit a runnable grant command.
    crate::authorization::revoke(&consent_root).expect("revoke registered external grant");
    let mut registered_recheck = IndexOptions {
        root: Some(consent_root.clone()),
        index_dir: Some(storage.clone()),
        ..IndexOptions::default()
    };
    prepare_index(&mut registered_recheck.clone()).expect("unchanged index needs no grant");
    fs::write(&document, "new text").expect("new document");
    let registered_err =
        prepare_index(&mut registered_recheck).expect_err("registered missing consent");
    let registered_help = registered_err.help().expect("registered consent help");
    assert!(
        registered_help.contains("zg --auth grant")
            && registered_help.contains("--capability embedding --scope workspace")
            && !registered_help.contains("--embedding")
            && !registered_help.contains("--endpoint"),
        "{registered_help}"
    );

    fs::remove_file(&document).expect("remove text");
    image::RgbImage::new(1, 1)
        .save(consent_root.join("photo.png"))
        .expect("new image");
    registered_recheck.image_embedding = Some("qwen/qwen3-vl-embedding".into());
    registered_recheck.rebuild = true;
    let image_error = prepare_index(&mut registered_recheck).expect_err("missing image consent");
    assert_eq!(image_error.help(), Some(registered_help));

    // Non-regular authorization files in a registered external storage must still be rejected consistently.
    fs::create_dir(storage.join("authorization.json")).expect("non-regular authorization entry");
    assert!(crate::authorization::status_snapshot(&consent_root).is_err());
    assert!(crate::authorization::grant(&consent_root).is_err());
    assert!(crate::authorization::revoke_all(&consent_root).is_err());
    fs::remove_dir(storage.join("authorization.json")).expect("cleanup non-regular entry");
}

async fn check_auth_file_validation_and_drop_locking(home: &Path) {
    let root = home.join("auth-drop-source");
    fs::create_dir(&root).expect("source");
    let root = resolve_directory(Some(&root)).expect("canonical source");
    let storage = root.parent().expect("parent").join("auth-drop-storage");
    let engine = crate::ZvecGrep::new();
    engine
        .index(IndexOptions {
            root: Some(root.clone()),
            index_dir: Some(storage.clone()),
            ..Default::default()
        })
        .await
        .expect("index external workspace");

    let expected_manifest = fs::read(storage.join("manifest.json")).expect("manifest");
    for entry in ["authorization.json", "authorization.lock"] {
        let bad = storage.join(entry);
        let _ = fs::remove_file(&bad);
        fs::create_dir(&bad).expect("non-regular auth entry");
        assert!(crate::authorization::status_snapshot(&root).is_err());
        assert!(crate::authorization::grant(&root).is_err());
        assert!(crate::authorization::revoke_all(&root).is_err());
        assert!(
            engine
                .drop_index(crate::api::info::InfoOptions {
                    root: Some(root.clone()),
                    ..Default::default()
                })
                .await
                .is_err()
        );
        assert_eq!(
            fs::read(storage.join("manifest.json")).expect("manifest preserved"),
            expected_manifest
        );
        assert!(storage.join("index").is_dir());
        assert!(is_registered(&root).expect("mapping preserved"));
        fs::remove_dir(&bad).expect("cleanup non-regular auth entry");
    }

    check_unix_fifo_authorization_guards(home, &root);

    // A busy authorization.lock must abort drop before deleting any index data.
    let auth_guard = crate::workspace::lock::try_acquire_file_lock(
        &storage.join("authorization.lock"),
        crate::workspace::lock::LockMode::Exclusive,
        "test.busy-auth-lock",
    )
    .expect("lock authorization");
    let busy_err = engine
        .drop_index(crate::api::info::InfoOptions {
            root: Some(root.clone()),
            ..Default::default()
        })
        .await
        .expect_err("busy authorization lock must fail drop");
    assert_eq!(busy_err.code(), EngineError::RESOURCE_BUSY);
    assert_eq!(
        fs::read(storage.join("manifest.json")).expect("manifest intact"),
        expected_manifest
    );
    assert!(storage.join("index").is_dir());
    assert!(is_registered(&root).expect("mapping intact"));
    drop(auth_guard);

    check_drop_blocks_concurrent_grant_until_unregistered(home, &root, &storage).await;
}

#[cfg(unix)]
fn check_unix_fifo_authorization_guards(home: &Path, root: &Path) {
    let fifo_dir = home.join("fifo-storage");
    fs::create_dir(&fifo_dir).expect("fifo storage");
    fs::write(fifo_dir.join("authorization.lock"), b"").expect("empty auth lock");
    let fifo = fifo_dir.join("authorization.json");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(status.success(), "mkfifo failed");
    assert!(!is_storage_directory(&fifo_dir));
    assert!(reusable_storage(root, &fifo_dir).is_err());
    fs::remove_dir_all(&fifo_dir).expect("cleanup fifo dir");
}

#[cfg(not(unix))]
fn check_unix_fifo_authorization_guards(_home: &Path, _root: &Path) {}

async fn check_drop_blocks_concurrent_grant_until_unregistered(
    home: &Path,
    root: &Path,
    storage: &Path,
) {
    let config_guard = crate::workspace::lock::try_acquire_file_lock(
        &home.join(".zvec-grep/locks/config"),
        crate::workspace::lock::LockMode::Exclusive,
        "test.drop-auth-window",
    )
    .expect("lock config");
    let drop_root = root.to_path_buf();
    let drop_task = tokio::spawn(async move {
        crate::ZvecGrep::new()
            .drop_index(crate::api::info::InfoOptions {
                root: Some(drop_root),
                ..Default::default()
            })
            .await
    });
    // Wait until drop has cleaned data and parked on the global config lock.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while storage.join("manifest.json").exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!storage.join("manifest.json").exists());
    assert!(!drop_task.is_finished(), "drop must wait on config lock");

    let grant_err = crate::authorization::grant(root)
        .expect_err("grant during external drop unregistration must be blocked");
    assert_eq!(grant_err.code(), EngineError::RESOURCE_BUSY);
    assert!(!storage.join("authorization.json").exists());

    drop(config_guard);
    drop_task
        .await
        .expect("join drop")
        .expect("drop completes cleanly");
    assert!(!is_registered(root).expect("unregistered"));
    assert!(!storage.join("authorization.json").exists());

    // Another workspace can immediately reuse the dropped directory.
    let next_root = home.join("auth-drop-reused-source");
    fs::create_dir(&next_root).expect("reused source");
    crate::ZvecGrep::new()
        .index(IndexOptions {
            root: Some(next_root),
            index_dir: Some(storage.to_path_buf()),
            ..Default::default()
        })
        .await
        .expect("reuse dropped external storage");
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
