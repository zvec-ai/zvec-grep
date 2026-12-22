# PDF extraction quality

Extraction-only evaluation of the production Rust **LiteParse + PP-DocLayout-S**
converter. This measures Markdown quality, not retrieval, indexing or OCR.
The [PDF extraction quality workflow](../../../.github/workflows/pdf-quality.yml)
has **only `workflow_dispatch`**. It is not part of default PR CI.

## Run in Actions

After the workflow is available on the repository's default branch, open
**Actions → PDF extraction quality → Run workflow**. Select the harness revision
and optionally set `candidate_ref` to a reviewed branch, tag or commit in this
repository; empty uses the selected workflow commit. The baseline is frozen at
main commit `d7184bed79b54c2024a8c105ded04d643c508ae1`, including PDF extraction
and the PP-S ModelScope fallback. Each checkout's actual SHA is recorded.

The same harness, corpus, scoring dependencies and production test entry point
run against both checkouts. Results appear in the job summary and the downloadable
`pdf-quality-<run-id>-<attempt>` artifact (14-day retention). It contains official
scores, per-metric denominators, predictions, per-document logs/timings/source
maps, build metadata, and `comparison/report.md` with Markdown diff links.
No PR comments are posted. Execution has read-only repository permissions and
receives no model/API secrets. A new workflow may be unavailable for dispatch
before merge; local validation is not evidence of a completed Actions run.

## Frozen inputs and official scoring

