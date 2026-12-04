"""Exercise the one-command entry point without downloads, builds or scoring."""

from contextlib import redirect_stderr, redirect_stdout
import importlib.util
import io
import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


SPEC = importlib.util.spec_from_file_location("pdf_quality_benchmark", Path(__file__).with_name("benchmark.py"))
benchmark = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(benchmark)


class EntryPointTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="pdf quality ")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name).resolve()
        self.candidate = self.source("candidate source")
        self.baseline = self.source("baseline source")
        self.argv = ["--candidate", str(self.candidate), "--baseline", str(self.baseline),
                     "--cache-dir", str(self.root / "shared cache"),
                     "--model-cache", str(self.root / "model cache"),
                     "--output-dir", str(self.root / "new results"), "--timeout", "47"]
        self.args = benchmark.parse_args(self.argv)

    def source(self, name):
        source = self.root / name
        (source / "rust").mkdir(parents=True)
        (source / "rust/Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
        return source

    def run_pipeline(self, failures=(), summaries=("baseline", "candidate"), interrupt=None):
        self.commands = {}

        def fake_stage(name, command, output, records):
            self.commands[name] = command
            log = output / "logs" / (name + ".log")
            log.parent.mkdir(parents=True, exist_ok=True)
            log.write_text(f"Attempted {name}\n", encoding="utf-8")
            records.append({"name": name, "command": command, "returncode": int(name in failures),
                            "wall_seconds": 0.01, "log": str(log.relative_to(output))})
            if name in summaries:
                directory = output / name
                directory.mkdir()
                (directory / "summary.json").write_text(json.dumps({"complete": name not in failures}))
            if name == interrupt:
                raise KeyboardInterrupt()
            if name == "compare":
                directory = output / "comparison"
                directory.mkdir()
                (directory / "report.md").write_text("Comparison evidence\n", encoding="utf-8")
            return name not in failures

        with patch.object(benchmark, "run_stage", side_effect=fake_stage), redirect_stdout(io.StringIO()):
            code = benchmark.run_benchmark(self.args)
        self.pipeline = json.loads((self.args.output_dir / "pipeline.json").read_text())
        return code

    def test_complete_pipeline_passes_sources_separate_targets_and_timeout(self):
        self.assertEqual(self.run_pipeline(), 0)
        self.assertTrue(self.pipeline["complete"])
        self.assertEqual(list(self.commands), ["prepare", "build-baseline", "build-candidate", "baseline", "candidate", "compare"])
        for label, source in (("baseline", self.baseline), ("candidate", self.candidate)):
            build = self.commands["build-" + label]
            self.assertEqual(build[build.index("--source") + 1], str(source))
            self.assertEqual(build[build.index("--target-dir") + 1], str(source / "rust/target"))
            run = self.commands[label]
            self.assertEqual(run[run.index("--timeout") + 1], "47")
            self.assertEqual(run[run.index("--model-cache") + 1], str(self.args.model_cache))
            self.assertEqual(run[run.index("--cache-dir") + 1], str(self.args.cache_dir))
            self.assertEqual(run[run.index("--build-json") + 1], str(self.args.output_dir / f"build-{label}/build.json"))

    def test_prepare_failure_stops_before_build_and_retains_log(self):
        self.assertEqual(self.run_pipeline(failures={"prepare"}), 1)
        self.assertEqual(list(self.commands), ["prepare"])
        self.assertFalse(self.pipeline["complete"])
        self.assertEqual(self.pipeline["stages"][0]["returncode"], 1)
        self.assertTrue((self.args.output_dir / "logs/prepare.log").is_file())

    def test_baseline_build_failure_still_runs_candidate(self):
        self.assertEqual(self.run_pipeline(failures={"build-baseline"}), 1)
        self.assertEqual(list(self.commands), ["prepare", "build-baseline", "build-candidate", "candidate"])
        self.assertFalse(self.pipeline["complete"])

    def test_candidate_build_failure_still_runs_baseline(self):
        self.assertEqual(self.run_pipeline(failures={"build-candidate"}), 1)
        self.assertEqual(list(self.commands), ["prepare", "build-baseline", "build-candidate", "baseline"])
        self.assertFalse(self.pipeline["complete"])

    def test_failed_baseline_with_partial_summary_still_compares_both(self):
        self.assertEqual(self.run_pipeline(failures={"baseline"}), 1)
        self.assertIn("candidate", self.commands)
        self.assertIn("compare", self.commands)
        self.assertFalse(self.pipeline["complete"])
        self.assertTrue((self.args.output_dir / "comparison/report.md").is_file())

    def test_failed_candidate_remains_failed_after_successful_compare(self):
        self.assertEqual(self.run_pipeline(failures={"candidate"}), 1)
        self.assertEqual(self.pipeline["stages"][-1]["returncode"], 0)
        self.assertFalse(self.pipeline["complete"])

    def test_missing_summary_prevents_compare_and_success(self):
        self.assertEqual(self.run_pipeline(summaries={"baseline"}), 1)
        self.assertNotIn("compare", self.commands)
        self.assertFalse(self.pipeline["complete"])

    def test_comparison_failure_is_not_hidden(self):
        self.assertEqual(self.run_pipeline(failures={"compare"}), 1)
        self.assertFalse(self.pipeline["complete"])

    def test_interrupt_preserves_stages_and_reports_failure(self):
        self.assertEqual(self.run_pipeline(interrupt="baseline"), 1)
        self.assertEqual(self.pipeline["stages"][-1]["name"], "baseline")
        self.assertIn("Interrupted", self.pipeline["errors"][0])
        self.assertFalse(self.pipeline["complete"])

    def test_existing_output_is_rejected_before_bootstrap_or_execution(self):
        self.args.output_dir.mkdir()
        evidence = self.args.output_dir / "do-not-overwrite.txt"
        evidence.write_text("original", encoding="utf-8")
        with patch.object(benchmark, "bootstrap") as setup, patch.object(benchmark, "run_benchmark") as execute:
            with redirect_stderr(io.StringIO()):
                self.assertEqual(benchmark.main(self.argv), 2)
        setup.assert_not_called()
        execute.assert_not_called()
        self.assertEqual(evidence.read_text(), "original")

    def test_default_candidate_is_harness_repository_root(self):
        args = benchmark.parse_args([])
        self.assertEqual(args.candidate, benchmark.REPOSITORY)
        self.assertEqual(args.baseline_ref, benchmark.BASELINE)
        self.assertIsNone(args.baseline)
        self.assertEqual(args.model_cache, args.cache_dir / "models")

    def test_invalid_ref_and_overlapping_cache_are_rejected(self):
        argv = ["--candidate", str(self.candidate), "--baseline-ref=-malicious"]
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            benchmark.parse_args(argv)
        argv = ["--candidate", str(self.candidate), "--output-dir", str(self.root / "results"),
                "--cache-dir", str(self.root / "results/cache")]
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            benchmark.parse_args(argv)

    def test_bootstrap_preserves_arguments_and_reexec_does_not_bootstrap_again(self):
        calls = []

        def invoke(command, **kwargs):
            calls.append((command, kwargs))
            return SimpleNamespace(returncode=1 if command[-1] == "--skip-setup" else 0)

        with patch.object(benchmark.shutil, "which", return_value="/tools/uv"), patch.object(benchmark.subprocess, "run", side_effect=invoke):
            self.assertEqual(benchmark.bootstrap(self.args, self.argv), 1)
        self.assertEqual(calls[0][0][:4], ["/tools/uv", "venv", "--python", benchmark.PYTHON])
        self.assertEqual(calls[1][0][:3], ["/tools/uv", "pip", "sync"])
        reexec = calls[-1][0]
        self.assertEqual(reexec[2:2 + len(self.argv)], self.argv)
        self.assertEqual(reexec[-3:], ["--output-dir", str(self.args.output_dir), "--skip-setup"])
        self.assertEqual(reexec.count("--skip-setup"), 1)
        self.assertTrue(all(not kwargs.get("shell", False) for _, kwargs in calls))
        with patch.object(benchmark, "bootstrap") as setup, patch.object(benchmark, "validate_environment") as validate:
            with patch.object(benchmark, "run_benchmark", return_value=1) as execute:
                self.assertEqual(benchmark.main(reexec[2:]), 1)
        setup.assert_not_called()
        validate.assert_called_once_with()
        execute.assert_called_once()

    def test_skip_setup_rejects_wrong_environment_before_running(self):
        with patch.object(benchmark, "validate_environment", side_effect=ValueError("wrong pinned version")):
            with patch.object(benchmark, "run_benchmark") as execute, redirect_stderr(io.StringIO()):
                self.assertEqual(benchmark.main(self.argv + ["--skip-setup"]), 2)
        execute.assert_not_called()


class CachedBaselineTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="pdf baseline ")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name).resolve()
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.command("init", "--quiet")
        self.command("config", "user.name", "Test")
        self.command("config", "user.email", "test@example.invalid")
        (self.repo / "tracked.txt").write_text("initial\n", encoding="utf-8")
        self.command("add", "tracked.txt")
        self.command("commit", "--quiet", "-m", "Initial")
        self.first = self.command("rev-parse", "HEAD")
        self.source = benchmark.resolve_baseline(self.repo, self.first, self.root / "cache")

    def command(self, *args, repo=None):
        return subprocess.check_output(["git", "-C", str(repo or self.repo), *args], text=True, stderr=subprocess.DEVNULL).strip()

    def test_cached_baseline_is_reused_without_switching_candidate(self):
        (self.repo / "tracked.txt").write_text("candidate local edit\n", encoding="utf-8")
        self.assertEqual(benchmark.resolve_baseline(self.repo, self.first, self.root / "cache"), self.source)
        self.assertEqual(self.command("rev-parse", "HEAD"), self.first)
        self.assertEqual((self.repo / "tracked.txt").read_text(), "candidate local edit\n")
        self.assertEqual((self.source / "tracked.txt").read_text(), "initial\n")

    def test_dirty_cached_baseline_is_rejected_without_overwriting_it(self):
        (self.source / "tracked.txt").write_text("baseline local edit\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "Cached baseline is changed"):
            benchmark.resolve_baseline(self.repo, self.first, self.root / "cache")
        self.assertEqual((self.source / "tracked.txt").read_text(), "baseline local edit\n")
        self.assertEqual(self.command("rev-parse", "HEAD"), self.first)

    def test_mismatched_cached_commit_is_rejected_without_reset(self):
        (self.repo / "tracked.txt").write_text("second\n", encoding="utf-8")
        self.command("commit", "--quiet", "-am", "Second")
        second = self.command("rev-parse", "HEAD")
        self.command("checkout", "--quiet", "--detach", second, repo=self.source)
        with self.assertRaisesRegex(ValueError, "Cached baseline is changed"):
            benchmark.resolve_baseline(self.repo, self.first, self.root / "cache")
        self.assertEqual(self.command("rev-parse", "HEAD", repo=self.source), second)
        self.assertEqual(self.command("rev-parse", "HEAD"), second)

    def test_missing_commit_is_fetched_without_switching_existing_checkout(self):
        clone = self.root / "local clone"
        subprocess.run(["git", "clone", "--quiet", "--no-hardlinks", str(self.repo), str(clone)],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        branch_before = self.command("symbolic-ref", "HEAD", repo=clone)
        head_before = self.command("rev-parse", "HEAD", repo=clone)
        (clone / "tracked.txt").write_text("keep candidate edit\n", encoding="utf-8")
        (self.repo / "tracked.txt").write_text("remote-only revision\n", encoding="utf-8")
        self.command("commit", "--quiet", "-am", "New remote revision")
        new_commit = self.command("rev-parse", "HEAD")
        absent = subprocess.run(["git", "-C", str(clone), "cat-file", "-e", new_commit + "^{commit}"],
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.assertNotEqual(absent.returncode, 0)

        # Exercise the real `git fetch --no-tags -- origin <sha>` fallback.
        source = benchmark.resolve_baseline(clone, new_commit, self.root / "fetch cache")

        self.assertEqual(self.command("rev-parse", "HEAD", repo=source), new_commit)
        self.assertEqual((source / "tracked.txt").read_text(), "remote-only revision\n")
        self.assertEqual(self.command("symbolic-ref", "HEAD", repo=clone), branch_before)
        self.assertEqual(self.command("rev-parse", "HEAD", repo=clone), head_before)
        self.assertEqual((clone / "tracked.txt").read_text(), "keep candidate edit\n")


class StageAndEnvironmentTests(unittest.TestCase):
    def test_subprocess_launch_failure_retains_log_and_failure_record(self):
        with tempfile.TemporaryDirectory() as directory:
            output, records = Path(directory), []
            with patch.object(benchmark.subprocess, "run", side_effect=OSError("unavailable executable")):
                with redirect_stdout(io.StringIO()):
                    self.assertFalse(benchmark.run_stage("build", ["missing"], output, records))
            self.assertEqual(records[0]["returncode"], 1)
            self.assertGreaterEqual(records[0]["wall_seconds"], 0)
            self.assertIn("unavailable executable", (output / records[0]["log"]).read_text())

    def test_python_patch_version_must_match(self):
        with patch.object(benchmark.sys, "version_info", (3, 14, 1, "final", 0)):
            with self.assertRaisesRegex(ValueError, "requires Python 3.14.2"):
                benchmark.validate_environment()

    def test_wrong_scoring_package_version_is_rejected(self):
        with patch.object(benchmark.sys, "version_info", (3, 14, 2, "final", 0)):
            with patch.object(benchmark.importlib.metadata, "version", return_value="incorrect"):
                with self.assertRaisesRegex(ValueError, "Expected apted==1.0.3"):
                    benchmark.validate_environment()

    def test_missing_scoring_package_is_rejected(self):
        missing = benchmark.importlib.metadata.PackageNotFoundError("apted")
        with patch.object(benchmark.sys, "version_info", (3, 14, 2, "final", 0)):
            with patch.object(benchmark.importlib.metadata, "version", side_effect=missing):
                with self.assertRaisesRegex(ValueError, "not installed"):
                    benchmark.validate_environment()


if __name__ == "__main__":
    unittest.main()
