//! Replay of the AACR-Bench caller/callee rejections through the engine API.
//!
//! `callgraph-cases.jsonl` holds the 249 rows of the `zg-proxy3` run whose
//! `zvec_grep_callers` / `zvec_grep_callees` answer was empty (`No matches`,
//! `No resolved call sites`) or an interface error (`index unavailable`,
//! `more than 10 indexed definitions`). Rows answered through `search`, the six
//! MCP transport EOFs, the ten partial answers (`has_edges`) and the four
//! volatile rows stay in `cases.jsonl` only.
//!
//! Every case keeps what the run recorded (`recorded`) and what the same call
//! answers with today's build (`expect`). The test calls
//! [`ZvecGrep::callers`] / [`ZvecGrep::callees`] in process — no MCP proxy, no
//! daemon, no CLI — and classifies the answer the same way the text renderer
//! does, so `No matches` and `No resolved call sites` stay distinguishable.
//!
//! ```text
//! cargo test -p zg-engine --test aacr_bench_callgraph_cases -- --ignored --nocapture
//! ```
//!
//! Environment:
//! - `ZG_AACR_REPO_ROOT` worktree parent (default `~/aacr-bench/evaluation/repo`)
//! - `ZG_AACR_CASES`     case file (default `<repo>/test/aacr-bench-cases/callgraph-cases.jsonl`)
//! - `ZG_AACR_FILTER`    substring filter on case id, category or symbol
//! - `ZG_AACR_REPO`      substring filter on the repository directory name
//! - `ZG_AACR_LIMIT`     execute at most N cases
//! - `ZG_AACR_REINDEX=1` rebuild worktrees whose index predates schema 3.
//!   This replaces `<worktree>/.zvec-grep` with a mock-embedding index, so the
//!   original semantic vectors are lost; leave it off unless replaying.
//! - `ZG_AACR_REQUIRE_ALL=1` fail instead of skipping cases the worktree cannot serve
//!
//! A worktree only serves the cases whose `head_commit` it is checked out at,
//! and only when its index was written by the current schema. Everything else
//! is reported as a skip with the reason, never silently dropped.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use support::{EmbeddingServer, configure_remote_model, index_options};
use zg_engine::{EngineError, ZvecGrep, api::relationships::RelationshipOptions};

/// Answers a caller/callee query can produce, in the order the renderer checks.
const ANSWERS: [&str; 7] = [
    "has_edges",
    "no_resolved",
    "no_matches",
    "index_unavailable",
    "invalid_argument_many_definitions",
    "invalid_glob",
    "error_other",
];

const RECORDED: [&str; 5] = [
    "no_matches",
    "no_resolved",
    "index_unavailable",
    "invalid_argument_many_definitions",
    "invalid_glob",
];

/// Fingerprint of the index schema this build reads.
const CURRENT_INDEX_VERSION: u32 = 3;

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

fn repo_root() -> PathBuf {
    std::env::var_os("ZG_AACR_REPO_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join("aacr-bench/evaluation/repo"))
}

fn case_file() -> PathBuf {
    std::env::var_os("ZG_AACR_CASES")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../test/aacr-bench-cases/callgraph-cases.jsonl")
        })
}

fn cases() -> Vec<Value> {
    let path = case_file();
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("case json"))
        .collect()
}

/// `git rev-parse HEAD`, or `None` when the directory is not a worktree.
fn head_of(repo: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// `indexVersion` from `.zvec-grep/manifest.json`, or `None` without an index.
fn index_version(repo: &Path) -> Option<u32> {
    let text = fs::read_to_string(repo.join(".zvec-grep/manifest.json")).ok()?;
    let rest = text.split("\"indexVersion\"").nth(1)?;
    let digits: String = rest
        .trim_start()
        .trim_start_matches(':')
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Same classification the text renderer applies to a successful reply.
fn classify(matches: &[zg_engine::api::relationships::SymbolRelationships]) -> &'static str {
    if matches.is_empty() {
        "no_matches"
    } else if matches.iter().all(|matched| matched.edges.is_empty()) {
        "no_resolved"
    } else {
        "has_edges"
    }
}

/// Interface errors are part of the case set, so they are classified too.
fn classify_error(error: &EngineError) -> &'static str {
    let message = error.message();
    if message.contains("more than 10 indexed definitions") {
        "invalid_argument_many_definitions"
    } else if message.contains("invalid file glob") {
        "invalid_glob"
    } else if message.contains("index is unavailable") || error.code() == EngineError::NOT_FOUND {
        "index_unavailable"
    } else if message.contains("incompatible with the current version") {
        "index_incompatible"
    } else if message.contains("graph support is disabled") {
        "graph_disabled"
    } else {
        "error_other"
    }
}

