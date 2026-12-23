use crate::{
    ZvecGrep,
    api::definitions::{DefinitionOptions, DefinitionPreview, DefinitionSource},
};
use std::{fmt::Write, fs, path::PathBuf};

fn commit_module(root: &std::path::Path, owner: &str, body: &str) -> std::io::Result<()> {
    fs::write(root.join("lib.rs"), owner)?;
    fs::write(root.join("api.rs"), body)?;
    for args in [
        &["init", "-q"][..],
        &["add", "api.rs", "lib.rs"],
        &["commit", "-qm", "snapshot"],
    ] {
        let mut git = std::process::Command::new("git");
        zg_testkit::isolate_git(&mut git, root);
        let result = git
            .current_dir(root)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()?;
        assert!(result.status.success(), "{result:?}");
    }
    Ok(())
}

#[tokio::test]
async fn moving_head_after_search_does_not_change_candidate_or_owner()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::pipelines::pattern_search::{PatternSearchService, types::PatternSearchRequest};
    use zg_pattern::revision::BlobRead;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    commit_module(root, "mod api;", "fn run() {}")?;
    let reply = PatternSearchService::new()
        .search(
            root,
            &PatternSearchRequest {
                revision: Some("HEAD".into()),
                patterns: vec!["run".into()],
                ..PatternSearchRequest::default()
            },
        )
        .await?;
    assert_eq!(reply.matches.len(), 1);
    let tree = reply.revision_tree.expect("pinned Git tree");
    commit_module(root, "mod other;", "fn changed() {}")?;
    for (file, expected) in [("api.rs", "fn run() {}"), ("lib.rs", "mod api;")] {
        let BlobRead::Data(bytes) = tree.read_blob(file.as_ref(), 100)? else {
            panic!("expected original {file}");
        };
        assert_eq!(bytes, expected.as_bytes());
    }
    assert!(tree.read_blob("../api.rs".as_ref(), 100).is_err());
    assert!(tree.read_blob(&root.join("api.rs"), 100).is_err());
    Ok(())
}

#[test]
fn cancelled_definition_lookup_identifies_the_operation() {
    let signal = tokio_util::sync::CancellationToken::new();
    signal.cancel();
    let error = super::check_cancelled(Some(&signal)).expect_err("cancelled lookup");
    assert_eq!(error.code(), crate::EngineError::CANCELLED);
    assert_eq!(error.message(), "definition lookup was cancelled");
}

#[tokio::test]
async fn preview_budgets_follow_the_final_locations() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir().expect("workspace");
    let body = "\twork();\r\n".repeat(18);
    let first = format!("fn run() {{\r\n{body}}}");
    let second = format!("fn run() {{ /*{}*/ }}", "名".repeat(600));
    let third = "fn run() {}";
    fs::write(
        dir.path().join("lib.rs"),
        format!("{first}\n{second} {third}"),
    )?;
    let engine = ZvecGrep::new();
    let request = |limit, preview| DefinitionOptions {
        root: Some(dir.path().into()),
        symbol: "run".into(),
        limit: Some(limit),
        preview,
        ..DefinitionOptions::default()
    };
    let single = engine
        .find_definition(request(1, DefinitionPreview::Short))
        .await?;
    assert!(single.truncated);
    assert_eq!(
        single.matches[0].source,
        Some(DefinitionSource::Complete(first.clone()))
    );

    let short = engine
        .find_definition(request(3, DefinitionPreview::Short))
        .await?;
    assert!(!short.truncated);
    let prefix = format!("fn run() {{\r\n{}", "\twork();\r\n".repeat(11));
    assert_eq!(
        short.matches[0].source,
        Some(DefinitionSource::Truncated(prefix))
    );
    assert_eq!(short.matches[1].source, Some(DefinitionSource::Omitted));
    assert_eq!(short.matches[2].source, None);

    let full = engine
        .find_definition(request(3, DefinitionPreview::Full))
        .await?;
    for (item, text) in full.matches.iter().zip([first, second, third.to_owned()]) {
        assert_eq!(item.source, Some(DefinitionSource::Complete(text)));
    }
    let none = engine
        .find_definition(request(3, DefinitionPreview::None))
        .await?;
    for mut result in [short, full] {
        for item in &mut result.matches {
            item.source = None;
        }
        assert_eq!(result, none);
    }
    Ok(())
}

