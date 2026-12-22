use super::*;

#[tokio::test]
async fn find_definition_returns_only_exact_locations() {
    let fixture = Fixture::new();
    let request = |name: &str| DefinitionOptions {
        root: Some(fixture.root.clone()),
        symbol: name.into(),
        ..DefinitionOptions::default()
    };
    for name in ["red.run", "red::run"] {
        let matches = fixture
            .engine
            .find_definition(request(name))
            .await
            .expect("qualified lookup");
        assert!(!matches.truncated);
        assert_eq!(matches.matches.len(), 1);
        let matches = matches.matches;
        assert_eq!(matches[0].symbol.name, "red::run");
        assert_eq!(matches[0].symbol.start_line, 2);
        assert!(
            serde_json::to_value(&matches[0])
                .expect("match")
                .get("edges")
                .is_none()
        );
    }
    fs::write(
        fixture.root.join("green.py"),
        "class green:\n    def run(self): pass\n",
    )
    .expect("unindexed edit");
    let missing = fixture
        .engine
        .find_definition(request("green::run"))
        .await
        .expect("miss");
    assert!(missing.matches.is_empty());
    assert!(!missing.truncated);
}

#[test]
fn invalid_queries_fail_validation() {
    for (symbol, limit) in [
        (String::new(), None),
        ("   ".into(), None),
        ("scope::".into(), None),
        ("::".into(), None),
        ("x".repeat(1025), None),
        ("run".into(), Some(0)),
        (
            "run".into(),
            Some(crate::api::relationships::MAX_RELATIONSHIP_EDGES + 1),
        ),
    ] {
        let options = RelationshipOptions {
            symbol,
            limit,
            ..RelationshipOptions::default()
        };
        let error = options.validate().expect_err("invalid query parameters");
        assert_eq!(error.code(), EngineError::INVALID_ARGUMENT, "{options:?}");
    }
}

#[tokio::test]
async fn exact_definitions_keep_scopes_order_and_per_symbol_limits() {
    let fixture = Fixture::new();
    let engine = &fixture.engine;
    let groups = fixture.callers(" run ").await.matches;
    let descriptions: Vec<_> = groups
        .iter()
        .map(|g| {
            (
                g.symbol.name.as_str(),
                g.symbol.file_path.to_str().expect("fixture path"),
                g.symbol.start_line,
                g.symbol.end_line,
                g.edges.len(),
                g.truncated,
            )
        })
        .collect();
    assert_eq!(
        descriptions,
        [
            ("red::run", "a.rs", 2, 2, 20, true),
            ("blue::run", "a.rs", 10, 10, 20, true),
            ("run", "z.rs", 3, 3, 1, false),
        ],
        "exact names exclude content-only FTS hits and preserve ordering"
    );
    assert_eq!(
        groups[0].edges[0].symbol.as_ref().expect("caller").name,
        "invoke"
    );
    let lines = groups[0]
        .edges
        .iter()
        .map(|edge| edge.line)
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        lines.len(),
        20,
        "keep distinct call sites without requiring their order"
    );
    assert!(groups[0].edges.iter().all(|edge| {
        edge.line.is_some_and(|line| (1..=25).contains(&line)) && edge.column == Some(4)
    }));

    engine
        .enable_read_session_cache()
        .expect("enable read cache");
    let cached = fixture.callers("run").await.matches;
    assert_eq!(cached.len(), groups.len());
    for (mut actual, mut expected) in cached.into_iter().zip(groups) {
        actual.edges.sort_by_key(|edge| (edge.line, edge.column));
        expected.edges.sort_by_key(|edge| (edge.line, edge.column));
        assert_eq!(actual, expected);
    }

    let limited = fixture.callers_with_limit("run", 2).await.matches;
    assert_eq!(
        limited
            .iter()
            .map(|group| group.edges.len())
            .collect::<Vec<_>>(),
        [2, 2, 1]
    );
    assert!(limited[0].truncated);
    let scoped = fixture.callers("blue::run").await.matches;
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].symbol.name, "blue::run");
    assert!(scoped[0].truncated);
    assert_eq!(
        engine.runtime_snapshot(),
        EngineRuntimeSnapshot::default(),
        "relationships do not load embedding models"
    );
}

