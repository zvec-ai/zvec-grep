use super::{Error, Repo, fs};
use zg_engine::{
    EngineError, ZvecGrep,
    api::definitions::{DefinitionOptions, DefinitionPreview, DefinitionSource},
};

fn request(repo: &Repo, symbol: &str) -> DefinitionOptions {
    DefinitionOptions {
        root: Some(repo.root.path().to_owned()),
        symbol: symbol.into(),
        revision: Some("HEAD".into()),
        ..DefinitionOptions::default()
    }
}

#[tokio::test]
async fn historical_definitions_match_the_clean_checkout() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    let engine = ZvecGrep::new();
    for name in ["a", "b", "c"] {
        fs::write(
            root.join(format!("{name}.rs")),
            format!(
                "// before\nfn target({name}: bool) {{\n{}}}\n",
                "    work();\n".repeat(28)
            ),
        )?;
    }
    repo.commit("base");
    repo.git(&["tag", "-a", "base", "-m", "annotated"]);
    let sha = String::from_utf8(repo.git(&["rev-parse", "HEAD"]).stdout)?;
    let checkout = repo.user.path().join("checkout");
    repo.git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        checkout.to_str().expect("checkout path"),
        "HEAD",
    ]);
    fs::rename(root.join("a.rs"), root.join("new.rs"))?;
    fs::remove_file(root.join("b.rs"))?;
    fs::remove_file(root.join("c.rs"))?;
    fs::write(root.join("new.rs"), "fn target() { committed(); }\n")?;
    repo.commit("head");
    fs::write(root.join("new.rs"), "fn target() { staged(); }\n")?;
    repo.git(&["add", "new.rs"]);
    fs::write(root.join("new.rs"), "fn target() { dirty(); }\n")?;
    fs::write(root.join("a.rs"), "fn target() { untracked(); }\n")?;

    let head = engine.find_definition(request(&repo, "target")).await?;
    assert_eq!(head.matches.len(), 1);
    assert_eq!(
        head.matches[0].source,
        Some(DefinitionSource::Complete(
            "fn target() { committed(); }".into()
        ))
    );
    assert!(!root.join(".zvec-grep").exists());
    fs::create_dir(root.join(".zvec-grep"))?;
    let manifest = root.join(".zvec-grep/manifest.json");
    fs::write(&manifest, "{")?;
    for (rev, preview, limit) in [
        ("HEAD~1", DefinitionPreview::None, 1),
        ("base", DefinitionPreview::Short, 3),
        (sha.trim(), DefinitionPreview::Full, 3),
    ] {
        let mut options = request(&repo, "target");
        options.preview = preview;
        options.limit = Some(limit);
        options.revision = Some(rev.into());
        let mut result = engine.find_definition(options.clone()).await?;
        assert_eq!(result.commit.take().as_deref(), Some(sha.trim()));
        assert_eq!(result.matches.len(), limit);
        assert_eq!(result.matches[0].symbol.start_line, 2);
        assert_eq!(result.truncated, limit < 3);
        options.revision = None;
        assert!(serde_json::to_value(&options)?.get("revision").is_none());
        assert!(engine.find_definition(options.clone()).await.is_err());
        options.root = Some(checkout.clone());
        let expected = engine.find_definition(options).await?;
        assert!(serde_json::to_value(&expected)?.get("commit").is_none());
        assert_eq!(result, expected);
    }
    assert_eq!(fs::read_to_string(manifest)?, "{");
    Ok(())
}

