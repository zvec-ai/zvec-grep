#[path = "support/embedding.rs"]
mod embedding;

use std::{
    fs,
    process::{Command, Output},
};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    state: TempDir,
}
impl Fixture {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("authorization test fixture operation"),
            state: tempfile::tempdir().expect("authorization test fixture operation"),
        }
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zg"));
        command
            .current_dir(self.root.path())
            .env("HOME", self.state.path())
            .env("USERPROFILE", self.state.path())
            .env("ZVEC_GREP_HOME", self.state.path())
            .env("USER", "zg-auth-test-user")
            .env("USERNAME", "zg-auth-test-user")
            .env_remove("ZVEC_GREP_MODE")
            .env_remove("ZVEC_GREP_EMBEDDING")
            .env_remove("ZVEC_GREP_DEVICE")
            .env_remove("ZVEC_GREP_ENDPOINT")
            .env_remove("ZVEC_GREP_API_KEY")
            .env_remove("ZVEC_GREP_MODEL_CACHE")
            .env_remove("DASHSCOPE_API_KEY")
            .env_remove("QWEN_API_KEY")
            .args(args);
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command(args)
            .output()
            .expect("authorization test fixture operation")
    }
    fn success(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("authorization test fixture operation")
    }
    fn grant(&self) {
        self.success(&[
            "--auth",
            "grant",
            ".",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
        ]);
    }
}

struct Stop<'a>(&'a Fixture);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.run(&["--server", "off"]);
    }
}

#[test]
fn grants_are_workspace_local_scoped_and_revocable_without_remote_requests() {
    let fixture = Fixture::new();
    let missing = fixture.success(&["--auth", "status", "--color", "never"]);
    assert!(missing.starts_with("○ Remote Embedding is not authorized\n  "));
    assert!(
        missing.contains("\n\nRun\n  zg --auth grant --capability embedding --scope workspace\n")
    );
    assert!(!missing.contains("\x1b["));
    assert!(!fixture.root.path().join(".zvec-grep").exists());
    fixture.grant();
    let status = fixture.success(&["--auth", "status", ".", "--color", "never"]);
    assert!(status.starts_with("✓ Remote Embedding is authorized\n  "));
    assert!(status.contains("\n\nAuthorization\n  Scope       Workspace\n"));
    assert!(status.contains("  Target      All remote embedding models and endpoints\n"));
    assert!(status.contains("Queries, text, code and images, including future watcher updates"));
    assert!(status.contains("\n\nStorage\n  Grant       "));
    assert!(!status.contains("https://") && !status.contains("\x1b["));
    assert!(
        !fixture
            .root
            .path()
            .join(".zvec-grep/manifest.json")
            .exists()
    );
    let path = fixture.root.path().join(".zvec-grep/authorization.json");
    let original = fs::read(&path).expect("authorization test fixture operation");
    let styled = fixture.success(&["--auth", "--color", "always", "status"]);
    assert!(styled.contains("\x1b[32m✓ Remote Embedding is authorized\x1b[0m"));
    assert!(styled.contains("\n\nAuthorization\n"));
    assert!(!styled.contains("\x1b[1mAuthorization"));
    let plain = fixture.success(&["--auth", "status", "--color", "never"]);
    assert!(!plain.contains("\x1b["));
    assert_eq!(fs::read(&path).expect("unchanged grants"), original);
    let other = Fixture::new();
    fs::create_dir_all(other.root.path().join(".zvec-grep"))
        .expect("authorization test fixture operation");
    fs::write(
        other.root.path().join(".zvec-grep/authorization.json"),
        &original,
    )
    .expect("authorization test fixture operation");
    assert!(
        other
            .success(&["--auth", "status"])
            .contains("not authorized")
    );
    let mut value: serde_json::Value =
        serde_json::from_slice(&original).expect("authorization test fixture operation");
    assert_eq!(value["version"], 2);
    assert_eq!(value["username"], "zg-auth-test-user");
    assert!(value.get("model").is_none());
    assert!(value.get("endpoint").is_none());
    assert!(
        fs::read_dir(fixture.state.path())
            .expect("user home")
            .next()
            .is_none()
    );
    value["scope"] = "once".into();
    fs::write(
        &path,
        serde_json::to_vec(&value).expect("authorization test fixture operation"),
    )
    .expect("authorization test fixture operation");
    assert!(!fixture.run(&["--auth", "status"]).status.success());
    assert_eq!(
        fixture.success(&["--auth", "revoke"]),
        "Revoked 1 Remote Embedding Workspace grant(s).\n",
    );
    assert_eq!(
        fixture.success(&["--auth", "revoke"]),
        "No Remote Embedding Workspace grants found.\n",
    );
    assert!(
        fixture
            .success(&["--auth", "status"])
            .contains("not authorized")
    );
}

