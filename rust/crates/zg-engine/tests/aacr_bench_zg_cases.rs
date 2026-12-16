//! Replay of the AACR-Bench zg defect cases through the MCP surface.
//!
//! `cases.jsonl` records 270 queries that zvec-grep answered with `No matches`,
//! `No resolved call sites`, or an error while the `zg-proxy3` run solved 151
//! PRs. Every case keeps the repository, the head commit, the symbol, the
//! recorded answer (`status`) and the answer expected today (`current`, updated
//! where a fix already changed it).
//!
//! The harness speaks MCP over stdio (`zg --server --stdio`) because that is the
//! channel the recorded run used; the CLI answers a few of these symbols
//! differently. Each case is replayed in its worktree and the recorded answer
//! must come back. A mismatch means either the environment changed (index built
//! by another build) or the defect was fixed — both need a human, so the report
//! names both.
//!
//! ```text
//! cargo test -p zg-engine --test aacr_bench_zg_cases -- --ignored --nocapture
//! ```
//!
//! Environment:
//! - `ZG_AACR_REPO_ROOT` worktree parent (default `~/aacr-bench/evaluation/repo`)
//! - `ZG_AACR_CASES`     case file (default `<repo>/test/aacr-bench-cases/cases.jsonl`)
//! - `ZG_AACR_BIN`       force one `zg` binary instead of picking per index version
//! - `ZG_AACR_FILTER`    substring filter on case id / category
//! - `ZG_AACR_LIMIT`     execute at most N cases
//! - `ZG_AACR_TIMEOUT`   seconds per call (default 180)
//! - `ZG_AACR_REQUIRE_ALL=1` fail instead of skipping cases the worktree cannot serve
//!
//! Indexes are not rebuilt: each worktree is replayed with the build that
//! indexed it (v2 → 0.3.0, v3 → 0.3.1). To grade the code under development,
//! rebuild a worktree with that build and pass it as `ZG_AACR_BIN`.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const MANY_DEFINITIONS: &str = "matches more than 10 indexed definitions";

fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
}

fn repo_root() -> PathBuf {
    match std::env::var_os("ZG_AACR_REPO_ROOT") {
        Some(path) => PathBuf::from(path),
        None => home().join("aacr-bench/evaluation/repo"),
    }
}

fn case_file() -> PathBuf {
    match std::env::var_os("ZG_AACR_CASES") {
        Some(path) => PathBuf::from(path),
        None => {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../test/aacr-bench-cases/cases.jsonl")
        }
    }
}

/// One binary per index version: the recorded run indexed with 0.3.0, the later
/// re-verification rebuilt with 0.3.1.
fn binary_for(version: u32) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ZG_AACR_BIN") {
        return Some(PathBuf::from(path));
    }
    let candidate = match version {
        2 => home().join("zvec-grep/.bench-target-v0.3.0/debug/zg"),
        _ => home().join("zvec-grep/rust/target/release/zg"),
    };
    candidate.exists().then_some(candidate)
}

/// Every build gets its own daemon home so the two versions never fight over
/// the same daemon state.
fn daemon_home(version: u32) -> PathBuf {
    std::env::temp_dir().join(format!("zg-aacr-replay-v{version}"))
}

/// ... and its own loopback port, because the default 7999 only fits one daemon.
fn daemon_port(version: u32) -> String {
    if let Some(port) = std::env::var_os(format!("ZG_AACR_PORT_V{version}")) {
        return port.to_string_lossy().into_owned();
    }
    format!("127.0.0.1:{}", 7910 + version)
}

/// The stdio proxy only forwards to a daemon that is already listening: it
/// cannot boot one on its own here, so the replay starts the daemon first and
/// stops it again when the run ends.
struct Daemon {
    bin: PathBuf,
    version: u32,
}

