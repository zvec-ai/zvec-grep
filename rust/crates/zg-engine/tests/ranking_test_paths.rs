//! End-to-end index-to-query regression tests for test-path ranking rules.

#[allow(dead_code)] // Shared harness; each test binary uses a different subset.
mod support;

use std::fs;

use support::{EmbeddingServer, configure_remote_model, index_options};
use zg_engine::{
    ZvecGrep,
    api::context::{
        ContextOptions,
        options::{ContextRoute, ContextRouteMode, GlobRule, QueryFilter},
    },
};

type ObservedHit = (String, Option<f64>);

struct SearchRequest {
    queries: Vec<String>,
    fuse: bool,
    globs: Vec<GlobRule>,
}

impl SearchRequest {
    fn fts(query: &str, globs: &[&str]) -> Self {
        Self {
            queries: vec![query.into()],
            fuse: false,
            globs: globs.iter().copied().map(Into::into).collect(),
        }
    }

    fn fts_rules(query: &str, globs: Vec<GlobRule>) -> Self {
        Self {
            queries: vec![query.into()],
            fuse: false,
            globs,
        }
    }

    fn fused_fts(queries: &[&str]) -> Self {
        Self {
            queries: queries.iter().copied().map(Into::into).collect(),
            fuse: true,
            globs: Vec::new(),
        }
    }
}

async fn query_indexed(
    files: &[(&str, &str)],
    requests: &[SearchRequest],
) -> Result<Vec<Vec<ObservedHit>>, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    for (name, body) in files {
        let file = root.join(name);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(file, body)?;
    }
    let server = EmbeddingServer::start()?;
    configure_remote_model(root, server.address)?;
    let engine = ZvecGrep::new();
    let report = engine.index(index_options(root)).await?;
    assert_eq!(report.files_failed, 0);

    let mut output = Vec::with_capacity(requests.len());
    for request in requests {
        let result = engine
            .context(ContextOptions {
                root: Some(root.to_owned()),
                trace: true,
                auto_update: false,
                fuse: request.fuse,
                routes: request
                    .queries
                    .iter()
                    .map(|query| ContextRoute {
                        mode: ContextRouteMode::Fts,
                        query: query.clone(),
                    })
                    .collect(),
                filter: QueryFilter {
                    globs: request.globs.clone(),
                    ..QueryFilter::default()
                },
                ..ContextOptions::default()
            })
            .await?;
        let observed = result
            .items
            .iter()
            .map(|item| {
                let factor = item
                    .trace
                    .as_ref()
                    .and_then(|t| t.ranking.as_ref())
                    .map(|r| r.path_factor);
                (
                    item.relative_path.to_string_lossy().replace('\\', "/"),
                    factor,
                )
            })
            .collect();
        output.push(observed);
    }
    engine.close();
    drop(server);
    Ok(output)
}

#[tokio::test]
async fn exact_symbol_in_test_directory_ranks_first() -> Result<(), Box<dyn std::error::Error>> {
    let target = "src/test/java/shop/RouterTest.java";
    let diag = "src/main/java/shop/Diagnostics.java";
    let rows = query_indexed(
        &[
            (
                "src/main/java/shop/Router.java",
                "package shop;\npublic class Router { public int route() { return 1; } }\n",
            ),
            (
                diag,
                "package shop;\npublic class Diagnostics { public int status() { return 200; } }\n",
            ),
            (
                target,
                "package shop;\npublic class RouterTest { public void check() { new Router().route(); } }\n",
            ),
        ],
        &[
            SearchRequest::fts("RouterTest", &[]),
            SearchRequest::fts("RouterTest.java", &[]),
            SearchRequest::fused_fts(&["RouterTest", "Diagnostics"]),
        ],
    )
    .await?;
    assert_eq!(rows[0][0], (target.to_owned(), Some(1.0)));
    assert_eq!(rows[1][0], (target.to_owned(), Some(1.0)));
    // Fusing with an unrelated production exact symbol keeps RouterTest waived.
    let fused_paths: Vec<&str> = rows[2].iter().take(2).map(|(p, _)| p.as_str()).collect();
    assert!(fused_paths.contains(&diag), "{:?}", rows[2]);
    assert!(fused_paths.contains(&target), "{:?}", rows[2]);
    let router_test = rows[2]
        .iter()
        .find(|(p, _)| p == target)
        .expect("RouterTest hit");
    assert_eq!(router_test.1, Some(1.0));
    Ok(())
}

