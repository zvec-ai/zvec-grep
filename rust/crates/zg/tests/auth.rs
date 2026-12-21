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
            "--embedding",
            "qwen/text-embedding-v4",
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
    assert!(status.contains("  Target      qwen/text-embedding-v4\n"));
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
    assert_eq!(value[0]["username"], "zg-auth-test-user");
    assert!(
        fs::read_dir(fixture.state.path())
            .expect("user home")
            .next()
            .is_none()
    );
    value[0]["scope"] = "once".into();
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
fn remembered_model_grants_coexist_and_remain_scoped_to_each_destination() {
    let fixture = Fixture::new();
    fs::write(fixture.root.path().join("guide.txt"), "pending document").expect("document");
    fixture.grant();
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
    ]);
    fixture.grant();
    let path = fixture.root.path().join(".zvec-grep/authorization.json");
    let grants: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).expect("grants")).expect("grant list");
    assert_eq!(grants.as_array().expect("two destinations").len(), 2);
    for model in ["qwen/text-embedding-v4", "qwen/qwen3-vl-embedding"] {
        let status = fixture.success(&["--auth", "status"]);
        assert!(status.contains(model));
        let output = fixture.run(&["--index", "--mode", "direct", "--embedding", model]);
        assert!(String::from_utf8_lossy(&output.stderr).contains("requires an API key"));
    }
    assert_eq!(
        fixture.success(&["--auth", "revoke"]),
        "Revoked 2 Remote Embedding Workspace grant(s).\n",
    );
    assert!(
        fixture
            .success(&["--auth", "status"])
            .contains("not authorized")
    );
}

#[test]
fn image_consent_is_explicit_and_visible_in_workspace_status() {
    let fixture = Fixture::new();
    let grant = |model| {
        fixture.success(&[
            "--auth",
            "grant",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
            "--embedding",
            model,
        ])
    };
    let status = || fixture.success(&["--auth", "status", "--color", "never"]);
    grant("qwen/qwen3-vl-embedding");
    assert!(status().contains("Target      qwen/qwen3-vl-embedding"));
    grant("image=qwen/qwen3-vl-embedding");
    assert!(status().contains("Target      image=qwen/qwen3-vl-embedding"));
    grant("qwen/qwen3-vl-embedding");
    assert!(!status().contains("image="));
    assert_eq!(
        fixture.success(&["--auth", "revoke"]),
        "Revoked 1 Remote Embedding Workspace grant(s).\n",
    );
}

#[test]
fn indexing_requires_matching_consent_before_credentials_or_network() {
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
    assert!(String::from_utf8_lossy(&changed.stderr).contains("authorization required"));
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
fn rejects_unsupported_scope_capability_and_local_models() {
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
            "local/potion-code-16m-v2",
        ],
    ] {
        assert!(!fixture.run(&args).status.success());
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
    fixture.success(&[
        "--auth",
        "grant",
        "--capability",
        "embedding",
        "--scope",
        "workspace",
        "--embedding",
        "qwen/text-embedding-v4",
        "--endpoint",
        &endpoint,
    ]);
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
fn api_base_url_grants_match_resolved_index_endpoints() {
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
        fixture.success(&[
            "--auth",
            "grant",
            ".",
            "--capability",
            "embedding",
            "--scope",
            "workspace",
            "--embedding",
            model,
            "--endpoint",
            &base,
        ]);
        let grant: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.root.path().join(".zvec-grep/authorization.json"))
                .expect("authorization"),
        )
        .expect("grant list");
        assert_eq!(grant[0]["endpoint"], endpoint);

        // Force a real request so both spellings must match the grant.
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
            "--embedding",
            "qwen/text-embedding-v4",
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
            "--embedding",
            "qwen/text-embedding-v4",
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

    // Grant from a nested directory without --embedding/--endpoint to verify external manifest lookup.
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
    assert!(grant_out.contains("qwen/text-embedding-v4"), "{grant_out}");
    assert!(grant_out.contains("provider.test"), "{grant_out}");
    let reported_grant = grant_out
        .lines()
        .find_map(|line| line.strip_prefix("  Grant       "))
        .expect("grant storage path");
    assert_eq!(
        fs::canonicalize(reported_grant).expect("canonical grant path"),
        target.join("authorization.json"),
        "{grant_out}"
    );
    assert!(target.join("authorization.json").is_file());
    assert!(!fixture.root.path().join(".zvec-grep").exists());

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
            "--embedding",
            "qwen/text-embedding-v4",
            "--endpoint",
            "https://provider.test/embeddings",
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
