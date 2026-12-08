#!/usr/bin/env python3
"""Prepare, build, extract, score and compare PDFs with one command."""

import argparse
from datetime import datetime
import hashlib
import importlib.metadata
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
import traceback

HERE = Path(__file__).resolve().parent
REPOSITORY = HERE.parents[2]
BASELINE = "d7184bed79b54c2024a8c105ded04d643c508ae1"
PYTHON = "3.14.2"
REQUIREMENTS = HERE / "requirements.lock.txt"


def positive_int(value):
    value = int(value)
    if value < 1:
        raise argparse.ArgumentTypeError("must be greater than zero")
    return value


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path, default=REPOSITORY,
                        help="candidate repository root, including local edits (default: this checkout)")
    baseline = parser.add_mutually_exclusive_group()
    baseline.add_argument("--baseline-ref", help=f"Git ref to resolve in this checkout (default: {BASELINE})")
    baseline.add_argument("--baseline", type=Path, help="use an existing baseline checkout without changing it")
    parser.add_argument("--output-dir", type=Path, help="new results directory (default: runs/<timestamp>)")
    parser.add_argument("--cache-dir", type=Path, default=HERE / ".cache", help="data, Python and baseline checkout cache")
    parser.add_argument("--model-cache", type=Path, help="model cache (default: <cache-dir>/models)")
    parser.add_argument("--timeout", type=positive_int, default=180, help="seconds per PDF (default: 180)")
    parser.add_argument("--skip-setup", action="store_true",
                        help="use the current Python environment after checking pinned versions (for CI)")
    args = parser.parse_args(argv)
    args.candidate = args.candidate.resolve()
    args.cache_dir = args.cache_dir.resolve()
    args.baseline = args.baseline.resolve() if args.baseline else None
    args.baseline_ref = args.baseline_ref or BASELINE
    args.model_cache = (args.model_cache or args.cache_dir / "models").resolve()
    args.output_dir = (args.output_dir or HERE / "runs" / datetime.now().strftime("%Y%m%d-%H%M%S-%f")).resolve()
    if args.baseline_ref.startswith("-"):
        parser.error("--baseline-ref must be a Git ref, not an option")
    for name, source in (("candidate", args.candidate), ("baseline", args.baseline)):
        if source is not None and not (source / "rust/Cargo.toml").is_file():
            parser.error(f"{name} must be a repository root containing rust/Cargo.toml: {source}")
    for cache in (args.cache_dir, args.model_cache):
        if cache == args.output_dir or args.output_dir in cache.parents:
            parser.error("caches must be outside the new results directory")
    return args


def git(repo, *arguments, quiet=False):
    return subprocess.check_output(["git", "-C", str(repo), *arguments], text=True,
                                   stderr=subprocess.DEVNULL if quiet else None).strip()


def resolve_baseline(repo, ref, cache):
    try:
        commit = git(repo, "rev-parse", "--verify", "--end-of-options", ref + "^{commit}", quiet=True)
    except subprocess.CalledProcessError:
        # Fetch only when the requested ref is unavailable locally. Never switch
        # the developer's checkout or advance a local branch.
        subprocess.run(["git", "-C", str(repo), "fetch", "--no-tags", "--", "origin", ref], check=True)
        commit = git(repo, "rev-parse", "--verify", "FETCH_HEAD^{commit}")
    source = cache / "sources" / commit
    if not source.exists():
        source.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "-C", str(repo), "worktree", "add", "--detach", str(source), commit], check=True)
    if git(source, "rev-parse", "HEAD") != commit or git(source, "status", "--porcelain"):
        raise ValueError(f"Cached baseline is changed; inspect it or choose another --cache-dir: {source}")
    return source


def validate_environment():
    actual = ".".join(map(str, sys.version_info[:3]))
    if actual != PYTHON:
        raise ValueError(f"Scoring requires Python {PYTHON}, got {actual}; omit --skip-setup")
    for line in REQUIREMENTS.read_text().splitlines():
        if not line or line.startswith("#"):
            continue
        name, expected = line.split("==", 1)
        try:
            actual = importlib.metadata.version(name)
        except importlib.metadata.PackageNotFoundError:
            actual = "not installed"
        if actual != expected:
            raise ValueError(f"Expected {name}=={expected}, got {actual}; omit --skip-setup")


