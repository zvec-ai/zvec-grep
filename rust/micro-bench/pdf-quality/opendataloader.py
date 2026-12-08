#!/usr/bin/env python3
"""Fetch pinned opendataloader inputs and run its unmodified Markdown evaluator."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time


LOCK = Path(__file__).with_name("opendataloader-manifest.json")


def read_json(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def write_json(path: Path, value: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def verify(upstream: Path, lock: dict) -> None:
    """Verify bytes even for a reused cache or a user-supplied local checkout."""
    expected = dict(lock["scoring_sha256"])
    for sample in lock["samples"]:
        expected[sample["pdf"]] = sample["pdf_sha256"]
        expected[sample["ground_truth"]] = sample["ground_truth_sha256"]
    for name, digest in expected.items():
        path = upstream / name
        if not path.is_file() or sha256(path) != digest:
            raise ValueError(f"Pinned opendataloader content mismatch: {path}")
    actual_pdfs = {p.stem for p in (upstream / "pdfs").glob("*.pdf")}
    actual_gt = {p.stem for p in (upstream / "ground-truth/markdown").glob("*.md")}
    expected_ids = {sample["id"] for sample in lock["samples"]}
    if actual_pdfs != expected_ids or actual_gt != expected_ids:
        raise ValueError("Pinned opendataloader corpus must contain exactly the 200 selected PDFs and references")


def prepare(cache_dir: Path, upstream_dir: Path | None = None) -> dict:
    lock = read_json(LOCK)
    cache_dir = cache_dir.resolve()
    cache_dir.mkdir(parents=True, exist_ok=True)
    upstream = upstream_dir.resolve() if upstream_dir else cache_dir / "upstream"
    if upstream_dir is not None:
        if not upstream.exists():
            raise FileNotFoundError(upstream)
        verify(upstream, lock)
    else:
        try:
            verify(upstream, lock)
        except ValueError:
            # A failed fetch/checkout must never leave a reusable final path.
            with tempfile.TemporaryDirectory(prefix=".opendataloader-", dir=cache_dir) as temporary:
                staging = Path(temporary)
                checkout = staging / "upstream"
                env = {**os.environ, "GIT_LFS_SKIP_SMUDGE": "1", "GIT_TERMINAL_PROMPT": "0"}
                subprocess.run(["git", "init", "--quiet", str(checkout)], check=True, env=env)
                subprocess.run(["git", "-C", str(checkout), "remote", "add", "origin", lock["repository"]], check=True, env=env)
                subprocess.run(["git", "-C", str(checkout), "fetch", "--depth=1", "origin", lock["commit"]], check=True, env=env)
                subprocess.run(["git", "-C", str(checkout), "checkout", "--quiet", "--detach", "FETCH_HEAD"], check=True, env=env)
                verify(checkout, lock)
                previous = staging / "previous"
                if os.path.lexists(upstream):
                    upstream.rename(previous)
                try:
                    checkout.rename(upstream)
                except OSError:
                    if os.path.lexists(previous):
                        previous.rename(upstream)
                    raise
    manifest = {
        **lock,
        "lock_sha256": sha256(LOCK),
        "upstream_dir": str(upstream),
        "samples": [
            {**sample, "pdf": str(upstream / sample["pdf"]),
             "ground_truth": str(upstream / sample["ground_truth"])}
            for sample in lock["samples"]
        ],
    }
    write_json(cache_dir / "manifest.json", manifest)
    return manifest


def score(cache_dir: Path, pred_dir: Path, output_dir: Path) -> dict:
    """Keep upstream failures/nulls, and detect its silent per-document skips."""
    lock = read_json(LOCK)
    manifest = read_json(cache_dir / "manifest.json")
    if manifest.get("lock_sha256") != sha256(LOCK):
        raise ValueError("Prepared opendataloader manifest is stale; run prepare again")
    upstream = Path(manifest["upstream_dir"])
    verify(upstream, lock)
    pred_dir = pred_dir.resolve()
    if not pred_dir.is_dir():
        raise FileNotFoundError(pred_dir)
    output_dir = output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)
    engine = output_dir / "official" / "zg"
    markdown = engine / "markdown"
    if engine.exists():
        raise FileExistsError(f"Refusing to mix scoring attempts: {engine}")
    markdown.mkdir(parents=True)
    missing = []
    for sample in lock["samples"]:
        source = pred_dir / (sample["id"] + ".md")
        if source.is_file():
            shutil.copyfile(source, markdown / source.name)
        else:
            missing.append(sample["id"])
    command = [
        sys.executable, str(upstream / "src/evaluator.py"),
        "--ground-truth-dir", str(upstream / "ground-truth/markdown"),
        "--prediction-root", str(engine.parent), "--engine", engine.name,
    ]
    started = time.perf_counter()
    with (output_dir / "scoring.log").open("w", encoding="utf-8") as log:
        process = subprocess.run(command, stdout=log, stderr=subprocess.STDOUT)
    elapsed = time.perf_counter() - started
    official_path = engine / "evaluation.json"
    if process.returncode != 0 or not official_path.is_file():
        write_json(output_dir / "summary.json", {
            "suite": "opendataloader", "status": "failed", "metrics": {},
            "scoring_wall_seconds": elapsed, "scoring_command": command,
            "returncode": process.returncode,
        })
        raise RuntimeError(f"Official opendataloader scorer failed; see {output_dir / 'scoring.log'}")
    official = read_json(official_path)
    documents = official["documents"]
    expected_ids = {sample["id"] for sample in lock["samples"]}
    actual_ids = [doc["document_id"] for doc in documents]
    scoring_failures = sorted(expected_ids - set(actual_ids))
    complete = set(actual_ids) == expected_ids and len(actual_ids) == len(expected_ids)
    metrics = {}
    for key, value in official["metrics"]["score"].items():
        score_name = key.removesuffix("_mean")
        metrics[key] = {
            "value": value,
            "count": sum(doc["scores"][score_name] is not None for doc in documents),
        }
    summary = {
        "suite": "opendataloader", "status": "complete" if complete else "incomplete",
        "scorer_commit": lock["commit"], "lock_sha256": sha256(LOCK),
        "documents": len(expected_ids), "pages": lock["pages"],
        "scored_documents": len(documents), "scoring_failures": scoring_failures,
        "missing_predictions": missing, "missing_predictions_count": len(missing),
        "metrics": metrics, "official_metrics": official["metrics"],
        "scoring_wall_seconds": elapsed, "scoring_command": command,
        "official_result": str(official_path.relative_to(output_dir)),
        "failure_policy": "Missing predictions remain absent. The unmodified upstream scorer reads them as empty text and applies its own zero/null rules; no documents are removed by this wrapper.",
        "overall_definition": "Official mean of per-document means of non-null NID, TEDS and MHS; not the mean of the three corpus means.",
    }
    write_json(output_dir / "summary.json", summary)
    if not complete:
        raise RuntimeError(f"Official scorer skipped or duplicated documents: {scoring_failures}")
    return summary


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    prepare_parser = commands.add_parser("prepare")
    prepare_parser.add_argument("--cache-dir", type=Path, required=True)
    prepare_parser.add_argument("--upstream-dir", type=Path, help="Reuse a local snapshot after checking every pinned file")
    score_parser = commands.add_parser("score")
    score_parser.add_argument("--cache-dir", type=Path, required=True)
    score_parser.add_argument("--pred-dir", type=Path, required=True)
    score_parser.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args()
    if args.command == "prepare":
        result = prepare(args.cache_dir, args.upstream_dir)
        print(json.dumps({"documents": result["documents"], "pages": result["pages"], "commit": result["commit"]}))
    else:
        print(json.dumps(score(args.cache_dir, args.pred_dir, args.output_dir), indent=2))


if __name__ == "__main__":
    main()