#[tokio::test]
async fn definition_limit_uses_source_order_across_batches_and_skips_later_files() {
    let fixture = Fixture::new();
    let later = fixture.add_symbols("z2.rs", &[("build", None, 1, "fn build() {}")]);
    let definitions: Vec<_> = (1..=150)
        .map(|line| ("build", None, line, "fn build() {}"))
        .collect();
    fixture.add_symbols("a2.rs", &definitions);
    corrupt_entity_bodies(fixture.storage_home(), std::slice::from_ref(later[0].id()));
    let result = fixture
        .engine
        .find_definition(DefinitionOptions {
            root: Some(fixture.root.clone()),
            symbol: "build".into(),
            limit: Some(3),
            ..DefinitionOptions::default()
        })
        .await
        .expect("only the first file needs bodies");
    assert!(result.truncated);
    let lines: Vec<_> = result.matches.iter().map(|m| m.symbol.start_line).collect();
    assert_eq!(lines, [1, 2, 3]);
}

#[tokio::test]
async fn common_names_are_bounded_after_scope_filtering_without_fts_fallback() {
    let fixture = Fixture::new();
    let common: Vec<_> = (1..=120)
        .map(|line| {
            (
                "new",
                Some(if line <= 10 { "Other" } else { "Rest" }),
                line,
                "fn new() {}",
            )
        })
        .collect();
    fixture.add_symbols("many.rs", &common);
    let foo = fixture.add_symbols(
        "foo.rs",
        &[
            ("helper", Some("Foo"), 5, "fn helper() { new(); }"),
            ("new", Some("Foo"), 10, "fn new() {}"),
        ],
    );
    insert_call(
        &fixture,
        foo[0].file_id().get(),
        foo[0].id().as_str(),
        foo[1].id().as_str(),
    );
    let engine = &fixture.engine;
    let scoped = fixture.callers("Foo::new").await.matches;
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].symbol.name, "Foo::new");
    assert_eq!(scoped[0].edges.len(), 1);
    assert!(!scoped[0].truncated);
    assert_eq!(
        scoped[0].edges[0].symbol.as_ref().expect("caller").name,
        "Foo::helper"
    );
    let others = fixture.callers("Other::new").await.matches;
    assert_eq!(others.len(), 10);
    assert!(others.iter().all(|group| group.symbol.name == "Other::new"));
    let error = engine
        .callees(RelationshipOptions {
            limit: Some(1),
            ..fixture.options("new")
        })
        .await
        .expect_err("too many definitions even with a small edge limit");
    assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
    assert!(error.message().contains("more than 10 indexed definitions"));
    for (name, limit, expected, truncated) in [
        ("new", None, 10, true),
        ("new", Some(1), 1, true),
        ("new", Some(11), 11, true),
        ("Other::new", Some(10), 10, false),
    ] {
        let result = engine
            .find_definition(DefinitionOptions {
                root: Some(fixture.root.clone()),
                symbol: name.into(),
                limit,
                ..DefinitionOptions::default()
            })
            .await
            .expect("bounded definition lookup");
        assert_eq!(result.matches.len(), expected, "{name}");
        assert_eq!(result.truncated, truncated, "{name}");
    }
    let suggestions = fixture.callers("MissingScope::new").await;
    assert!(suggestions.matches.is_empty());
    assert_eq!(suggestions.suggestions.len(), 5);
    assert!(
        suggestions
            .suggestions
            .iter()
            .all(|symbol| symbol.name.ends_with("::new"))
    );
}

