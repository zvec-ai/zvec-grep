"""Run with the CPU environment from pdf/page-score-requirements.txt."""

import copy
import hashlib
import importlib.util
import json
import math
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import pytrec_eval


SCRIPT = Path(__file__).resolve().parents[1] / "pdf" / "page-score.py"
SPEC = importlib.util.spec_from_file_location("page_score", SCRIPT)
SCORER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(SCORER)


class PageScoreTest(unittest.TestCase):
    def test_graded_gain_missing_queries_and_extra_queries(self):
        qrels = {"graded": {"high": 2, "low": 1}, "missing": {"hit": 1}, "zero": {"no": 0}}
        run = {"graded": {"low": 2, "high": 1}, "zero": {}, "extra": {"hit": 9}}
        before = copy.deepcopy((qrels, run))
        result = SCORER.evaluate(qrels, run)
        expected = (1 + 2 / math.log2(3)) / (2 + 1 / math.log2(3))
        self.assertAlmostEqual(result["per_query"]["graded"]["ndcg_cut_10"], expected)
        self.assertAlmostEqual(result["official_metrics"]["ndcg_cut_10"], expected / 3)
        self.assertAlmostEqual(result["official_metrics"]["recall_10"], 1 / 3)
        self.assertAlmostEqual(result["additional_metrics"]["mrr_at_10"], 1 / 3)
        self.assertTrue(all(value == 0 for value in result["per_query"]["missing"].values()))
        self.assertEqual(result["missing_run_queries"], ["missing"])
        self.assertEqual(result["missing_run_query_count"], 1)
        self.assertEqual(result["extra_run_queries"], ["extra"])
        self.assertEqual(result["extra_run_query_count"], 1)
        self.assertEqual(result["query_count"], 3)
        self.assertEqual(result["queries_without_positive_qrels"], ["zero"])
        self.assertFalse(result["diagnostics"]["missing"]["run_query_present"])
        self.assertIsNone(result["diagnostics"]["missing"]["first_relevant_rank"])
        self.assertEqual((qrels, run), before)

    def test_recall_counts_all_relevant_pages_and_keeps_full_run_rr(self):
        qrels = {"q": {"first": 2, "second": 1}}
        pages = {"miss-%02d" % i: 30 - i for i in range(10)}
        pages.update({"first": 10, "second": 9})
        result = SCORER.evaluate(qrels, {"q": pages})
        query = result["per_query"]["q"]
        self.assertAlmostEqual(query["recip_rank"], 1 / 11)
        self.assertEqual(query["rr_at_10"], 0)
        self.assertEqual(query["recall_10"], 0)
        self.assertEqual(query["recall_20"], 1)
        self.assertEqual(result["diagnostics"]["q"]["first_relevant_rank"], 11)
        self.assertEqual(result["diagnostics"]["q"]["first_relevant_page_id"], "first")
        self.assertEqual(result["diagnostics"]["q"]["retrieved_relevant_page_count"], 2)
        partial = SCORER.evaluate(qrels, {"q": {"first": 1}})
        self.assertEqual(partial["official_metrics"]["recall_10"], 0.5)

    def test_ties_are_reverse_lexical_in_metrics_diagnostics_and_cutoff(self):
        qrels = {"q": {"a": 1}}
        # All tied; a sorts after b..k, putting the first relevant page at 11.
        pages = {chr(ord("a") + i): 1 for i in range(11)}
        result = SCORER.evaluate(qrels, {"q": pages})
        self.assertAlmostEqual(result["official_metrics"]["recip_rank"], 1 / 11)
        self.assertEqual(result["additional_metrics"]["mrr_at_10"], 0)
        self.assertEqual(result["diagnostics"]["q"]["first_relevant_rank"], 11)
        self.assertEqual(result["diagnostics"]["q"]["tied_score_count"], 10)

    def test_full_metrics_equal_direct_backend_on_fixed_query_population(self):
        qrels = {"a": {"p1": 2, "p2": 0, "p3": 1}, "b": {"p2": 1}}
        run = {"a": {"p2": 4, "p1": 3, "p3": -1}}
        actual = SCORER.evaluate(qrels, run)
        expected = pytrec_eval.RelevanceEvaluator(qrels, set(SCORER.METRICS)).evaluate({**run, "b": {}})
        for qid in qrels:
            self.assertEqual({key: actual["per_query"][qid][key] for key in SCORER.METRICS}, expected[qid])

    def test_float32_score_ties_match_backend_before_cutoff(self):
        qrels = {"q": {"a": 1}}
        pages = {chr(ord("a") + i): 1.0 for i in range(11)}
        pages["a"] += 1e-10  # Distinct as double, tied in trec_eval's float score.
        result = SCORER.evaluate(qrels, {"q": pages})
        direct = pytrec_eval.RelevanceEvaluator(qrels, {"recip_rank"}).evaluate({"q": pages})
        self.assertEqual(result["official_metrics"]["recip_rank"], direct["q"]["recip_rank"])
        self.assertAlmostEqual(result["official_metrics"]["recip_rank"], 1 / 11)
        self.assertEqual(result["additional_metrics"]["mrr_at_10"], 0)
        self.assertEqual(result["diagnostics"]["q"]["first_relevant_rank"], 11)
        self.assertEqual(result["diagnostics"]["q"]["tied_score_count"], 10)

    def test_invalid_judgments_and_scores_fail_before_scoring(self):
        for qrels, run in [
            ({}, {}), ({"q": {}}, {}), ({"q": {"p": True}}, {}),
            ({"q": {"p": 1.0}}, {}), ({"q": {"p": 2 ** 31}}, {}),
            ({"q": {"p": 1}}, {"q": {"p": True}}),
            ({"q": {"p": 1}}, {"q": {"p": float("inf")}}),
            ({"q": {"p": 1}}, {"q": {"p": float("nan")}}),
            ({"q": {"p": 1}}, {"q": {"p": 1e40}}),
            ({"q": {"p": 1}}, {"q": {"p": -1e40}}),
            ({"q": {"p": 1}}, {"q": {"p": 10 ** 1000}}),
            ({"q\0": {"p": 1}}, {}), ({"q": {"p": 1}}, {"q": []}),
        ]:
            with self.subTest(qrels=qrels, run=run), self.assertRaises(ValueError):
                SCORER.evaluate(qrels, run)

    def test_optional_page_and_query_identity_guards(self):
        qrels, run = {"q": {"p": 1}}, {"q": {"p": 2}}
        manifest = {"schema_version": 1, "pages": [{"id": "p"}]}
        queries = [{"id": "q", "query": "original query"}]
        self.assertEqual(SCORER.evaluate(qrels, run, manifest, queries)["query_count"], 1)
        for changed_qrels, changed_run, changed_manifest, changed_queries in [
            (qrels, {"q": {"unknown": 1}}, manifest, queries),
            ({"q": {"unknown": 1}}, run, manifest, queries),
            (qrels, {**run, "extra": {"unknown": 1}}, manifest, queries),
            (qrels, run, {"schema_version": True, "pages": [{"id": "p"}]}, queries),
            (qrels, run, {"schema_version": 1, "pages": [{"id": "p"}, {"id": "p"}]}, queries),
            (qrels, run, manifest, queries * 2),
            (qrels, run, manifest, [{"id": "other", "query": "query"}]),
        ]:
            with self.subTest(inputs=(changed_qrels, changed_run, changed_manifest, changed_queries)):
                with self.assertRaises(ValueError):
                    SCORER.evaluate(changed_qrels, changed_run, changed_manifest, changed_queries)

    def test_json_duplicate_keys_and_nonfinite_numbers_are_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "bad.json"
            for text in ['{"q":{},"q":{}}', '{"q":{"p":1,"p":2}}', '{"q":{"p":NaN}}']:
                path.write_text(text)
                with self.subTest(text=text), self.assertRaises(ValueError):
                    SCORER.read_json(path)

    def test_cli_traces_exact_input_bytes_and_refuses_existing_output(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            values = {
                "qrels": {"q": {"p": 1}}, "run": {"q": {"p": 1}},
                "manifest": {"schema_version": 1, "pages": [{"id": "p"}]},
                "queries": [{"id": "q", "query": "original query"}],
            }
            args = [sys.executable, str(SCRIPT)]
            for name, value in values.items():
                path = root / (name + ".json")
                path.write_text(json.dumps(value, indent=2) + "\n")
                args.extend(["--" + name, str(path)])
            output = root / "result.json"
            args.extend(["--output", str(output)])
            first = subprocess.run(args, capture_output=True, text=True)
            self.assertEqual(first.returncode, 0, first.stderr)
            result = json.loads(output.read_text())
            self.assertEqual(result["input_hash_kind"], "file-bytes")
            for name in values:
                self.assertEqual(result["input_sha256"][name], hashlib.sha256((root / (name + ".json")).read_bytes()).hexdigest())
            self.assertEqual(result["scorer_sha256"], hashlib.sha256(SCRIPT.read_bytes()).hexdigest())
            self.assertEqual(result["backend"]["version"], "0.5.11")
            original = output.read_bytes()
            second = subprocess.run(args, capture_output=True, text=True)
            self.assertNotEqual(second.returncode, 0)
            self.assertIn("output already exists", second.stderr)
            self.assertEqual(output.read_bytes(), original)


if __name__ == "__main__":
    unittest.main()