| Suite | Corpus | Scorer/data revision | Official metrics |
| --- | --- | --- | --- |
| READoc | Historical fixed 40 documents: 20 arXiv + 20 GitHub; 458 pages | [Scorer `afa0477`](https://github.com/icip-cas/READoc/tree/afa047715184ac319046ce0230a6109cd270e6fc); [data `782bf95`](https://huggingface.co/datasets/lazyc/READoc/tree/782bf954e4d9a31ae2bcfe14ff59f1f4b2467592) | text EDS/F1, heading EDS/TEDS, inline/outline formula EDS, table EDS/TEDS, segment/word Kendall tau and Spearman |
| opendataloader-bench | All 200 single-page documents | [Scorer + data `340f25d`](https://github.com/firecrawl/opendataloader-bench/tree/340f25d70f5b2dbc4bc1cc6b154769f74b1fc745) | overall, NID/NID-S, TEDS/TEDS-S, MHS/MHS-S |

The manifests pin every PDF/reference SHA-256. READoc preserves the subset frozen
on 2026-11-05: seeded SHA-256 ranking, first 20 per source, with four previously
used arXiv IDs on an exclusion list (none matched the eligible universe);
no length/native-text filtering or result-driven
replacement. It is a regression subset, not a full READoc leaderboard run.
opendataloader includes its entire pinned corpus. Reference answers are unchanged.

The upstream evaluators are fetched and run unmodified. READoc's adapter records
the official per-document return values and verifies all 12 aggregate values
against `e2e_evaluate` output. opendataloader runs its official `evaluator.py` CLI.
Null/inapplicable components and original per-metric denominators are retained.
READoc averages applicable document scores. opendataloader's overall is the
mean of each document's mean of non-null NID/TEDS/MHS, **not** the mean of three
corpus means. No new quality threshold or composite score is introduced.

Both sides retain all fixed documents. A timeout, warning/fallback, empty native
extraction, or failed source-map/entity assertion fails the existing strict Rust
driver. Its log is retained; its prediction stays missing. Official scorers read
missing predictions as empty text and apply their original zero/null rules.
These scores remain visible, but the run is marked incomplete and fails after
report upload. Scorer errors/skipped documents likewise fail; unknown scores
are never replaced with invented zeros. No retries, outlier removal or filtering
of unsuccessful samples occurs in a measured run.

## Execution and timing

`build.py` uses `cargo test --locked --release -p zg-engine --lib --no-run` and
selects the executable from that invocation's Cargo JSON output. It records
the full name of the ignored `pdf_native_layout_smoke` test in `build.json`
so each revision runs its own driver with `--exact`. The test invokes
`PdfExtractionService` directly and writes complete Markdown before indexing.
No production extraction rules or public API are changed.

There is one first-READoc-document warmup per version, retained but excluded
from measurement. It populates the disk model cache. Each measured PDF then
runs once in a fresh process, serially, with the production CPU backend and
thread defaults. This is **not** a persistent-worker throughput measurement.
Baseline runs first, then candidate; one pass is sufficient for quality replay,
not a statistically controlled speed claim. Host load can affect wall time.

- **Rust conversion seconds:** sum of successful `elapsed_ms`, covering file
  read, model initialization, LiteParse, page rendering, PP-S and Markdown
  assembly. Excludes process startup, entity extraction, output writes and
  scoring. The number of timed documents is shown; failed conversions have no
  Rust timing and are not silently assigned zero latency.
- **All subprocess wall seconds:** all measured documents, including failures,
  process startup, initialization, entity extraction and writes. Excludes
  warmup, compilation, downloads, and scoring.
- **Scoring wall seconds:** each official scoring adapter subprocess, including
  imports, validation, normalization and report writes. Scorers also retain
  their narrower internal timing. Warmup and build times are recorded separately.

## Local reproduction

Prerequisites: Python 3.9+ to launch the runner, `uv`, Git, and the normal
[native Rust build prerequisites](../../docs/development/building.md).
From the repository root:

```sh
python3 rust/micro-bench/pdf-quality/benchmark.py
```

This one command prepares Python **3.14.2** and the locked scoring dependencies,
verifies/downloads both fixed datasets, creates an isolated baseline checkout,
builds both versions, extracts and scores every PDF, then writes the comparison.
The default candidate is the checkout containing this script, including local
edits; the default baseline is the frozen main SHA above. Other checkouts are
never switched or reset.

Results go to a new `rust/micro-bench/pdf-quality/runs/<timestamp>/` directory.
The command prints each stage's status and log location, then the path to
`comparison/report.md`. `pipeline.json` records commands, failures and timings;
both versions retain their official scores and document-level evidence.
Existing result directories are refused. A failed side does not prevent the
other side from running; incomplete comparisons exit nonzero after saving logs.

Common parameters:

```sh
python3 rust/micro-bench/pdf-quality/benchmark.py \
  --candidate /path/to/candidate-checkout \
  --baseline-ref main \
  --output-dir /tmp/pdf-quality-run
```

- `--candidate PATH`: repository root to build; defaults to this checkout.
- `--baseline-ref REF`: resolve a local Git ref, fetching from `origin` only if
  missing. The resolved commit gets its own cached detached checkout. To use
  an existing baseline directory instead, pass `--baseline PATH`.
- `--output-dir PATH`: a new output directory; defaults to a timestamped run.
- `--cache-dir PATH`, `--model-cache PATH`, `--timeout SECONDS`: override the
  caches or per-PDF timeout (180 seconds by default).

Python environments, data and baseline checkouts are reused under `.cache/`;
models default to `.cache/models/`. The runner syncs the exact scoring lock on
startup. CI calls the same entry point with `--skip-setup` because its Python
and dependencies are already installed; that option still verifies every pinned
version. Run `benchmark.py --help` for all options. The lower-level `build.py`
and `run.py` commands remain available for individual stages.

The candidate must retain the production test entry point. Comparisons reject
differing corpora, scoring adapters, environments or models. Changing model
bytes requires a separately specified comparison protocol.

## Downloads, licenses and storage

No data, model weights or large outputs are committed. Public downloads require
no credentials. READoc fetches only the 40 selected PDF ZIP members using HTTP
Range (rejecting servers that ignore Range), and pinned reference Markdown;
this avoids downloading the roughly 1.8 GB full archives. It also fetches its
pinned scorer, checksummed NLTK WordNet, and checksummed Pandoc 3.2.1 for Linux
x86_64 or macOS arm64. opendataloader fetches one shallow pinned Git snapshot
(about 36 MB of PDFs); all PDF/reference/scoring-source checksums are verified
even when cached. PP-S uses zg's existing verified model download/cache and
fallback behavior, with its actual model hashes recorded in each run.

READoc's [pinned dataset card](https://huggingface.co/datasets/lazyc/READoc/blob/782bf954e4d9a31ae2bcfe14ff59f1f4b2467592/README.md)
declares MIT; source documents retain their upstream rights. The pinned READoc
code has no separate LICENSE file, so no broader license grant is asserted and
its source is fetched for evaluation rather than vendored. opendataloader's
[code license](https://github.com/firecrawl/opendataloader-bench/blob/340f25d70f5b2dbc4bc1cc6b154769f74b1fc745/LICENSE)
is Apache-2.0; its [DP-Bench source dataset](https://huggingface.co/datasets/upstage/dp-bench)
declares MIT. Pandoc is GPL-2.0-or-later and WordNet retains its upstream license;
tools are downloaded into the runner cache, not redistributed in the result.

Actions caches scoring inputs by manifest/adapter/dependency hashes, model
artifacts by source catalog hashes, and Cargo/native SDKs through the existing
Rust cache action. Cache hits still validate inputs. Outputs are uploaded even
on failure and expire after 14 days; download evidence before expiry. Local
`.cache/`, `.venv/` and `runs/` are ignored.