#[tokio::test]
async fn full_preview_keeps_complete_entities_that_fit_the_remaining_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir().expect("workspace");
    let mut source = String::new();
    for size in [17000, 9000, 8000, 100] {
        writeln!(source, "fn run() {{ /*{}*/ }}", "x".repeat(size))?;
    }
    fs::write(dir.path().join("lib.rs"), source)?;
    let result = ZvecGrep::new()
        .find_definition(DefinitionOptions {
            root: Some(dir.path().into()),
            symbol: "run".into(),
            preview: DefinitionPreview::Full,
            ..DefinitionOptions::default()
        })
        .await?;
    assert_eq!(result.matches.len(), 4);
    assert_eq!(result.matches[0].source, Some(DefinitionSource::Omitted));
    assert!(matches!(
        result.matches[1].source,
        Some(DefinitionSource::Complete(_))
    ));
    assert_eq!(result.matches[2].source, Some(DefinitionSource::Omitted));
    assert!(matches!(
        result.matches[3].source,
        Some(DefinitionSource::Complete(_))
    ));
    Ok(())
}

#[tokio::test]
async fn unindexed_rust_module_checks_respect_parent_edits_and_scan_limits() {
    let dir = tempfile::tempdir().expect("workspace");
    let root = dir.path();
    let parent = root.join("main.rs");
    fs::write(root.join("api.rs"), "pub fn build() {}").expect("module");
    let engine = ZvecGrep::new();
    for (source, count, incomplete) in [
        ("mod api;".to_owned(), 1, false),
        ("// mod api;".to_owned(), 0, false),
        (
            "#[cfg_attr(test, allow(dead_code))] mod api;".to_owned(),
            1,
            false,
        ),
        (
            "#[cfg_attr(test, doc = \"path = something\")] mod api;".to_owned(),
            1,
            false,
        ),
        (
            "#[cfg_attr(test, path = \"other.rs\")] mod api;".to_owned(),
            0,
            false,
        ),
        (
            "#[cfg_attr(test, cfg_attr(unix, path = \"other.rs\"))] mod api;".to_owned(),
            0,
            false,
        ),
        ("#[path = \"other.rs\"]\nmod api;".to_owned(), 0, false),
        (
            format!("mod api; //{}", "x".repeat(2 * 1024 * 1024)),
            0,
            true,
        ),
    ] {
        fs::write(&parent, source).expect("crate root");
        let result = engine
            .find_definition(DefinitionOptions {
                root: Some(root.to_owned()),
                symbol: "crate::api::build".into(),
                ..DefinitionOptions::default()
            })
            .await
            .expect("query");
        assert_eq!(result.matches.len(), count);
        assert_eq!(result.scan_incomplete, incomplete);
    }
}

#[tokio::test]
async fn unindexed_definitions_confirm_syntax_scope_and_ordered_globs() {
    let dir = tempfile::tempdir().expect("temporary workspace");
    let root = dir.path();
    fs::write(
        root.join("api.py"),
        "class Service:\n    def run(self):\n        pass\n\ndef run():\n    pass\n",
    )
    .expect("definitions");
    fs::write(
        root.join("usage.py"),
        "def caller():\n    run() # def run():\n    missing()\n",
    )
    .expect("calls");
    fs::write(root.join("other.py"), "def run():\n    pass\n").expect("another definition");
    let engine = ZvecGrep::new();
    let request = |symbol: &str| DefinitionOptions {
        root: Some(root.to_owned()),
        symbol: symbol.into(),
        ..DefinitionOptions::default()
    };
    for name in ["Service.run", "Service::run"] {
        let result = engine
            .find_definition(request(name))
            .await
            .expect("qualified");
        assert_eq!(result.matches.len(), 1);
        let item = &result.matches[0];
        assert_eq!(item.symbol.name, "Service::run");
        assert_eq!((item.symbol.start_line, item.symbol.end_line), (2, 3));
        assert!(
            item.signature
                .as_deref()
                .is_some_and(|s| s.contains("def run"))
        );
        assert!(!result.truncated && !result.scan_incomplete);
    }
    let mut top = request("::run");
    top.globs = vec![
        crate::domain::GlobRule {
            pattern: "*.PY".into(),
            case_insensitive: true,
        },
        "!other.py".into(),
    ];
    let result = engine.find_definition(top).await.expect("filtered");
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].symbol.start_line, 5);
    for name in ["Missing.run", "missing"] {
        assert!(
            engine
                .find_definition(request(name))
                .await
                .expect("miss")
                .matches
                .is_empty()
        );
    }
    let mut limited = request("run");
    limited.limit = Some(1);
    let result = engine.find_definition(limited).await.expect("limited");
    assert!(result.truncated);
    assert_eq!(result.matches.len(), 1);
    assert!(!root.join(".zvec-grep").exists());
}

