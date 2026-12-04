use super::{tests::empty_index_options, *};
use crate::api::index::options::WorkspaceChange;
use std::{collections::BTreeMap, fs, path::PathBuf, sync::atomic::Ordering};
use tempfile::tempdir;

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root).expect("index directory") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            files.extend(snapshot(&path));
        } else {
            files.insert(path.clone(), fs::read(path).expect("index bytes"));
        }
    }
    files
}

fn open_fixture(root: &Path, models: &ModelRuntimeManager) -> IndexStore {
    let layout = WorkspaceLayout::new(root.join(".zvec-grep")).expect("layout");
    let workspace = read_workspace_manifest(root, &layout)
        .expect("read")
        .expect("index");
    let acquired = acquire_index_models(
        models,
        Some(&workspace),
        &empty_index_options(root),
        false,
        workspace.index().descriptor().expect("descriptor").fts(),
    )
    .expect("models");
    IndexStore::open(WorkspaceIndexStorageOptions::ReadWrite {
        fts: workspace.index().descriptor().expect("descriptor").fts(),
        storage_path: layout.index_dir().to_path_buf(),
        graph_enabled: false,
        embeddings: acquired
            .runtimes
            .iter()
            .map(|model| model.info().clone())
            .collect(),
    })
    .expect("fixture writer")
}

#[tokio::test]
async fn unchanged_pass_keeps_every_index_byte_and_opens_no_writer() {
    let directory = tempdir().expect("workspace");
    fs::write(directory.path().join("source.txt"), "orchard fixture text").expect("source");
    let service = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let options = empty_index_options(directory.path());
    service
        .index(&models, options.clone())
        .await
        .expect("initial index");
    let before = snapshot(&directory.path().join(".zvec-grep"));
    let opens = service.writable_store_opens.load(Ordering::Relaxed);
    let result = service
        .index(&models, options)
        .await
        .expect("unchanged pass");
    assert_eq!(result.files_unchanged, 1);
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), opens);
    assert!(
        snapshot(&directory.path().join(".zvec-grep")) == before,
        "no-op changed index bytes"
    );
    models.close();
}

#[tokio::test]
async fn ignored_directory_deletion_opens_no_writer() {
    let directory = tempdir().expect("workspace");
    fs::create_dir(directory.path().join("build")).expect("ignored directory");
    fs::write(directory.path().join("build/output.txt"), "ignored output").expect("output");
    let service = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let mut options = empty_index_options(directory.path());
    service
        .index(&models, options.clone())
        .await
        .expect("initial index");
    let before = snapshot(&directory.path().join(".zvec-grep"));
    fs::remove_dir_all(directory.path().join("build")).expect("remove ignored directory");
    options.changes = vec![WorkspaceChange::DeletePrefix(PathBuf::from("build"))];
    service
        .index(&models, options)
        .await
        .expect("deletion pass");
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 1);
    assert!(
        snapshot(&directory.path().join(".zvec-grep")) == before,
        "no-op changed index bytes"
    );
    models.close();
}

#[tokio::test]
async fn indexed_file_deletion_still_removes_search_hits() {
    let directory = tempdir().expect("workspace");
    let source = directory.path().join("source.txt");
    fs::write(&source, "orchard fixture text").expect("source");
    let service = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let mut options = empty_index_options(directory.path());
    service
        .index(&models, options.clone())
        .await
        .expect("initial index");
    let storage = open_fixture(directory.path(), &models);
    assert!(
        !storage
            .search_fts("orchard", 10, None)
            .expect("before search")
            .is_empty()
    );
    storage.close().expect("close");
    fs::remove_file(source).expect("remove source");
    options.changes = vec![WorkspaceChange::Delete(PathBuf::from("source.txt"))];
    let result = service
        .index(&models, options)
        .await
        .expect("deletion pass");
    assert_eq!(result.files_deleted, 1);
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 2);
    let storage = open_fixture(directory.path(), &models);
    assert!(
        storage
            .search_fts("orchard", 10, None)
            .expect("after search")
            .is_empty()
    );
    storage.close().expect("close");
    models.close();
}

