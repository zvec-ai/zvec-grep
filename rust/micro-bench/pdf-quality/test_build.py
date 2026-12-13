"""Check build provenance and runtime selection without compiling native code."""

from contextlib import redirect_stdout
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import platform
import subprocess
import tarfile
import tempfile
import unittest
from unittest.mock import patch


SPEC = importlib.util.spec_from_file_location("pdf_quality_build", Path(__file__).with_name("build.py"))
builder = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(builder)
REAL_RUN = subprocess.run
REAL_CHECK_OUTPUT = subprocess.check_output


class BuildTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="pdf build ")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name).resolve()
        self.source = self.root / "source"
        (self.source / "rust/src").mkdir(parents=True)
        (self.source / ".gitignore").write_text(".cache/\n/rust/target/\n/rust/micro-bench/pdf-quality/runs/\n")
        (self.source / "rust/Cargo.toml").write_text("[workspace]\n")
        (self.source / "rust/src/lib.rs").write_text("pub fn answer() -> u32 { 42 }\n")
        self.git("init", "--quiet")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("add", ".")
        self.git("commit", "--quiet", "-m", "Baseline")
        self.output = self.root / "evidence"
        self.binary = self.source / "rust/target/release/deps/zg_engine-test"
        self.binary.parent.mkdir(parents=True)
        self.binary.write_bytes(b"compiled test fixture")
        ort_name = ("onnxruntime.dll" if os.name == "nt" else "libonnxruntime.1.dylib"
                    if platform.system() == "Darwin" else "libonnxruntime.so.1")
        self.staged_ort = self.binary.parent.parent / ort_name
        self.external_ort = self.root / "external runtime" / ort_name
        self.external_ort.parent.mkdir()
        self.external_ort.write_bytes(b"custom runtime fixture")

    def git(self, *arguments, source=None):
        return REAL_CHECK_OUTPUT(["git", "-C", str(source or self.source), *arguments],
                                 text=True, stderr=subprocess.DEVNULL).strip()

    def build(self, external=None, during_cargo=None, driver="extraction::extractors::pdf::tests::pdf_native_layout_smoke"):
        self.cargo_env = None
        self.listing_env = None

        def invoke(command, *args, **kwargs):
            if command[0] != "cargo":
                return REAL_RUN(command, *args, **kwargs)
            self.cargo_env = kwargs["env"]
            if during_cargo:
                during_cargo()
            kwargs["stdout"].write(json.dumps({
                "reason": "compiler-artifact", "target": {"name": "zg_engine"},
                "profile": {"test": True}, "executable": str(self.binary),
            }) + "\n")
            return subprocess.CompletedProcess(command, 0)

        def capture(command, *args, **kwargs):
            if command[0] == str(self.binary):
                self.listing_env = kwargs["env"]
                return driver + ": test\n"
            if command[0] == "rustc":
                return "rustc test-toolchain\n"
            return REAL_CHECK_OUTPUT(command, *args, **kwargs)

        environment = dict(os.environ)
        environment.pop("ORT_DYLIB_PATH", None)
        if external is not None:
            environment["ORT_DYLIB_PATH"] = str(external)
        with patch.dict(os.environ, environment, clear=True), patch.object(builder.subprocess, "run", side_effect=invoke):
            with patch.object(builder.subprocess, "check_output", side_effect=capture), redirect_stdout(io.StringIO()):
                return builder.build(self.source, self.output)

    def test_frozen_baseline_driver_is_recorded_with_its_original_module_path(self):
        driver = "extraction::pdf::tests::pdf_native_layout_smoke"
        self.assertEqual(self.build(external=self.external_ort, driver=driver)["test_name"], driver)

    def test_external_runtime_works_without_staged_library(self):
        result = self.build(external=self.external_ort)
        self.assertFalse(self.staged_ort.exists())
        self.assertEqual(result["ort_runtime"], {
            "path": str(self.external_ort), "sha256": hashlib.sha256(self.external_ort.read_bytes()).hexdigest(),
            "source": "ORT_DYLIB_PATH",
        })
        self.assertEqual(self.cargo_env["ORT_DYLIB_PATH"], str(self.external_ort))
        self.assertEqual(self.listing_env["ORT_DYLIB_PATH"], str(self.external_ort))
        self.assertEqual(result["runtime_env"]["ORT_DYLIB_PATH"], str(self.external_ort))
        runtime_variable = "PATH" if os.name == "nt" else "DYLD_FALLBACK_LIBRARY_PATH" if platform.system() == "Darwin" else "LD_LIBRARY_PATH"
        self.assertIn(str(self.external_ort.parent), result["runtime_env"][runtime_variable].split(os.pathsep))

    def test_stale_staged_runtime_cannot_override_explicit_library(self):
        self.staged_ort.write_bytes(b"stale runtime fixture")
        result = self.build(external=self.external_ort)
        self.assertEqual(result["ort_runtime"]["sha256"], builder.sha256(self.external_ort))
        self.assertNotEqual(result["ort_runtime"]["sha256"], builder.sha256(self.staged_ort))
        self.assertEqual(self.listing_env["ORT_DYLIB_PATH"], str(self.external_ort))

    def test_default_runtime_is_recorded_when_no_override_exists(self):
        self.staged_ort.write_bytes(b"pinned runtime fixture")
        result = self.build()
        self.assertEqual(result["ort_runtime"], {
            "path": str(self.staged_ort), "sha256": builder.sha256(self.staged_ort), "source": "cargo_profile",
        })
        self.assertNotIn("ORT_DYLIB_PATH", self.cargo_env)

    def test_explicit_runtime_symlink_records_the_actual_library(self):
        alias = self.root / "runtime-link"
        alias.symlink_to(self.external_ort)
        result = self.build(external=alias)
        self.assertEqual(result["ort_runtime"]["path"], str(self.external_ort))
        self.assertEqual(self.listing_env["ORT_DYLIB_PATH"], str(self.external_ort))

    def test_empty_runtime_override_is_rejected_before_cargo(self):
        with self.assertRaisesRegex(ValueError, "must name a runtime library"):
            self.build(external="")
        self.assertIsNone(self.cargo_env)

    def test_external_runtime_change_during_build_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "Runtime changed during compilation"):
            self.build(external=self.external_ort,
                       during_cargo=lambda: self.external_ort.write_bytes(b"replacement runtime"))
        self.assertFalse((self.output / "build.json").exists())

    def test_untracked_module_changes_are_detected_when_tracked_diff_is_identical(self):
        (self.source / "rust/src/lib.rs").write_text("mod feature;\n")
        module = self.source / "rust/src/feature.rs"
        module.write_text("pub const ANSWER: u32 = 42;\n")
        before = builder.source_snapshot(self.source)
        module.write_text("pub const ANSWER: u32 = 7;\n")
        after = builder.source_snapshot(self.source)
        self.assertEqual(before["source_commit"], after["source_commit"])
        self.assertEqual(before["source_diff"], after["source_diff"])
        self.assertNotEqual(before["source_untracked"], after["source_untracked"])
        self.assertEqual(after["source_untracked"][0]["path"], "rust/src/feature.rs")
        self.assertEqual(after["source_untracked"][0]["sha256"], builder.sha256(module))

    def test_patch_and_untracked_archive_restore_the_candidate_sources(self):
        (self.source / "rust/src/lib.rs").write_text("mod feature;\n")
        module = self.source / "rust/src/feature.rs"
        module.write_text("pub const ANSWER: u32 = 7;\n")
        module.chmod(0o755)
        self.staged_ort.write_bytes(b"pinned runtime fixture")
        result = self.build()
        restored = self.root / "restored"
        REAL_RUN(["git", "clone", "--quiet", "--no-hardlinks", str(self.source), str(restored)],
                 check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.git("apply", str(self.output / result["source_patch"]), source=restored)
        archive = self.output / result["source_untracked_archive"]
        with tarfile.open(archive) as stream:
            for member in stream.getmembers():
                path = restored / member.name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(stream.extractfile(member).read())
                path.chmod(member.mode)
        self.assertEqual(builder.source_snapshot(restored), builder.source_snapshot(self.source))
        self.assertEqual(result["source_patch_sha256"], builder.sha256(self.output / "source.patch"))
        self.assertEqual(result["source_untracked_archive_sha256"], builder.sha256(archive))

    def test_ignored_run_cache_and_target_files_are_not_archived(self):
        for name in ("rust/micro-bench/pdf-quality/runs/private-output.txt", "rust/.cache/model.onnx", "rust/target/generated.rs"):
            path = self.source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("excluded output\n")
        (self.source / "rust/src/new.rs").write_text("pub const NEW: bool = true;\n")
        self.staged_ort.write_bytes(b"pinned runtime fixture")
        result = self.build()
        self.assertEqual([entry["path"] for entry in result["source_untracked"]], ["rust/src/new.rs"])
        with tarfile.open(self.output / result["source_untracked_archive"]) as stream:
            self.assertEqual(stream.getnames(), ["rust/src/new.rs"])

    def test_source_symlink_is_archived_without_reading_its_target(self):
        (self.source / "rust/src/linked.rs").symlink_to(self.external_ort)
        self.staged_ort.write_bytes(b"pinned runtime fixture")
        result = self.build()
        with tarfile.open(self.output / result["source_untracked_archive"]) as stream:
            member = stream.getmember("rust/src/linked.rs")
            self.assertTrue(member.issym())
            self.assertEqual(member.linkname, str(self.external_ort))
            self.assertEqual(member.size, 0)

    def test_untracked_source_change_during_build_rejects_provenance(self):
        module = self.source / "rust/src/feature.rs"
        module.write_text("pub const ANSWER: u32 = 42;\n")
        self.staged_ort.write_bytes(b"pinned runtime fixture")
        with self.assertRaisesRegex(ValueError, "Rust source changed during compilation"):
            self.build(during_cargo=lambda: module.write_text("pub const ANSWER: u32 = 7;\n"))
        self.assertFalse((self.output / "build.json").exists())
        self.assertTrue((self.output / "source-provenance.json").is_file())


if __name__ == "__main__":
    unittest.main()
