#!/usr/bin/env python3
"""Prepare the pinned complete ViDoRe v3 HR English retrieval inputs.

Only original PDFs enter corpus/. Full query/answer and relevance annotation
records remain in source-records/, outside the searchable directory. Source
projections are generated from hash-verified Parquet; page images are not downloaded.
"""

import argparse
import concurrent.futures
import errno
import hashlib
import json
import os
import pathlib
import re
import shutil
import sys
import tempfile
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
REVISION = "0cdf0979f2c5a0fd3e335e6373b9da48a9fe3bc3"
DATASET = "vidore/vidore_v3_hr"
BASE = f"https://huggingface.co/datasets/{DATASET}/resolve/{REVISION}/"
FROZEN = ("manifest.frozen.json", "queries.raw.json", "qrels.raw.json", "corpus-map.json")
GENERATED = FROZEN[:3]
PYPDF_VERSION = "5.1.0"
PYARROW_VERSION = "19.0.1"
SOURCE_PATHS = {"queries.parquet": "queries/test-00000-of-00001.parquet",
                "qrels.parquet": "qrels/test-00000-of-00001.parquet",
                "documents_metadata.parquet": "documents_metadata/test-00000-of-00001.parquet"}
EXPECTED = {"documents": 14, "physical_pages": 1110, "english_queries": 318,
            "english_qrel_rows": 1731, "english_unique_query_page_pairs": 1731}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def file_hash(path):
    digest = hashlib.sha256()
    with pathlib.Path(path).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def json_bytes(value):
    return (json.dumps(value, ensure_ascii=False, indent=2) + "\n").encode("utf8")


def integer(value, minimum=0):
    return type(value) is int and value >= minimum


def check_bytes(data, identity, label):
    require(len(data) == identity["bytes"], f"{label}: byte count changed")
    require(sha256(data) == identity["sha256"], f"{label}: SHA-256 changed")


def load_lock(directory=HERE):
    directory = pathlib.Path(directory)
    lock_bytes = (directory / "source.lock.json").read_bytes()
    lock = json.loads(lock_bytes)
    require(lock["schema_version"] == 1, "unsupported HR source lock")
    require(lock["dataset"] == {"id": DATASET, "revision": REVISION,
                               "split": "test", "language": "english"}, "dataset identity changed")
    require(set(lock["frozen_files"]) == set(FROZEN), "unexpected frozen source files")
    return lock, lock_bytes


