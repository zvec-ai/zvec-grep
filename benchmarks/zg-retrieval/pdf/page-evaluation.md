# Independent PDF page evaluation

This retrieval-only tool accepts a dataset supplied by the caller. It does not
select, download or filter a dataset. Corpus preparation and relevance review
must be completed before acquisition. The default embedding remains
`local/bekko-256-int8` on CPU.

This is a separate protocol from the [existing text-evidence pilot](README.md).
Its K counts distinct pages, while the pilot's K counts native entities. Existing
pilot results and the same-file-penalty experiment are not rewritten.

## Inputs

Keep these three JSON files outside the source PDF directory:

- `manifest.json`: pinned dataset identity, PDF hashes and a complete mapping
  from each physical page to its original corpus ID.
- `queries.json`: an array of `{ "id": "original-query-id", "query": "Original query" }`.
  Original text is passed unchanged to ZG. Queries contain no answers or qrels.
- `qrels.json`: `{ "original-query-id": { "original-page-id": 2 } }`, with
  integer relevance grades from the dataset. Keep all declared judgments; do not
  create labels from returned entities. The scorer alone reads this file.

A minimal manifest has this shape; replace the illustrative hash with the PDF's
actual SHA-256:

```json
{
  "schema_version": 1,
  "dataset": { "id": "chosen-dataset", "revision": "pinned-source-revision" },
  "documents": [
    { "path": "report.pdf", "pages": 2, "sha256": "<64 lowercase hexadecimal characters>" }
  ],
  "pages": [
    { "id": "original-page-a", "path": "report.pdf", "page": 1 },
    { "id": "original-page-b", "path": "report.pdf", "page": 2 }
  ]
}
```

Page numbers are one-based physical PDF pages, not printed page labels. Corpus
IDs are opaque strings. Every page of every supplied PDF needs exactly one
mapping; duplicate IDs, missing pages and out-of-range mappings are rejected.
The preparer must verify actual PDF page counts against the pinned source.
Paths must be normalized relative paths ending in `.pdf`. Preserve dataset
licenses, annotation provenance, language/split rules and preparation commands
alongside these inputs; additional manifest metadata is retained.

## Acquisition and page ranking

```sh
node benchmarks/zg-retrieval/pdf/page-run.mjs \
  --cli /absolute/path/to/zg \
  --corpus /absolute/path/to/pdfs \
  --manifest /absolute/path/to/manifest.json \
  --queries /absolute/path/to/queries.json \
  --output .cache/pdf-page-run \
  --model-cache .cache/pdf-retrieval-models-bekko \
  --embedding local/bekko-256-int8 \
  --modes hybrid,fts,vector --repetitions 5 \
  --entity-limit 1000 --page-limit 100
```

The output directory must not exist. Only verified manifest PDFs are copied
into its `corpus/`; each acquisition builds a fresh native index. All modes and
repetitions use that index, with direct CLI, detail preview and refresh off.
Defaults are three modes, one repetition, 1,000 entities and 100 pages. Limits
are separate and configurable, and must match across compared runs.

Remote Qwen models are also supported. Select, for example,
`--embedding qwen/text-embedding-v4`, and set `ZVEC_GREP_API_KEY` and
`ZVEC_GREP_ENDPOINT` in the calling environment. The endpoint must be an explicit
HTTPS embedding URL without credentials or query parameters. For the standard
Beijing service it is
`https://dashscope.aliyuncs.com/compatible-mode/v1/embeddings`.
The runner forwards the credential only through the child environment, records
the endpoint and model name, and uses `--allow-remote` for each indexing/search
command. It does not create a persistent workspace authorization. Only the
manifest PDFs and original queries enter this retrieval path; relevance labels
remain scoring-side. Local PDF preprocessing remains on CPU.

Remote weights cannot be checksummed or frozen by this runner; model-cache
hashes cover local preprocessing artifacts only. A model change can also change
the product's embedding input budget and fragment count, which public index
status records. Keep the PDF/query/qrels inputs, candidate, retrieval limits,
default ranking and scorer fixed when comparing embeddings, and report these
model-dependent differences. Remote latency includes provider/network time.

Protocol `pdf-independent-pages-v1` orders native entities by their original
rank, then expands each entity's explicit page references in ascending physical
page order. Keep the first occurrence of each page. Each distinct page consumes
one rank, including every page of a multi-page entity. Sparse references such as
`[5, 7]` never imply page 6. Truncate only after deduplication; do not fill a short
run with unreturned corpus pages. Displayed rounded entity scores do not reorder
results. Export page scores as `1 / page_rank`, giving deterministic, strictly
decreasing scores for standard evaluation tools.

Detail parsing accepts both the frozen pilot's normalized boxes and the current
CLI's page-grouped point coordinates. Current coordinates remain unchanged in
`point_boxes`; neither box format affects page ranking.

Outputs include:

