import copy
import importlib.util
import io
import json
import pathlib
import shutil
import tempfile
import unittest
from unittest import mock

from pypdf import PdfWriter

SPEC = importlib.util.spec_from_file_location("hr_prepare", pathlib.Path(__file__).with_name("prepare.py"))
prepare = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(prepare)


class PreparationTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = pathlib.Path(self.temporary.name)
        stream = io.BytesIO()
        writer = PdfWriter()
        writer.add_blank_page(width=612, height=792)
        writer.write(stream)
        self.pdf = stream.getvalue()
        self.document = {"path": "fixture.pdf", "pages": 1, "bytes": len(self.pdf),
                         "sha256": prepare.sha256(self.pdf), "download_url": prepare.BASE + "pdfs/fixture.pdf"}
        self.cache = self.root / "cache"
        self.cache.mkdir()

    def cached(self):
        path = self.cache / (self.document["sha256"] + ".pdf")
        path.write_bytes(self.pdf)
        return path

    def fixture_bundle(self):
        manifest = {"schema_version": 1, "dataset": {"id": "synthetic"}, "documents": [self.document],
                    "pages": [{"id": "opaque-0", "path": "fixture.pdf", "page": 1}]}
        raw_queries = [{"query_id": 7, "language": "english", "query": '  unchanged "query"?  ',
                        "answer": "Gold must not be indexed"}]
        raw_qrels = [{"query_id": 7, "corpus_id": "opaque-0", "score": 2, "bounding_boxes": [], "content_type": ["Text"]}]
        blobs = {"manifest.frozen.json": prepare.json_bytes(manifest), "queries.raw.json": prepare.json_bytes(raw_queries),
                 "qrels.raw.json": prepare.json_bytes(raw_qrels), "corpus-map.json": b"[]\n"}
        outputs = {"manifest.json": blobs["manifest.frozen.json"], "queries.json": prepare.json_bytes([
            {"id": "7", "query": raw_queries[0]["query"]}]), "qrels.json": prepare.json_bytes({"7": {"opaque-0": 2}})}
        identity = lambda data: {"sha256": prepare.sha256(data), "bytes": len(data)}
        lock = {"frozen_files": {name: identity(data) for name, data in blobs.items()},
                "outputs": {name: identity(data) for name, data in outputs.items()},
                "counts": {"documents": 1, "physical_pages": 1, "english_queries": 1, "english_qrel_rows": 1}}
        return {"lock": lock, "lock_bytes": prepare.json_bytes(lock), "manifest": manifest, "blobs": blobs, "outputs": outputs}

    def test_frozen_full_hr_preserves_population_and_annotations(self):
        bundle = prepare.load_frozen()
        queries = json.loads(bundle["outputs"]["queries.json"])
        raw_queries = json.loads(bundle["blobs"]["queries.raw.json"])
        rows = json.loads(bundle["blobs"]["qrels.raw.json"])
        grades = json.loads(bundle["outputs"]["qrels.json"])
        self.assertEqual(len(queries), 318)
        self.assertEqual(len(rows), 1731)
        self.assertEqual(queries, [{"id": str(q["query_id"]), "query": q["query"]} for q in raw_queries])
        self.assertEqual(sum(len(values) for values in grades.values()), 1731)
        self.assertTrue(any(q["content_type"] != ["Text"] for q in raw_queries))
        self.assertTrue(any(len(row["bounding_boxes"]) > 1 for row in rows))
        for row in rows:
            self.assertEqual(grades[str(row["query_id"])][str(row["corpus_id"])], row["score"])

    def test_changed_frozen_bytes_fail_before_any_download(self):
        for name in (*prepare.FROZEN, "source.lock.json"):
            shutil.copyfile(prepare.HERE / name, self.root / name)
        with (self.root / "queries.raw.json").open("ab") as stream:
            stream.write(b" ")
        with self.assertRaisesRegex(ValueError, "byte count changed"):
            prepare.load_frozen(self.root)

    def test_semantic_mapping_and_duplicate_judgments_are_rejected(self):
        for file_name in ("manifest.frozen.json", "qrels.raw.json"):
            with self.subTest(file_name=file_name):
                for name in (*prepare.FROZEN, "source.lock.json"):
                    shutil.copyfile(prepare.HERE / name, self.root / name)
                data = json.loads((self.root / file_name).read_bytes())
                if file_name.startswith("manifest"):
                    data["pages"][0]["page"] = 2
                else:
                    data.append(copy.deepcopy(data[0]))
                encoded = prepare.json_bytes(data)
                (self.root / file_name).write_bytes(encoded)
                lock = json.loads((self.root / "source.lock.json").read_bytes())
                lock["frozen_files"][file_name] = {"sha256": prepare.sha256(encoded), "bytes": len(encoded)}
                (self.root / "source.lock.json").write_bytes(prepare.json_bytes(lock))
                with self.assertRaisesRegex(ValueError, "duplicate"):
                    prepare.load_frozen(self.root)

    def test_cache_hit_is_verified_and_never_downloaded(self):
        expected = self.cached()
        with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=AssertionError("network used")):
            actual, origin = prepare.cached_pdf(self.document, self.cache, offline=True)
        self.assertEqual(actual, expected)
        self.assertEqual(origin, "verified-cache")

    def test_corrupt_cached_pdf_is_preserved_and_rejected(self):
        cached = self.cached()
        damaged = self.pdf[:-1] + b"x"
        cached.write_bytes(damaged)
        with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=AssertionError("network used")):
            with self.assertRaisesRegex(ValueError, "SHA-256 changed"):
                prepare.cached_pdf(self.document, self.cache)
        self.assertEqual(cached.read_bytes(), damaged)

    def test_pdf_page_count_mismatch_is_not_hidden_by_a_matching_hash(self):
        self.cached()
        with self.assertRaisesRegex(ValueError, "physical page count"):
            prepare.cached_pdf({**self.document, "pages": 2}, self.cache)

    def test_cache_symlink_and_offline_miss_are_rejected(self):
        target = self.root / "outside.pdf"
        target.write_bytes(self.pdf)
        link = self.cache / (self.document["sha256"] + ".pdf")
        link.symlink_to(target)
        with self.assertRaisesRegex(ValueError, "regular file"):
            prepare.cached_pdf(self.document, self.cache)
        link.unlink()
        with self.assertRaisesRegex(ValueError, "offline"):
            prepare.cached_pdf(self.document, self.cache, offline=True)

    def test_complete_download_is_published_after_validation(self):
        with mock.patch.object(prepare.urllib.request, "urlopen", return_value=io.BytesIO(self.pdf)) as opened:
            path, origin = prepare.cached_pdf(self.document, self.cache)
        self.assertEqual(path.read_bytes(), self.pdf)
        self.assertEqual(origin, "downloaded")
        self.assertEqual(opened.call_args.args[0].full_url, self.document["download_url"])
        self.assertEqual(list(self.cache.iterdir()), [path])

    def test_invalid_downloads_leave_no_published_or_partial_file(self):
        for data in (self.pdf[:-5], self.pdf + b"unexpected bytes", b"x" * len(self.pdf)):
            with self.subTest(bytes=len(data)):
                with mock.patch.object(prepare.urllib.request, "urlopen", return_value=io.BytesIO(data)):
                    with self.assertRaises(ValueError):
                        prepare.cached_pdf(self.document, self.cache)
                self.assertEqual(list(self.cache.iterdir()), [])
        with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=TimeoutError("fixture timeout")):
            with self.assertRaises(TimeoutError):
                prepare.cached_pdf(self.document, self.cache)
        self.assertEqual(list(self.cache.iterdir()), [])

    def test_preparation_isolates_gold_and_verifier_detects_extra_corpus_files(self):
        self.cached()
        (self.cache / "answers.json").write_text('{"answer":"never searchable"}')
        output = self.root / "output"
        bundle = self.fixture_bundle()
        with mock.patch.object(prepare, "load_frozen", return_value=bundle):
            result = prepare.prepare(output, self.cache, offline=True)
            self.assertEqual(result["status"], "success")
            self.assertEqual([p.name for p in (output / "corpus").iterdir()], ["fixture.pdf"])
            self.assertEqual((output / "source-records/queries.raw.json").read_bytes(), bundle["blobs"]["queries.raw.json"])
            self.assertEqual((output / "queries.json").read_bytes(), bundle["outputs"]["queries.json"])
            prepare.verify_prepared(output)
            (output / "corpus/answers.json").write_text("Gold")
            with self.assertRaisesRegex(ValueError, "extra files"):
                prepare.verify_prepared(output)
            with self.assertRaises(FileExistsError):
                prepare.prepare(output, self.cache, offline=True)

    def test_failed_preparation_preserves_failure_record_without_manifest(self):
        output = self.root / "failed"
        with mock.patch.object(prepare, "load_frozen", return_value=self.fixture_bundle()):
            with self.assertRaisesRegex(ValueError, "offline"):
                prepare.prepare(output, self.cache, offline=True)
        self.assertEqual(json.loads((output / "provenance.json").read_bytes())["status"], "failure")
        self.assertFalse((output / "manifest.json").exists())
        self.assertFalse((output / "corpus").exists())
        self.assertFalse((output / ".prepared").exists())

    def test_verification_rejects_changed_raw_annotations_and_provenance(self):
        self.cached()
        bundle = self.fixture_bundle()
        with mock.patch.object(prepare, "load_frozen", return_value=bundle):
            output = self.root / "output"
            prepare.prepare(output, self.cache, offline=True)
            provenance_path = output / "provenance.json"
            original = provenance_path.read_bytes()
            provenance = json.loads(original)
            provenance["source_lock_sha256"] = "0" * 64
            provenance_path.write_bytes(prepare.json_bytes(provenance))
            with self.assertRaisesRegex(ValueError, "source lock differs"):
                prepare.verify_prepared(output)
            provenance_path.write_bytes(original)
            (output / "source-records/qrels.raw.json").write_text("[]")
            with self.assertRaisesRegex(ValueError, "byte count changed"):
                prepare.verify_prepared(output)


if __name__ == "__main__":
    unittest.main()