#[test]
fn malformed_grants_can_be_revoked_without_claiming_a_record_count() {
    let fixture = Fixture::new();
    let home = fixture.root.path().join(".zvec-grep");
    fs::create_dir(&home).expect("authorization directory");
    let path = home.join("authorization.json");
    fs::write(&path, "{malformed authorization").expect("malformed grant fixture");
    assert!(!fixture.run(&["--auth", "status"]).status.success());
    assert_eq!(
        fixture.success(&["--auth", "revoke"]),
        "Removed Remote Embedding Workspace authorization.\n",
    );
    assert!(!path.exists());
    assert_eq!(
        fixture.success(&["--auth", "revoke"]),
        "No Remote Embedding Workspace grants found.\n",
    );
}

#[test]
fn one_workspace_grant_covers_model_and_endpoint_changes() {
    let fixture = Fixture::new();
    fs::write(fixture.root.path().join("guide.txt"), "pending document").expect("document");
    fixture.grant();
    fixture.grant();
    for model in ["qwen/text-embedding-v4", "qwen/qwen3.7-text-embedding"] {
        let provider = embedding::EmbeddingServer::start().expect("embedding provider");
        let endpoint = format!("http://{}/embeddings", provider.address);
        fixture.success(&[
            "--index",
            "--mode",
            "direct",
            "--rebuild",
            "--embedding",
            model,
            "--endpoint",
            &endpoint,
            "--api-key",
            "test-key",
        ]);
        assert_eq!(
            provider.requests.load(std::sync::atomic::Ordering::Acquire),
            1
        );
    }
    assert_eq!(
        fixture.success(&["--auth", "revoke"]),
        "Revoked 1 Remote Embedding Workspace grant(s).\n",
    );
    assert!(
        fixture
            .success(&["--auth", "status"])
            .contains("not authorized")
    );
}

#[test]
fn rebuilding_a_v2_index_requires_fresh_consent_even_for_the_same_destination() {
    let fixture = Fixture::new();
    let provider = embedding::EmbeddingServer::start().expect("embedding provider");
    let endpoint = format!("http://{}/embeddings", provider.address);
    let args = [
        "--index",
        "--mode",
        "direct",
        "--rebuild",
        "--embedding",
        "qwen/text-embedding-v4",
        "--endpoint",
        &endpoint,
        "--api-key",
        "test-key",
    ];
    fixture.success(&args);
    fs::write(fixture.root.path().join("guide.txt"), "pending document").expect("document");
    let home = fixture.root.path().join(".zvec-grep");
    let manifest = home.join("manifest.json");
    let mut saved: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).expect("manifest")).expect("JSON");
    saved["indexVersion"] = 2.into();
    let v2 = serde_json::to_vec(&saved).expect("v2 manifest");
    fs::write(&manifest, &v2).expect("v2 manifest");
    let path = home.join("authorization.json");
    let original = serde_json::to_vec(&serde_json::json!([{
        "version": 1,
        "root": fs::canonicalize(fixture.root.path()).expect("root"),
        "username": "zg-auth-test-user",
        "capability": "embedding",
        "scope": "workspace",
        "model": "qwen/text-embedding-v4",
        "endpoint": endpoint
    }]))
    .expect("old grant");
    fs::write(&path, &original).expect("authorization");
    assert!(
        fixture
            .success(&["--auth", "status"])
            .contains("not authorized")
    );
    let denied = fixture.run(&args);
    assert!(!denied.status.success());
    let message = String::from_utf8_lossy(&denied.stderr);
    assert!(message.contains("authorization required"), "{message}");
    assert_eq!(
        provider.requests.load(std::sync::atomic::Ordering::Acquire),
        0
    );
    assert_eq!(fs::read(&manifest).expect("unchanged manifest"), v2);
    assert_eq!(fs::read(&path).expect("unchanged grant"), original);
    fixture.grant();
    fixture.success(&args);
    assert_eq!(
        provider.requests.load(std::sync::atomic::Ordering::Acquire),
        1
    );
    let rebuilt: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).expect("manifest")).expect("JSON");
    assert_eq!(rebuilt["indexVersion"], 4);
    assert!(
        fixture
            .success(&["--auth", "status"])
            .contains("is authorized")
    );
}