async fn rebuild(repo: &Path, server: &EmbeddingServer) -> Result<(), String> {
    configure_remote_model(repo, server.address).map_err(|error| format!("configure: {error}"))?;
    let engine = ZvecGrep::new();
    let mut options = index_options(repo);
    options.graph_indexing = Some(true);
    options.rebuild = true;
    let indexed = engine.index(options).await;
    engine.close();
    let indexed = indexed.map_err(|error| format!("index: {error}"))?;
    if indexed.files_failed > 0 {
        // Unreadable sources (encrypted PDFs, skipped formats) do not make the
        // graph index unusable; the queries below still answered.
        println!(
            "  rebuilt {} with {} failed file(s)",
            repo.display(),
            indexed.files_failed
        );
    }
    Ok(())
}

/// Replays one case and returns its answer label.
async fn answer(engine: &ZvecGrep, root: &Path, case: &Value, quiet: bool) -> String {
    let options = RelationshipOptions {
        root: Some(root.to_path_buf()),
        symbol: case["symbol"].as_str().unwrap_or_default().to_owned(),
        limit: Some(zg_engine::api::relationships::MAX_RELATIONSHIP_EDGES),
        ..RelationshipOptions::default()
    };
    let outcome = match case["tool"].as_str().unwrap_or_default() {
        "callers" => engine.callers(options).await,
        "callees" => engine.callees(options).await,
        other => panic!("unknown tool {other}"),
    };
    match outcome {
        Ok(result) => classify(&result.matches).to_owned(),
        Err(error) => {
            if !quiet {
                println!(
                    "  error [{}] {}: {}",
                    case["id"].as_str().unwrap_or_default(),
                    error.code(),
                    error.message()
                );
            }
            classify_error(&error).to_owned()
        }
    }
}

#[test]
fn case_file_stays_inside_the_caller_callee_surface() {
    let read = cases();
    assert!(
        !read.is_empty(),
        "empty case file: {}",
        case_file().display()
    );
    let mut seen = std::collections::HashSet::new();
    for case in &read {
        let id = case["id"].as_str().expect("case id");
        assert!(seen.insert(id.to_owned()), "duplicate case id {id}");
        assert!(
            matches!(case["tool"].as_str(), Some("callers" | "callees")),
            "{id}: tool must be callers or callees"
        );
        let recorded = case["recorded"].as_str().expect("recorded answer");
        assert!(
            RECORDED.contains(&recorded),
            "{id}: unexpected recorded {recorded}"
        );
        let expect = case["expect"].as_str().expect("expected answer");
        assert!(
            ANSWERS.contains(&expect),
            "{id}: unexpected expect {expect}"
        );
        for field in ["repo", "head_commit", "symbol", "category"] {
            assert!(
                case[field].as_str().is_some_and(|value| !value.is_empty()),
                "{id}: missing {field}"
            );
        }
    }
    println!("{} caller/callee cases", read.len());
}