def load_frozen(directory=HERE, source_output=None):
    """Verify generated projections and derive unchanged scoring inputs, without I/O to the network."""
    directory = pathlib.Path(directory)
    source_output = pathlib.Path(source_output) if source_output is not None else (
        directory / ".generated" if directory == HERE else directory)
    lock, lock_bytes = load_lock(directory)
    require(not source_output.is_symlink(), "generated sources must not be a symlink")
    blobs = {}
    for name in FROZEN:
        path = (source_output if name in GENERATED else directory) / name
        require(not path.is_symlink() and path.is_file(), f"missing or unsafe source: {path}; run --sources-only first")
        blobs[name] = path.read_bytes()
        check_bytes(blobs[name], lock["frozen_files"][name], name)
    manifest = json.loads(blobs["manifest.frozen.json"])
    raw_queries = json.loads(blobs["queries.raw.json"])
    rows = json.loads(blobs["qrels.raw.json"])
    mapping = json.loads(blobs["corpus-map.json"])
    require(manifest["schema_version"] == 1 and manifest["dataset"] == lock["dataset"], "manifest identity changed")
    require(not ({"qrels", "answers"} & manifest.keys()), "Gold must remain outside manifest/corpus")
    documents = {}
    for document in manifest["documents"]:
        name = document["path"]
        require(isinstance(name, str) and re.fullmatch(r"[A-Za-z0-9_-]+\.pdf", name), "unsafe PDF filename")
        require(name not in documents, "duplicate PDF filename")
        require(integer(document["pages"], 1) and integer(document["bytes"], 5), "invalid PDF dimensions/bytes")
        require(re.fullmatch(r"[0-9a-f]{64}", document["sha256"]), "invalid PDF SHA-256")
        require(document["download_url"] == BASE + "pdfs/" + name, "PDF source is not the pinned revision")
        metadata = document["metadata"]
        require(metadata["file_name"] == name and metadata["doc_id"] + ".pdf" == name,
                "document metadata filename differs")
        require(metadata["page_number"] == document["pages"], "document metadata page count differs")
        require(metadata["license"] == "cc-by-4.0" and metadata["url"].startswith("https://"),
                "document license/publisher attribution missing")
        documents[name] = document
    page_ids, locations = set(), set()
    for page in manifest["pages"]:
        require(isinstance(page["id"], str) and page["id"] and page["id"] not in page_ids, "duplicate/invalid corpus ID")
        document = documents.get(page["path"])
        require(document and integer(page["page"], 1) and page["page"] <= document["pages"], "invalid physical page")
        location = (page["path"], page["page"])
        require(location not in locations, "duplicate physical page")
        page_ids.add(page["id"])
        locations.add(location)
    require(locations == {(name, page) for name, doc in documents.items()
                          for page in range(1, doc["pages"] + 1)}, "incomplete physical page mapping")
    require(manifest["pages"] == [{"id": str(row["corpus_id"]), "path": row["doc_id"] + ".pdf",
                                   "page": row["page_number_in_doc"] + 1} for row in mapping],
            "official corpus mapping changed")
    require(sha256(blobs["corpus-map.json"]) == lock["corpus_source"]["projection_sha256"],
            "official corpus projection changed")
    require(all(integer(q["query_id"]) and q["language"] == "english"
                and isinstance(q["query"], str) and q["query"].strip() for q in raw_queries), "invalid English query")
    query_ids = {str(q["query_id"]) for q in raw_queries}
    require(len(query_ids) == len(raw_queries), "duplicate query ID")
    require(raw_queries == sorted(raw_queries, key=lambda q: q["query_id"]), "query order changed")
    queries = [{"id": str(q["query_id"]), "query": q["query"]} for q in raw_queries]
    qrels, pairs, grades = {}, set(), {}
    for row in rows:
        qid, pid, grade = str(row["query_id"]), str(row["corpus_id"]), row["score"]
        require(qid in query_ids and pid in page_ids and integer(grade, 1), "invalid relevance judgment")
        require((qid, pid) not in pairs, "duplicate query/page judgment; aggregation is not allowed")
        require(isinstance(row["bounding_boxes"], list) and isinstance(row["content_type"], list),
                "original annotation metadata missing")
        pairs.add((qid, pid))
        qrels.setdefault(qid, {})[pid] = grade
        grades[str(grade)] = grades.get(str(grade), 0) + 1
    require(set(qrels) == query_ids, "query without judgments")
    counts = {"documents": len(documents), "physical_pages": len(locations), "english_queries": len(queries),
              "english_qrel_rows": len(rows), "english_unique_query_page_pairs": len(pairs)}
    require(counts == EXPECTED, "complete HR population changed")
    require(all(lock["counts"][key] == value for key, value in counts.items()), "locked population differs")
    require(grades == {"1": 1450, "2": 281} == lock["counts"]["english_qrel_grade_counts"], "grades changed")
    outputs = {"manifest.json": blobs["manifest.frozen.json"], "queries.json": json_bytes(queries),
               "qrels.json": json_bytes(qrels)}
    for name, data in outputs.items():
        check_bytes(data, lock["outputs"][name], name)
    return {"lock": lock, "lock_bytes": lock_bytes, "blobs": blobs, "manifest": manifest, "outputs": outputs}


def verify_source(path, source):
    path = pathlib.Path(path)
    require(not path.is_symlink() and path.is_file(), "cached Parquet must be a regular file")
    require(path.stat().st_size == source["bytes"], "cached Parquet byte count changed")
    require(file_hash(path) == source["sha256"], "cached Parquet SHA-256 changed")