#[tokio::test]
async fn unindexed_scan_marks_incomplete_and_does_not_mask_invalid_indexes() {
    let dir = tempfile::tempdir().expect("workspace");
    let root = dir.path();
    let file = root.join("large.rs");
    let body = "\nfn run() {}";
    let mut source = " ".repeat(2 * 1024 * 1024 - body.len());
    source.push_str(body);
    fs::write(&file, &source).expect("source at the size limit");
    let engine = ZvecGrep::new();
    let request = DefinitionOptions {
        root: Some(root.into()),
        symbol: "run".into(),
        ..DefinitionOptions::default()
    };
    let result = engine
        .find_definition(request.clone())
        .await
        .expect("exactly 2 MiB");
    assert!(!result.scan_incomplete);
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].symbol.start_line, 2);

    source.push('\n');
    fs::write(&file, source).expect("one byte over the limit");
    let result = engine
        .find_definition(request.clone())
        .await
        .expect("incomplete");
    assert!(result.matches.is_empty() && result.scan_incomplete);
    fs::create_dir(root.join(".zvec-grep")).expect("invalid index");
    fs::write(root.join(".zvec-grep/manifest.json"), "{").expect("invalid manifest");
    assert!(engine.find_definition(request).await.is_err());
}

#[tokio::test]
async fn unindexed_scan_reserves_the_budget_for_symbol_extractors() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    for i in 0..128 {
        fs::write(root.join(format!("a{i}.css")), "/* function Widget() */")?;
    }
    fs::write(root.join("Widget.sql"), "SELECT Widget")?;
    fs::write(
        root.join("jsconfig.json"),
        format!(r#"{{"Widget":"{}"}}"#, "x".repeat(2 * 1024 * 1024)),
    )?;
    fs::write(root.join("z.ts"), "export function Widget() {}")?;
    for path in ["view.vue", "view.svelte"] {
        fs::write(root.join(path), "<script>\nfunction Widget() {}\n</script>")?;
    }
    let result = ZvecGrep::new()
        .find_definition(DefinitionOptions {
            root: Some(root.into()),
            symbol: "Widget".into(),
            ..DefinitionOptions::default()
        })
        .await
        .expect("scan");
    let paths: Vec<_> = result
        .matches
        .into_iter()
        .map(|item| item.symbol.file_path)
        .collect();
    assert_eq!(
        paths,
        ["view.svelte", "view.vue", "z.ts"].map(PathBuf::from)
    );
    assert!(!result.scan_incomplete);
    Ok(())
}

#[tokio::test]
async fn unindexed_scan_prioritizes_likely_definitions_over_uses() {
    let dir = tempfile::tempdir().expect("workspace");
    let root = dir.path();
    for i in 0..129 {
        fs::write(root.join(format!("a{i}.rs")), "fn call() { target(); }").expect("usage");
    }
    fs::write(
        root.join("z.rs"),
        "fn caller() { target(); }\nfn target() {}",
    )
    .expect("definition");
    let result = ZvecGrep::new()
        .find_definition(DefinitionOptions {
            root: Some(root.into()),
            symbol: "target".into(),
            ..DefinitionOptions::default()
        })
        .await
        .expect("scan");
    assert!(result.scan_incomplete && !result.truncated);
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].symbol.file_path, PathBuf::from("z.rs"));
}
