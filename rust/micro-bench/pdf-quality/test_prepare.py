"""Preparation retries use real local Git repositories and injected failures."""

import hashlib
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import opendataloader
import readoc


class PrepareRetryTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="pdf-quality-prepare-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.source = self.root / "source"
        self.source.mkdir()
        self.original_run = subprocess.run
        self.git("init", "--quiet")
        self.files = {
            "src/evaluator.py": b"scorer = 1\n",
            "src/scoring.py": b"scorer = 1\n",
            "scripts/evaluate.sh": b"# fixture\n",
            "pdfs/sample.pdf": b"%PDF-fixture\n",
            "ground-truth/markdown/sample.md": b"# Reference\n",
        }
        for name, data in self.files.items():
            path = self.source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        self.git("add", ".")
        self.git("-c", "user.name=Prepare test", "-c", "user.email=test@example.invalid",
                 "commit", "--quiet", "-m", "pinned fixture")
        self.commit = self.git("rev-parse", "HEAD").stdout.strip()
        # A clone without the pinned checkout must not accidentally be valid.
        (self.source / "src/scoring.py").write_text("scorer = 2\n")
        self.git("add", ".")
        self.git("-c", "user.name=Prepare test", "-c", "user.email=test@example.invalid",
                 "commit", "--quiet", "-m", "later upstream head")
        self.pin = {"code_url": str(self.source), "code_commit": self.commit}
        digest = lambda name: hashlib.sha256(self.files[name]).hexdigest()
        self.lock = {
            "repository": str(self.source), "commit": self.commit,
            "documents": 1, "pages": 1,
            "scoring_sha256": {"src/evaluator.py": digest("src/evaluator.py")},
            "samples": [{"id": "sample", "pdf": "pdfs/sample.pdf",
                         "pdf_sha256": digest("pdfs/sample.pdf"),
                         "ground_truth": "ground-truth/markdown/sample.md",
                         "ground_truth_sha256": digest("ground-truth/markdown/sample.md")}],
        }
        self.lock_path = self.root / "lock.json"
        self.lock_path.write_text(json.dumps(self.lock))
        self.enterContext(patch.object(opendataloader, "LOCK", self.lock_path))

    def git(self, *arguments):
        return self.original_run(["git", "-C", str(self.source), *arguments],
                                 check=True, capture_output=True, text=True)

    def fail_command(self, command_name):
        def run(command, **kwargs):
            if command_name in command:
                raise subprocess.CalledProcessError(128, command, stderr="simulated interrupted download")
            return self.original_run(command, **kwargs)
        return patch.object(subprocess, "run", side_effect=run)

    def test_opendataloader_interrupted_fetch_can_retry_without_manual_cleanup(self):
        cache = self.root / "opendataloader"
        with self.fail_command("fetch"):
            with self.assertRaises(subprocess.CalledProcessError):
                opendataloader.prepare(cache)
        self.assertEqual(list(cache.iterdir()), [])
        manifest = opendataloader.prepare(cache)
        self.assertEqual(Path(manifest["upstream_dir"]), (cache / "upstream").resolve())
        opendataloader.verify(cache / "upstream", self.lock)

    def test_readoc_interrupted_checkout_can_retry_without_manual_cleanup(self):
        cache = self.root / "readoc"
        with self.fail_command("checkout"):
            with self.assertRaises(subprocess.CalledProcessError):
                readoc.prepare_code(cache, self.pin)
        self.assertEqual(list(cache.iterdir()), [])
        readoc.prepare_code(cache, self.pin)
        readoc.check_code(cache, self.pin)

    def test_opendataloader_recovers_legacy_partial_cache_after_failed_retry(self):
        cache = self.root / "opendataloader"
        old = cache / "upstream"
        old.mkdir(parents=True)
        (old / "partial").write_text("previous interrupted fetch")
        with self.fail_command("fetch"):
            with self.assertRaises(subprocess.CalledProcessError):
                opendataloader.prepare(cache)
        self.assertEqual((old / "partial").read_text(), "previous interrupted fetch")
        self.assertEqual(list(cache.iterdir()), [old])
        opendataloader.prepare(cache)
        opendataloader.verify(old, self.lock)
        self.assertFalse((old / "partial").exists())

    def test_readoc_recovers_legacy_checkout_after_failed_retry(self):
        cache = self.root / "readoc"
        cache.mkdir()
        old = cache / "code"
        self.original_run(["git", "clone", "--quiet", "--no-checkout", str(self.source), str(old)], check=True)
        old_head = subprocess.check_output(["git", "-C", str(old), "rev-parse", "HEAD"], text=True)
        with self.fail_command("checkout"):
            with self.assertRaises(subprocess.CalledProcessError):
                readoc.prepare_code(cache, self.pin)
        self.assertEqual(subprocess.check_output(["git", "-C", str(old), "rev-parse", "HEAD"], text=True), old_head)
        self.assertEqual(list(cache.iterdir()), [old])
        readoc.prepare_code(cache, self.pin)
        readoc.check_code(cache, self.pin)

    def test_opendataloader_does_not_publish_unverified_checkout(self):
        cache = self.root / "opendataloader"
        self.lock["scoring_sha256"]["src/evaluator.py"] = "0" * 64
        self.lock_path.write_text(json.dumps(self.lock))
        with self.assertRaisesRegex(ValueError, "content mismatch"):
            opendataloader.prepare(cache)
        self.assertEqual(list(cache.iterdir()), [])

    def test_explicit_upstream_is_not_replaced_or_modified(self):
        supplied = self.root / "user-checkout"
        supplied.mkdir()
        (supplied / "keep.txt").write_text("user work")
        with patch.object(subprocess, "run") as run:
            with self.assertRaisesRegex(ValueError, "content mismatch"):
                opendataloader.prepare(self.root / "cache", upstream_dir=supplied)
        run.assert_not_called()
        self.assertEqual(list(supplied.iterdir()), [supplied / "keep.txt"])
        self.assertEqual((supplied / "keep.txt").read_text(), "user work")

    def test_valid_managed_caches_are_reused_without_downloading(self):
        od_cache, rd_cache = self.root / "opendataloader", self.root / "readoc"
        opendataloader.prepare(od_cache)
        readoc.prepare_code(rd_cache, self.pin)
        with patch.object(subprocess, "run", side_effect=self.original_run) as run:
            opendataloader.prepare(od_cache)
            readoc.prepare_code(rd_cache, self.pin)
        initialization = {"clone", "init", "fetch", "checkout", "sparse-checkout"}
        self.assertFalse(any(initialization.intersection(call.args[0]) for call in run.call_args_list))


if __name__ == "__main__":
    unittest.main()