impl Daemon {
    fn start(bin: &Path, version: u32) -> Result<Self, String> {
        let _ = fs::create_dir_all(daemon_home(version));
        let output = Command::new(bin)
            .env("ZVEC_GREP_HOME", daemon_home(version))
            .args(["--server", "on", "--listen", &daemon_port(version)])
            .output()
            .map_err(|error| format!("start daemon v{version}: {error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // A daemon left over from an earlier run already answers on the
            // port; the stdio proxy will reach it either way.
            if !stderr.contains("already in use") {
                return Err(format!("start daemon v{version}: {}", stderr.trim()));
            }
        }
        Ok(Self {
            bin: bin.to_path_buf(),
            version,
        })
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // `--server off` takes no listen address: it stops whatever daemon this
        // home owns.
        let _ = Command::new(&self.bin)
            .env("ZVEC_GREP_HOME", daemon_home(self.version))
            .args(["--server", "off"])
            .output();
    }
}

fn index_version(repo: &Path) -> Option<u32> {
    let text = fs::read_to_string(repo.join(".zvec-grep/manifest.json")).ok()?;
    let rest = text.split("\"indexVersion\"").nth(1)?;
    let digits: String = rest
        .trim_start()
        .trim_start_matches(':')
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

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

fn classify_text(text: &str) -> String {
    if text.contains(MANY_DEFINITIONS) {
        return "invalid_argument_many_definitions".into();
    }
    if text.contains("index is unavailable") || text.contains("NOT_FOUND") {
        return "index_unavailable".into();
    }
    if text.contains("incompatible with the current version") {
        return "index_incompatible".into();
    }
    if text.contains("invalid file glob") {
        return "invalid_glob".into();
    }
    // A multi-definition answer can hold both a resolved and an empty entity;
    // the call sites are what the agent saw, so they win.
    if text.contains("call at ") {
        return "has_edges".into();
    }
    if text.contains("No resolved call sites") {
        return "no_resolved".into();
    }
    if text.contains("No matches") {
        return "no_matches".into();
    }
    format!("error_other: {}", text.lines().next().unwrap_or_default())
}

fn timeout() -> Duration {
    let seconds = std::env::var("ZG_AACR_TIMEOUT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(180u64);
    Duration::from_secs(seconds)
}

/// Kills the proxy if a call never comes back, so one sick case cannot hang the
/// whole replay.
struct Watchdog {
    armed: Arc<AtomicBool>,
}

impl Watchdog {
    fn arm(pid: u32, limit: Duration) -> Self {
        let armed = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&armed);
        thread::spawn(move || {
            let deadline = Instant::now() + limit;
            while Instant::now() < deadline {
                if !flag.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(250));
            }
            if flag.swap(false, Ordering::Relaxed) {
                let _ = Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        });
        Self { armed }
    }

    fn disarm(self) {
        self.armed.store(false, Ordering::Relaxed);
    }
}

/// Reads until the reply carrying `id`; notifications and interleaved log lines
/// are skipped.
fn read_reply(reader: &mut impl BufRead, id: u64) -> Result<Value, String> {
    let mut line = String::new();
    for _ in 0..4000 {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => return Err(format!("EOF before reply to {id}")),
            Ok(_) => {}
            Err(error) => return Err(format!("read: {error}")),
        }
        let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if message["id"] != json!(id) {
            continue;
        }
        if let Some(error) = message.get("error") {
            return Err(error["message"].as_str().unwrap_or_default().to_owned());
        }
        return Ok(message["result"].clone());
    }
    Err(format!("no reply to {id} within 4000 lines"))
}

fn replay(
    bin: &Path,
    version: u32,
    root: &Path,
    tool: &str,
    symbol: &str,
) -> Result<String, String> {
    let mut child = Command::new(bin)
        .current_dir(root)
        .env("ZVEC_GREP_HOME", daemon_home(version))
        .args(["--server", "--stdio", "--listen", &daemon_port(version)])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("spawn {}: {error}", bin.display()))?;
    let watchdog = Watchdog::arm(child.id(), timeout());
    let mut reader = BufReader::new(child.stdout.take().ok_or("no stdout")?);
    // Keep stdin open: closing it makes the proxy exit before answering.
    let mut stdin = child.stdin.take().ok_or("no stdin")?;

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "aacr-bench-replay", "version": "0" },
        },
    });
    // The proxy answers `initialize` before it serves tools, so the call goes
    // out only after the handshake reply.
    let outcome = write_json(&mut stdin, &initialize)
        .and_then(|()| read_reply(&mut reader, 1).map(|_| ()))
        .and_then(|()| {
            let initialized = json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
                "params": {},
            });
            let call = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": format!("zvec_grep_{tool}"),
                    "arguments": { "symbol": symbol, "root": root.to_string_lossy() },
                },
            });
            write_json(&mut stdin, &initialized)?;
            write_json(&mut stdin, &call)?;
            read_reply(&mut reader, 2)
        })
        .and_then(|result| {
            let text = result["content"]
                .as_array()
                .and_then(|items| items.first())
                .and_then(|item| item["text"].as_str())
                .unwrap_or_default()
                .to_owned();
            if result["isError"].as_bool() == Some(true) {
                Err(format!("{tool} failed: {text}"))
            } else {
                Ok(text)
            }
        });

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    watchdog.disarm();
    outcome
}