#[tokio::test]
async fn rust_owners_use_the_same_subtree_even_outside_globs() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path().join("src");
    fs::create_dir(&root)?;
    fs::write(root.join("lib.rs"), "pub mod api;\n")?;
    fs::write(root.join("api.rs"), "pub fn run() {}\n")?;
    repo.commit("base");
    fs::write(root.join("lib.rs"), "#[path = \"other.rs\"] pub mod api;\n")?;
    repo.commit("redirected");
    fs::remove_file(root.join("api.rs"))?;
    fs::write(root.join("lib.rs"), "pub mod api;\n")?;
    let engine = ZvecGrep::new();
    let mut options = request(&repo, "api::run");
    options.root = Some(root.clone());
    options.globs = vec!["!*.rs".into(), "api.rs".into()];
    let redirected = engine.find_definition(options.clone()).await?;
    assert!(redirected.matches.is_empty() && !redirected.scan_incomplete);
    options.revision = Some("HEAD^".into());
    let base = engine.find_definition(options.clone()).await?;
    assert_eq!(base.matches.len(), 1);
    assert_eq!(
        base.matches[0].symbol.file_path,
        std::path::Path::new("api.rs")
    );
    let added = root.join("added");
    fs::create_dir(&added)?;
    fs::write(added.join("api.rs"), "fn run() {}")?;
    options.root = Some(added);
    options.symbol = "run".into();
    let empty = engine.find_definition(options).await?;
    assert!(empty.matches.is_empty() && !empty.scan_incomplete);
    assert_eq!(empty.commit, base.commit);
    Ok(())
}

#[tokio::test]
async fn path_order_breaks_ties_before_the_scan_limit() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    fs::create_dir(root.join("a"))?;
    fs::write(root.join("a/core.rs"), "fn target() {}")?;
    // Byte order puts "a." before "a/", while Path compares components.
    for i in 0..128 {
        fs::write(root.join(format!("a.{i}.rs")), "// fn target() {}")?;
    }
    repo.commit("tied candidates");
    let engine = ZvecGrep::new();
    let mut options = request(&repo, "target");
    let mut historical = engine.find_definition(options.clone()).await?;
    historical.commit.take().expect("resolved commit");
    options.revision = None;
    let local = engine.find_definition(options).await?;
    assert!(local.scan_incomplete);
    assert_eq!(local.matches.len(), 1);
    assert_eq!(historical, local);
    Ok(())
}

#[tokio::test]
async fn only_existing_rust_owners_need_a_scan_slot() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    for i in 0..127 {
        fs::write(root.join(format!("a{i}.rs")), "// run")?;
    }
    fs::create_dir(root.join("z"))?;
    fs::write(root.join("z/api.rs"), "pub fn run() {}")?;
    repo.commit("no owner");
    fs::write(root.join("z/main.rs"), "mod api;")?;
    repo.commit("main declares api");
    let engine = ZvecGrep::new();
    for (rev, incomplete) in [("HEAD^", false), ("HEAD", true)] {
        let mut options = request(&repo, "api::run");
        options.revision = Some(rev.into());
        let result = engine.find_definition(options).await?;
        assert!(result.matches.is_empty());
        assert_eq!(result.scan_incomplete, incomplete, "{rev}");
    }
    Ok(())
}

#[tokio::test]
async fn definition_skips_unsupported_blobs_before_reading() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    fs::write(repo.root.path().join("code.rs"), "fn target() {}")?;
    fs::write(repo.root.path().join("asset.dat"), "target")?;
    repo.commit("unrelated asset");
    let blob = String::from_utf8(repo.git(&["rev-parse", "HEAD:asset.dat"]).stdout)?;
    let (dir, file) = blob.trim().split_at(2);
    fs::remove_file(repo.root.path().join(".git/objects").join(dir).join(file))?;
    let result = ZvecGrep::new()
        .find_definition(request(&repo, "target"))
        .await?;
    assert_eq!(result.matches.len(), 1);
    assert!(!result.scan_incomplete);
    let rg = repo
        .zg("direct")
        .args(["--rev", "HEAD", "target"])
        .output()?;
    assert!(
        String::from_utf8_lossy(&rg.stderr).contains("cannot read Git object"),
        "{rg:?}"
    );
    Ok(())
}

