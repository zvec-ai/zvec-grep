#!/usr/bin/env python3
"""Build the existing ignored PDF extraction driver from one source checkout."""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import stat
import subprocess
import tarfile
import time


def checked_output(command, cwd):
    return subprocess.check_output(command, cwd=cwd, text=True).strip()


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def source_snapshot(source):
    untracked = subprocess.check_output(
        ["git", "ls-files", "--others", "--exclude-standard", "-z", "--", "rust"], cwd=source,
    )
    entries = []
    for name in sorted(os.fsdecode(value) for value in untracked.split(b"\0") if value):
        path = source / name
        mode = path.lstat().st_mode
        entry = {"path": name, "mode": stat.S_IMODE(mode)}
        if stat.S_ISLNK(mode):
            target = os.readlink(path)
            entry.update(kind="symlink", target=target, sha256=hashlib.sha256(os.fsencode(target)).hexdigest())
        elif stat.S_ISREG(mode):
            entry.update(kind="file", sha256=sha256(path))
        else:
            raise ValueError(f"Cannot record untracked source type: {path}")
        entries.append(entry)
    return {
        "source_commit": checked_output(["git", "rev-parse", "HEAD"], source),
        "source_diff": subprocess.check_output(
            ["git", "diff", "--binary", "--no-ext-diff", "--no-textconv", "HEAD", "--", "rust"], cwd=source, text=True,
        ),
        "source_untracked": entries,
    }


def save_source_snapshot(source, output, snapshot):
    patch = output / "source.patch"
    patch.write_text(snapshot["source_diff"], encoding="utf-8")
    archive = output / "source-untracked.tar"
    # Git's exclude-standard selection keeps ignored runs/caches/build output out.
    # Archive symlinks themselves, never follow them outside the source checkout.
    with tarfile.open(archive, "w") as stream:
        for entry in snapshot["source_untracked"]:
            item = tarfile.TarInfo(entry["path"])
            item.mode = entry["mode"]
            if entry["kind"] == "symlink":
                item.type = tarfile.SYMTYPE
                item.linkname = entry["target"]
                stream.addfile(item)
            else:
                data = (source / entry["path"]).read_bytes()
                if hashlib.sha256(data).hexdigest() != entry["sha256"]:
                    raise ValueError(f"Source changed while recording it: {entry['path']}")
                item.size = len(data)
                stream.addfile(item, io.BytesIO(data))
    return {
        **snapshot,
        "source_patch": patch.name, "source_patch_sha256": sha256(patch),
        "source_untracked_archive": archive.name,
        "source_untracked_archive_sha256": sha256(archive),
    }


def build(source, output, target_dir=None):
    source, output = source.resolve(), output.resolve()
    workspace = source / "rust"
    output.mkdir(parents=True, exist_ok=True)
    snapshot = source_snapshot(source)
    provenance = save_source_snapshot(source, output, snapshot)
    (output / "source-provenance.json").write_text(json.dumps(provenance, indent=2) + "\n", encoding="utf-8")
    build_env = dict(os.environ)
    external_ort = None
    external_ort_sha256 = None
    if "ORT_DYLIB_PATH" in build_env:
        if not build_env["ORT_DYLIB_PATH"]:
            raise ValueError("ORT_DYLIB_PATH must name a runtime library file, or be unset")
        external_ort = Path(build_env["ORT_DYLIB_PATH"]).resolve(strict=True)
        if not external_ort.is_file():
            raise ValueError(f"ORT_DYLIB_PATH must name a runtime library file: {external_ort}")
        external_ort_sha256 = sha256(external_ort)
        build_env["ORT_DYLIB_PATH"] = str(external_ort)
    command = ["cargo", "test", "--locked", "--release", "-p", "zg-engine",
               "--lib", "--no-run", "--message-format=json"]
    if target_dir is not None:
        command += ["--target-dir", str(target_dir.resolve())]
    # Capture only the active Cargo invocation, never select a stale binary by glob.
    started = time.monotonic()
    with (output / "cargo.jsonl").open("w") as messages, (output / "build.log").open("w") as log:
        subprocess.run(command, cwd=workspace, env=build_env, stdout=messages, stderr=log, check=True)
    elapsed = time.monotonic() - started
    records = [json.loads(line) for line in (output / "cargo.jsonl").read_text().splitlines()
               if line.strip()]
    binaries = [record["executable"] for record in records
                if record.get("reason") == "compiler-artifact"
                and record["target"]["name"] == "zg_engine"
                and record["profile"]["test"] and record.get("executable")]
    if len(binaries) != 1:
        raise RuntimeError(f"Expected one current zg-engine test executable: {binaries}")
    binary = Path(binaries[0]).resolve(strict=True)
    profile = binary.parent.parent
    ort_name = ("onnxruntime.dll" if os.name == "nt" else "libonnxruntime.1.dylib"
                if platform.system() == "Darwin" else "libonnxruntime.so.1")
    ort_path = external_ort if external_ort is not None else (profile / ort_name).resolve(strict=True)
    ort_sha256 = sha256(ort_path)
    if external_ort_sha256 is not None and ort_sha256 != external_ort_sha256:
        raise ValueError("External ONNX Runtime changed during compilation")
    # Mirror Cargo's test library lookup using active build-script outputs.
    directories = {profile, binary.parent, ort_path.parent}
    for record in records:
        if record.get("reason") == "build-script-executed":
            for value in record.get("linked_paths", []):
                path = Path(value.split("=", 1)[-1])
                if path.is_dir():
                    directories.add(path.resolve())
    variable = ("PATH" if os.name == "nt" else "DYLD_FALLBACK_LIBRARY_PATH"
                if platform.system() == "Darwin" else "LD_LIBRARY_PATH")
    runtime_env = {variable: os.pathsep.join(map(str, sorted(directories)))}
    runtime_env["ORT_DYLIB_PATH"] = str(ort_path)
    listing = subprocess.check_output(
        [str(binary), "--list", "--ignored"],
        env={**build_env, **runtime_env}, text=True,
    )
    drivers = [line.removesuffix(": test") for line in listing.splitlines()
               if line.endswith("::pdf::tests::pdf_native_layout_smoke: test")]
    if len(drivers) != 1:
        raise RuntimeError(f"Expected one ignored PDF extraction driver, found: {drivers}")
    if sha256(ort_path) != ort_sha256:
        raise ValueError("ONNX Runtime changed while checking the extraction driver")
    if source_snapshot(source) != snapshot:
        raise ValueError("Rust source changed during compilation; retry with a stable checkout")
    result = {
        **provenance,
        "executable": str(binary),
        "executable_sha256": sha256(binary),
        "test_name": drivers[0],
        "runtime_env": runtime_env,
        "ort_runtime": {"path": str(ort_path), "sha256": ort_sha256,
                        "source": "ORT_DYLIB_PATH" if external_ort is not None else "cargo_profile"},
        "command": command,
        "toolchain": checked_output(["rustc", "--version", "--verbose"], workspace),
        "wall_seconds": elapsed,
        "platform": platform.platform(),
        "machine": platform.machine(),
    }
    (output / "build.json").write_text(json.dumps(result, indent=2) + "\n")
    print(output / "build.json")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--target-dir", type=Path)
    args = parser.parse_args()
    build(args.source, args.output, args.target_dir)


if __name__ == "__main__":
    main()
