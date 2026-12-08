#!/usr/bin/env python3
"""Score saved page rankings with pytrec_eval; this never runs retrieval.

Qrels are {query_id: {page_id: integer_grade}}; runs use numeric scores in place
of grades. Every qrels query contributes equally, including missing run queries.
The full-run recip_rank and the additional truncated MRR@10 are separate.

This uses the same metric semantics and backend API as ViDoRe's pipeline
evaluator, without importing its framework or claiming its historical package
versions are known. Reference commit: de1d88c14c31d9e0d761b7099fe6eb4f876f8912,
src/vidore_benchmark/pipeline_evaluation/evaluator.py (illuin-tech/vidore-benchmark).
"""

import argparse
import hashlib
import importlib.metadata
import json
import math
from pathlib import Path
import platform
import struct
import sys


BACKEND_DISTRIBUTION = "pytrec-eval-terrier"
BACKEND_VERSION = "0.5.11"
PROTOCOL = "pdf-page-pytrec-eval-v1"
METRICS = (
    "ndcg_cut_1", "ndcg_cut_5", "ndcg_cut_10", "ndcg_cut_20", "ndcg_cut_100",
    "recall_1", "recall_5", "recall_10", "recall_20", "recall_50", "recall_100",
    "P_1", "P_5", "P_10", "P_20", "map", "map_cut_1", "map_cut_10",
    "map_cut_100", "recip_rank",
)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def object_hash(value):
    return digest(json.dumps(value, sort_keys=True, separators=(",", ":"),
                             ensure_ascii=False, allow_nan=False).encode("utf-8"))


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON key: %r" % key)
        result[key] = value
    return result


def reject_constant(value):
    raise ValueError("non-finite JSON number: " + value)


def read_json(path):
    data = Path(path).read_bytes()
    return json.loads(data.decode("utf-8"), object_pairs_hook=unique_object,
                      parse_constant=reject_constant), digest(data)


def valid_id(value):
    return isinstance(value, str) and bool(value.strip()) and "\0" not in value


def backend_score(value):
    """trec_eval stores scores as float32, including for its tie ordering."""
    if type(value) not in (int, float):
        raise ValueError("run scores must be finite numbers representable as float32")
    try:
        score = struct.unpack("f", struct.pack("f", float(value)))[0]
    except (OverflowError, struct.error) as error:
        raise ValueError("run scores must be finite numbers representable as float32") from error
    if not math.isfinite(score):
        raise ValueError("run scores must be finite numbers representable as float32")
    return score


def validate(qrels, run, manifest=None, queries=None):
    if not isinstance(qrels, dict) or not qrels:
        raise ValueError("qrels must be a nonempty object")
    if not isinstance(run, dict):
        raise ValueError("run must be an object")
    for qid, judgments in qrels.items():
        if not valid_id(qid) or not isinstance(judgments, dict) or not judgments:
            raise ValueError("each qrels query needs a nonempty string ID and nonempty judgments")
        for pid, grade in judgments.items():
            if not valid_id(pid) or type(grade) is not int or not -(2 ** 31) <= grade < 2 ** 31:
                raise ValueError("qrels page IDs must be nonempty strings and grades must be signed 32-bit integers")
    for qid, pages in run.items():
        if not valid_id(qid) or not isinstance(pages, dict):
            raise ValueError("each run query needs a nonempty string ID and an object of page scores")
        for pid, score in pages.items():
            if not valid_id(pid):
                raise ValueError("run page IDs must be nonempty strings")
            backend_score(score)
    if manifest is not None:
        if (not isinstance(manifest, dict) or type(manifest.get("schema_version")) is not int
                or manifest["schema_version"] != 1
                or not isinstance(manifest.get("pages"), list) or not manifest["pages"]):
            raise ValueError("manifest must have schema_version 1 and a nonempty pages array")
        page_ids = set()
        for page in manifest["pages"]:
            if not isinstance(page, dict) or not valid_id(page.get("id")):
                raise ValueError("manifest page ID must be a nonempty string")
            if page["id"] in page_ids:
                raise ValueError("duplicate manifest page ID: %s" % page["id"])
            page_ids.add(page["id"])
        for label, data in (("qrels", qrels), ("run", run)):
            unknown = sorted({pid for pages in data.values() for pid in pages} - page_ids)
            if unknown:
                raise ValueError("%s page IDs absent from manifest: %s" % (label, unknown))
    if queries is not None:
        if not isinstance(queries, list) or not queries:
            raise ValueError("queries must be a nonempty array")
        query_ids = set()
        for query in queries:
            if not isinstance(query, dict) or not valid_id(query.get("id")):
                raise ValueError("query ID must be a nonempty string")
            if query["id"] in query_ids:
                raise ValueError("duplicate query ID: %s" % query["id"])
            if not isinstance(query.get("query"), str) or not query["query"].strip():
                raise ValueError("each query needs nonempty original query text")
            query_ids.add(query["id"])
        if query_ids != set(qrels):
            raise ValueError("query IDs differ from qrels: missing=%s extra=%s" % (
                sorted(query_ids - set(qrels)), sorted(set(qrels) - query_ids)))


def ordered(pages):
    # trec_eval resolves equal scores by descending document-ID lexical order.
    return sorted(pages.items(), key=lambda item: (item[1], item[0]), reverse=True)