#[tokio::test]
async fn historical_scan_reports_file_and_byte_limits() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    let engine = ZvecGrep::new();
    let padded =
        |code: &str, extra| format!("{code}{}", " ".repeat(2 * 1024 * 1024 - code.len() + extra));
    fs::write(root.join("lib.rs"), padded("mod api;", 1))?;
    fs::write(root.join("api.rs"), "fn run() {}")?;
    fs::write(root.join("exact.rs"), padded("fn exact() {}", 0))?;
    fs::write(root.join("large.rs"), padded("fn large() {}", 1))?;
    for i in 0..129 {
        fs::write(root.join(format!("a{i}.css")), "/* exact */")?;
        fs::write(root.join(format!("b{i}.rs")), "fn common() {}")?;
    }
    repo.commit("limits");
    let exact = engine.find_definition(request(&repo, "exact")).await?;
    assert_eq!(exact.matches.len(), 1);
    assert!(!exact.scan_incomplete);
    for name in ["api::run", "large"] {
        let result = engine.find_definition(request(&repo, name)).await?;
        assert!(
            result.scan_incomplete && result.matches.is_empty(),
            "{name}"
        );
    }
    let common = engine.find_definition(request(&repo, "common")).await?;
    assert!(common.scan_incomplete && common.truncated);
    assert_eq!(common.matches.len(), 10);
    Ok(())
}

#[tokio::test]
async fn only_tracked_regular_files_are_candidates() -> Result<(), Box<dyn Error>> {
    let repo = Repo::new();
    let root = repo.root.path();
    fs::write(root.join(".hidden.rs"), "fn target() {}")?;
    fs::write(root.join("ignored.rs"), "fn target() {}")?;
    repo.commit("tracked");
    fs::write(root.join(".gitignore"), "ignored.rs\n")?;
    repo.commit("ignored");
    let blob = String::from_utf8(repo.git(&["rev-parse", "HEAD:ignored.rs"]).stdout)?;
    let commit = String::from_utf8(repo.git(&["rev-parse", "HEAD"]).stdout)?;
    let mut entries = format!(
        "120000 {}\tlink.rs\x00160000 {}\tmodule.rs\0",
        blob.trim(),
        commit.trim()
    )
    .into_bytes();
    entries.extend_from_slice(format!("100644 {}\traw-", blob.trim()).as_bytes());
    entries.extend_from_slice(b"\xff.rs\0");
    repo.commit_entries(&entries)?;
    let result = ZvecGrep::new()
        .find_definition(request(&repo, "target"))
        .await?;
    let files: Vec<_> = result
        .matches
        .iter()
        .map(|m| m.symbol.file_path.as_os_str().as_encoded_bytes())
        .collect();
    assert!(files.contains(&b".hidden.rs".as_slice()));
    assert!(files.contains(&b"ignored.rs".as_slice()));
    if cfg!(unix) {
        assert!(files.contains(&b"raw-\xff.rs".as_slice()));
        assert_eq!(files.len(), 3);
        assert!(!result.scan_incomplete);
    } else {
        assert_eq!(files.len(), 2);
        assert!(result.scan_incomplete);
    }
    Ok(())
}

#[tokio::test]
async fn errors_never_fall_back_to_the_checkout() -> Result<(), Box<dyn Error>> {
    let repo = Repo::uninitialized();
    let engine = ZvecGrep::new();
    fs::write(repo.root.path().join("file.rs"), "fn target() {}")?;
    let mut options = request(&repo, "target");
    assert!(engine.find_definition(options.clone()).await.is_err());
    repo.git(&["init", "-q"]);
    repo.commit("base");
    for rev in ["", "--help", "HEAD:file.rs", "missing"] {
        options.revision = Some(rev.into());
        let error = engine
            .find_definition(options.clone())
            .await
            .expect_err("invalid revision");
        assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
    }
    let mut options = request(&repo, "target");
    let signal = tokio_util::sync::CancellationToken::new();
    signal.cancel();
    options.signal = Some(signal);
    let error = engine
        .find_definition(options)
        .await
        .expect_err("cancelled scan");
    assert_eq!(error.code(), EngineError::CANCELLED);
    let blob = String::from_utf8(repo.git(&["rev-parse", "HEAD:file.rs"]).stdout)?;
    let (dir, file) = blob.trim().split_at(2);
    fs::remove_file(repo.root.path().join(".git/objects").join(dir).join(file))?;
    let error = engine
        .find_definition(request(&repo, "target"))
        .await
        .expect_err("missing Git blob");
    assert!(
        error.to_string().contains("cannot read Git object"),
        "{error}"
    );
    Ok(())
}
