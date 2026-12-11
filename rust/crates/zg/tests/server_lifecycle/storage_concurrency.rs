use super::*;

struct Build(Option<Child>);

impl Drop for Build {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn direct_and_server_builds_arbitrate_external_storage_at_publication() -> Result<(), Box<dyn Error>>
{
    let _permit = server_test_permit();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_zg"));
    let home = TempDir::new()?;
    let source = TempDir::new()?;
    let storage = TempDir::new()?;
    let configure = |command: &mut Command| {
        command
            .env("HOME", home.path())
            .env("USERPROFILE", home.path());
        for key in [
            "ZVEC_GREP_EMBEDDING",
            "ZVEC_GREP_ENDPOINT",
            "ZVEC_GREP_DEVICE",
        ] {
            command.env_remove(key);
        }
    };
    let (mut server, _) = start_server(&binary, &home, "full", None, configure)?;
    let config = home.path().join(".zvec-grep/config.json");
    std::fs::create_dir_all(config.parent().ok_or("config parent")?.join("locks"))?;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(config.parent().ok_or("config parent")?.join("locks/config"))?;
    lock.lock()?;
    let mut builds = Vec::new();
    for mode in ["direct", "server"] {
        let target = storage.path().join(mode);
        let mut command = Command::new(&binary);
        configure(&mut command);
        let child = command
            .current_dir(source.path())
            .args(["--index", "--mode", mode, "--home"])
            .arg(home.path())
            .arg("--index-dir")
            .arg(&target)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        builds.push((target, Build(Some(child))));
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while !builds
        .iter()
        .all(|(target, _)| target.join("temp/new").is_dir())
    {
        assert!(
            Instant::now() < deadline,
            "both modes must stage before registration"
        );
        for (_, build) in &mut builds {
            if build.0.as_mut().ok_or("build")?.try_wait()?.is_some() {
                let output = build.0.take().ok_or("build")?.wait_with_output()?;
                panic!(
                    "build exited before publication: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!config.exists());
    drop(lock);
    let mut successful = Vec::new();
    for (target, mut build) in builds {
        let output = build.0.take().ok_or("build")?.wait_with_output()?;
        if output.status.success() {
            assert!(target.join("manifest.json").is_file());
            successful.push(target);
        } else {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("Drop the existing index"),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!target.join("manifest.json").exists());
            assert!(!target.join("temp/build.json").exists());
        }
    }
    assert_eq!(successful.len(), 1);
    let config: serde_json::Value = serde_json::from_slice(&std::fs::read(config)?)?;
    assert_eq!(
        config["workspaceStorage"][source.path().canonicalize()?.to_str().ok_or("root")?],
        json!(successful[0].canonicalize()?)
    );
    assert!(!source.path().join(".zvec-grep").exists());
    assert!(
        !home
            .path()
            .join(".zvec-grep/locks/workspace-locations")
            .exists()
    );
    assert_command_success(&server.stop()?);
    Ok(())
}