fn write_json(stdin: &mut impl Write, message: &Value) -> Result<(), String> {
    stdin
        .write_all(format!("{message}\n").as_bytes())
        .and_then(|()| stdin.flush())
        .map_err(|error| format!("write: {error}"))
}

#[test]
#[ignore = "needs the AACR-Bench worktrees and the zg builds that indexed them"]
#[allow(clippy::too_many_lines)]
fn cases_still_reproduce() {
    let cases_path = case_file();
    let text = fs::read_to_string(&cases_path)
        .unwrap_or_else(|error| panic!("read {}: {error}", cases_path.display()));
    let filter = std::env::var("ZG_AACR_FILTER").unwrap_or_default();
    let limit: usize = std::env::var("ZG_AACR_LIMIT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(usize::MAX);
    let require_all = std::env::var("ZG_AACR_REQUIRE_ALL").as_deref() == Ok("1");
    let root = repo_root();

    let mut read = 0usize;
    let mut executed = 0usize;
    let mut skipped = 0usize;
    let mut reproduced = 0usize;
    let mut failures: Vec<String> = Vec::new();
    let mut gates: Vec<String> = Vec::new();
    let mut daemons: Vec<Daemon> = Vec::new();

    let mut skip = |reason: String, id: &str, category: &str, gates: &mut Vec<String>| {
        skipped += 1;
        println!("SKIP {id} [{category}] {reason}");
        if require_all {
            gates.push(format!("{id} [{category}] skipped: {reason}"));
        }
    };

    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        read += 1;
        let case: Value = serde_json::from_str(line).expect("case json");
        let id = case["id"].as_str().unwrap_or("<unnamed>");
        let category = case["category"].as_str().unwrap_or_default();
        if !filter.is_empty() && !id.contains(&filter) && !category.contains(&filter) {
            continue;
        }
        if executed >= limit {
            break;
        }

        if case["repro"].as_str() != Some("engine") {
            skip(
                "connection-loss case, one call cannot reproduce it".into(),
                id,
                category,
                &mut gates,
            );
            continue;
        }
        if case["volatile"].as_bool() == Some(true) {
            skip(
                "recorded twice with contradicting answers".into(),
                id,
                category,
                &mut gates,
            );
            continue;
        }
        let repo_dir = root.join(case["repo"].as_str().unwrap_or_default());
        if !repo_dir.join(".git").exists() {
            skip("worktree missing".into(), id, category, &mut gates);
            continue;
        }
        let head = head_of(&repo_dir).unwrap_or_default();
        let wanted = case["head_commit"].as_str().unwrap_or_default();
        if !head.starts_with(&wanted[..wanted.len().min(12)]) {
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
        let Some(version) = index_version(&repo_dir) else {
            skip("no graph index".into(), id, category, &mut gates);
            continue;
        };
        let Some(bin) = binary_for(version) else {
            skip(
                format!("no zg build for index v{version}"),
                id,
                category,
                &mut gates,
            );
            continue;
        };

        if !daemons.iter().any(|daemon| daemon.version == version) {
            match Daemon::start(&bin, version) {
                Ok(daemon) => daemons.push(daemon),
                Err(message) => {
                    skip(message, id, category, &mut gates);
                    continue;
                }
            }
        }

        let expected = case["current"].as_str().unwrap_or_default();
        let answer = replay(
            &bin,
            version,
            &repo_dir,
            case["tool"].as_str().unwrap_or_default(),
            case["symbol"].as_str().unwrap_or_default(),
        );
        let actual = match answer {
            Ok(text) => classify_text(&text),
            Err(message) => classify_text(&message),
        };
        if actual.starts_with("index_") {
            skip(
                format!("v{version} index unusable: {actual}"),
                id,
                category,
                &mut gates,
            );
            continue;
        }

        executed += 1;
        if actual == expected {
            reproduced += 1;
            println!("PASS {id} [{category}] {expected} (index v{version})");
        } else {
            println!("FAIL {id} [{category}] expected {expected}, got {actual} (index v{version})");
            failures.push(format!(
                "{id} [{category}] {} -> expected {expected}, got {actual}",
                case["symbol"].as_str().unwrap_or_default()
            ));
        }
    }

    println!(
        "\ncases: {read} read, {executed} executed ({reproduced} reproduced, {} drifted), \
         {skipped} skipped (file: {})",
        failures.len(),
        cases_path.display()
    );
    for version in [2u32, 3u32] {
        if let Some(path) = binary_for(version) {
            println!("  index v{version}: {}", path.display());
        }
    }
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
