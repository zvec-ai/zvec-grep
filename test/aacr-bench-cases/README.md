# AACR-Bench zg case files

Two views of the same `zg-proxy3` run (151 PRs, 150 with results):

```
test/aacr-bench-cases/
├── README.md
├── callgraph-cases.jsonl      # 249 caller/callee empty-or-error rows
├── cases.jsonl                # all 270 defect rows (superset)
├── replay-summary.json        # last replay: executed/drifted/skipped
└── scripts/
    ├── build_callgraph_cases.py   # cases.jsonl -> callgraph-cases.jsonl
    └── calibrate_expect.py        # replay log -> expect + replay-summary.json
```

Replayed in process by `rust/crates/zg-engine/tests/aacr_bench_callgraph_cases.rs`;
the worktrees live in the separate `aacr-bench` checkout.

## `callgraph-cases.jsonl` — caller/callee interface (249 rows)

One row per `zvec_grep_callers` / `zvec_grep_callees` answer that was empty
(`No matches`, `No resolved call sites`) or an error (`index unavailable`,
`more than 10 indexed definitions`), replayed through `ZvecGrep::callers` /
`ZvecGrep::callees`.

| field | meaning |
|---|---|
| `id` | `<owner>/<repo>#<commit>-<nn>` |
| `repo`, `head_commit` | worktree directory under `~/aacr-bench/evaluation/repo` and the commit it must be checked out at |
| `tool` | `callers` or `callees` |
| `symbol` | the query string the agent sent |
| `recorded` | what the MCP call answered during the run |
| `expect` | what the same call answers with the current build (`has_edges` means the defect was fixed) |
| `category`, `confidence`, `reference_related`, `observed` | provenance from aacr-bench `reports/zg-151-defects.jsonl` |
| `drifted_from` | present on the 6 rows whose `expect` moved during the first full replay (see `replay-summary.json`) |

Rows left out of this file: 10 partial answers (`has_edges`), 6 MCP transport
EOF rows (`mcp_connection_lost`), 4 volatile rows recorded twice with
contradicting answers, and 1 `search` row. They stay in `cases.jsonl`.

The 249 rows are a strict subset of the 270 in `cases.jsonl`. Regenerate them
with `python3 scripts/build_callgraph_cases.py` (existing `expect` and
`drifted_from` are kept; pass `--reset` to return to the recorded `current`),
and recalibrate `expect` from a replay log with
`python3 scripts/calibrate_expect.py <log>`.

## `cases.jsonl` — all 270 defect rows

Superset with every tool and the MCP-level transport failures. Replayed over
MCP stdio by `rust/crates/zg-engine/tests/aacr_bench_zg_cases.rs`.

## Running

```bash
cd ~/zvec-grep/rust
# contract check (no worktrees needed)
cargo test -p zg-engine --test aacr_bench_callgraph_cases

# replay; only worktrees whose HEAD matches a case and that carry an index
# written by this build execute
cargo test -p zg-engine --test aacr_bench_callgraph_cases -- --ignored --nocapture

# rebuild stale worktree indexes (replaces <worktree>/.zvec-grep, mock embeddings)
ZG_AACR_REINDEX=1 cargo test -p zg-engine --test aacr_bench_callgraph_cases -- --ignored --nocapture

# narrow down
ZG_AACR_FILTER=index_unavailable ...
ZG_AACR_REPO=opencv ...
```

Each executed case prints `PASS` or `FAIL`; the run ends with a summary and a
panic listing drifted cases. `SKIP` lines carry the reason (worktree at another
commit, no index, stale index).

## Replay summary

`replay-summary.json` records the last full replay (release build, 31 worktrees,
23 rebuilt): 81 executed, 75 matched, 6 drifted (bitcoin `ServicesList` /
`FormatServices` / `NetinfoRequestHandler::ServicesList`, langflow
`Vertex::get_result`), 168 skipped because the worktree HEAD was at another
commit. After calibration the same run reports 81/81 PASS in ~8s without
reindexing.

## Related fixture tests

`rust/crates/zg-engine/tests/` holds the small deterministic fixtures behind
the defects: `same_class_member_call_edges.rs`,
`member_receiver_call_edges.rs`, `dotted_scope_input.rs`, plus
`aacr_bench_zg_cases.rs` (MCP stdio replay of all 270 `cases.jsonl` rows).
`tests/support/mod.rs` serves mock embedding connections on a thread each with
a 120s timeout so large worktrees can rebuild.
