use crate::{ZvecGrep, api::definitions::DefinitionOptions};
use std::{fs, path::PathBuf};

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
