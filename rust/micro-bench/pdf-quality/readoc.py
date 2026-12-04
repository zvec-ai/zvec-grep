#!/usr/bin/env python3
"""Obtain the frozen READoc subset and call its unchanged official evaluator."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import importlib.metadata
import json
import math
import os
from pathlib import Path
import platform
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import traceback
import urllib.request
import zipfile
import zlib

HERE = Path(__file__).resolve().parent
MANIFEST = HERE / "readoc-manifest.json"
WORDNET_URL = "https://raw.githubusercontent.com/nltk/nltk_data/550b6625bcef1f2abff2ff770a5a0d272c9c6b2a/packages/corpora/wordnet.zip"
WORDNET_SHA256 = "cbda5ea6eef7f36a97a43d4a75f85e07fccbb4f23657d27b4ccbc93e2646ab59"
PANDOC = {
    ("Linux", "x86_64"): ("pandoc-3.2.1-linux-amd64.tar.gz", "3568b0ab38aa8c7ddce0812fa9f7bea8aa43d1657c5e1e816ed92807719c0e2d"),
    ("Darwin", "arm64"): ("pandoc-3.2.1-arm64-macOS.zip", "ba8121d7f8bd0ad1ad1b271b669b4f4ac11c1fe6d800fe45c3c6ceafbee6f9f1"),
}
METRICS = {
    "text_eds": ("plain", "metrics", "edit_dist_sim"),
    "text_f1": ("plain", "metrics", "f_measure"),
    "head_eds": ("head", "concated", "edit_dist_sim"),
    "head_teds": ("head", "logical", "teds"),
    "inline_eds": ("math", "inline_concated", "edit_dist_sim"),
    "outline_eds": ("math", "outline_concated", "edit_dist_sim"),
    "table_eds": ("table", "concated", "edit_dist_sim"),
    "table_teds": ("table", "mapped", "teds_min"),
    "seg_kt": ("order", "segment", "kendall_tau"),
    "word_kt": ("order", "word", "kendall_tau"),
    "seg_sp": ("order", "segment", "spearmanr"),
    "word_sp": ("order", "word", "spearmanr"),
}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def save_json(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2, allow_nan=False) + "\n")


def verify(path, expected):
    if not path.is_file() or digest(path.read_bytes()) != expected:
        raise ValueError(f"Missing or changed pinned input: {path}")


def download(url, start=None, end=None):
    """Request only selected ZIP members; never silently download a 1 GB archive."""
    headers = {}
    if start is not None:
        headers["Range"] = f"bytes={start}-{end}"
        url += f"?range={start}-{end}"
    for attempt in range(4):
        try:
            request = urllib.request.Request(url, headers=headers)
            with urllib.request.urlopen(request, timeout=120) as response:
                if start is not None:
                    expected = f"bytes {start}-{end}/"
                    if response.status != 206 or not response.headers.get("Content-Range", "").startswith(expected):
                        raise ValueError(f"Server did not honor HTTP Range for {url}")
                data = response.read()
                if start is not None and len(data) != end - start + 1:
                    raise ValueError(f"Truncated HTTP Range for {url}")
                return data
        except Exception:
            if attempt == 3:
                raise
            time.sleep(attempt + 1)


def cached_file(path, expected, fetch):
    if path.exists():
        verify(path, expected)
        return
    data = fetch()
    if digest(data) != expected:
        raise ValueError(f"Download checksum mismatch: {path.name}")
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_name(path.name + ".partial")
    temporary.write_bytes(data)
    temporary.replace(path)


def pdf_member(url, record):
    entry = record["zip"]
    start = entry["header_offset"]
    header = struct.unpack("<4s5H3I2H", download(url, start, start + 29))
    if header[0] != b"PK\x03\x04" or header[3] != entry["method"]:
        raise ValueError(f"Invalid ZIP header: {record['id']}")
    offset = start + 30 + header[-2] + header[-1]
    compressed = download(url, offset, offset + entry["compressed_size"] - 1)
    if entry["method"] == 8:
        data = zlib.decompress(compressed, -15)
    elif entry["method"] == 0:
        data = compressed
    else:
        raise ValueError(f"Unsupported ZIP compression: {entry['method']}")
    if len(data) != entry["size"] or zlib.crc32(data) & 0xFFFFFFFF != entry["crc32"]:
        raise ValueError(f"ZIP size/CRC mismatch: {record['id']}")
    return data


def check_code(cache, pin):
    code = cache / "code"
    commit = subprocess.check_output(["git", "-C", str(code), "rev-parse", "HEAD"], text=True).strip()
    dirty = subprocess.check_output(["git", "-C", str(code), "status", "--porcelain"], text=True).strip()
    if commit != pin["code_commit"] or dirty:
        raise ValueError("READoc scorer checkout must be clean and match its pinned commit")


def prepare_code(cache, pin):
    """Publish only a verified checkout; replace incomplete managed caches."""
    cache.mkdir(parents=True, exist_ok=True)
    code = cache / "code"
    if code.exists():
        try:
            check_code(cache, pin)
            return
        except (ValueError, subprocess.CalledProcessError):
            pass
    with tempfile.TemporaryDirectory(prefix=".readoc-code-", dir=cache) as temporary:
        staging = Path(temporary)
        checkout = staging / "code"
        subprocess.run(["git", "clone", "--filter=blob:none", "--no-checkout", pin["code_url"], str(checkout)], check=True)
        subprocess.run(["git", "-C", str(checkout), "sparse-checkout", "set", "src", "scripts"], check=True)
        subprocess.run(["git", "-C", str(checkout), "checkout", pin["code_commit"]], check=True)
        check_code(staging, pin)
        previous = staging / "previous"
        if os.path.lexists(code):
            code.rename(previous)
        try:
            checkout.rename(code)
        except OSError:
            if os.path.lexists(previous):
                previous.rename(code)
            raise


def setup_tools(cache, pin):
    prepare_code(cache, pin)
    cached_file(cache / "nltk_data/corpora/wordnet.zip", WORDNET_SHA256, lambda: download(WORDNET_URL))
    platform_key = (platform.system(), platform.machine())
    if platform_key not in PANDOC:
        raise ValueError(f"Pinned Pandoc available for Linux x86_64 and macOS arm64, got {platform_key}")
    name, expected = PANDOC[platform_key]
    archive = cache / "downloads" / name
    cached_file(archive, expected, lambda: download(f"https://github.com/jgm/pandoc/releases/download/3.2.1/{name}"))
    # Extract only the executable; archive paths are never written to the filesystem.
    if name.endswith(".zip"):
        with zipfile.ZipFile(archive) as source:
            member = next(n for n in source.namelist() if n.endswith("/bin/pandoc"))
            data = source.read(member)
    else:
        with tarfile.open(archive) as source:
            member = next(m for m in source.getmembers() if m.name.endswith("/bin/pandoc"))
            data = source.extractfile(member).read()
    binary = cache / "bin/pandoc"
    binary.parent.mkdir(parents=True, exist_ok=True)
    binary.write_bytes(data)
    binary.chmod(0o755)
    return {"pandoc_version": "3.2.1", "pandoc_archive_sha256": expected, "pandoc_binary_sha256": digest(data), "wordnet_sha256": WORDNET_SHA256}


def prepare(cache):
    cache = cache.resolve()
    cache.mkdir(parents=True, exist_ok=True)
    pin = json.loads(MANIFEST.read_text())
    base_url = f"{pin['dataset_url']}/resolve/{pin['dataset_commit']}"

    def one(record):
        pdf = cache / "pdf" / record["subset"] / (record["source_id"] + ".pdf")
        gold = cache / "gold" / (record["id"] + ".md")
        cached_file(pdf, record["sha256"], lambda: pdf_member(f"{base_url}/{record['subset']}.zip", record))
        cached_file(gold, record["gold_sha256"], lambda: download(f"{base_url}/{record['ground_truth_source']}"))
        return {**record, "pdf": str(pdf), "gold": str(gold)}

    with ThreadPoolExecutor(max_workers=6) as pool:
        samples = list(pool.map(one, pin["files"]))
    tools = setup_tools(cache, pin)
    manifest = {"suite": "readoc", "samples": samples, "sample_count": len(samples),
                "pages": sum(r["pages"] for r in samples), "dataset_commit": pin["dataset_commit"],
                "code_commit": pin["code_commit"], "sample_manifest_sha256": digest(MANIFEST.read_bytes()), **tools}
    save_json(cache / "manifest.json", manifest)
    return manifest


def value_at(raw, path):
    value = raw
    for key in path:
        value = value.get(key, {})
    return None if isinstance(value, dict) else value


def aggregate(rows):
    result = {}
    for name in METRICS:
        values = [r["metrics"][name] for r in rows if r["metrics"][name] is not None]
        result[name] = {"value": sum(values) / len(values) if values else None, "count": len(values)}
    return result


def score(cache, predictions, output):
    cache, predictions, output = cache.resolve(), predictions.resolve(), output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    pin = json.loads(MANIFEST.read_text())
    manifest = json.loads((cache / "manifest.json").read_text())
    if manifest["sample_manifest_sha256"] != digest(MANIFEST.read_bytes()):
        raise ValueError("Prepared cache does not match the frozen sample manifest")
    check_code(cache, pin)
    verify(cache / "bin/pandoc", manifest["pandoc_binary_sha256"])
    verify(cache / "nltk_data/corpora/wordnet.zip", WORDNET_SHA256)
    os.environ["NLTK_DATA"] = str(cache / "nltk_data")
    os.environ["PATH"] = str(cache / "bin") + os.pathsep + os.environ["PATH"]
    sys.path.insert(0, str(cache / "code/src/evaluation"))
    import suite_e2e

    gold_dir = cache / "gold"
    # Use the same filesystem iteration as the official suite to identify rows.
    files = [Path(p) for p in suite_e2e.glob(f"{gold_dir}/*.md")]
    by_name = {r["id"] + ".md": r for r in pin["files"]}
    if set(p.name for p in files) != set(by_name):
        raise ValueError("Gold directory must exactly match the fixed 40-sample manifest")
    unexpected = set(p.name for p in predictions.glob("*.md")) - set(by_name)
    if unexpected:
        raise ValueError(f"Unexpected predictions: {sorted(unexpected)}")
    inputs = []
    for path in files:
        record = by_name[path.name]
        verify(path, record["gold_sha256"])
        pred = predictions / path.name
        inputs.append({"id": record["id"], "subset": record["subset"], "gold_sha256": record["gold_sha256"],
                       "prediction_exists": pred.exists(), "prediction_bytes": pred.stat().st_size if pred.exists() else 0,
                       "prediction_sha256": digest(pred.read_bytes()) if pred.exists() else None})
    report = {"suite": "readoc", "code_commit": pin["code_commit"], "dataset_commit": pin["dataset_commit"],
              "sample_manifest_sha256": digest(MANIFEST.read_bytes()), "samples_expected": len(files),
              "missing_predictions": sum(not r["prediction_exists"] for r in inputs),
              "empty_predictions": sum(r["prediction_exists"] and r["prediction_bytes"] == 0 for r in inputs),
              "timing_scope": "Official e2e_evaluate call including adapter diagnostic writes: read Markdown, normalize, segment, score and write JSON; excludes extraction, setup and imports",
              "aggregation": "Official arithmetic document mean; absent/inapplicable gold components omitted per metric; missing predictions scored as empty by upstream",
              "python": sys.version, "platform": platform.platform(),
              "packages": {d.metadata["Name"]: d.version for d in importlib.metadata.distributions()},
              "tools": {key: manifest[key] for key in ("pandoc_version", "pandoc_archive_sha256", "pandoc_binary_sha256", "wordnet_sha256")},
              "per_document": [], "errors": []}
    original = suite_e2e.file_evaluate

    def recording_evaluate(gold, pred):
        record = inputs[len(report["per_document"])]
        try:
            result = original(gold, pred)
            raw = {key: value.metric_dict for key, value in result.items()}
            metrics = {name: value_at(raw, path) for name, path in METRICS.items()}
            if any(value is not None and not math.isfinite(value) for value in metrics.values()):
                raise ValueError("Non-finite official score")
            report["per_document"].append({**record, "metrics": metrics, "official_all_metrics": raw})
            save_json(output / "diagnostics.in-progress.json", report)
            print(f"READoc scored {len(report['per_document'])}/{len(files)} {record['id']}", flush=True)
            return result
        except Exception:
            report["errors"].append({"id": record["id"], "traceback": traceback.format_exc()})
            raise

    suite_e2e.file_evaluate = recording_evaluate
    started = time.perf_counter()
    try:
        suite_e2e.e2e_evaluate(str(gold_dir), str(predictions), str(output / "official.json"))
        report["scoring_seconds"] = time.perf_counter() - started
        if len(report["per_document"]) != len(files):
            raise ValueError("Official evaluator did not score every fixed sample")
        report["metrics"] = aggregate(report["per_document"])
        official = json.loads((output / "official.json").read_text())
        for name, value in official.items():
            measured = report["metrics"][name]["value"]
            if measured is None or not math.isclose(value, measured, abs_tol=1e-12):
                raise ValueError(f"Official aggregate mismatch: {name}")
        for path, record in zip(files, inputs):
            verify(path, record["gold_sha256"])
            pred = predictions / path.name
            actual = digest(pred.read_bytes()) if pred.exists() else None
            if actual != record["prediction_sha256"]:
                raise ValueError(f"Prediction changed during scoring: {pred}")
        report["subsets"] = {subset: aggregate([r for r in report["per_document"] if r["subset"] == subset]) for subset in ("arxiv", "github")}
        report["status"] = "complete"
    except Exception:
        report["status"] = "failed"
        report["scoring_seconds"] = time.perf_counter() - started
        report["failure"] = traceback.format_exc()
        raise
    finally:
        suite_e2e.file_evaluate = original
        report["samples_scored"] = len(report["per_document"])
        save_json(output / "diagnostics.json", report)
        save_json(output / "summary.json", {k: v for k, v in report.items() if k not in ("per_document", "packages")})
    (output / "diagnostics.in-progress.json").unlink(missing_ok=True)
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    prep = commands.add_parser("prepare")
    prep.add_argument("--cache-dir", type=Path, required=True)
    scoring = commands.add_parser("score")
    scoring.add_argument("--cache-dir", type=Path, required=True)
    scoring.add_argument("--pred-dir", type=Path, required=True)
    scoring.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args()
    if args.command == "prepare":
        result = prepare(args.cache_dir)
        print(f"READoc ready: {result['sample_count']} samples, {result['pages']} pages")
    else:
        score(args.cache_dir, args.pred_dir, args.output_dir)


if __name__ == "__main__":
    main()
