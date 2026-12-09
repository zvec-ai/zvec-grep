import copy
import errno
import importlib.util
import io
import json
import pathlib
import shutil
import subprocess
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

    def copy_frozen(self):
        bundle = prepare.load_frozen()
        for name, data in bundle["blobs"].items():
            (self.root / name).write_bytes(data)
        (self.root / "source.lock.json").write_bytes(bundle["lock_bytes"])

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
        self.copy_frozen()
        with (self.root / "queries.raw.json").open("ab") as stream:
            stream.write(b" ")
        with self.assertRaisesRegex(ValueError, "byte count changed"):
            prepare.load_frozen(self.root)

    def test_semantic_mapping_and_duplicate_judgments_are_rejected(self):
        for file_name in ("manifest.frozen.json", "qrels.raw.json"):
            with self.subTest(file_name=file_name):
                self.copy_frozen()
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
        with mock.patch.object(prepare, "load_frozen", return_value=bundle), \
                mock.patch.object(prepare, "hydrate_sources"):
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
        with mock.patch.object(prepare, "load_frozen", return_value=self.fixture_bundle()), \
                mock.patch.object(prepare, "hydrate_sources"):
            with self.assertRaisesRegex(ValueError, "offline"):
                prepare.prepare(output, self.cache, offline=True)
        self.assertEqual(json.loads((output / "provenance.json").read_bytes())["status"], "failure")
        self.assertFalse((output / "manifest.json").exists())
        self.assertFalse((output / "corpus").exists())
        self.assertFalse((output / ".prepared").exists())

    def test_verification_rejects_changed_raw_annotations_and_provenance(self):
        self.cached()
        bundle = self.fixture_bundle()
        with mock.patch.object(prepare, "load_frozen", return_value=bundle), \
                mock.patch.object(prepare, "hydrate_sources"):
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


class SourcePreparationTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = pathlib.Path(self.temporary.name)
        self.cache = self.root / "cache"
        self.output = self.root / "generated"
        self.directory = self.root / "pins"
        self.directory.mkdir()
        self.bundle = prepare.load_frozen()
        self.lock = copy.deepcopy(self.bundle["lock"])
        self.downloads = {}
        for source in self.lock["source_files"]:
            data = b"fixture parquet " + source["local_path"].encode()
            source.update(sha256=prepare.sha256(data), bytes=len(data))
            self.downloads[source["url"]] = data
        (self.directory / "source.lock.json").write_bytes(prepare.json_bytes(self.lock))
        for name in ("corpus-map.json", "pdfs.json"):
            shutil.copyfile(prepare.HERE / name, self.directory / name)
        self.rows = {"queries.parquet": json.loads(self.bundle["blobs"]["queries.raw.json"]),
                     "qrels.parquet": json.loads(self.bundle["blobs"]["qrels.raw.json"]),
                     "documents_metadata.parquet": [d["metadata"] for d in self.bundle["manifest"]["documents"]]}

    def hydrate(self, offline=False):
        return prepare.hydrate_sources(self.cache, offline, self.output, self.directory)

    def network(self, request, timeout):
        self.assertEqual(timeout, 60)
        return io.BytesIO(self.downloads[request.full_url])

    def test_first_download_and_offline_cache_regeneration_match_all_original_bytes(self):
        with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=self.network) as opened, \
                mock.patch.object(prepare, "source_rows", return_value=self.rows):
            first = self.hydrate()
        self.assertEqual(opened.call_count, 3)
        self.assertTrue(all(s["acquisition"] == "downloaded" for s in first["sources"]))
        for name in prepare.GENERATED:
            self.assertEqual((self.output / name).read_bytes(), self.bundle["blobs"][name])
        self.assertEqual(prepare.load_frozen(self.directory, self.output)["outputs"], self.bundle["outputs"])
        shutil.rmtree(self.output)
        with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=AssertionError("network used")), \
                mock.patch.object(prepare, "source_rows", return_value=self.rows):
            second = self.hydrate(offline=True)
        self.assertTrue(all(s["acquisition"] == "verified-cache" for s in second["sources"]))
        self.assertEqual(len(list(self.cache.iterdir())), 3)

    def test_invalid_parquet_downloads_never_publish_cache_or_generated_sources(self):
        source = self.lock["source_files"][0]
        data = self.downloads[source["url"]]
        for invalid in (data[:-1], data + b"extra", b"x" * len(data)):
            with self.subTest(data=invalid), \
                    mock.patch.object(prepare.urllib.request, "urlopen", return_value=io.BytesIO(invalid)):
                with self.assertRaises(ValueError):
                    self.hydrate()
                self.assertEqual(list(self.cache.iterdir()), [])
                self.assertFalse(self.output.exists())

    def test_corrupt_parquet_cache_and_symlink_are_rejected_without_replacement(self):
        source = self.lock["source_files"][0]
        self.cache.mkdir()
        target = self.cache / (source["sha256"] + ".parquet")
        target.write_bytes(b"x" * source["bytes"])
        with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=AssertionError("network used")):
            with self.assertRaisesRegex(ValueError, "SHA-256 changed"):
                self.hydrate()
            self.assertEqual(target.read_bytes(), b"x" * source["bytes"])
            target.unlink()
            outside = self.root / "outside.parquet"
            outside.write_bytes(self.downloads[source["url"]])
            target.symlink_to(outside)
            with self.assertRaisesRegex(ValueError, "regular file"):
                self.hydrate()

    def test_offline_missing_source_fails_without_network(self):
        with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=AssertionError("network used")):
            with self.assertRaisesRegex(ValueError, "Parquet not cached in offline mode"):
                self.hydrate(offline=True)
        self.assertFalse(self.output.exists())

    def test_changed_projection_or_pdf_checksum_is_not_published(self):
        for change in ("answer", "pdf"):
            with self.subTest(change=change):
                rows = copy.deepcopy(self.rows)
                if change == "answer":
                    rows["queries.parquet"][0]["answer"] += " changed"
                else:
                    inventory = json.loads((self.directory / "pdfs.json").read_bytes())
                    inventory[0]["sha256"] = "0" * 64
                    (self.directory / "pdfs.json").write_bytes(prepare.json_bytes(inventory))
                with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=self.network), \
                        mock.patch.object(prepare, "source_rows", return_value=rows):
                    with self.assertRaisesRegex(ValueError, "byte count changed|SHA-256 changed"):
                        self.hydrate()
                self.assertFalse(self.output.exists())
                self.assertFalse(list(self.output.parent.glob(".hr-sources-*")))

    def test_existing_generated_drift_is_rejected_without_network_or_replacement(self):
        with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=self.network), \
                mock.patch.object(prepare, "source_rows", return_value=self.rows):
            self.hydrate()
        with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=AssertionError("network used")):
            self.assertEqual(self.hydrate()["acquisition"], "verified-generated")
            changed = self.output / "qrels.raw.json"
            data = changed.read_bytes() + b" "
            changed.write_bytes(data)
            with self.assertRaisesRegex(ValueError, "byte count changed"):
                self.hydrate()
            self.assertEqual(changed.read_bytes(), data)

    def test_verification_never_hydrates_missing_sources(self):
        with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=AssertionError("network used")), \
                mock.patch.object(prepare, "hydrate_sources", side_effect=AssertionError("hydration used")), \
                mock.patch.object(prepare.sys, "argv", ["prepare.py", "--verify-only", "--output", str(self.root / "prepared"),
                                                       "--source-output", str(self.output)]):
            with self.assertRaisesRegex(ValueError, "run --sources-only first"):
                prepare.main()

    def test_sources_only_cli_needs_no_output_and_never_downloads_pdfs(self):
        with mock.patch.object(prepare.sys, "argv", ["prepare.py", "--sources-only", "--cache", str(self.cache),
                                                   "--source-output", str(self.output)]), \
                mock.patch.object(prepare, "hydrate_sources", return_value={"status": "success", "counts": {},
                                                                           "source_lock_sha256": "fixture"}) as hydrate, \
                mock.patch.object(prepare, "prepare", side_effect=AssertionError("PDF preparation used")), \
                mock.patch("sys.stdout", new_callable=io.StringIO):
            prepare.main()
        hydrate.assert_called_once_with(self.cache, False, self.output)


