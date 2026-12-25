//! End-to-end index-to-query regression tests for test-path ranking rules.

#[allow(dead_code)] // Shared harness; each test binary uses a different subset.
mod support;

use std::fs;

use support::{EmbeddingServer, configure_remote_model, index_options};
use zg_engine::{
    ZvecGrep,
    api::context::{
        ContextOptions,
        options::{ContextRoute, ContextRouteMode, QueryFilter},
    },
};

type ObservedHit = (String, Option<f64>);

async fn query_indexed(
    files: &[(&str, &str)],
    requests: &[(&str, &[&str])],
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
    for &(query, globs) in requests {
        let result = engine
            .context(ContextOptions {
                root: Some(root.to_owned()),
                trace: true,
                auto_update: false,
                routes: vec![ContextRoute {
                    mode: ContextRouteMode::Fts,
                    query: query.into(),
                }],
                filter: QueryFilter {
                    globs: globs.iter().copied().map(Into::into).collect(),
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
    let rows = query_indexed(
        &[
            (
                "src/main/java/shop/Router.java",
                "package shop;\npublic class Router { public int route() { return 1; } }\n",
            ),
            (
                target,
                "package shop;\npublic class RouterTest { public void check() { new Router().route(); } }\n",
            ),
        ],
        &[("RouterTest", &[]), ("RouterTest.java", &[])],
    )
    .await?;
    assert_eq!(rows[0][0], (target.to_owned(), Some(1.0)));
    assert_eq!(rows[1][0], (target.to_owned(), Some(1.0)));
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
            ("loginprobe in e2e/", &[]),
            (r"loginprobe in e2e\", &[]),
            ("loginprobe in e2e/login.ts", &[]),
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
            ("globprobe src/widget.spec.ts", &[]),
            ("globprobe src/widget.spec.ts:2", &[]),
            ("globprobe src/widget.spec.ts:2:15", &[]),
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
            ("globprobe", &["**/*.spec.js", "**/*.spec.ts"]),
            ("globprobe", &["**/*.spec.{js,ts}"]),
            ("globprobe", &["**/*.spec.[tj]s"]),
        ],
    )
    .await?;
    assert_eq!(rows[0][0], ("src/widget.spec.ts".to_owned(), Some(1.0)));
    assert_eq!(
        rows[0][1],
        ("examples/sandbox.spec.ts".to_owned(), Some(0.75))
    );
    assert_eq!(rows[0], rows[1]);
    assert_eq!(rows[0], rows[2]);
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
            ("storyprobe", &[]),
            ("sdkprobe", &[]),
            ("statistic", &[]),
            ("luaprobe", &[]),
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