#[tokio::test]
async fn interrupted_optimize_is_retried_without_file_changes() {
    let directory = tempdir().expect("workspace");
    let service = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let options = empty_index_options(directory.path());
    service
        .index(&models, options.clone())
        .await
        .expect("initial index");
    let marker = directory.path().join(".zvec-grep/index/optimize.pending");
    for contents in ["", "interrupted"] {
        fs::write(&marker, contents).expect("interrupted optimize marker");
        let opens = service.writable_store_opens.load(Ordering::Relaxed);
        service
            .index(&models, options.clone())
            .await
            .expect("retry optimize");
        assert_eq!(
            service.writable_store_opens.load(Ordering::Relaxed),
            opens + 1
        );
        assert!(!marker.exists());
    }
    models.close();
}

#[tokio::test]
async fn failed_file_is_retried_by_an_unscoped_pass() {
    let directory = tempdir().expect("workspace");
    fs::write(directory.path().join("source.txt"), "orchard fixture text").expect("source");
    let service = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let options = empty_index_options(directory.path());
    service
        .index(&models, options.clone())
        .await
        .expect("initial index");
    let storage = open_fixture(directory.path(), &models);
    let file = storage.list_files().expect("files").remove(0);
    storage
        .mark_file_failed(&file, "interrupted fixture")
        .expect("mark failed");
    storage.close().expect("close fixture writer");
    let result = service
        .index(&models, options)
        .await
        .expect("retry failed file");
    assert_eq!(result.files_pending, 1);
    assert_eq!(result.files_failed, 0);
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 2);
    models.close();
}

#[tokio::test]
async fn selection_change_still_publishes_an_empty_pass() {
    let directory = tempdir().expect("workspace");
    let service = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let mut options = empty_index_options(directory.path());
    service
        .index(&models, options.clone())
        .await
        .expect("initial index");
    let manifest = directory.path().join(".zvec-grep/manifest.json");
    let before = fs::read(&manifest).expect("manifest");
    options.scan.globs = Some(vec!["*.rs".into()]);
    service
        .index(&models, options)
        .await
        .expect("selection update");
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 2);
    assert_ne!(fs::read(manifest).expect("updated manifest"), before);
    models.close();
}

#[tokio::test]
async fn edit_while_waiting_for_the_workspace_lock_is_indexed() {
    let directory = tempdir().expect("workspace");
    let source = directory.path().join("source.txt");
    fs::write(&source, "orchard fixture text").expect("source");
    let service = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let options = empty_index_options(directory.path());
    service
        .index(&models, options.clone())
        .await
        .expect("initial index");
    let layout = WorkspaceLayout::new(directory.path().join(".zvec-grep")).expect("layout");
    let writer = LockWait::new(None, None)
        .expect("wait")
        .acquire(
            directory.path(),
            &layout,
            LockMode::Exclusive,
            "fixture writer",
        )
        .await
        .expect("hold workspace lock");
    let refresh = service.index(&models, options);
    tokio::pin!(refresh);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(30), refresh.as_mut())
            .await
            .is_err()
    );
    fs::write(&source, "vineyard fixture text changed while waiting").expect("edit while queued");
    drop(writer);
    let result = refresh.await.expect("index queued edit");
    assert_eq!(result.files_modified, 1);
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 2);
    let before = snapshot(&directory.path().join(".zvec-grep"));
    service
        .index(&models, empty_index_options(directory.path()))
        .await
        .expect("unchanged with deferred debt");
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 2);
    assert!(
        snapshot(&directory.path().join(".zvec-grep")) == before,
        "no-op changed index bytes"
    );
    models.close();
}