#[tokio::test]
#[ignore = "needs the AACR-Bench worktrees and the zg builds that indexed them"]
async fn cases_replay_through_the_engine_api() {
    let filter = std::env::var("ZG_AACR_FILTER").unwrap_or_default();
    let repo_filter = std::env::var("ZG_AACR_REPO").unwrap_or_default();
    let limit: usize = std::env::var("ZG_AACR_LIMIT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(usize::MAX);
    let reindex = std::env::var("ZG_AACR_REINDEX").as_deref() == Ok("1");
    let require_all = std::env::var("ZG_AACR_REQUIRE_ALL").as_deref() == Ok("1");
    let root = repo_root();
    let server = reindex.then(|| EmbeddingServer::start().expect("embedding server"));

    let (mut executed, mut reproduced, mut skipped) = (0usize, 0usize, 0usize);
    let mut rebuilt: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut failures: Vec<String> = Vec::new();
    let mut gates: Vec<String> = Vec::new();
    let mut skip = |reason: String, id: &str, category: &str, gates: &mut Vec<String>| {
        skipped += 1;
        println!("SKIP {id} [{category}] {reason}");
        if require_all {
            gates.push(format!("{id} [{category}] skipped: {reason}"));
        }
    };

    let engine = ZvecGrep::new();
    for case in cases() {
        let id = case["id"].as_str().unwrap_or("<unnamed>");
        let category = case["category"].as_str().unwrap_or_default();
        let symbol = case["symbol"].as_str().unwrap_or_default();
        if !filter.is_empty()
            && !id.contains(&filter)
            && !category.contains(&filter)
            && !symbol.contains(&filter)
        {
            continue;
        }
        let repo = case["repo"].as_str().unwrap_or_default();
        if !repo_filter.is_empty() && !repo.contains(&repo_filter) {
            continue;
        }
        if executed >= limit {
            break;
        }

        let worktree = root.join(repo);
        if !worktree.join(".git").exists() {
            skip("worktree missing".into(), id, category, &mut gates);
            continue;
        }
        let head = head_of(&worktree).unwrap_or_default();
        let wanted = case["head_commit"].as_str().unwrap_or_default();
        if !head.is_empty() && !head.starts_with(&wanted[..wanted.len().min(12)]) {
            skip(
                format!(
                    "worktree at {} (case head {})",
                    &head[..head.len().min(12)],
                    &wanted[..wanted.len().min(12)]
                ),
                id,
                category,
                &mut gates,
            );
            continue;
        }
        match index_version(&worktree) {
            Some(CURRENT_INDEX_VERSION) if !reindex => {}
            Some(_) if reindex => {}
            Some(version) if !reindex => {
                skip(
                    format!(
                        "index v{version} predates schema {CURRENT_INDEX_VERSION}; set ZG_AACR_REINDEX=1"
                    ),
                    id,
                    category,
                    &mut gates,
                );
                continue;
            }
            None if reindex => {}
            None => {
                skip("no graph index".into(), id, category, &mut gates);
                continue;
            }
            _ => {}
        }
        // A version-3 manifest can still carry a descriptor written by an older
        // build (for example `graphIndexing` before `graph`), which only fails
        // when the index is opened. Probe once per repository: a workspace this
        // build already indexed answers without `index_incompatible`, so only
        // stale workspaces pay for a rebuild.
        if reindex && !rebuilt.contains(repo) {
            let probe = answer(&engine, &worktree, &case, true).await;
            if matches!(
                probe.as_str(),
                "index_incompatible" | "index_unavailable" | "graph_disabled"
            ) {
                println!("REINDEX {repo} ({probe})");
                if let Err(message) = rebuild(&worktree, server.as_ref().expect("server")).await {
                    skip(message, id, category, &mut gates);
                    continue;
                }
            }
            rebuilt.insert(repo.to_owned());
        }

        let expect = case["expect"].as_str().unwrap_or_default();
        let actual = answer(&engine, &worktree, &case, false).await;
        if actual.starts_with("index_") {
            skip(
                format!("index unusable: {actual}; set ZG_AACR_REINDEX=1 to rebuild"),
                id,
                category,
                &mut gates,
            );
            continue;
        }
        executed += 1;
        if actual == expect {
            reproduced += 1;
            println!(
                "PASS {id} [{category}] {} ({actual})",
                case["tool"].as_str().unwrap_or_default()
            );
        } else {
            println!(
                "FAIL {id} [{category}] {symbol}: expected {expect}, got {actual} (recorded {})",
                case["recorded"].as_str().unwrap_or_default()
            );
            failures.push(format!(
                "{id} [{category}] {symbol} -> expected {expect}, got {actual}"
            ));
        }
    }
    engine.close();

    println!(
        "\ncases: {executed} executed ({reproduced} reproduced, {} drifted), {skipped} skipped",
        failures.len()
    );
    if !failures.is_empty() {
        let sample = failures
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n  ");
        panic!(
            "{} case(s) no longer reproduce:\n  {sample}",
            failures.len()
        );
    }
    if !gates.is_empty() {
        let sample = gates
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n  ");
        panic!("{} case(s) could not run:\n  {sample}", gates.len());
    }
    assert!(
        executed > 0,
        "no case executed; check ZG_AACR_REPO_ROOT, worktree heads and indexes"
    );
}