#[test]
fn indexing_requires_consent_before_credentials_or_network() {
    let fixture = Fixture::new();
    fs::write(fixture.root.path().join("guide.txt"), "pending document").expect("document");
    let args = [
        "--index",
        "--mode",
        "direct",
        "--embedding",
        "qwen/text-embedding-v4",
    ];
    let denied = fixture.run(&args);
    assert!(String::from_utf8_lossy(&denied.stderr).contains("authorization required"));
    fixture.grant();
    let approved = fixture.run(&args);
    assert!(String::from_utf8_lossy(&approved.stderr).contains("requires an API key"));
    let changed = fixture.run(&[
        "--index",
        "--mode",
        "direct",
        "--embedding",
        "qwen/text-embedding-v4",
        "--endpoint",
        "https://example.test/embeddings",
    ]);
    assert!(String::from_utf8_lossy(&changed.stderr).contains("requires an API key"));
    fixture.success(&["--auth", "revoke"]);
    let once = fixture.run(&[
        "--index",
        "--mode",
        "direct",
        "--embedding",
        "qwen/text-embedding-v4",
        "--allow-remote",
    ]);
    assert!(String::from_utf8_lossy(&once.stderr).contains("requires an API key"));
    assert!(
        fixture
            .success(&["--auth", "status"])
            .contains("not authorized")
    );
    assert!(String::from_utf8_lossy(&fixture.run(&args).stderr).contains("authorization required"));
}

#[test]
fn rejects_unsupported_scope_capability_and_incomplete_destinations() {
    let fixture = Fixture::new();
    for args in [
        vec![
            "--auth",
            "grant",
            "--capability",
            "embedding",
            "--scope",
            "once",
        ],
        vec![
            "--auth",
            "grant",
            "--capability",
            "other",
            "--scope",
            "workspace",
        ],
        vec![
            "--auth",
            "grant",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
            "--embedding",
            "qwen/text-embedding-v4",
        ],
        vec![
            "--auth",
            "grant",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
            "--endpoint",
            "https://example.test/embeddings",
        ],
    ] {
        assert!(!fixture.run(&args).status.success());
        assert!(
            !fixture
                .root
                .path()
                .join(".zvec-grep/authorization.json")
                .exists()
        );
    }
    assert!(
        fs::read_dir(fixture.state.path())
            .expect("user home")
            .next()
            .is_none()
    );
}

#[test]
fn resident_server_observes_grant_and_revoke_without_restart() {
    let fixture = Fixture::new();
    let provider = embedding::EmbeddingServer::start().expect("embedding provider");
    let endpoint = format!("http://{}/embeddings", provider.address);
    let requests = || provider.requests.load(std::sync::atomic::Ordering::Acquire);
    fs::write(fixture.root.path().join("sample.txt"), "needle").expect("document");
    let socket =
        std::net::TcpListener::bind("127.0.0.1:0").expect("authorization test fixture operation");
    let address = socket
        .local_addr()
        .expect("authorization test fixture operation")
        .to_string();
    drop(socket);
    let _stop = Stop(&fixture);
    fixture.success(&["--server", "on", "--listen", &address]);
    let args = [
        "--index",
        "--mode",
        "server",
        "--embedding",
        "qwen/text-embedding-v4",
        "--endpoint",
        &endpoint,
        "--api-key",
        "test-key",
    ];
    assert!(String::from_utf8_lossy(&fixture.run(&args).stderr).contains("authorization required"));
    assert_eq!(requests(), 0);
    fixture.grant();
    fixture.success(&args);
    assert_eq!(requests(), 1);
    let search = ["--mode", "server", "--vector", "needle", "--refresh", "off"];
    fixture.success(&["--index", "--mode", "server"]);
    fixture.success(&["--auth", "revoke"]);
    // An unchanged index needs no provider calls, even after revocation.
    fixture.success(&args);
    assert!(
        String::from_utf8_lossy(&fixture.run(&search).stderr).contains("authorization required")
    );
    let rebuild = ["--index", "--mode", "server", "--rebuild"];
    assert!(
        String::from_utf8_lossy(&fixture.run(&rebuild).stderr).contains("authorization required")
    );
    assert_eq!(requests(), 1);
    fixture.success(&[rebuild.as_slice(), &["--allow-remote"]].concat());
    assert_eq!(requests(), 2);
    assert!(
        fixture
            .success(&["--auth", "status"])
            .contains("not authorized")
    );
    assert!(
        String::from_utf8_lossy(&fixture.run(&rebuild).stderr).contains("authorization required")
    );
}

