"""Build callgraph-cases.jsonl from cases.jsonl.

`cases.jsonl` holds all 270 AACR-Bench defect rows. This script keeps the
caller/callee interface subset (249 rows): every `zvec_grep_callers` /
`zvec_grep_callees` answer that was empty (`No matches`, `No resolved call
sites`) or an error (`index unavailable`, `more than 10 indexed
definitions`).

Rows already present in `callgraph-cases.jsonl` keep their calibrated `expect`
and `drifted_from` fields; pass `--reset` to drop the calibration and go back
to the `current` value recorded in `cases.jsonl`.

Usage:
    python3 scripts/build_callgraph_cases.py [--reset]
"""

from __future__ import annotations

import argparse
import collections
import json
from pathlib import Path

CASES_DIR = Path(__file__).resolve().parent.parent
SOURCE = CASES_DIR / "cases.jsonl"
OUTPUT = CASES_DIR / "callgraph-cases.jsonl"

REJECTED = {
    "no_matches",
    "no_resolved",
    "index_unavailable",
    "invalid_argument_many_definitions",
    "invalid_glob",
}
EXPECTED = REJECTED | {"has_edges"}
TOOLS = {"callers", "callees"}


def keep(case: dict) -> bool:
    return (
        case["tool"] in TOOLS
        and case["status"] in REJECTED
        and case["repro"] == "engine"
        and not case.get("volatile")
    )


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--reset", action="store_true", help="drop calibrated expect")
    args = parser.parse_args()

    previous = {}
    if OUTPUT.exists():
        previous = {
            row["id"]: row
            for row in (json.loads(line) for line in OUTPUT.read_text().splitlines() if line.strip())
        }

    cases = [json.loads(line) for line in SOURCE.read_text().splitlines() if line.strip()]
    kept = [case for case in cases if keep(case)]
    assert all(case["current"] in EXPECTED for case in kept), "unexpected expectation"

    with OUTPUT.open("w") as out:
        for case in kept:
            row = {
                "id": case["id"],
                "instance_id": case["instance_id"],
                "repo": case["repo"],
                "head_commit": case["head_commit"],
                "tool": case["tool"],
                "symbol": case["symbol"],
                # `recorded` is what the MCP call answered during the run;
                # `expect` is what the same call answers today.
                "recorded": case["status"],
                "expect": case["current"],
                "category": case["category"],
                "confidence": case["confidence"],
                "reference_related": case["reference_related"],
                "observed": case["observed"][:300],
            }
            old = previous.get(case["id"])
            if old and not args.reset:
                row["expect"] = old.get("expect", row["expect"])
                if "drifted_from" in old:
                    row["drifted_from"] = old["drifted_from"]
            out.write(json.dumps(row, ensure_ascii=False) + "\n")

    dropped = collections.Counter(
        "search" if case["tool"] == "search"
        else "mcp_eof" if case["status"] == "mcp_eof"
        else "has_edges" if case["status"] == "has_edges"
        else "volatile"
        for case in cases
        if not keep(case)
    )
    print(f"kept {len(kept)} / {len(cases)} -> {OUTPUT}")
    print("dropped:", dict(dropped))
    print("recorded:", dict(collections.Counter(case["status"] for case in kept)))
    print("expect:  ", dict(collections.Counter(case["current"] for case in kept)))
    print("prs:", len({case["instance_id"] for case in kept}))
    print("repos:", len({case["repo"] for case in kept}))


if __name__ == "__main__":
    main()