#[tokio::test]
async fn unchanged_graph_pass_skips_writer_and_repairs_missing_additions() {
    let directory = tempdir().expect("workspace");
    let service = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let mut options = empty_index_options(directory.path());
    options.graph_indexing = Some(true);
    service
        .index(&models, options.clone())
        .await
        .expect("initial graph index");
    let before = snapshot(&directory.path().join(".zvec-grep"));
    service
        .index(&models, options.clone())
        .await
        .expect("unchanged graph");
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 1);
    assert!(
        snapshot(&directory.path().join(".zvec-grep")) == before,
        "no-op changed index bytes"
    );
    let path = directory.path().join(".zvec-grep/index/graph/graph.sqlite");
    let connection = rusqlite::Connection::open(&path).expect("graph");
    connection
        .execute_batch("DROP TABLE zg_stale_names;")
        .expect("older graph schema");
    drop(connection);
    service
        .index(&models, options)
        .await
        .expect("repair graph additions");
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 2);
    models.close();
}

#[tokio::test]
async fn unfinished_file_outside_the_changed_scope_is_retried() {
    let directory = tempdir().expect("workspace");
    fs::write(directory.path().join("source.txt"), "orchard fixture text").expect("source");
    let service = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let mut options = empty_index_options(directory.path());
    service
        .index(&models, options.clone())
        .await
        .expect("initial index");
    let path = directory.path().join(".zvec-grep/index/files");
    #[cfg(windows)]
    let path = dunce::simplified(&path);
    let collection =
        zvec_rust::Collection::open(path.to_str().expect("path"), None).expect("native files");
    let mut documents = collection
        .iter_with_options(None, false)
        .expect("files")
        .collect::<Result<Vec<_>, _>>()
        .expect("stored file");
    let file = documents.remove(0);
    let mut payload: serde_json::Value = serde_json::from_str(
        &file
            .get_string("payload")
            .expect("payload field")
            .expect("payload"),
    )
    .expect("file payload");
    payload["index_status"] = serde_json::json!({"kind": "not_indexed"});
    let mut update = zvec_rust::Doc::new().expect("update");
    update.set_pk(file.get_pk().expect("file primary key"));
    update
        .add_string(
            "payload",
            &serde_json::to_string(&payload).expect("payload"),
        )
        .expect("update payload");
    collection.update(&[&update]).expect("unfinished status");
    collection.flush().expect("persist interruption");
    collection.close().expect("close native writer");
    options.changes = vec![WorkspaceChange::DeletePrefix(PathBuf::from("build"))];
    let result = service
        .index(&models, options)
        .await
        .expect("retry unfinished file");
    assert_eq!(result.files_pending, 1);
    assert_eq!(result.files_failed, 0);
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 2);
    models.close();
}

#[tokio::test]
async fn failed_file_outside_the_changed_scope_does_not_open_writer() {
    let directory = tempdir().expect("workspace");
    fs::write(directory.path().join("source.txt"), "orchard fixture text").expect("source");
    let service = WorkspaceIndexService::new();
    let models = ModelRuntimeManager::new();
    let mut options = empty_index_options(directory.path());
    service
        .index(&models, options.clone())
        .await
        .expect("initial index");
    let storage = open_fixture(directory.path(), &models);
    let file = storage.list_files().expect("files").remove(0);
    storage
        .mark_file_failed(&file, "permanent fixture failure")
        .expect("failed file");
    storage.close().expect("close fixture writer");
    let before = snapshot(&directory.path().join(".zvec-grep"));
    options.changes = vec![WorkspaceChange::DeletePrefix(PathBuf::from("build"))];
    let result = service
        .index(&models, options)
        .await
        .expect("unrelated scoped pass");
    assert_eq!(result.files_pending, 0);
    assert_eq!(service.writable_store_opens.load(Ordering::Relaxed), 1);
    assert!(
        snapshot(&directory.path().join(".zvec-grep")) == before,
        "failed file was retried outside its scope"
    );
    models.close();
}