def bootstrap(args, argv):
    uv = shutil.which("uv")
    if not uv:
        raise ValueError("Install uv first (https://docs.astral.sh/uv/getting-started/installation/), then rerun this command")
    fingerprint = hashlib.sha256(REQUIREMENTS.read_bytes()).hexdigest()[:12]
    environment = args.cache_dir / "venvs" / f"python-{PYTHON}-{fingerprint}"
    python = environment / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    if not python.exists():
        subprocess.run([uv, "venv", "--python", PYTHON, str(environment)], check=True)
    subprocess.run([uv, "pip", "sync", "--python", str(python), str(REQUIREMENTS)], check=True)
    # Pin the generated output path across re-execution and avoid recursion.
    command = [str(python), str(Path(__file__).resolve()), *argv,
               "--output-dir", str(args.output_dir), "--skip-setup"]
    return subprocess.run(command).returncode


def run_stage(name, command, output, records):
    log = output / "logs" / f"{name}.log"
    log.parent.mkdir(parents=True, exist_ok=True)
    record = {"name": name, "command": command, "log": str(log.relative_to(output))}
    records.append(record)
    print(f"[{name}] {log}", flush=True)
    started = time.monotonic()
    try:
        with log.open("w", encoding="utf-8") as stream:
            record["returncode"] = subprocess.run(command, stdout=stream, stderr=subprocess.STDOUT).returncode
    except Exception as exc:
        record.update(returncode=1, error=str(exc))
        with log.open("a", encoding="utf-8") as stream:
            stream.write(traceback.format_exc())
    finally:
        record["wall_seconds"] = time.monotonic() - started
    ok = record.get("returncode") == 0
    print(f"[{name}] {'complete' if ok else 'FAILED'} ({record['wall_seconds']:.1f}s)", flush=True)
    return ok


def run_benchmark(args):
    output = args.output_dir
    output.mkdir(parents=True, exist_ok=False)
    pipeline = {"complete": False, "candidate": str(args.candidate),
                "baseline_ref": args.baseline_ref if not args.baseline else None,
                "cache_dir": str(args.cache_dir), "model_cache": str(args.model_cache),
                "timeout": args.timeout, "python": sys.version, "stages": [], "errors": []}

    def save():
        (output / "pipeline.json").write_text(json.dumps(pipeline, indent=2) + "\n", encoding="utf-8")

    def step(name, script, *arguments):
        ok = run_stage(name, [sys.executable, str(HERE / script), *map(str, arguments)], output, pipeline["stages"])
        save()
        return ok

    save()
    try:
        baseline = args.baseline or resolve_baseline(REPOSITORY, args.baseline_ref, args.cache_dir)
        pipeline["baseline"] = str(baseline)
        save()
        if not step("prepare", "run.py", "prepare", "--cache-dir", args.cache_dir):
            return 1
        built = {}
        for label, source in (("baseline", baseline), ("candidate", args.candidate)):
            built[label] = step(f"build-{label}", "build.py", "--source", source,
                                "--target-dir", source / "rust/target", "--output", output / f"build-{label}")
        for label in ("baseline", "candidate"):
            if built[label]:
                step(label, "run.py", "run", "--cache-dir", args.cache_dir,
                     "--build-json", output / f"build-{label}/build.json", "--output-dir", output / label,
                     "--model-cache", args.model_cache, "--timeout", args.timeout)
        if all((output / label / "summary.json").is_file() for label in ("baseline", "candidate")):
            step("compare", "run.py", "compare", "--baseline-dir", output / "baseline",
                 "--candidate-dir", output / "candidate", "--output-dir", output / "comparison")
        required = {"prepare", "build-baseline", "build-candidate", "baseline", "candidate", "compare"}
        passed = {row["name"] for row in pipeline["stages"] if row.get("returncode") == 0}
        pipeline["complete"] = passed == required
    except KeyboardInterrupt:
        pipeline["errors"].append("Interrupted; completed stages and logs are retained")
    except Exception:
        pipeline["errors"].append(traceback.format_exc())
    finally:
        save()
        report = output / "comparison/report.md"
        print(f"\n{'Complete' if pipeline['complete'] else 'Incomplete'}. Results: {output}", flush=True)
        if report.is_file():
            print(f"Report: {report}", flush=True)
        else:
            print(f"Inspect {output / 'pipeline.json'} and logs/ for failures.", flush=True)
    return 0 if pipeline["complete"] else 1


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    args = parse_args(argv)
    if args.output_dir.exists():
        print(f"Refusing to overwrite existing results: {args.output_dir}", file=sys.stderr)
        return 2
    try:
        if not args.skip_setup:
            return bootstrap(args, argv)
        validate_environment()
        return run_benchmark(args)
    except (ValueError, subprocess.CalledProcessError) as exc:
        print(str(exc), file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