#[tokio::test]
async fn symbol_spellings_select_expected_scopes() {
    let fixture = Fixture::new();
    fixture.add_symbols(
        "scopes.rs",
        &[
            ("main", None, 1, "fn main() {}"),
            ("main", Some("Foo"), 2, "fn main() {}"),
            ("f", Some("ns"), 3, "fn f() {}"),
            ("empty_scope", Some(""), 4, "fn empty_scope() {}"),
            ("bar", Some("ns::Foo"), 5, "fn bar() {}"),
            ("bar", Some("pkg.Foo"), 6, "fn bar() {}"),
        ],
    );
    let engine = &fixture.engine;
    for (query, expected) in [
        ("::main", &["main"][..]),
        ("main", &["main", "Foo::main"][..]),
        ("::ns::f", &["ns::f"][..]),
        ("ns::f", &["ns::f"][..]),
        ("::empty_scope", &["empty_scope"][..]),
        ("red.run", &["red::run"][..]),
        ("red::run", &["red::run"][..]),
        ("ns::Foo::bar", &["ns::Foo::bar"][..]),
        ("ns.Foo.bar", &["ns::Foo::bar"][..]),
        ("ns::Foo.bar", &["ns::Foo::bar"][..]),
        ("::ns.Foo.bar", &["ns::Foo::bar"][..]),
        ("pkg::Foo::bar", &["pkg.Foo::bar"][..]),
        ("pkg.Foo.bar", &["pkg.Foo::bar"][..]),
        ("pkg.Foo::bar", &["pkg.Foo::bar"][..]),
    ] {
        let result = fixture.callers(query).await;
        assert_eq!(
            result
                .matches
                .iter()
                .map(|m| m.symbol.name.as_str())
                .collect::<Vec<_>>(),
            expected,
            "{query}"
        );
        assert!(result.suggestions.is_empty());
    }
    let error = engine
        .callers(fixture.options("::"))
        .await
        .expect_err("empty name");
    assert_eq!(
        error.message(),
        "expected a symbol name after '::', e.g. 'Foo::bar'"
    );
}

#[tokio::test]
async fn glob_filters_disambiguate_common_scoped_and_top_level_names_before_the_cap() {
    let fixture = Fixture::new();
    let store = fixture.open_store();
    for index in 0..=100 {
        write_symbols(
            &store,
            &format!("pkg{index}/main.rs"),
            &[
                ("setup", Some("tests"), 1, "fn setup() {}"),
                ("main", None, 2, "fn main() {}"),
            ],
        );
    }
    store.close().expect("close writer");
    let engine = &fixture.engine;
    for name in ["tests::setup", "::main"] {
        let error = engine
            .callers(fixture.options(name))
            .await
            .expect_err("ambiguous across files");
        assert!(error.message().contains("glob filter"));
        for path in ["pkg1/**", "pkg1/main.rs", "/pkg1/**"] {
            let options = RelationshipOptions {
                globs: vec![path.into()],
                ..fixture.options(name)
            };
            let result = engine
                .callers(options.clone())
                .await
                .expect("filtered callers");
            assert_eq!(
                result.matches.len(),
                1,
                "directory must not match pkg10 etc"
            );
            assert_eq!(
                result.matches[0].symbol.file_path,
                PathBuf::from("pkg1/main.rs")
            );
        }
    }
    let suggestions = engine
        .callers(RelationshipOptions {
            globs: vec!["pkg99/**".into()],
            ..fixture.options("wrong::setup")
        })
        .await
        .expect("path-scoped exact-name suggestions");
    assert_eq!(suggestions.suggestions.len(), 1);
    assert_eq!(
        suggestions.suggestions[0].file_path,
        PathBuf::from("pkg99/main.rs")
    );
    for path in ["", "!", "["] {
        let error = engine
            .callers(RelationshipOptions {
                globs: vec![path.into()],
                ..fixture.options("main")
            })
            .await
            .expect_err("invalid glob filter");
        assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
    }
}