def cached_source(source, cache, offline=False):
    """Download a locked Parquet atomically; a damaged existing cache is never repaired silently."""
    require(source["local_path"] in SOURCE_PATHS
            and source["url"] == BASE + SOURCE_PATHS[source["local_path"]], "untrusted Parquet download URL")
    require(integer(source["bytes"], 1) and re.fullmatch(r"[0-9a-f]{64}", source["sha256"]),
            "invalid Parquet identity")
    cache = pathlib.Path(cache)
    require(not cache.is_symlink(), "download cache must not be a symlink")
    cache.mkdir(parents=True, exist_ok=True)
    target = cache / (source["sha256"] + ".parquet")
    if target.exists() or target.is_symlink():
        verify_source(target, source)
        return target, "verified-cache"
    require(not offline, f"Parquet not cached in offline mode: {source['local_path']}")
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(dir=cache, prefix=".source-", suffix=".part", delete=False) as stream:
            temporary = pathlib.Path(stream.name)
            request = urllib.request.Request(source["url"], headers={"User-Agent": "zg-vidore-hr-benchmark/1"})
            with urllib.request.urlopen(request, timeout=60) as response:
                count = 0
                while True:
                    chunk = response.read(min(1024 * 1024, source["bytes"] - count + 1))
                    if not chunk:
                        break
                    count += len(chunk)
                    require(count <= source["bytes"], "download exceeds locked Parquet size")
                    stream.write(chunk)
        verify_source(temporary, source)
        try:
            target.hardlink_to(temporary)
        except FileExistsError:
            verify_source(target, source)
        return target, "downloaded"
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def source_rows(paths):
    import pyarrow
    import pyarrow.parquet as pq
    require(pyarrow.__version__ == PYARROW_VERSION,
            f"pyarrow=={PYARROW_VERSION} required; install hr/requirements.txt")
    return {name: pq.read_table(path).to_pylist() for name, path in paths.items()}


def generate_sources(rows, lock, directory=HERE):
    """Reconstruct the original serialized projections, rejecting any byte drift."""
    directory = pathlib.Path(directory)
    mapping_bytes = (directory / "corpus-map.json").read_bytes()
    check_bytes(mapping_bytes, lock["frozen_files"]["corpus-map.json"], "corpus-map.json")
    mapping = json.loads(mapping_bytes)
    inventory = json.loads((directory / "pdfs.json").read_bytes())
    metadata = {row["file_name"]: row for row in rows["documents_metadata.parquet"]}
    require(len(metadata) == len(rows["documents_metadata.parquet"]) == len(inventory) == 14,
            "PDF inventory/metadata population changed")
    require(len({d["path"] for d in inventory}) == 14 and set(metadata) == {d["path"] for d in inventory},
            "PDF inventory/metadata filenames changed")
    require(all(set(d) == {"path", "sha256", "bytes"} for d in inventory), "unexpected PDF checksum fields")
    documents = [{"path": d["path"], "pages": metadata[d["path"]]["page_number"],
                  "sha256": d["sha256"], "bytes": d["bytes"], "download_url": BASE + "pdfs/" + d["path"],
                  "metadata": metadata[d["path"]]} for d in sorted(inventory, key=lambda d: d["path"])]
    manifest = {"schema_version": 1, "dataset": lock["dataset"], "documents": documents,
                "pages": [{"id": str(r["corpus_id"]), "path": r["doc_id"] + ".pdf",
                           "page": r["page_number_in_doc"] + 1} for r in mapping]}
    queries = sorted((q for q in rows["queries.parquet"] if q["language"] == "english"),
                     key=lambda q: q["query_id"])
    ids = {q["query_id"] for q in queries}
    qrels = [r for r in rows["qrels.parquet"] if r["query_id"] in ids]
    blobs = {"manifest.frozen.json": json_bytes(manifest), "queries.raw.json": json_bytes(queries),
             "qrels.raw.json": json_bytes(qrels)}
    for name, data in blobs.items():
        check_bytes(data, lock["frozen_files"][name], name)
    return blobs


def hydrate_sources(cache, offline=False, source_output=None, directory=HERE):
    """Generate all three source records transactionally, or validate an existing generation."""
    directory = pathlib.Path(directory)
    output = pathlib.Path(source_output) if source_output is not None else directory / ".generated"
    require(not output.is_symlink(), "generated sources must not be a symlink")
    lock, lock_bytes = load_lock(directory)
    result = {"status": "success", "counts": lock["counts"], "source_lock_sha256": sha256(lock_bytes),
              "source_output": str(output.resolve()), "sources": []}
    if output.exists():
        load_frozen(directory, output)
        result["acquisition"] = "verified-generated"
        return result
    cache = pathlib.Path(cache)
    require(output.resolve() != cache.resolve() and output.resolve() not in cache.resolve().parents
            and cache.resolve() not in output.resolve().parents,
            "generated sources and download cache must be separate directories")
    require({s["local_path"] for s in lock["source_files"]} == set(SOURCE_PATHS)
            and len(lock["source_files"]) == 3, "unexpected Parquet sources")
    paths = {}
    for source in lock["source_files"]:
        path, acquisition = cached_source(source, cache, offline)
        paths[source["local_path"]] = path
        result["sources"].append({"path": source["local_path"], "sha256": source["sha256"],
                                  "bytes": source["bytes"], "acquisition": acquisition})
    blobs = generate_sources(source_rows(paths), lock, directory)
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent, prefix=".hr-sources-") as staging_name:
        staging = pathlib.Path(staging_name)
        for name, data in blobs.items():
            (staging / name).write_bytes(data)
        load_frozen(directory, staging)
        if output.exists() or output.is_symlink():
            load_frozen(directory, output)
        else:
            try:
                staging.rename(output)
            except OSError as error:
                if error.errno not in (errno.EEXIST, errno.ENOTEMPTY):
                    raise
                load_frozen(directory, output)
    result["acquisition"] = "generated"
    return result