#[test]
fn workspace_grants_cover_resolved_api_base_urls() {
    let model = "qwen/qwen3.7-text-embedding";
    for mode in ["direct", "server"] {
        let provider = embedding::EmbeddingServer::start().expect("embedding provider");
        let base = format!("http://{}/compatible-mode/v1/", provider.address);
        let endpoint = format!("{base}embeddings");
        let fixture = Fixture::new();
        fs::write(fixture.root.path().join("guide.txt"), "pending document").expect("document");
        let _stop = Stop(&fixture);
        if mode == "server" {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("available port");
            let address = listener.local_addr().expect("address").to_string();
            drop(listener);
            fixture.success(&["--server", "on", "--listen", &address]);
        }
        fixture.grant();
        // Force a real request for both spellings of the endpoint.
        for requested in [&base, &endpoint] {
            fixture.success(&[
                "--index",
                "--rebuild",
                "--mode",
                mode,
                "--embedding",
                model,
                "--endpoint",
                requested,
                "--api-key",
                "test-key",
            ]);
            let manifest: serde_json::Value = serde_json::from_slice(
                &fs::read(fixture.root.path().join(".zvec-grep/manifest.json")).expect("manifest"),
            )
            .expect("workspace manifest");
            assert_eq!(
                manifest["index"]["descriptor"]["embeddingConfigs"][model]["endpoint"],
                endpoint
            );
        }
        assert_eq!(
            provider.requests.load(std::sync::atomic::Ordering::Acquire),
            2
        );
    }
}

#[test]
fn changed_user_requires_consent_without_blocking_reauthorization() {
    let fixture = Fixture::new();
    fixture.grant();
    let grant_path = fixture.root.path().join(".zvec-grep/authorization.json");
    let original = fs::read(&grant_path).expect("original grant");
    let status = fixture
        .command(&["--auth", "status"])
        .env("USER", "another-user")
        .env("USERNAME", "another-user")
        .output()
        .expect("status for another user");
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("not authorized"));
    assert_eq!(fs::read(&grant_path).expect("unchanged grant"), original);

    let granted = fixture
        .command(&[
            "--auth",
            "grant",
            ".",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
        ])
        .env("USER", "another-user")
        .env("USERNAME", "another-user")
        .output()
        .expect("grant for another user");
    assert!(
        granted.status.success(),
        "{}",
        String::from_utf8_lossy(&granted.stderr)
    );
    let status = fixture
        .command(&["--auth", "status"])
        .env("USER", "another-user")
        .env("USERNAME", "another-user")
        .output()
        .expect("status after reauthorization");
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("is authorized"));
    assert!(
        fixture
            .success(&["--auth", "status"])
            .contains("not authorized")
    );
}

#[test]
fn matching_path_and_username_reuse_grants_without_user_home_state() {
    let fixture = Fixture::new();
    fixture.grant();
    let other_home = tempfile::tempdir().expect("another user home");
    let grant_path = fixture.root.path().join(".zvec-grep/authorization.json");
    let original = fs::read(&grant_path).expect("original grant");
    let status = fixture
        .command(&["--auth", "status"])
        .env("HOME", other_home.path())
        .env("USERPROFILE", other_home.path())
        .env("ZVEC_GREP_HOME", other_home.path())
        .output()
        .expect("status in another home");
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("is authorized"));
    assert_eq!(fs::read(&grant_path).expect("unchanged grant"), original);
    for home in [fixture.state.path(), other_home.path()] {
        assert!(fs::read_dir(home).expect("user home").next().is_none());
    }
}

#[test]
fn missing_username_requires_explicit_single_request_authorization() {
    let fixture = Fixture::new();
    fs::write(fixture.root.path().join("guide.txt"), "pending document").expect("document");
    fixture.grant();
    let grant_path = fixture.root.path().join(".zvec-grep/authorization.json");
    let original = fs::read(&grant_path).expect("original grant");
    let status = fixture
        .command(&["--auth", "status"])
        .env_remove("USER")
        .env_remove("USERNAME")
        .output()
        .expect("status without username");
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("not authorized"));
    let denied = fixture
        .command(&[
            "--auth",
            "grant",
            ".",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
        ])
        .env_remove("USER")
        .env_remove("USERNAME")
        .output()
        .expect("grant without username");
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("--allow-remote"));
    let once = fixture
        .command(&[
            "--index",
            "--mode",
            "direct",
            "--embedding",
            "qwen/text-embedding-v4",
            "--allow-remote",
        ])
        .env_remove("USER")
        .env_remove("USERNAME")
        .output()
        .expect("single request without username");
    assert!(String::from_utf8_lossy(&once.stderr).contains("requires an API key"));
    assert_eq!(fs::read(&grant_path).expect("unchanged grant"), original);
}

