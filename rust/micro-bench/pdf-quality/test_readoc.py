"""Offline regressions for frozen inputs and READoc failure/coverage reporting."""

import glob
import json
import os
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

import readoc


class ReadocTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(os.environ))
        self.enterContext(patch.object(sys, "path", sys.path.copy()))

    def test_pinned_subset_is_original_40_documents(self):
        manifest = json.loads(readoc.MANIFEST.read_text())
        rows = manifest["files"]
        self.assertEqual(len({r["id"] for r in rows}), 40)
        self.assertEqual(sum(r["pages"] for r in rows), 458)
        self.assertEqual(sum(r["subset"] == "arxiv" for r in rows), 20)
        self.assertEqual(sum(r["subset"] == "github" for r in rows), 20)
        self.assertEqual(manifest["seed"], "zg-fast-readoc-subset40-v1")
        self.assertFalse(any(Path(r["archive_member"]).is_absolute() for r in rows))

    def test_corrupt_cache_is_rejected_without_silently_replacing_it(self):
        with tempfile.TemporaryDirectory() as directory:
            target = Path(directory) / "sample.pdf"
            target.write_bytes(b"changed input")
            fetch = Mock(return_value=b"pinned input")
            with self.assertRaisesRegex(ValueError, "changed pinned input"):
                readoc.cached_file(target, readoc.digest(b"pinned input"), fetch)
            fetch.assert_not_called()
            self.assertEqual(target.read_bytes(), b"changed input")

    def test_range_ignoring_server_does_not_download_full_archive(self):
        response = Mock(status=200, headers={})
        response.__enter__ = Mock(return_value=response)
        response.__exit__ = Mock(return_value=False)
        with patch.object(readoc.urllib.request, "urlopen", return_value=response), patch.object(readoc.time, "sleep"):
            with self.assertRaisesRegex(ValueError, "did not honor HTTP Range"):
                readoc.download("https://example.invalid/large.zip", 10, 20)
        response.read.assert_not_called()

    def score_fixture(self, root, fail=False):
        """Fake only upstream scoring; exercise adapter coverage and reports."""
        cache, predictions = root / "cache", root / "predictions"
        predictions.mkdir()
        (cache / "gold").mkdir(parents=True)
        (cache / "bin").mkdir()
        (cache / "nltk_data/corpora").mkdir(parents=True)
        (cache / "bin/pandoc").write_bytes(b"pinned-pandoc")
        wordnet = cache / "nltk_data/corpora/wordnet.zip"
        wordnet.write_bytes(b"pinned-wordnet")
        records = []
        for index, subset in enumerate(("arxiv", "github")):
            name = f"{subset}__{index}"
            content = name.encode()
            (cache / "gold" / f"{name}.md").write_bytes(content)
            records.append({"id": name, "subset": subset, "gold_sha256": readoc.digest(content)})
        (predictions / "arxiv__0.md").write_text("prediction")
        pin = root / "pin.json"
        readoc.save_json(pin, {"files": records, "code_commit": "code-pin", "dataset_commit": "data-pin"})
        readoc.save_json(cache / "manifest.json", {
            "sample_manifest_sha256": readoc.digest(pin.read_bytes()), "pandoc_version": "3.2.1",
            "pandoc_archive_sha256": "archive-pin", "pandoc_binary_sha256": readoc.digest(b"pinned-pandoc"),
            "wordnet_sha256": readoc.digest(wordnet.read_bytes()),
        })

        def evaluate(gold, pred):
            if fail and not pred:
                raise RuntimeError("scorer failed on missing prediction")
            value = float(bool(pred))
            return {"plain": SimpleNamespace(metric_dict={"metrics": {"edit_dist_sim": value, "f_measure": value}})}

        suite = SimpleNamespace(glob=glob.glob, file_evaluate=evaluate)

        def e2e(gold_dir, pred_dir, output):
            scores = []
            for path in suite.glob(f"{gold_dir}/*.md"):
                pred = Path(pred_dir) / Path(path).name
                row = suite.file_evaluate(Path(path).read_text(), pred.read_text() if pred.exists() else "")
                scores.append(row["plain"].metric_dict["metrics"]["edit_dist_sim"])
            readoc.save_json(Path(output), {"text_eds": sum(scores) / len(scores)})

        suite.e2e_evaluate = e2e
        return cache, predictions, pin, suite, readoc.digest(wordnet.read_bytes())

    def test_missing_predictions_stay_in_applicable_metric_denominators(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cache, predictions, pin, suite, wordnet_hash = self.score_fixture(root)
            with patch.object(readoc, "MANIFEST", pin), patch.object(readoc, "WORDNET_SHA256", wordnet_hash), patch.object(readoc, "check_code"), patch.dict("sys.modules", {"suite_e2e": suite}):
                report = readoc.score(cache, predictions, root / "scores")
            self.assertEqual(report["status"], "complete")
            self.assertEqual(report["samples_scored"], 2)
            self.assertEqual(report["missing_predictions"], 1)
            self.assertEqual(report["metrics"]["text_eds"], {"value": 0.5, "count": 2})
            self.assertEqual(report["metrics"]["table_teds"], {"value": None, "count": 0})

    def test_scoring_exception_preserves_diagnostics_and_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cache, predictions, pin, suite, wordnet_hash = self.score_fixture(root, fail=True)
            with patch.object(readoc, "MANIFEST", pin), patch.object(readoc, "WORDNET_SHA256", wordnet_hash), patch.object(readoc, "check_code"), patch.dict("sys.modules", {"suite_e2e": suite}):
                with self.assertRaisesRegex(RuntimeError, "scorer failed"):
                    readoc.score(cache, predictions, root / "scores")
            report = json.loads((root / "scores/summary.json").read_text())
            self.assertEqual(report["status"], "failed")
            self.assertEqual(report["errors"][0]["id"], "github__1")
            self.assertNotIn("metrics", report)
            self.assertFalse((root / "scores/official.json").exists())


if __name__ == "__main__":
    unittest.main()