class PreparationBoundaryTests(unittest.TestCase):
    """Small filesystem fixtures: no generated HR records, PDFs, or network are required."""

    def test_autocrlf_checkout_preserves_byte_pinned_hr_json(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary)
            shutil.copyfile(prepare.HERE.parents[3] / ".gitattributes", root / ".gitattributes")
            paths = [root / "benchmarks/zg-retrieval/pdf/hr" / name
                     for name in ("source.lock.json", "small.json", "corpus-map.json", "pdfs.json")]
            data = b'{"fixture":true}\n'
            paths[0].parent.mkdir(parents=True)
            for path in paths:
                path.write_bytes(data)
            def git(*args):
                subprocess.run(["git", "-c", "core.autocrlf=true", "-C", str(root), *args],
                               check=True, capture_output=True)
            git("init", "-q")
            git("add", ".")
            for path in paths:
                path.unlink()
            git("checkout-index", "-f", "-a")
            self.assertTrue(all(path.read_bytes() == data for path in paths))

    def test_source_publish_checks_collision_winner_and_preserves_other_errors(self):
        for code, valid in ((errno.EEXIST, True), (errno.ENOTEMPTY, True),
                            (errno.ENOTEMPTY, False), (errno.EACCES, True)):
            with self.subTest(errno=code, valid_winner=valid), tempfile.TemporaryDirectory() as temporary:
                root = pathlib.Path(temporary)
                output = root / "sources"
                blobs = {name: b"[]\n" for name in prepare.GENERATED}
                verified = []
                def verify(directory, source_output):
                    verified.append(source_output)
                    if any((source_output / name).read_bytes() != data for name, data in blobs.items()):
                        raise ValueError("winner source hash changed")
                def collision(source, destination):
                    destination.mkdir()
                    for name, data in blobs.items():
                        (destination / name).write_bytes(data if valid else b"corrupt")
                    raise OSError(code, "fixture rename collision")
                lock = {"counts": {}, "source_files": [{"local_path": n, "sha256": "fixture", "bytes": 3}
                                                      for n in prepare.SOURCE_PATHS]}
                with mock.patch.object(prepare, "load_lock", return_value=(lock, b"{}")), \
                        mock.patch.object(prepare, "cached_source", return_value=(root / "unused", "verified-cache")), \
                        mock.patch.object(prepare, "source_rows", return_value={}), \
                        mock.patch.object(prepare, "generate_sources", return_value=blobs), \
                        mock.patch.object(prepare, "load_frozen", side_effect=verify), \
                        mock.patch.object(pathlib.Path, "rename", autospec=True, side_effect=collision):
                    if code == errno.EACCES:
                        with self.assertRaises(OSError) as raised:
                            prepare.hydrate_sources(root / "cache", True, output, root)
                        self.assertEqual(raised.exception.errno, errno.EACCES)
                        self.assertNotIn(output, verified)
                    elif not valid:
                        with self.assertRaisesRegex(ValueError, "winner source hash changed"):
                            prepare.hydrate_sources(root / "cache", True, output, root)
                    else:
                        self.assertEqual(prepare.hydrate_sources(root / "cache", True, output, root)["status"], "success")
                        self.assertIn(output, verified)
                self.assertFalse(list(root.glob(".hr-sources-*")))

    def test_source_failure_retains_provenance_and_existing_output_is_untouched(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary)
            output = root / "prepared"
            with mock.patch.object(prepare.urllib.request, "urlopen", side_effect=AssertionError("network used")):
                with self.assertRaisesRegex(ValueError, "Parquet not cached in offline mode"):
                    prepare.prepare(output, root / "cache", offline=True, source_output=root / "sources")
            original = (output / "provenance.json").read_bytes()
            provenance = json.loads(original)
            self.assertEqual(provenance["status"], "failure")
            self.assertEqual(provenance["failure_stage"], "source_preparation")
            self.assertIn("Parquet not cached", provenance["error"])
            self.assertEqual([p.name for p in output.iterdir()], ["provenance.json"])
            with mock.patch.object(prepare, "hydrate_sources", side_effect=AssertionError("existing output touched")):
                with self.assertRaises(FileExistsError):
                    prepare.prepare(output, root / "cache", offline=True)
            self.assertEqual((output / "provenance.json").read_bytes(), original)

    def test_source_directory_environment_default_and_explicit_override(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = pathlib.Path(temporary)
            for explicit in (False, True):
                args = ["prepare.py", "--sources-only", "--cache", str(root / "cache")]
                if explicit:
                    args += ["--source-output", str(root / "explicit")]
                with self.subTest(explicit=explicit), \
                        mock.patch.dict(prepare.os.environ, {"ZG_PDF_HR_SOURCE_DIR": str(root / "env")}), \
                        mock.patch.object(prepare.sys, "argv", args), \
                        mock.patch.object(prepare, "hydrate_sources", return_value={"status": "success", "counts": {},
                                                                                   "source_lock_sha256": "fixture"}) as hydrate, \
                        mock.patch("sys.stdout", new_callable=io.StringIO):
                    prepare.main()
                hydrate.assert_called_once_with(root / "cache", False, root / ("explicit" if explicit else "env"))


if __name__ == "__main__":
    unittest.main()