def pdf_library():
    import pypdf
    require(pypdf.__version__ == PYPDF_VERSION, f"pypdf=={PYPDF_VERSION} required; install hr/requirements.txt")
    return pypdf


def verify_pdf(path, document):
    path = pathlib.Path(path)
    require(not path.is_symlink() and path.is_file(), f"PDF must be a regular file: {path}")
    require(path.stat().st_size == document["bytes"], f"PDF byte count changed: {path.name}")
    require(file_hash(path) == document["sha256"], f"PDF SHA-256 changed: {path.name}")
    with path.open("rb") as stream:
        require(stream.read(5) == b"%PDF-", f"PDF header missing: {path.name}")
        stream.seek(0)
        reader = pdf_library().PdfReader(stream)
        require(not reader.is_encrypted, f"encrypted PDF: {path.name}")
        require(len(reader.pages) == document["pages"], f"PDF physical page count changed: {path.name}")


def cached_pdf(document, cache, offline=False):
    """Publish only completely verified downloads; never replace a corrupt cache."""
    cache = pathlib.Path(cache)
    cache.mkdir(parents=True, exist_ok=True)
    target = cache / (document["sha256"] + ".pdf")
    if target.exists() or target.is_symlink():
        verify_pdf(target, document)
        return target, "verified-cache"
    require(not offline, f"PDF not cached in offline mode: {document['path']}")
    require(document["download_url"] == BASE + "pdfs/" + document["path"], "untrusted PDF download URL")
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(dir=cache, prefix=".download-", suffix=".part", delete=False) as stream:
            temporary = pathlib.Path(stream.name)
            request = urllib.request.Request(document["download_url"], headers={"User-Agent": "zg-vidore-hr-benchmark/1"})
            with urllib.request.urlopen(request, timeout=60) as response:
                count = 0
                while True:
                    chunk = response.read(1024 * 1024)
                    if not chunk:
                        break
                    count += len(chunk)
                    require(count <= document["bytes"], "download exceeds locked PDF size")
                    stream.write(chunk)
        verify_pdf(temporary, document)
        # A concurrent preparer may have published the same content-addressed PDF.
        if target.exists() or target.is_symlink():
            verify_pdf(target, document)
        else:
            temporary.replace(target)
        return target, "downloaded"
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def verify_prepared(output, bundle=None):
    """Recheck a prepared directory against repository pins, including every PDF."""
    bundle = bundle or load_frozen()
    output = pathlib.Path(output)
    provenance = json.loads((output / "provenance.json").read_bytes())
    require(provenance["status"] == "success", "input preparation did not complete")
    require(provenance["source_lock_sha256"] == sha256(bundle["lock_bytes"]), "prepared source lock differs")
    require(provenance["source_lock"] == bundle["lock"], "prepared source provenance differs")
    require(provenance["dataset"] == bundle["manifest"]["dataset"]
            and provenance["counts"] == bundle["lock"]["counts"], "prepared dataset/population differs")
    require(provenance["outputs"] == bundle["lock"]["outputs"], "prepared input identities differ")
    for name, identity in bundle["lock"]["outputs"].items():
        check_bytes((output / name).read_bytes(), identity, name)
    documents = bundle["manifest"]["documents"]
    corpus = output / "corpus"
    require(not corpus.is_symlink(), "corpus must not be a symlink")
    require({p.name for p in corpus.iterdir()} == {d["path"] for d in documents}, "corpus contains missing or extra files")
    for document in documents:
        verify_pdf(corpus / document["path"], document)
    for name in FROZEN:
        check_bytes((output / "source-records" / name).read_bytes(), bundle["lock"]["frozen_files"][name], name)
    require((output / "source-records/source.lock.json").read_bytes() == bundle["lock_bytes"], "saved source lock changed")
    return provenance