#[tokio::test]
async fn explicit_test_directory_waives_penalty() -> Result<(), Box<dyn std::error::Error>> {
    let rows = query_indexed(
        &[
            (
                "e2e/login.ts",
                "export function authenticate() { return 'loginprobe'; }\n",
            ),
            (
                "src/login.ts",
                "export function validate() { return 'loginprobe'; }\n",
            ),
        ],
        &[
            SearchRequest::fts("loginprobe in e2e/", &[]),
            SearchRequest::fts(r"loginprobe in e2e\", &[]),
            SearchRequest::fts("loginprobe in e2e/login.ts", &[]),
        ],
    )
    .await?;
    for row in rows {
        assert_eq!(row[0], ("e2e/login.ts".to_owned(), Some(1.0)));
    }
    Ok(())
}

#[tokio::test]
async fn path_with_line_number_preserves_test_waiver() -> Result<(), Box<dyn std::error::Error>> {
    let rows = query_indexed(
        &[
            (
                "src/widget.spec.ts",
                "// example\nexport function lookupWidget() { return 'globprobe'; }\n",
            ),
            (
                "src/widget.ts",
                "export function widget() { return 'globprobe'; }\n",
            ),
        ],
        &[
            SearchRequest::fts("globprobe src/widget.spec.ts", &[]),
            SearchRequest::fts("globprobe src/widget.spec.ts:2", &[]),
            SearchRequest::fts("globprobe src/widget.spec.ts:2:15", &[]),
        ],
    )
    .await?;
    for row in rows {
        assert_eq!(row[0], ("src/widget.spec.ts".to_owned(), Some(1.0)));
    }
    Ok(())
}

#[tokio::test]
async fn equivalent_test_globs_keep_same_ranking_and_factors()
-> Result<(), Box<dyn std::error::Error>> {
    let rows = query_indexed(
        &[
            (
                "src/widget.spec.ts",
                "export function lookupWidget() { return 'globprobe some useful words here in the widget test'; }\n",
            ),
            (
                "examples/sandbox.spec.ts",
                "export function lookupExample() { return 'globprobe globprobe globprobe'; }\n",
            ),
        ],
        &[
            SearchRequest::fts("globprobe", &["**/*.spec.js", "**/*.spec.ts"]),
            SearchRequest::fts("globprobe", &["**/*.spec.{js,ts}"]),
            SearchRequest::fts("globprobe", &["**/*.spec.[tj]s"]),
            SearchRequest::fts("globprobe", &["**/[a-z]*.spec.js", "**/[a-z]*.spec.ts"]),
            SearchRequest::fts("globprobe", &["**/[a-z]*.spec.{js,ts}"]),
            SearchRequest::fts("globprobe", &["**/[0-9a-z]*.spec.[tj]s"]),
        ],
    )
    .await?;
    assert_eq!(rows[0][0], ("src/widget.spec.ts".to_owned(), Some(1.0)));
    assert_eq!(
        rows[0][1],
        ("examples/sandbox.spec.ts".to_owned(), Some(0.75))
    );
    for row in &rows[1..] {
        assert_eq!(&rows[0], row);
    }
    Ok(())
}

#[tokio::test]
async fn case_insensitive_test_globs_keep_same_ranking_and_factors()
-> Result<(), Box<dyn std::error::Error>> {
    let iglob = |pattern: &str| {
        vec![GlobRule {
            pattern: pattern.into(),
            case_insensitive: true,
        }]
    };
    let rows = query_indexed(
        &[
            (
                "src/WidgetTest.ts",
                "export function lookupWidget() { return 'globprobe'; }\n",
            ),
            (
                "examples/SandboxTest.ts",
                "export function lookupExample() { return 'globprobe globprobe globprobe'; }\n",
            ),
        ],
        &[
            SearchRequest::fts_rules("globprobe", iglob("**/*Test.ts")),
            SearchRequest::fts_rules("globprobe", iglob("**/*test.ts")),
        ],
    )
    .await?;
    assert_eq!(rows[0].len(), 2);
    assert_eq!(rows[0], rows[1]);
    assert!(rows[0].iter().all(|(_, factor)| *factor == Some(0.55)));
    Ok(())
}

#[tokio::test]
async fn storybook_framework_src_main_and_lua_spec_boundaries()
-> Result<(), Box<dyn std::error::Error>> {
    let rows = query_indexed(
        &[
            (
                "ui/TestConnection.stories.tsx",
                "export function Success() { return 'storyprobe'; }\n",
            ),
            (
                "ui/ab-test.stories.tsx",
                "export function Metrics() { return 'storyprobe'; }\n",
            ),
            (
                "ui/Button.stories.tsx",
                "export function Main() { return 'storyprobe'; }\n",
            ),
            (
                "packages/playwright/src/driver.ts",
                "export function launchBrowser() { return 'sdkprobe'; }\n",
            ),
            (
                "src/main/java/stats/ChiSquareTest.java",
                "package stats;\npublic class ChiSquareTest { public int statistic() { return 43; } }\n",
            ),
            (
                "src/Widget.spec.lua",
                "return function() describe('luaprobe', function() end) end\n",
            ),
        ],
        &[
            SearchRequest::fts("storyprobe", &[]),
            SearchRequest::fts("sdkprobe", &[]),
            SearchRequest::fts("statistic", &[]),
            SearchRequest::fts("luaprobe", &[]),
        ],
    )
    .await?;
    assert_eq!(rows[0].len(), 3);
    assert!(rows[0].iter().all(|(_, factor)| *factor == Some(1.0)));
    assert_eq!(
        rows[1][0],
        ("packages/playwright/src/driver.ts".to_owned(), Some(1.0))
    );
    assert_eq!(
        rows[2][0],
        (
            "src/main/java/stats/ChiSquareTest.java".to_owned(),
            Some(1.0)
        )
    );
    assert_eq!(rows[3][0], ("src/Widget.spec.lua".to_owned(), Some(0.55)));
    Ok(())
}

#[tokio::test]
async fn storybook_test_files_remain_penalized() -> Result<(), Box<dyn std::error::Error>> {
    let rows = query_indexed(
        &[
            (
                "ui/Button.tsx",
                "export function Button() { return 'storyprobe'; }\n",
            ),
            (
                "ui/Button.stories.test.tsx",
                "import * as stories from './Button.stories';\ntest('storyprobe storyprobe', () => { void stories; });\n",
            ),
            (
                "ui/Button.stories.spec.tsx",
                "import * as stories from './Button.stories';\nit('storyprobe storyprobe', () => { void stories; });\n",
            ),
        ],
        &[SearchRequest::fts("storyprobe", &[])],
    )
    .await?;
    assert_eq!(rows[0].len(), 3);
    assert_eq!(rows[0][0], ("ui/Button.tsx".to_owned(), Some(1.0)));
    assert!(
        rows[0][1..].iter().all(|(_, factor)| *factor == Some(0.55)),
        "{:?}",
        rows[0]
    );
    Ok(())
}
