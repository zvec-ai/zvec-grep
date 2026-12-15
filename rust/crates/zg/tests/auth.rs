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
            .env_remove("ZVEC_GREP_EMBEDDING")
            .env_remove("ZVEC_GREP_ENDPOINT")
            .env_remove("ZVEC_GREP_API_KEY")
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
fn indexing_requires_matching_consent_before_credentials_or_network() {
    let fixture = Fixture::new();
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
        "--api-key",
        "test-key",
    ];
    assert!(String::from_utf8_lossy(&fixture.run(&args).stderr).contains("authorization required"));
    fixture.grant();
    // An empty workspace initializes the remote runtime without sending content.
    fixture.success(&args);
    let search = ["--mode", "server", "--vector", "needle", "--refresh", "off"];
    fixture.success(&["--index", "--mode", "server"]);
    fixture.success(&["--auth", "revoke"]);
    assert!(
        String::from_utf8_lossy(&fixture.run(&search).stderr).contains("authorization required")
    );
    assert!(String::from_utf8_lossy(&fixture.run(&args).stderr).contains("authorization required"));
    fixture.success(&[
        "--index",
        "--mode",
        "server",
        "--embedding",
        "qwen/text-embedding-v4",
        "--api-key",
        "test-key",
        "--allow-remote",
    ]);
    assert!(
        fixture
            .success(&["--auth", "status"])
            .contains("not authorized")
    );
    assert!(String::from_utf8_lossy(&fixture.run(&args).stderr).contains("authorization required"));
}

#[test]
fn api_base_url_grants_match_resolved_index_endpoints() {
    let model = "qwen/qwen3.7-text-embedding";
    let base = "https://example.test/compatible-mode/v1/";
    let endpoint = "https://example.test/compatible-mode/v1/embeddings";
    for mode in ["direct", "server"] {
        let fixture = Fixture::new();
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
            base,
        ]);
        let grant: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.root.path().join(".zvec-grep/authorization.json"))
                .expect("authorization"),
        )
        .expect("grant list");
        assert_eq!(grant[0]["endpoint"], endpoint);

        // Empty workspaces resolve and persist the runtime without network I/O.
        // Both spellings must reuse the grant for the actual request URL.
        for requested in [base, endpoint] {
            fixture.success(&[
                "--index",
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
                    let body_bytes = header_end.map_or(&[][..], |end| {
                        &req[end..req.len().min(end + content_len)]
                    });
                    let body: serde_json::Value =
                        serde_json::from_slice(body_bytes).unwrap_or_default();
                    let dim = usize::try_from(
                        body["parameters"]["dimension"].as_u64().unwrap_or(1024),
                    )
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
    fs::write(fixture.root.path().join("uncertain_formula.docx"), &uncertain_docx)
        .expect("write uncertain");
    let denied_uncertain = fixture.run(&["--index", "--mode", "direct", "--api-key", "test-key"]);
    assert!(
        !denied_uncertain.status.success(),
        "S02-R3: Uncertain oversized DOCX with formula must be blocked by runtime media gate!"
    );
    let stderr_uncertain = String::from_utf8_lossy(&denied_uncertain.stderr);
    assert!(
        stderr_uncertain.contains("document_media") || stderr_uncertain.contains("--allow-remote-media"),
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