def prepare(output, cache, offline=False, source_output=None):
    require(not pathlib.Path(output).is_symlink(), "output must not be a symlink")
    output, cache = pathlib.Path(output).resolve(), pathlib.Path(cache).resolve()
    require(output != cache and output not in cache.parents and cache not in output.parents,
            "output and download cache must be separate directories")
    output.parent.mkdir(parents=True, exist_ok=True)
    output.mkdir()  # Refuse existing outputs, including partial previous preparations.
    staging = output / ".prepared"
    provenance = {"schema_version": 1, "status": "preparing",
                  "dataset": {"id": DATASET, "revision": REVISION, "split": "test", "language": "english"},
                  "runtime": {"python": sys.version.split()[0]}, "documents": []}
    stage = "source_preparation"
    try:
        hydrate_sources(cache, offline, source_output)
        bundle = load_frozen(source_output=source_output)
        provenance.update(dataset=bundle["manifest"]["dataset"],
                          source_lock_sha256=sha256(bundle["lock_bytes"]), source_lock=bundle["lock"],
                          outputs=bundle["lock"]["outputs"], counts=bundle["lock"]["counts"])
        stage = "pdf_preparation"
        pdf_library()
        provenance["runtime"]["pypdf"] = PYPDF_VERSION
        (staging / "corpus").mkdir(parents=True)

        def materialize(document):
            cached, acquisition = cached_pdf(document, cache, offline)
            destination = staging / "corpus" / document["path"]
            shutil.copyfile(cached, destination)
            verify_pdf(destination, document)
            return {"path": document["path"], "sha256": document["sha256"], "bytes": document["bytes"],
                    "physical_pages_verified": document["pages"], "acquisition": acquisition}

        with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
            provenance["documents"] = list(pool.map(materialize, bundle["manifest"]["documents"]))
        for name, data in bundle["outputs"].items():
            (staging / name).write_bytes(data)
        records = staging / "source-records"
        records.mkdir()
        for name, data in bundle["blobs"].items():
            (records / name).write_bytes(data)
        (records / "source.lock.json").write_bytes(bundle["lock_bytes"])
        provenance["status"] = "success"
        (staging / "provenance.json").write_bytes(json_bytes(provenance))
        verify_prepared(staging, bundle)
        for path in staging.iterdir():
            path.rename(output / path.name)
        staging.rmdir()
        return provenance
    except Exception as error:
        shutil.rmtree(staging, ignore_errors=True)
        provenance["status"] = "failure"
        provenance["failure_stage"] = stage
        provenance["error"] = str(error)
        (output / "provenance.json").write_bytes(json_bytes(provenance))
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=pathlib.Path, help="prepared input directory; must be new unless verifying")
    parser.add_argument("--verify-only", action="store_true", help="verify existing inputs without downloads or changes")
    parser.add_argument("--sources-only", action="store_true", help="generate locked source JSON without downloading PDFs")
    parser.add_argument("--source-output", type=pathlib.Path, default=os.environ.get("ZG_PDF_HR_SOURCE_DIR"),
                        help="generated source directory (default: ZG_PDF_HR_SOURCE_DIR or .generated/ beside this script)")
    parser.add_argument("--cache", type=pathlib.Path, help="content-addressed Parquet/PDF download cache")
    parser.add_argument("--offline", action="store_true", help="require missing sources and PDFs in download cache")
    args = parser.parse_args()
    if args.verify_only:
        if args.offline or args.sources_only or not args.output:
            parser.error("--verify-only requires --output and does not accept --offline/--sources-only")
        result = verify_prepared(args.output, load_frozen(source_output=args.source_output))
    else:
        if not args.cache:
            parser.error("--cache is required for preparation")
        if args.sources_only:
            if args.output:
                parser.error("--sources-only does not accept --output")
            result = hydrate_sources(args.cache, args.offline, args.source_output)
        else:
            if not args.output:
                parser.error("--output or --sources-only is required")
            result = prepare(args.output, args.cache, args.offline, args.source_output)
    print(json.dumps({"status": result["status"], "counts": result["counts"],
                      "source_lock_sha256": result["source_lock_sha256"]}))


if __name__ == "__main__":
    main()