#[tokio::test]
async fn glob_filters_exclude_other_files_before_loading_symbol_metadata() {
    let fixture = Fixture::new();
    fixture.add_symbols("keep/main.rs", &[("localize", None, 1, "fn localize() {}")]);
    let outside = fixture.add_symbols(
        "keepers/other.rs",
        &[("localize", None, 1, "fn localize() {}")],
    );
    corrupt_entity_metadata(fixture.storage_home(), &[outside[0].id().clone()]);
    let engine = &fixture.engine;
    assert!(
        engine.callers(fixture.options("localize")).await.is_err(),
        "unfiltered metadata is corrupt"
    );
    for path in ["keep/**", "keep/main.rs", "missing/**"] {
        for (name, exact) in [
            ("localize", true),
            ("wrong::localize", false),
            ("LOCALIZE", false),
        ] {
            let result = engine
                .callers(RelationshipOptions {
                    globs: vec![path.into()],
                    ..fixture.options(name)
                })
                .await
                .expect("outside metadata must not be fetched");
            let count = usize::from(path != "missing/**");
            assert_eq!(
                result.matches.len(),
                if exact { count } else { 0 },
                "{path}: {name}"
            );
            assert_eq!(
                result.suggestions.len(),
                if exact { 0 } else { count },
                "{path}: {name}"
            );
        }
    }
}

#[tokio::test]
async fn ordered_and_insensitive_globs_filter_definitions_but_not_call_sites() {
    use crate::domain::GlobRule;
    let fixture = Fixture::new();
    for globs in [
        vec!["*.rs".into(), "!z.rs".into()],
        vec!["*.rs".into(), "!a.rs".into(), "a.rs".into(), "!z.rs".into()],
        vec![GlobRule {
            pattern: "A.RS".into(),
            case_insensitive: true,
        }],
    ] {
        let result = fixture
            .engine
            .callers(RelationshipOptions {
                globs: globs.clone(),
                ..fixture.options("run")
            })
            .await
            .expect("filtered definitions");
        assert_eq!(result.matches.len(), 2);
        assert!(
            result
                .matches
                .iter()
                .all(|m| m.symbol.file_path == std::path::Path::new("a.rs"))
        );
        let result = fixture
            .engine
            .callees(RelationshipOptions {
                globs,
                limit: Some(crate::api::relationships::MAX_RELATIONSHIP_EDGES),
                ..fixture.options("invoke")
            })
            .await
            .expect("unrestricted callees");
        assert!(result.matches[0].edges.iter().any(|edge| {
            edge.symbol
                .as_ref()
                .is_some_and(|symbol| symbol.file_path == std::path::Path::new("z.rs"))
        }));
    }
}

#[tokio::test]
async fn literal_dotted_names_round_trip_before_qualified_fallback() {
    let fixture = Fixture::new();
    fixture.add_symbols(
        "api.ts",
        &[
            ("user.get", Some("api"), 1, "'user.get': () => 1"),
            ("get", Some("api::user"), 2, "get() {}"),
            ("user.get", None, 3, "function dotted() {}"),
            ("run", Some("pkg.Type"), 4, "run() {}"),
            ("user.", Some("api"), 5, "'user.': () => 1"),
        ],
    );
    for (query, expected) in [
        ("api::user.get", "api::user.get"),
        ("api::user.", "api::user."),
        ("user.", "api::user."),
        ("::user.get", "user.get"),
        ("pkg.Type.run", "pkg.Type::run"),
    ] {
        let matches = fixture.callers(query).await.matches;
        assert_eq!(matches.len(), 1, "{query}");
        assert_eq!(matches[0].symbol.name, expected);
        let retry = fixture.callers(&matches[0].symbol.name).await;
        // An unqualified literal name may match the same name in several scopes.
        assert!(retry.matches.iter().any(|m| m.symbol == matches[0].symbol));
    }
    for query in ["scope.", ".run"] {
        assert!(fixture.callers(query).await.matches.is_empty(), "{query}");
    }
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