#[test]
fn external_storage_auth_grant_status_and_revoke_use_registered_index_dir() {
    let fixture = Fixture::new();
    let storage = tempfile::tempdir().expect("external storage");
    let target = storage.path().join("external-index");
    let nested = fixture.root.path().join("src/nested");
    fs::create_dir_all(&nested).expect("nested directory");

    // Empty workspace indexes without remote requests while saving the remote model in manifest.json.
    fixture.success(&[
        "--index",
        "--mode",
        "direct",
        "--index-dir",
        target.to_str().expect("UTF-8 target"),
        "--embedding",
        "qwen/text-embedding-v4",
        "--endpoint",
        "https://provider.test/embeddings",
        "--api-key",
        "test-secret-key",
        "--allow-remote",
    ]);
    let target = fs::canonicalize(&target).expect("canonical external storage");
    assert!(!fixture.root.path().join(".zvec-grep").exists());

    let before = fixture.success(&["--auth", "status", "--color", "never"]);
    assert!(before.contains("not authorized"), "{before}");
    assert!(!fixture.root.path().join(".zvec-grep").exists());

    // Grant from a nested directory to verify external storage lookup.
    let grant = fixture
        .command(&[
            "--auth",
            "grant",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
            "--color",
            "never",
        ])
        .current_dir(&nested)
        .output()
        .expect("grant in nested dir");
    assert!(
        grant.status.success(),
        "{}",
        String::from_utf8_lossy(&grant.stderr)
    );
    let grant_out = String::from_utf8(grant.stdout).expect("UTF-8 grant output");
    assert!(grant_out.contains("is authorized"), "{grant_out}");
    assert!(
        grant_out.contains("All remote embedding models and endpoints"),
        "{grant_out}"
    );
    let reported_grant = grant_out
        .lines()
        .find_map(|line| line.strip_prefix("  Grant       "))
        .expect("grant storage path");
    assert_eq!(
        fs::canonicalize(reported_grant).expect("canonical grant path"),
        target.join("authorization.json"),
        "{grant_out}"
    );
    // Subsequent indexing without --allow-remote uses the persisted external grant.
    fixture.success(&["--index", "--mode", "direct"]);

    // Status and revoke from the nested directory also target the external storage.
    let status = fixture
        .command(&["--auth", "status", "--color", "never"])
        .current_dir(&nested)
        .output()
        .expect("status in nested dir");
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(String::from_utf8_lossy(&status.stdout).contains("is authorized"));

    let revoke = fixture
        .command(&["--auth", "revoke"])
        .current_dir(&nested)
        .output()
        .expect("revoke in nested dir");
    assert!(
        revoke.status.success(),
        "{}",
        String::from_utf8_lossy(&revoke.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&revoke.stdout),
        "Revoked 1 Remote Embedding Workspace grant(s).\n"
    );
    assert!(!target.join("authorization.json").exists());
    assert!(!fixture.root.path().join(".zvec-grep").exists());
    assert!(
        fixture
            .success(&["--auth", "status", "--color", "never"])
            .contains("not authorized")
    );

    // Revoking must block subsequent non-interactive remote indexing without --allow-remote.
    fs::write(nested.join("guide.txt"), "pending document").expect("document");
    let denied = fixture.run(&["--index", "--mode", "direct"]);
    assert!(!denied.status.success());
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("Remote embedding authorization"),
        "{}",
        String::from_utf8_lossy(&denied.stderr)
    );
}

