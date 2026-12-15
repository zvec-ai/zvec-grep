#!/usr/bin/env python3
"""Run the production Rust PDF converter and compare unchanged official scores."""

import argparse
import difflib
import hashlib
import importlib.metadata
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import time
from datetime import datetime, timezone

HERE = Path(__file__).resolve().parent
SUITES = ("readoc", "opendataloader")
BASELINE = "d7184bed79b54c2024a8c105ded04d643c508ae1"


def read_json(path):
    return json.loads(Path(path).read_text(encoding="utf-8"))


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2, allow_nan=False) + "\n", encoding="utf-8")


def sha256(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def timestamp():
    return datetime.now(timezone.utc).isoformat()


def extractor_model_cache(root, binary_sha256):
    # Each executable gets an exclusive cache. A populated shared cache must
    # never make different selected models look identical on a repeated run.
    cache = root.resolve() / "extractors" / binary_sha256
    cache.mkdir(parents=True, exist_ok=True)
    return cache


def selected_model(cache):
    # The production PP-S driver loads one ONNX file. A successful warmup in
    # this exclusive cache identifies it without changing the frozen driver.
    # Refuse ambiguous/future multi-model configurations instead of guessing.
    weights = sorted(cache.rglob("*.onnx"))
    if len(weights) != 1 or not weights[0].is_file():
        raise ValueError(f"Expected exactly one model in the extractor's exclusive cache, found {len(weights)}: {cache}")
    return {"path": str(weights[0]), "sha256": sha256(weights[0])}


def corpus_identity(suite, manifest):
    pinned = HERE / f"{suite}-manifest.json"
    lock = read_json(pinned)
    records = lock["files"] if suite == "readoc" else lock["samples"]
    samples = manifest["samples"]
    if [sample["id"] for sample in samples] != [record["id"] for record in records]:
        raise ValueError(f"{suite}: prepared corpus differs from the pinned sample inventory/order")
    contents = []
    for sample, record in zip(samples, records):
        pdf = sha256(sample["pdf"])
        gold_key = "gold" if suite == "readoc" else "ground_truth"
        gold = sha256(sample[gold_key])
        if pdf != record.get("sha256", record.get("pdf_sha256")) or gold != record[f"{gold_key}_sha256"]:
            raise ValueError(f"{suite}/{sample['id']}: pinned PDF or reference checksum mismatch")
        contents.append({"id": sample["id"], "pdf_sha256": pdf, "reference_sha256": gold})
    return {"manifest_sha256": sha256(pinned),
            "corpus_sha256": hashlib.sha256(json.dumps(contents, sort_keys=True).encode()).hexdigest()}


def unified_patch(old, new, name):
    lines = difflib.unified_diff(old.splitlines(keepends=True), new.splitlines(keepends=True),
                                 fromfile=f"baseline/{name}.md", tofile=f"candidate/{name}.md")
    return "".join(line if line.endswith("\n") else line + "\n\\ No newline at end of file\n"
                   for line in lines)


def verify_runtime(build):
    runtime = build["ort_runtime"]
    if sha256(runtime["path"]) != runtime["sha256"]:
        raise ValueError("ONNX Runtime library changed after build metadata was recorded")


def prepare(args):
    for suite in SUITES:
        subprocess.run([sys.executable, str(HERE / f"{suite}.py"), "prepare",
                        "--cache-dir", str(args.cache_dir.resolve() / suite)], check=True)


def extract(command, sample, output, env, timeout):
    output.mkdir(parents=True)
    row = {"id": sample["id"], "input_sha256": sha256(sample["pdf"]), "command": command}
    expected = sample.get("sha256", sample.get("pdf_sha256"))
    if not expected or row["input_sha256"] != expected:
        raise ValueError(f"Pinned input checksum mismatch: {sample['pdf']}")
    with (output / "process.log").open("wb") as log:
        started = time.perf_counter()
        try:
            process = subprocess.run(command, env={**env, "ZG_PDF_SAMPLE": str(sample["pdf"]),
                                                   "ZG_PDF_OUTPUT": str(output)},
                                     stdout=log, stderr=subprocess.STDOUT, timeout=timeout)
            row["returncode"] = process.returncode
        except subprocess.TimeoutExpired:
            row.update(returncode=None, error=f"Timed out after {timeout} seconds")
    row["process_wall_seconds"] = time.perf_counter() - started
    prediction = output / "conversion.md"
    timing = output / "timing.json"
    row["success"] = row["returncode"] == 0 and prediction.is_file() and timing.is_file()
    if row["success"]:
        row["prediction_sha256"] = sha256(prediction)
        row["converter_timing"] = read_json(timing)
        row["conversion_seconds"] = row["converter_timing"]["elapsed_ms"] / 1000
    else:
        row.setdefault("error", "Rust extraction smoke failed or did not write complete output; see process.log")
    write_json(output / "record.json", row)
    return row


def run(args):
    output = args.output_dir.resolve()
    output.mkdir(parents=True, exist_ok=False)
    build = read_json(args.build_json)
    binary = Path(build["executable"]).resolve()
    if sha256(binary) != build["executable_sha256"]:
        raise ValueError("Extractor executable changed after build metadata was recorded")
    verify_runtime(build)
    model_cache = extractor_model_cache(args.model_cache, build["executable_sha256"])
    env = {**os.environ, **build.get("runtime_env", {}),
           "ZG_PDF_MODEL_CACHE": str(model_cache)}
    # A renamed/removed test must not silently report success with zero tests.
    test_name = build["test_name"]
    listing = subprocess.check_output([str(binary), "--list", "--ignored"], env=env, text=True)
    if f"{test_name}: test" not in listing.splitlines():
        raise RuntimeError(f"Required production extraction entry point is absent: {test_name}")
    command = [str(binary), "--exact", test_name, "--ignored", "--nocapture"]
    report = {
        "schema": 2, "started_at": timestamp(), "build": build, "model_cache": str(model_cache),
        "binary_sha256": sha256(binary), "harness_sha256": sha256(__file__),
        "environment": {"platform": platform.platform(), "machine": platform.machine(),
                        "python": sys.version, "cpu_count": os.cpu_count(),
                        "pp_s_device": "cpu", "compute_threads": "host_available_parallelism",
                        "ort_threading": "production_defaults",
                        "packages": sorted(f"{d.metadata['Name']}=={d.version}" for d in importlib.metadata.distributions())},
        "protocol": {
            "repetitions": 1, "order": list(SUITES), "timeout_seconds_per_document": args.timeout,
            "entry_point": "pdf_native_layout_smoke", "failure_policy": "Retain failed documents as missing predictions; official scorers use empty text. Never drop them from the fixed corpus.",
            "warmup": "One first READoc PDF before measurement, to populate disk model cache; retained separately. Each measured PDF runs in a fresh process with model initialization.",
            "conversion_time": "Sum of successful Rust elapsed_ms: file read + model initialization + LiteParse + page rendering + PP-S + Markdown assembly. Excludes process startup, entity extraction, writes and scoring. Failed conversions have no Rust timing.",
            "process_time": "Sum of wall time for every measured subprocess, including failures, process startup, model initialization, entity extraction and artifact writes; excludes warmup, build, downloads and scoring.",
        }, "suites": {}, "errors": [],
    }
    write_json(output / "summary.json", report)
    first_manifest = read_json(args.cache_dir / "readoc" / "manifest.json")
    report["warmup"] = extract(command, first_manifest["samples"][0], output / "warmup", env, args.timeout)
    if not report["warmup"]["success"]:
        report["errors"].append("Warmup failed; measured documents are still retained and attempted.")
    try:
        report["model"] = selected_model(model_cache)
    except ValueError as error:
        report.update(complete=False, finished_at=timestamp())
        report["errors"].append(str(error))
        write_json(output / "summary.json", report)
        return 1
    for suite in SUITES:
        suite_output = output / suite
        predictions = suite_output / "predictions"
        predictions.mkdir(parents=True)
        manifest_path = args.cache_dir / suite / "manifest.json"
        manifest = read_json(manifest_path)
        samples = manifest["samples"]
        ids = [sample["id"] for sample in samples]
        if len(ids) != len(set(ids)) or any(Path(name).name != name for name in ids):
            raise ValueError(f"Invalid or duplicate sample IDs in {suite}")
        write_json(suite_output / "data-manifest.json", manifest)
        suite_report = {
            **corpus_identity(suite, manifest), "adapter_sha256": sha256(HERE / f"{suite}.py"),
            "expected": len(samples), "documents": [], "scoring": None,
        }
        report["suites"][suite] = suite_report
        for index, sample in enumerate(samples, 1):
            row = extract(command, sample, suite_output / "documents" / sample["id"], env, args.timeout)
            if row["success"]:
                shutil.copyfile(suite_output / "documents" / sample["id"] / "conversion.md",
                                predictions / f"{sample['id']}.md")
            suite_report["documents"].append(row)
            print(f"{suite} {index}/{len(samples)} {sample['id']}: {'ok' if row['success'] else 'FAILED'} ({row['process_wall_seconds']:.2f}s)", flush=True)
            write_json(output / "summary.json", report)
        rows = suite_report["documents"]
        suite_report.update(
            succeeded=sum(row["success"] for row in rows),
            failed=sum(not row["success"] for row in rows),
            process_wall_seconds=sum(row["process_wall_seconds"] for row in rows),
            conversion_seconds=sum(row.get("conversion_seconds", 0) for row in rows),
            conversion_timed_documents=sum("conversion_seconds" in row for row in rows),
        )
        started = time.perf_counter()
        with (suite_output / "scoring.log").open("wb") as log:
            process = subprocess.run([sys.executable, str(HERE / f"{suite}.py"), "score",
                                      "--cache-dir", str(args.cache_dir.resolve() / suite),
                                      "--pred-dir", str(predictions), "--output-dir", str(suite_output / "scores")],
                                     stdout=log, stderr=subprocess.STDOUT)
        suite_report["scoring_wall_seconds"] = time.perf_counter() - started
        if process.returncode == 0:
            suite_report["scoring"] = read_json(suite_output / "scores" / "summary.json")
        else:
            report["errors"].append(f"{suite} official scoring failed ({process.returncode}); see scoring.log")
        write_json(output / "summary.json", report)
    try:
        if selected_model(model_cache) != report["model"]:
            report["errors"].append("Selected model changed during evaluation")
        verify_runtime(build)
    except ValueError as error:
        report["errors"].append(str(error))
    if sha256(binary) != report["binary_sha256"]:
        report["errors"].append("Extractor executable changed during evaluation")
    report["finished_at"] = timestamp()
    report["complete"] = not report["errors"] and all(not suite["failed"] for suite in report["suites"].values())
    write_json(output / "summary.json", report)
    return 0 if report["complete"] else 1


def number(value):
    return "n/a" if value is None else f"{value:.6f}"


def compare(args):
    output = args.output_dir.resolve()
    output.mkdir(parents=True, exist_ok=False)
    baseline = read_json(args.baseline_dir / "summary.json")
    candidate = read_json(args.candidate_dir / "summary.json")
    comparison = {"schema": 2, "baseline_commit": baseline["build"]["source_commit"],
                  "candidate_commit": candidate["build"]["source_commit"],
                  "complete": baseline.get("complete", False) and candidate.get("complete", False),
                  "suites": {}}
    for variant in (baseline, candidate):
        if set(variant["suites"]) != set(SUITES):
            raise ValueError("A comparison requires both complete fixed suite inventories")
        for suite_name, suite in variant["suites"].items():
            if len(suite["documents"]) != suite["expected"]:
                raise ValueError("Measured document count differs from the fixed corpus")
            if len({row["id"] for row in suite["documents"]}) != suite["expected"]:
                raise ValueError("Measured document IDs are not unique")
            scoring = suite.get("scoring")
            if not scoring or scoring.get("status") != "complete" or not scoring.get("metrics"):
                comparison["complete"] = False
            elif suite_name == "readoc":
                if scoring.get("samples_expected") != suite["expected"] or scoring.get("samples_scored") != suite["expected"]:
                    raise ValueError("readoc: official scorer coverage differs from measured corpus")
                if scoring.get("missing_predictions") != suite["failed"]:
                    raise ValueError("readoc: official missing predictions differ from extraction failures")
            else:
                if scoring.get("documents") != suite["expected"] or scoring.get("scored_documents") != suite["expected"]:
                    raise ValueError("opendataloader: official scorer coverage differs from measured corpus")
                if scoring.get("missing_predictions_count") != suite["failed"]:
                    raise ValueError("opendataloader: official missing predictions differ from extraction failures")
            if suite["failed"] or suite["succeeded"] != suite["expected"]:
                comparison["complete"] = False
            if any(not row["success"] for row in suite["documents"]):
                comparison["complete"] = False
    if baseline["harness_sha256"] != candidate["harness_sha256"] or baseline["protocol"] != candidate["protocol"]:
        raise ValueError("Cannot compare runs made with different harnesses or protocols")
    if baseline["environment"] != candidate["environment"]:
        raise ValueError("Cannot compare runs with different environments")
    if not baseline.get("model") or not candidate.get("model"):
        raise ValueError("Cannot compare runs without exclusive-cache model evidence; rerun extraction")
    if baseline["model"]["sha256"] != candidate["model"]["sha256"]:
        raise ValueError("Cannot compare runs with different selected model weights")
    if baseline["build"]["ort_runtime"]["sha256"] != candidate["build"]["ort_runtime"]["sha256"]:
        raise ValueError("Cannot compare runs with different ONNX Runtime libraries")
    lines = ["# PDF extraction quality comparison", "",
             f"Baseline: `{comparison['baseline_commit']}`; candidate: `{comparison['candidate_commit']}`.", "",
             f"Status: **{'complete' if comparison['complete'] else 'incomplete — inspect failures'}**. One pass, CPU; all fixed samples retained.", ""]
    for suite in SUITES:
        base = baseline["suites"][suite]
        head = candidate["suites"][suite]
        for key in ("manifest_sha256", "corpus_sha256", "adapter_sha256", "expected"):
            if base[key] != head[key]:
                raise ValueError(f"{suite}: mismatched {key}")
        base_rows = {row["id"]: row for row in base["documents"]}
        head_rows = {row["id"]: row for row in head["documents"]}
        if set(base_rows) != set(head_rows):
            raise ValueError(f"{suite}: different document sets")
        changes = []
        identical = 0
        for name, before in base_rows.items():
            after = head_rows[name]
            if before["input_sha256"] != after["input_sha256"]:
                raise ValueError(f"{suite}/{name}: input changed")
            if before["success"] and after["success"] and before["prediction_sha256"] == after["prediction_sha256"]:
                identical += 1
                continue
            old = args.baseline_dir / suite / "predictions" / f"{name}.md"
            new = args.candidate_dir / suite / "predictions" / f"{name}.md"
            diff = output / "diffs" / suite / f"{name}.diff"
            diff.parent.mkdir(parents=True, exist_ok=True)
            diff.write_text(unified_patch(
                old.read_text(encoding="utf-8") if old.exists() else "",
                new.read_text(encoding="utf-8") if new.exists() else "", name), encoding="utf-8")
            changes.append({"id": name, "baseline_success": before["success"], "candidate_success": after["success"],
                            "diff": str(diff.relative_to(output))})
        metrics = {}
        lines += [f"## {suite}", "", f"Samples: {base['expected']}; identical successful Markdown: {identical}.", "",
                  "| Measurement | Baseline | Candidate |", "| --- | ---: | ---: |",
                  f"| Extraction success / failure | {base['succeeded']} / {base['failed']} | {head['succeeded']} / {head['failed']} |",
                  f"| Rust conversion seconds (timed documents) | {base['conversion_seconds']:.3f} ({base['conversion_timed_documents']}) | {head['conversion_seconds']:.3f} ({head['conversion_timed_documents']}) |",
                  f"| All subprocess wall seconds | {base['process_wall_seconds']:.3f} | {head['process_wall_seconds']:.3f} |",
                  f"| Scoring wall seconds | {base['scoring_wall_seconds']:.3f} | {head['scoring_wall_seconds']:.3f} |", ""]
        if base["scoring"] is not None and head["scoring"] is not None:
            a, b = base["scoring"]["metrics"], head["scoring"]["metrics"]
            if set(a) != set(b):
                raise ValueError(f"{suite}: different metric sets")
            lines += ["| Official metric (higher is better) | Baseline (n) | Candidate (n) | Delta |",
                      "| --- | ---: | ---: | ---: |"]
            for name in a:
                delta = b[name]["value"] - a[name]["value"] if a[name]["value"] is not None and b[name]["value"] is not None else None
                metrics[name] = {"baseline": a[name], "candidate": b[name], "delta": delta}
                lines.append(f"| {name} | {number(a[name]['value'])} ({a[name]['count']}) | {number(b[name]['value'])} ({b[name]['count']}) | {number(delta)} |")
        else:
            lines.append("Official scores unavailable: inspect the per-version scoring logs.")
        lines += ["", "Changed/failed documents:", ""]
        lines += [f"- [{row['id']}]({row['diff']}) (success: {row['baseline_success']} → {row['candidate_success']})" for row in changes] or ["None."]
        lines += [""]
        comparison["suites"][suite] = {"metrics": metrics, "identical_markdown": identical, "changes": changes}
    lines += ["## Timing and evidence", "", baseline["protocol"]["warmup"], "",
              baseline["protocol"]["conversion_time"], "", baseline["protocol"]["process_time"], "",
              "Each version retains predictions, per-document process logs/timings/source maps, exact manifests, official score output and metric denominators. Failure counts are diagnostics, not quality scores.", ""]
    write_json(output / "comparison.json", comparison)
    (output / "report.md").write_text("\n".join(lines), encoding="utf-8")
    print("\n".join(lines))
    return 0 if comparison["complete"] else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    setup = commands.add_parser("prepare")
    setup.add_argument("--cache-dir", type=Path, required=True)
    execute = commands.add_parser("run")
    execute.add_argument("--cache-dir", type=Path, required=True)
    execute.add_argument("--build-json", type=Path, required=True)
    execute.add_argument("--output-dir", type=Path, required=True)
    execute.add_argument("--model-cache", type=Path, required=True)
    execute.add_argument("--timeout", type=int, default=180)
    diff = commands.add_parser("compare")
    diff.add_argument("--baseline-dir", type=Path, required=True)
    diff.add_argument("--candidate-dir", type=Path, required=True)
    diff.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args()
    return {"prepare": prepare, "run": run, "compare": compare}[args.command](args)


if __name__ == "__main__":
    sys.exit(main())
