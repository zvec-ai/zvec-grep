# ViDoRe v3 HR retrieval suite

This is the fifth suite in the shared [Retrieval-only benchmark](../../README.md).
It runs in the same manual, PR and pinned base/head workflows and appears in
combined results and `retrieval-trace.html`. It uses the packaged native ZG
product's public direct CLI detail output, with unchanged questions and a fresh
index. There is no answering agent, query rewriting or LLM judge.

PRs use **small**, a frozen stratified selection of 50 original English queries.
Manual runs can select **full**, all 318. Both profiles search all 14 complete
PDFs and all 1,110 physical pages; only the query and qrel inputs are projected.

This suite uses the [independent page evaluator](../page-evaluation.md), original
page judgments and the product's normal ranking behavior. It does not disable
same-file decay or apply a benchmark-specific product optimization.

## Frozen inputs

| Input | Fixed selection |
| --- | --- |
| Dataset | [`vidore/vidore_v3_hr`](https://huggingface.co/datasets/vidore/vidore_v3_hr/tree/0cdf0979f2c5a0fd3e335e6373b9da48a9fe3bc3), test split |
| Revision | `0cdf0979f2c5a0fd3e335e6373b9da48a9fe3bc3` |
| Search corpus | All 14 complete original PDFs, 1,110 physical pages |
| Prepared queries | All 318 original English queries, including every content type |
| Prepared Gold | All 1,731 original English query/page judgments: 1,450 grade 1 and 281 grade 2 |

[source.lock.json](source.lock.json) records the upstream Parquet and dataset-card
hashes, immutable PDF inventory, frozen record hashes and exact prepared-input
hashes. Git keeps this lock, the 14-PDF checksum inventory in [pdfs.json](pdfs.json),
the compact [corpus-map.json](corpus-map.json) projection and the fixed 50-query
selection. Large annotation JSON files are generated locally, not committed.

Preparation downloads the three SHA-256-pinned upstream Parquet files for
queries, qrels and document metadata. It regenerates `manifest.frozen.json`,
`queries.raw.json` and `qrels.raw.json` under the ignored `.generated/` directory,
and verifies their exact bytes against the existing lock. The manifest records
each PDF’s source URL, checksum, size, page count and publisher metadata. The
checked-in map links official `corpus_id` through `doc_id` and zero-based
`page_number_in_doc + 1` to physical PDF pages; printed page labels are not used.
No upstream page images are downloaded.

The generated raw records retain original queries, answers, grades, boxes,
annotators and content-type labels for provenance.
Preparation selects English without Text-only, document-size or retrieval-result
filtering. It projects the original query IDs, page IDs and grades into evaluator
JSON, rejecting duplicate query/page rows rather than merging grades. These are
imported upstream annotations, not a new human adjudication or a claim of
exhaustive answer coverage.

[small.json](small.json) freezes the 50 selected query IDs and selection
provenance. [select-small.mjs](select-small.mjs) allocates content-type ×
query-format strata by largest remainder, then uses a fixed SHA-256 seed order
and deterministic swaps within each stratum to cover all 14 Gold documents,
all seven query types, multi-file questions and Gold-page-count ranges.
It uses only frozen annotation metadata, never retrieval results. Small retains
all **247** original positive judgments for its selected queries, covering 202
distinct Gold pages. Original question text, grades and all relevant pages for
each selected query are unchanged. Reproduce the selection without retrieval:

```sh
node benchmarks/zg-retrieval/pdf/hr/select-small.mjs --check
```

[profiles.mjs](profiles.mjs) defines both exact query/qrel projections and their
hashes. The small selection manifest hash is part of its report identity;
full uses a null selection hash. Reports with different profiles cannot be
compared as a base/head pair. This sample is a PR regression set, not an estimate
of all ViDoRe v3 scenarios or a replacement for full HR evaluation.

The dataset declares **CC BY 4.0**. [NOTICE.md](NOTICE.md) gives attribution and
describes the transformations; original publisher URLs and per-document license
fields remain in the frozen manifest. PDFs are downloaded from the pinned public
dataset revision and are not committed to this repository.

## Prepare and verify

Use Python 3.12, Node.js and npm. Building the native package locally additionally
requires Rust and a supported platform. From the repository root:

```sh
pdf_work="$(mktemp -d)"
python3.12 -m venv "$pdf_work/venv"
pdf_python="$pdf_work/venv/bin/python"
"$pdf_python" -m pip install \
  -r benchmarks/zg-retrieval/pdf/hr/requirements.txt \
  -r benchmarks/zg-retrieval/pdf/page-score-requirements.txt

"$pdf_python" benchmarks/zg-retrieval/pdf/hr/prepare.py \
  --output "$pdf_work/input" \
  --cache "$PWD/.cache/pdf-hr-downloads"

"$pdf_python" benchmarks/zg-retrieval/pdf/hr/prepare.py \
  --output "$pdf_work/input" \
  --verify-only
```

Preparation uses pinned `pypdf==5.1.0` and `pyarrow==19.0.1`; the second
requirements file installs the pinned CPU scorer (`pytrec-eval-terrier==0.5.11`
and its numerical dependencies). The three upstream annotation/metadata files
total 643,529 bytes; original PDFs total 52,777,414 bytes. A first run downloads
missing inputs from the pinned public revision without Hugging Face credentials.
The 442 MB page-image Parquet is not needed.

To run contract tests, reproduce the 50-query selection, or render saved HR
reports in a fresh checkout, prepare only the source records first:

```sh
"$pdf_python" benchmarks/zg-retrieval/pdf/hr/prepare.py \
  --sources-only --cache "$PWD/.cache/pdf-hr-downloads"

node benchmarks/zg-retrieval/pdf/hr/select-small.mjs --check
```

This does not download or index PDFs. CI performs this preparation before
contract tests and report publication, including the default-branch PR publisher.
Report modules verify generated bytes against the trusted checkout’s lock; they
do not trust source identities supplied by the candidate report. Standalone
code/text report commands do not require HR source preparation.

For source records outside the checkout, set `ZG_PDF_HR_SOURCE_DIR` to an
absolute directory before running the Python preparer or any Node selection,
benchmark or report command:

```sh
export ZG_PDF_HR_SOURCE_DIR="$pdf_work/source-records"
"$pdf_python" benchmarks/zg-retrieval/pdf/hr/prepare.py \
  --sources-only --cache "$PWD/.cache/pdf-hr-downloads"
node benchmarks/zg-retrieval/pdf/hr/select-small.mjs --check
```

Python's `--source-output` overrides that default for preparation; if you use
the flag, set `ZG_PDF_HR_SOURCE_DIR` to the same directory for Node commands.
An existing prepared input's `source-records/` can also be used. Readers always
verify these records against the lock in the trusted checkout.

The prepared directory has this boundary:

```text
input/
  corpus/             # Exactly 14 original PDFs; the only searchable input
  manifest.json       # PDF identities and physical-page mapping
  queries.json        # Original IDs and unmodified question text
  qrels.json          # Original relevance grades, scoring-side only
  provenance.json
  source-records/     # Source lock, frozen manifest, raw queries/qrels and page map
```

Reference answers and Gold never enter `corpus/`. The runner copies only
manifest-listed PDFs into its own fresh search directory. `--verify-only` makes
no downloads or changes: it checks the source-lock identity, all frozen source
records and scoring inputs, the exact corpus file list, PDF hashes and byte
counts, and physical page counts read by pypdf.

Preparation always produces the complete inputs above, regardless of the later
run profile. Do not pass `--profile` to `prepare.py`; the CI wrapper verifies the
full prepared inputs before projecting queries and qrels.

The cache stores content-addressed `<sha256>.parquet` and `<sha256>.pdf`
downloads and revalidates every reuse. Downloads and generated source records
are published atomically after validation. Existing verified `.generated/`
records need no repeated Parquet download. Corrupt or symlink cache/generated
entries fail rather than being silently replaced. Add `--offline` to forbid
network access: source generation requires cached Parquet files unless verified
generated records already exist; full preparation also requires every PDF in
cache. Prepared output directories are never overwritten. Keep the output and
cache separate, with neither inside the other. Failed preparation retains
failure provenance, including source-download failures when `--output` is used.
`--sources-only` has no evaluation output directory and reports failures on stderr.

## Run locally

Use the official native npm package, `@zvec/zvec-grep`. The CI
`package-candidate` artifact supplies a verified `candidate.tgz` for its pinned
commit. Alternatively, build that package from the checked-out candidate:

```sh
pdf_candidate_commit="$(git rev-parse HEAD)"
mkdir "$pdf_work/package"
(cd rust && npm ci && npm run pack:local)
cp rust/dist/npm/*.tgz "$pdf_work/package/"

node benchmarks/zg-retrieval/pdf/ci-run.mjs \
  --package "$pdf_work/package" \
  --input "$pdf_work/input" \
  --profile small \
  --output "$pdf_work/pdf" \
  --model-cache "$PWD/.cache/pdf-models" \
  --candidate-commit "$pdf_candidate_commit" \
  --python "$pdf_python"
```

`--package` accepts the tarball itself or a directory containing exactly one
`.tgz`; `--candidate-commit` is its full 40-character source SHA. The wrapper
verifies the frozen inputs again, installs the package into an isolated consumer,
records package and lock identities, and builds a fresh native index. PDF and
model downloads may be cached; indexes and output directories are not reused.
The PDF index preserves the candidate's default FTS settings and records them,
matching the code and English text suites; only DuRetrieval passes `--fts-lang zh`.

`--profile small` is the default and makes **50 × 3 × 1 = 150 calls** per
candidate. Use `--profile full` and a new output directory for all
**318 × 3 × 1 = 954 calls**. PR runs explicitly select small; both manual
workflow entry points offer small/full, defaulting to small. Paired runs must
use the same profile on both candidates.

The default model is `local/bekko-256-int8`. The shared
[remote embedding option](../../README.md#remote-embedding) applies to manual
runs; PR comparisons use local embedding. Neither profile selects a best run or
changes selection based on observed scores. Each original
question is passed directly to `--hybrid`, `--fts` or `--vector`, with detail
output, refresh off and `--limit 1000`. The adapter exports at most 100 distinct
pages. The scorer runs three times, once for each mode's `rep-1.json` page run.
There is no repeated-call stability measurement: Stable Top 10 is **N/A**.
Latency includes direct CLI/process/model startup and excludes indexing;
fixed mode order and shared caches make it unsuitable as a controlled speed test.

Read `$pdf_work/pdf/report.md` or `report.json` for the standalone result. To
build the shared five-suite report, supply reports from the other four complete
suites for the same candidate:

```sh
RETRIEVAL_CANDIDATE_COMMIT="$pdf_candidate_commit" \
RETRIEVAL_CANDIDATE_REF="$pdf_candidate_commit" \
RETRIEVAL_HARNESS_COMMIT="$(git rev-parse HEAD)" \
node benchmarks/zg-retrieval/ci-report.mjs \
  --zg /absolute/path/to/zg/report.json \
  --beir /absolute/path/to/beir/report.json \
  --duretrieval /absolute/path/to/duretrieval/report.json \
  --quarry /absolute/path/to/quarry/report.json \
  --pdf "$pdf_work/pdf/report.json" \
  --output "$pdf_work/combined"
```

Missing or invalid suite reports stay unavailable and fail the combined command;
a PDF-only run does not establish a complete five-suite result. Paired CI uses the
same frozen harness and input identities for base and head, with separate fresh
indexes and matching models and scoring protocols. The environment variables
above identify the candidate and harness to the combined reporter; CI supplies
them automatically. Use the harness commit that generated the supplied reports.

Each call retains the original first ten results in `native_top10` and each distinct
path with its first native position in `file_ranking`. The one-based
`file_first_hit_rank` counts distinct files, including hits beyond the cutoff.
To rescore an older run, use the full saved acquisition. Its first ten results
and first 100 pages can both omit files needed for scoring.

## Page scoring and failure semantics

Suite protocol `vidore-v3-hr-retrieval-only-v4` changes only PDF file scoring.
V3 used native result positions and introduced frozen profiles. V2 used all
318 queries once and v1 used all 318 five times. Preserve earlier artifacts
and compare both candidates under the same protocol and profile.

The page protocol remains `pdf-matched-pages-v2` and the scorer remains
`pdf-page-pytrec-eval-v1`. Explicit Matched page
references select pages from an entity; only an absent Matched field falls back
to its complete Pages references. Malformed Matched output is a harness failure.
The adapter preserves native entity order, expands selected physical pages in
ascending order within an entity, and retains a page at its first occurrence.
Later supporting entities remain diagnostic evidence without voting or score
bonuses. Sparse page references do not imply intervening pages. Exported page
ranks are independent, distinct-page positions with reciprocal-rank run scores.

The pinned scorer uses all selected queries and their complete original qrels. Positive grades
count as relevant for Recall and RR; nDCG uses original linear grades. Within
each mode, metrics give each selected query's single call equal weight
(50 small / 318 full):

- **File MRR@10** scans all returned hits in native order and keeps each path
  once. The first file with any positive page judgment earns the reciprocal
  of its distinct-file rank if it is among the first ten files, otherwise zero.
  The returned page itself need not be relevant.
- **Page Recall@10, MRR@10 and nDCG@10** use the first ten distinct page results.
- **Page Recall@100 and MRR@100** use the first 100 distinct page results.
  MRR@100 averages each query’s reciprocal rank at that cutoff; MRR@10 uses
  the first ten pages. Per-query HTML details label these values RR@100 and RR@10.
  The JSON field remains `page_recip_rank` for compatibility.

There is no Entity containment score in this suite. Source text, normalized
boxes and raw point boxes remain diagnostics; they do not replace original page
Gold or certify complete extraction. No queries are removed after the profile is
frozen, and no mode is chosen using Gold. Quality scores have no arbitrary
pass threshold.

A recorded product query failure retains its raw evidence, contributes an empty
run and zero retrieval credit, and makes the suite fail CI. Index failures do
not produce a complete scored suite. Startup failures without a product result,
malformed CLI output, changed input/model/index identities, missing evidence or
invalid scorer output are harness/integrity failures: they remain unavailable,
not fabricated zero scores. The wrapper returns nonzero and preserves the
failure report; the combined report cannot turn it into a passing result.

The shared HTML trace shows original Gold, native entity ranks, selected entity
ranks and independent page ranks. PDF internal FTS/vector recall pools and
RRF/rule stages are **N/A**: `--gold-stages` records the request but does not make
those stages available. A native page reference alone cannot distinguish a
ranking problem from incomplete extraction.

## CI artifacts and retained evidence

The [reusable workflow](../../../../.github/workflows/retrieval-only.yml) prepares
inputs on Python 3.12, caches verified Parquet/PDF downloads under keys
derived from `source.lock.json`, and uses a separate local-model cache. It
publishes `retrieval-pdf-report` and `retrieval-pdf-evidence`; paired runs use
`retrieval-base-pdf-*` and `retrieval-head-pdf-*`. PDF also appears in
`retrieval-results`, `retrieval-comparison` and `retrieval-trace.html`.

Evidence includes preparation logs, input verification, frozen source records,
package/model/index identities, copied harness files, compressed raw stdout and
stderr, per-call commands and failures, exported page runs and pinned scorer
outputs. CI excludes the installed consumer, indexed corpus copies and runtime
homes. Reconstruct original PDFs with the pinned preparation command rather than
expecting the artifact to contain a reusable index. **Artifacts expire after
14 days**; download reports and evidence before expiry for long-term retention.

The [offline page replay command](../page-evaluation.md) can validate and adapt
saved raw responses without querying the product again. Replaying or rescoring
is not a new retrieval run. Preserve earlier artifacts, record the scorer and
adapter identities, and apply the same rules to both compared versions.

Preparation checks can be run without querying a product:

```sh
"$pdf_python" -m unittest discover \
  -s benchmarks/zg-retrieval/pdf/hr -p 'test_*.py'
```