def load_backend():
    try:
        version = importlib.metadata.version(BACKEND_DISTRIBUTION)
        import pytrec_eval
    except (ImportError, importlib.metadata.PackageNotFoundError) as error:
        raise RuntimeError("install page-score-requirements.txt into the scoring environment") from error
    if version != BACKEND_VERSION:
        raise RuntimeError("expected %s==%s, found %s" % (BACKEND_DISTRIBUTION, BACKEND_VERSION, version))
    return pytrec_eval, version


def evaluate(qrels, run, manifest=None, queries=None):
    validate(qrels, run, manifest, queries)
    backend, version = load_backend()
    qids = sorted(qrels)
    # Keep the fixed qrels population. Extra run queries are reported, not scored.
    # Match the backend's score representation before sorting or cutting ranks.
    filled = {qid: {pid: backend_score(score) for pid, score in run.get(qid, {}).items()} for qid in qids}
    per_query = backend.RelevanceEvaluator(qrels, set(METRICS)).evaluate(filled)
    top10 = {qid: dict(ordered(filled[qid])[:10]) for qid in qids}
    truncated = backend.RelevanceEvaluator(qrels, {"recip_rank"}).evaluate(top10)
    if set(per_query) != set(qids) or set(truncated) != set(qids):
        raise RuntimeError("backend omitted a qrels query; refusing a partial aggregate")
    metrics = {name: sum(per_query[qid][name] for qid in qids) / len(qids) for name in METRICS}
    diagnostics = {}
    for qid in qids:
        pages = ordered(filled[qid])
        positives = {pid for pid, grade in qrels[qid].items() if grade > 0}
        first = next(((rank, pid) for rank, (pid, _) in enumerate(pages, 1) if pid in positives), None)
        per_query[qid]["rr_at_10"] = truncated[qid]["recip_rank"]
        diagnostics[qid] = {
            "run_query_present": qid in run,
            "returned_page_count": len(pages),
            "relevant_page_count": len(positives),
            "retrieved_relevant_page_count": sum(pid in positives for pid, _ in pages),
            "first_relevant_rank": first[0] if first else None,
            "first_relevant_page_id": first[1] if first else None,
            "tied_score_count": len(pages) - len({score for _, score in pages}),
        }
    missing = sorted(set(qrels) - set(run))
    extra = sorted(set(run) - set(qrels))
    inputs = {"qrels": qrels, "run": run}
    if manifest is not None:
        inputs["manifest"] = manifest
    if queries is not None:
        inputs["queries"] = queries
    return {
        "schema_version": 1,
        "kind": "pdf-independent-page-score",
        "protocol": PROTOCOL,
        "input_sha256": {name: object_hash(value) for name, value in inputs.items()},
        "input_hash_kind": "canonical-json",
        "scorer_sha256": digest(Path(__file__).read_bytes()),
        "backend": {"import": "pytrec_eval", "distribution": BACKEND_DISTRIBUTION,
                    "version": version, "python_version": platform.python_version()},
        "query_count": len(qids),
        "run_query_count": len(run),
        "missing_run_query_count": len(missing),
        "missing_run_queries": missing,
        "extra_run_query_count": len(extra),
        "extra_run_queries": extra,
        "queries_without_positive_qrels": [qid for qid in qids if not any(g > 0 for g in qrels[qid].values())],
        "aggregation": "macro over every qrels query; missing run queries contribute zero; extra run queries excluded",
        "ranking": "float32 score descending, then page ID lexicographic descending",
        "official_metrics": metrics,
        "additional_metrics": {"mrr_at_10": sum(truncated[qid]["recip_rank"] for qid in qids) / len(qids)},
        "per_query": per_query,
        "diagnostics": diagnostics,
    }


def score_files(qrels_path, run_path, manifest_path=None, queries_path=None):
    paths = {"qrels": qrels_path, "run": run_path}
    if manifest_path is not None:
        paths["manifest"] = manifest_path
    if queries_path is not None:
        paths["queries"] = queries_path
    loaded = {name: read_json(path) for name, path in paths.items()}
    result = evaluate(**{name: value[0] for name, value in loaded.items()})
    result["input_sha256"] = {name: value[1] for name, value in loaded.items()}
    result["input_hash_kind"] = "file-bytes"
    return result


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--qrels", type=Path, required=True)
    parser.add_argument("--run", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True, help="new output JSON; existing files are refused")
    parser.add_argument("--manifest", type=Path, help="optional page-run manifest for page-ID validation")
    parser.add_argument("--queries", type=Path, help="optional page-run queries; IDs must equal qrels IDs")
    args = parser.parse_args(argv)
    try:
        if args.output.exists():
            raise FileExistsError("output already exists: %s" % args.output)
        result = score_files(args.qrels, args.run, args.manifest, args.queries)
        payload = json.dumps(result, indent=2, ensure_ascii=False, allow_nan=False) + "\n"
        args.output.parent.mkdir(parents=True, exist_ok=True)
        # Exclusive create also handles a concurrent writer after the preflight.
        with args.output.open("x", encoding="utf-8") as stream:
            stream.write(payload)
    except (ValueError, OSError, RuntimeError) as error:
        parser.error(str(error))
    print(json.dumps({"output": str(args.output), "query_count": result["query_count"],
                      "official_metrics": result["official_metrics"],
                      "additional_metrics": result["additional_metrics"]}, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())