- `runs/<mode>/rep-N.json`: standard `{ query_id: { page_id: score } }` runs.
- `report.json` and `calls.jsonl`: per-call native entities, page ranks, source
  entity rank, limits, failures, timings and repeated-ranking stability.
- `evidence/`: full compressed query stdout/stderr, index logs and public status
  snapshots. Raw Source text remains in this evidence.
- `harness-snapshot/`: acquisition modules and their relative import dependencies.
  The report records code, PDF, candidate/runtime and model hashes, input bytes'
  hashes, Node version and platform. Public index status is checked before and
  after retrieval; it does not expose or checksum individual persisted vectors.

Acquisition report schema 2 retains only each native entity's rank, path and
pages in the aggregate. Full summaries and geometry remain in compressed raw
evidence; `native_results_sha256` hashes the complete parsed metadata for repeat
stability checks. This avoids duplicating large geometry records across queries
without changing page ranking or scoring.

`at_entity_limit` and `page_shortfall` expose candidate truncation and insufficient
unique-page coverage. Query latency includes CLI/process/model startup. Fixed
mode order and shared caches do not provide controlled cold-start comparisons.

Known product query failures retain raw evidence and produce an empty run, with
`completed_with_product_failures` and a nonzero CLI exit. Process startup errors,
malformed public output, or identity drift stop the run as `harness_failure` and
withhold completed run exports. Product index failures are `index_failure`.
An unsuccessful acquisition must not be reported as a clean benchmark result.

## Scoring

The scorer is validated with Python 3.9.6 and this pinned CPU backend:

```sh
python3 -m venv .cache/pdf-page-eval-venv
.cache/pdf-page-eval-venv/bin/python -m pip install \
  -r benchmarks/zg-retrieval/pdf/page-score-requirements.txt
.cache/pdf-page-eval-venv/bin/python benchmarks/zg-retrieval/pdf/page-score.py \
  --qrels /absolute/path/to/qrels.json \
  --run .cache/pdf-page-run/runs/hybrid/rep-1.json \
  --manifest .cache/pdf-page-run/manifest.json \
  --queries .cache/pdf-page-run/queries.json \
  --output .cache/pdf-page-run/metrics/hybrid-rep-1.json
```

The output must not already exist. Supplying manifest and queries is recommended:
it checks page-ID membership and exact query population against qrels, preventing
an ID-conversion mistake from appearing as low recall. The scorer also accepts
standalone standard qrels/run files for use with other retrievers.

The scorer uses `pytrec-eval-terrier==0.5.11` (`import pytrec_eval`) with the
evaluation semantics used by the [ViDoRe pipeline evaluator at pinned commit
de1d88c](https://github.com/illuin-tech/vidore-benchmark/blob/de1d88c14c31d9e0d761b7099fe6eb4f876f8912/src/vidore_benchmark/pipeline_evaluation/evaluator.py).
It does not require the ViDoRe framework. The historical leaderboard's installed
backend version is not published, so identical historical dependencies are not
claimed.

- `official_metrics` includes Recall@K, nDCG@K and `recip_rank`. Positive grades
  count as relevant for Recall/RR; nDCG uses linear graded gain.
- `recip_rank` uses the complete supplied run depth, at most 100 pages with the
  acquisition defaults. `additional_metrics.mrr_at_10` separately truncates at 10.
- Every qrels query has equal weight. Missing run queries are explicitly listed
  and contribute zero; extra run queries are listed and excluded from that fixed
  denominator. Queries with no positive judgments remain visible and included.
- Per-query metrics and diagnostics identify the first relevant page/rank and
  returned relevant-page counts. Input/scorer hashes and backend version are saved.

Ordering follows trec_eval's float32 score representation, then descending
lexicographic page ID for ties. The independent page adapter's default top-100
rank-derived scores remain distinct. Scores that overflow float32 are rejected.

Score **every** repetition. For a mode's final metric, average repetitions within
each query, then queries equally; averaging complete per-repetition macro scores
gives the same result. Never select the best repetition. Preserve each result
and the acquisition stability flags as evidence for the current experiment.
Page metrics diagnose ranking but do not themselves determine whether missing
text arose from extraction, indexing, FTS or embedding.

Compare leaderboard scores only after agreeing on corpus, eligible questions,
qrels, language/split, page mapping, run depth and scoring policy. Choosing those
inputs is a separate step from developing this tool.

## Tests without a dataset run

```sh
node --test benchmarks/zg-retrieval/test/pdf-page-ranking.test.mjs \
  benchmarks/zg-retrieval/test/pdf-page-run.test.mjs
.cache/pdf-page-eval-venv/bin/python -m unittest discover \
  -s benchmarks/zg-retrieval/test -p 'test_pdf_page_score.py'
```

Tests use synthetic page mappings, injected CLI responses and the real scoring
backend. They require no dataset download, PDF indexing or embedding inference.