#[test]
fn empty_registered_external_child_isolates_parent_grants_and_drop_clears_external_auth() {
    let fixture = Fixture::new();
    fixture.grant();
    let parent_grant = fixture.root.path().join(".zvec-grep/authorization.json");
    assert!(parent_grant.is_file());

    let child = fixture.root.path().join("child");
    let child_nested = child.join("sub");
    fs::create_dir_all(&child_nested).expect("child workspace");
    let storage = tempfile::tempdir().expect("external storage");
    let child_storage = storage.path().join("child-empty-index");
    fs::create_dir(&child_storage).expect("empty registered external dir");

    let canonical_child = fs::canonicalize(&child).expect("canonical child");
    let canonical_storage = fs::canonicalize(&child_storage).expect("canonical storage");
    let config_dir = fixture.state.path().join(".zvec-grep");
    fs::create_dir_all(&config_dir).expect("config dir");
    fs::write(
        config_dir.join("config.json"),
        serde_json::json!({
            "version": 1,
            "workspaceStorage": {
                canonical_child.to_str().expect("UTF-8 child"): canonical_storage.to_str().expect("UTF-8 storage")
            }
        })
        .to_string(),
    )
    .expect("register empty external child");

    // An empty registered external child must not inherit or revoke the parent workspace's grant.
    let status = fixture
        .command(&["--auth", "status", "--color", "never"])
        .current_dir(&child_nested)
        .output()
        .expect("child status");
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("not authorized"));

    let revoke = fixture
        .command(&["--auth", "revoke"])
        .current_dir(&child_nested)
        .output()
        .expect("child revoke");
    assert!(revoke.status.success());
    assert_eq!(
        String::from_utf8_lossy(&revoke.stdout),
        "No Remote Embedding Workspace grants found.\n"
    );
    assert!(parent_grant.is_file(), "parent grant must remain intact");

    // Granting in the empty registered child writes to its external directory, never the source.
    let grant = fixture
        .command(&[
            "--auth",
            "grant",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
        ])
        .current_dir(&child_nested)
        .output()
        .expect("child grant");
    assert!(
        grant.status.success(),
        "{}",
        String::from_utf8_lossy(&grant.stderr)
    );
    assert!(canonical_storage.join("authorization.json").is_file());
    assert!(!child.join(".zvec-grep").exists());

    // Dropping the external workspace clears its external authorization.json so it cannot linger
    // or block another workspace from reusing the directory.
    assert_drop_clears_and_reuses_external_storage(
        &fixture,
        &child,
        &canonical_storage,
        &parent_grant,
    );
}

fn assert_drop_clears_and_reuses_external_storage(
    fixture: &Fixture,
    child: &std::path::Path,
    canonical_storage: &std::path::Path,
    parent_grant: &std::path::Path,
) {
    let drop_out = fixture
        .command(&["--index", "--drop", "--mode", "direct"])
        .current_dir(child)
        .output()
        .expect("drop external child");
    assert!(
        drop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drop_out.stderr)
    );
    assert!(!canonical_storage.join("authorization.json").exists());
    assert!(parent_grant.is_file(), "parent grant must remain intact");

    // Reusing the same unregistered directory for the same root must not resurrect old consent,
    // and its error must not suggest `zg --auth grant`.
    fs::write(child.join("guide.txt"), "pending document").expect("document");
    let denied = fixture
        .command(&[
            "--index",
            "--mode",
            "direct",
            "--index-dir",
            canonical_storage.to_str().expect("UTF-8 storage"),
            "--embedding",
            "qwen/text-embedding-v4",
            "--endpoint",
            "https://provider.test/embeddings",
            "--api-key",
            "test-secret-key",
        ])
        .current_dir(child)
        .output()
        .expect("unregistered external build without consent");
    assert!(!denied.status.success());
    let stderr = String::from_utf8_lossy(&denied.stderr);
    assert!(
        stderr.contains("--allow-remote") && !stderr.contains("zg --auth grant"),
        "{stderr}"
    );

    // Another workspace (e.g. after rename) can now cleanly reuse the dropped external directory.
    let renamed = tempfile::tempdir().expect("renamed workspace");
    let reuse = fixture
        .command(&[
            "--index",
            "--mode",
            "direct",
            "--index-dir",
            canonical_storage.to_str().expect("UTF-8 storage"),
        ])
        .current_dir(renamed.path())
        .output()
        .expect("reuse dropped external storage");
    assert!(
        reuse.status.success(),
        "{}",
        String::from_utf8_lossy(&reuse.stderr)
    );
    assert!(canonical_storage.join("manifest.json").is_file());
}

