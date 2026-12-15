"""Calibrate `expect` from a replay log and write replay-summary.json.

Reads `callgraph-cases.jsonl` plus the `--nocapture` output of
`cargo test -p zg-engine --test aacr_bench_callgraph_cases -- --ignored`:

- `replay-summary.json`: executed/drifted/skipped counts, per-repo breakdown,
  skip reasons and the cases whose answer moved.
- `callgraph-cases.jsonl`: drifted rows get the replayed answer as `expect` and
  keep the old value in `drifted_from`.

Usage:
    python3 scripts/calibrate_expect.py /tmp/aacr-replay.log
"""

from __future__ import annotations

import collections
import json
import re
import sys
from pathlib import Path

CASES_DIR = Path(__file__).resolve().parent.parent
CASES = CASES_DIR / "callgraph-cases.jsonl"
SUMMARY = CASES_DIR / "replay-summary.json"

PASS = re.compile(r"^PASS (\S+) \[([^\]]+)\] (?:(\S+) \()?([a-z_]+)\)?$")
FAIL = re.compile(
    r"^FAIL (\S+) \[([^\]]+)\] (.+?): expected ([a-z_]+), got ([a-z_]+) \(recorded ([a-z_]+)\)$"
)
SKIP = re.compile(r"^SKIP (\S+) \[([^\]]+)\] (.+)$")
TOTAL = re.compile(r"^cases: (\d+) executed \((\d+) reproduced, (\d+) drifted\), (\d+) skipped$")


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: calibrate_expect.py <replay.log>")
    log = Path(sys.argv[1])
    lines = log.read_text().splitlines()
    passed: dict[str, str] = {}
    failed: dict[str, dict] = {}
    skipped: dict[str, str] = {}
    declared: tuple[int, int, int, int] | None = None
    for line in lines:
        if match := PASS.match(line):
            passed[match.group(1)] = match.group(4)
        elif match := FAIL.match(line):
            failed[match.group(1)] = {
                "category": match.group(2),
                "symbol": match.group(3),
                "expected": match.group(4),
                "actual": match.group(5),
                "recorded": match.group(6),
            }
        elif match := SKIP.match(line):
            skipped[match.group(1)] = match.group(3)
        elif match := TOTAL.match(line):
            declared = tuple(int(part) for part in match.groups())

    cases = [json.loads(line) for line in CASES.read_text().splitlines() if line.strip()]
    by_id = {case["id"]: case for case in cases}
    drift = []
    for case_id, info in failed.items():
        case = by_id[case_id]
        case["drifted_from"] = case["expect"]
        case["expect"] = info["actual"]
        drift.append({"id": case_id, **info})

    with CASES.open("w") as out:
        for case in cases:
            out.write(json.dumps(case, ensure_ascii=False) + "\n")

    skip_reasons = collections.Counter()
    for reason in skipped.values():
        if reason.startswith("worktree at"):
            skip_reasons["worktree at another commit"] += 1
        elif "predates schema" in reason:
            skip_reasons["index predates schema 3"] += 1
        elif reason == "no graph index":
            skip_reasons["no graph index"] += 1
        else:
            skip_reasons[reason.split(";")[0].split(":")[0]] += 1

    repos = collections.Counter(by_id[case_id]["repo"] for case_id in passed | failed)
    summary = {
        "log": str(log),
        "executed": len(passed) + len(failed),
        "matched": len(passed),
        "drifted": drift,
        "skipped": len(skipped),
        "skip_reasons": dict(skip_reasons),
        "repos_executed": len(repos),
        "repo_counts": dict(repos.most_common()),
        "declared": {
            "executed": declared[0],
            "reproduced": declared[1],
            "drifted": declared[2],
            "skipped": declared[3],
        }
        if declared
        else None,
    }
    SUMMARY.write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n")
    print(json.dumps({k: v for k, v in summary.items() if k != "repo_counts"}, indent=2, ensure_ascii=False))


if __name__ == "__main__":
    main()