fn cli_crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn cli_adler32(bytes: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in bytes {
        s1 = (s1 + u32::from(b)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    (s2 << 16) | s1
}

fn cli_four_color_png_16x16() -> Vec<u8> {
    let mut raw = Vec::with_capacity(16 * (1 + 16 * 3));
    for y in 0..16u8 {
        raw.push(0);
        for x in 0..16u8 {
            let rgb = match (x < 8, y < 8) {
                (true, true) => [220, 40, 40],
                (false, true) => [40, 200, 40],
                (true, false) => [40, 80, 220],
                (false, false) => [230, 200, 30],
            };
            raw.extend_from_slice(&rgb);
        }
    }
    let mut zlib = Vec::with_capacity(2 + 5 + raw.len() + 4);
    zlib.extend_from_slice(&[0x78, 0x01, 0x01]);
    let len = u16::try_from(raw.len()).expect("raw len");
    zlib.extend_from_slice(&len.to_le_bytes());
    zlib.extend_from_slice(&(!len).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&cli_adler32(&raw).to_be_bytes());
    let write_chunk = |out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]| {
        out.extend_from_slice(&u32::try_from(data.len()).expect("len").to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(data);
        let mut crc_in = Vec::with_capacity(4 + data.len());
        crc_in.extend_from_slice(tag);
        crc_in.extend_from_slice(data);
        out.extend_from_slice(&cli_crc32_ieee(&crc_in).to_be_bytes());
    };
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&16u32.to_be_bytes());
    ihdr.extend_from_slice(&16u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    write_chunk(&mut png, b"IHDR", &ihdr);
    write_chunk(&mut png, b"IDAT", &zlib);
    write_chunk(&mut png, b"IEND", &[]);
    png
}

fn cli_build_store_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, data) in entries {
        let offset = u32::try_from(out.len()).expect("offset");
        let crc = cli_crc32_ieee(data);
        let size = u32::try_from(data.len()).expect("size");
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).expect("name len");

        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&size.to_le_bytes());
        cd.extend_from_slice(&size.to_le_bytes());
        cd.extend_from_slice(&name_len.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }
    let cd_offset = u32::try_from(out.len()).expect("cd offset");
    let cd_size = u32::try_from(cd.len()).expect("cd size");
    let count = u16::try_from(entries.len()).expect("count");
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
#[allow(clippy::too_many_lines)]
fn s02_r3_cli_media_consent_preflight_runtime_gate_and_one_time_scope_independence() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    use std::time::Duration;

    let text_inputs = Arc::new(AtomicUsize::new(0));
    let image_inputs = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock qwen");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let endpoint = format!("http://{addr}/embeddings");

    let srv_text = Arc::clone(&text_inputs);
    let srv_image = Arc::clone(&image_inputs);
    let srv_stop = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        while !srv_stop.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut req = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    while let Ok(n) = stream.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&buf[..n]);
                        if header_end.is_none()
                            && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&req[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && req.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let body_bytes = header_end
                        .map_or(&[][..], |end| &req[end..req.len().min(end + content_len)]);
                    let body: serde_json::Value =
                        serde_json::from_slice(body_bytes).unwrap_or_default();
                    let dim =
                        usize::try_from(body["parameters"]["dimension"].as_u64().unwrap_or(1024))
                            .unwrap_or(1024);
                    let contents = body["input"]["contents"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    let embeddings: Vec<serde_json::Value> = contents
                        .iter()
                        .enumerate()
                        .map(|(idx, item)| {
                            if item.get("image").is_some() {
                                srv_image.fetch_add(1, Ordering::SeqCst);
                            } else {
                                srv_text.fetch_add(1, Ordering::SeqCst);
                            }
                            serde_json::json!({
                                "index": idx,
                                "embedding": vec![0.25f32; dim],
                            })
                        })
                        .collect();
                    let resp_body = serde_json::to_vec(&serde_json::json!({
                        "output": { "embeddings": embeddings }
                    }))
                    .expect("json");
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&resp_body);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let fixture = Fixture::new();
    let png = cli_four_color_png_16x16();
    let ct = br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
    let root_rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#;

    // 1. Pure-text DOCX mentioning "GeoMath" + unreferenced `word/media/unused.png` -> TextCode-only grant succeeds!
    let pure_docx = cli_build_store_zip(&[
        ("[Content_Types].xml", ct),
        ("_rels/.rels", root_rels),
        (
            "word/document.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>GeoMath plain prose only.</w:t></w:r></w:p></w:body></w:document>"#,
        ),
        ("word/media/unused.png", &png),
    ]);
    fs::write(fixture.root.path().join("pure.docx"), &pure_docx).expect("write pure");
    fixture.success(&[
        "--auth",
        "grant",
        ".",
        "--capability",
        "embedding",
        "--scope",
        "workspace",
        "--embedding",
        "qwen/qwen3-vl-embedding",
        "--endpoint",
        &endpoint,
    ]);
    let ok_pure = fixture.run(&[
        "--index",
        "--mode",
        "direct",
        "--embedding",
        "qwen/qwen3-vl-embedding",
        "--endpoint",
        &endpoint,
        "--api-key",
        "test-key",
    ]);
    assert!(
        ok_pure.status.success(),
        "S02-R3: pure-text GeoMath DOCX + unreferenced unused.png must succeed with TextCode-only grant: {}",
        String::from_utf8_lossy(&ok_pure.stderr)
    );
    assert!(text_inputs.load(Ordering::SeqCst) >= 1);
    assert_eq!(image_inputs.load(Ordering::SeqCst), 0);

    // 2. Oversized-XML `Uncertain` DOCX (>4 MiB XML with `<m:oMath>` at the end): preflight defers
    //    to runtime RemoteMediaAuthGate, which MUST reject with actionable document_media consent
    //    error and ZERO image uploads!
    let mut big_xml = String::with_capacity(4_300_000);
    big_xml.push_str(r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math"><w:body>"#);
    let pad_para = format!("<w:p><w:r><w:t>{}</w:t></w:r></w:p>", "P".repeat(4000));
    while big_xml.len() < 4_250_000 {
        big_xml.push_str(&pad_para);
    }
    big_xml.push_str("<w:p><m:oMathPara><m:oMath><m:r><m:t>E=m</m:t></m:r><m:sSup><m:e><m:r><m:t>c</m:t></m:r></m:e><m:sup><m:r><m:t>2</m:t></m:r></m:sup></m:sSup></m:oMath></m:oMathPara></w:p></w:body></w:document>");
    let uncertain_docx = cli_build_store_zip(&[
        ("[Content_Types].xml", ct),
        ("_rels/.rels", root_rels),
        ("word/document.xml", big_xml.as_bytes()),
    ]);
    fs::write(
        fixture.root.path().join("uncertain_formula.docx"),
        &uncertain_docx,
    )
    .expect("write uncertain");
    let denied_uncertain = fixture.run(&["--index", "--mode", "direct", "--api-key", "test-key"]);
    assert!(
        !denied_uncertain.status.success(),
        "S02-R3: Uncertain oversized DOCX with formula must be blocked by runtime media gate!"
    );
    let stderr_uncertain = String::from_utf8_lossy(&denied_uncertain.stderr);
    assert!(
        stderr_uncertain.contains("document_media")
            || stderr_uncertain.contains("--allow-remote-media"),
        "expected actionable document_media consent error, got: {stderr_uncertain}"
    );
    assert_eq!(
        image_inputs.load(Ordering::SeqCst),
        0,
        "S02-R3: ZERO image/formula payloads may upload when runtime media gate rejects!"
    );
    fs::remove_file(fixture.root.path().join("uncertain_formula.docx")).expect("rm uncertain");

    // 3. Add referenced embedded-image DOCX: without `--allow-remote-media`, CLI rejects with 0 image uploads;
    //    with `--allow-remote-media`, CLI succeeds and uploads image!
    let img_docx = cli_build_store_zip(&[
        ("[Content_Types].xml", ct),
        ("_rels/.rels", root_rels),
        (
            "word/_rels/document.xml.rels",
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/fig1.png"/></Relationships>"#,
        ),
        (
            "word/document.xml",
            br#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><w:body><w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="Fig1"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rIdImg1"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p></w:body></w:document>"#,
        ),
        ("word/media/fig1.png", &png),
    ]);
    fs::write(fixture.root.path().join("with_fig.docx"), &img_docx).expect("write fig");
    let denied_img = fixture.run(&["--index", "--mode", "direct", "--api-key", "test-key"]);
    assert!(!denied_img.status.success());
    assert_eq!(image_inputs.load(Ordering::SeqCst), 0);

    let ok_img = fixture.run(&[
        "--index",
        "--mode",
        "direct",
        "--api-key",
        "test-key",
        "--allow-remote-media",
    ]);
    assert!(
        ok_img.status.success(),
        "S02-R3: --allow-remote-media with persisted TextCode grant must succeed: {}",
        String::from_utf8_lossy(&ok_img.stderr)
    );
    assert!(image_inputs.load(Ordering::SeqCst) >= 1);

    // 4. Revoke grants: `--allow-remote-media` ALONE (without `--allow-remote`) MUST NOT authorize TextCode!
    fixture.success(&["--auth", "revoke"]);
    let before_text = text_inputs.load(Ordering::SeqCst);
    let before_img = image_inputs.load(Ordering::SeqCst);
    let denied_media_only = fixture.run(&[
        "--index",
        "--mode",
        "direct",
        "--rebuild",
        "--embedding",
        "qwen/qwen3-vl-embedding",
        "--endpoint",
        &endpoint,
        "--api-key",
        "test-key",
        "--allow-remote-media",
    ]);
    assert!(
        !denied_media_only.status.success(),
        "S02-R3: --allow-remote-media alone MUST NOT satisfy TextCode consent!"
    );
    assert_eq!(text_inputs.load(Ordering::SeqCst), before_text);
    assert_eq!(image_inputs.load(Ordering::SeqCst), before_img);

    stop.store(true, Ordering::Release);
    let _ = server.join();
}
