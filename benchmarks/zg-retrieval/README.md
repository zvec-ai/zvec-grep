# ZG Retrieval-only benchmark

Compare FTS, Vector and Hybrid search on five frozen suites. Each request uses the original question. The four code/text suites use the Rust public MCP search interface; the PDF suite uses public direct CLI detail output. There is no answering agent, query rewriting or LLM judge.

The [ViDoRe v3 HR suite](pdf/hr/README.md) searches all 14 complete PDFs and
1,110 pages in both profiles: PRs use the fixed stratified **small** selection
of 50 original English queries; manual runs can select **full**, all 318.
Both use the shared base/head CI, combined results and trace artifacts.
PDF source records are downloaded from a pinned revision, hash-verified and
generated locally; see [input preparation](pdf/hr/README.md#prepare-and-verify).

The [dataset-independent PDF page evaluator](pdf/page-evaluation.md) supplies
the page-ranking protocol and pinned CPU `pytrec_eval` scorer. It also accepts
explicit manifests, original queries and qrels without choosing a dataset.
Page evaluation uses the CLI's Matched page references when available, records
whole-entity fallbacks otherwise, and retains native entity order. Its offline
replay command applies the current adapter to saved responses without rerunning
retrieval; compare candidate versions only under the same page protocol.

## Run

| Entry point | What to select |
| --- | --- |
| PR comparison | Opening, reopening or updating a PR compares its pinned base and head automatically with PDF `small` (50 queries). An authorized `@zg-bench` comment also requests a comparison with the same default. |
| [Manual single-version run](../../.github/workflows/retrieval-only.yml) | **Retrieval-only → Run workflow**. The workflow ref selects the harness; `candidate_ref` selects the Rust candidate and defaults to `main`. `pdf_profile` defaults to `small`; choose `full` for all 318 queries. Enable `gold_stages` for traces. |
| [Manual paired comparison](../../.github/workflows/retrieval-pr.yml) | **Retrieval-only PR → Run workflow**. Supply full `baseline_sha` / `candidate_sha` and `baseline_repository` / `candidate_repository` (`owner/name`). Select one `pdf_profile` for both candidates, default `small`. This does not post a PR comment. |

SWE-QA20, Quarry, BEIR and the PDF suite preserve the candidate's default FTS settings (`standard` with `lowercase`, plus automatic `code` filtering for code-dominant workspaces). Only DuRetrieval passes `--fts-lang zh` (Jieba with lowercase); for older candidates whose index help predates language presets, it uses their built-in Jieba default. Index evidence records the arguments and observed settings.

All runs include all three modes. Paired runs use the same harness and configured local models, build separate fresh indexes, and request stage capture on both versions. Code/text traces expose internal stages when supported; PDF traces show native-to-page projection, with internal stages unavailable. Paired runs do not run answering-agent E2E tests or receive remote model credentials.

Manual and comment runs require maintain/admin access for both the original actor and the re-run actor. See [benchmark setup](../README.md) for repository configuration. The [PR result publisher](../../.github/workflows/retrieval-pr-comment.yml) must be merged into the default branch before it can update comments; it ignores cancelled or outdated runs.

New PR runs use the frozen `small` PDF profile and the five-suite comparison format (schema 4). Until the updated publisher reaches the default branch, the automatic comment may show **Failed / incomplete**. The downloadable comparison remains available.

For in-flight runs and reruns, the updated publisher checks the suite jobs and dependencies in the original workflow. It can display earlier comparisons (schemas 1–3), including the separate lookup scores from the frozen seven- and ten-query code-review suites. Outdated PR commits are still skipped. Use the original harness commit for offline replay.

## Read the results

The PR comment shows code/text File/Entity tables, PDF File/Page tables and a **download link to `retrieval-trace.html`**. Download the HTML and open it locally: it is a single file, not a ZIP, and needs no server or external resources. It contains suite summaries, original questions, per-question FTS/Vector/Hybrid Recall, Gold IDs and ranks. PDF rows distinguish native entity, selected entity and independent page ranks.

**Artifacts expire after 14 days.** Save the reports and raw evidence if you need a longer-lived comparison.

| Artifact | Contents |
| --- | --- |
| `retrieval-trace.html` | Interactive trace for paired runs; select suite, question, baseline/candidate and repetition. PDF shows the observed native-to-page projection. |
| `retrieval-comparison` | Paired `summary.md` and `summary.json`; exact scores and deltas remain in JSON. |
| `retrieval-results` | Single-version combined summary across all five suites. |
| `retrieval-{zg,beir,duretrieval,quarry}-report` | Suite scores and per-question results. SWE-QA20 also retains `report.json`, `report.md` and `scores.jsonl`. |
| `retrieval-{zg,beir,duretrieval,quarry}-evidence` | Public requests/responses, corpus/model inventories and index status. |
| `retrieval-pdf-report` | HR `report.json` and `report.md`, including the selected profile identity and every selected query/mode/repetition. |
| `retrieval-pdf-evidence` | Frozen inputs and source records, preparation log, raw compressed CLI responses, page runs, scorer outputs, package/model identities and harness snapshots. Installed consumers, indexed PDF copies and runtime homes are excluded; pinned source PDFs can be prepared again. |

Paired runs prefix underlying artifacts with `retrieval-base-` or `retrieval-head-`. Combined report bundles retain available code/text stage sidecars as `reports/{suite}-gold-stages.json`; PDF does not capture internal retrieval stages.

Equal comparison values appear once; changes show **baseline → candidate**. **N/A** means unavailable or unscored, never zero; **—** means a route did not run. Missing artifacts and failed questions remain visible. Invalid evidence fails CI even when a diagnostic partial table can be shown; quality scores have no arbitrary pass threshold.

## Protocol and scores

| Suite | Original queries | Indexed corpus |
| --- | ---: | --- |
| SWE-QA20 | 20 | 11 pinned repositories |
| BEIR | 20 | Four datasets; 75,128 unique documents |
| DuRetrieval | 10 | 100,001 passages |
| Quarry | 20 | 20 pinned preimages across eight languages |
| ViDoRe v3 HR | 50 small / 318 full | Both index all 14 complete PDFs and 1,110 physical pages; small retains all 247 original judgments for its queries, full all 1,731 |

The four code/text suites use these MCP inputs:

| Mode | Public search input |
| --- | --- |
| Hybrid | `query: originalQuestion` |
| FTS | `fts: [originalQuestion]` |
| Vector | `vector: [originalQuestion]` |

Code/text requests use `preview: "full"`, `limit: 10`, `autoUpdate: false`, `freshness: eventual` and `preferSymbol: false`. FTS and Vector omit `query` and the other route. Preview affects presentation, not native ranking or Entity matching.

All suites run **hybrid → fts → vector**. The four code/text suites use **five calls per question/mode**; PDF HR uses **one call per question/mode**. PDF uses direct CLI detail output with refresh off, a **1,000-entity acquisition limit** and a **100-distinct-page export limit**: small makes **50 × 3 × 1 = 150 calls** per candidate, full **318 × 3 × 1 = 954 calls**. Both use three page-scoring runs, one per mode. Page selection uses explicit Matched references, falling back to whole-entity Pages only when Matched is absent. Native entity order is preserved; repeated support for a page does not increase its score. See the [HR profiles, protocol and commands](pdf/hr/README.md).

The frozen small selection uses annotation metadata, not retrieval scores. Both profiles preserve every original Gold page for each selected question and the complete searchable corpus. Compare base/head only with matching profiles, query/qrel hashes and selection identity; small and full scores have different query populations and are not interchangeable. The earlier 18m22 CI result measured full (318 queries), not small. Measure runtime from each run’s job timings; indexing, builds and other suites can limit the overall reduction.

| Report value | Counting rule |
| --- | --- |
| Code/text File/Entity Hit@1/5/10, Recall@1/5/10, MRR@10, nDCG@10 | Average five calls within each question, then give scored questions equal weight. PR SWE-QA20 rows use QA diagnostic labels; legacy File scores stay separate. |
| PDF File MRR@10; Page Recall@10, MRR@10, nDCG@10, Recall@100, MRR@100 | Give every selected query's single call equal weight within each mode (50 small / 318 full). File ranks retain native entity positions; page ranks are independent, distinct-page positions. Original positive grades define relevance; nDCG uses the original linear grades. Page MRR@100 averages reciprocal ranks across queries using the first 100 exported pages; Page MRR@10 uses the first ten. |
| Stable Top 10 | Code/text: the five ordered public result locations match exactly. PDF: N/A; one call does not measure repeat stability. |
| Mean output (KiB) | Public MCP text or PDF CLI stdout UTF-8 bytes / 1024. Use successful fifth calls for code/text and the sole successful call per query/mode for PDF. Output size is reported separately and does not affect scores. |
| Avg / P50 RT (ms) | All successful search calls, excluding indexing. Fixed mode order and shared caches prevent interpreting this as a controlled speed comparison. |
| Indexed Entities / Fragments | Sum each independently built index once, without multiplying by modes or repetitions. Missing counts remain N/A. |

Repeated chunks keep their native ranks. A single result in the same file must cover the entire Gold span. SWE-QA20 and Quarry use inclusive line ranges, including single-line targets. BEIR and DuRetrieval use verified UTF-8 byte ranges. Partial overlap is a miss. Full HR scores original page judgments, not the older pilot's Entity text-containment rule. Unknown matches, missing annotations and parsing failures do not become zero scores. Gold and reports stay outside indexed sources. These development datasets diagnose retrieval regressions; their recorded positives do not establish exhaustive answer coverage. Suite scores remain separate rather than pooled across datasets.

Frozen SWE-QA20 inputs are [the source lock](data/source.lock.json), [queries](data/queries.jsonl), [protocol](configs/protocol.json) and [Gold](gold/). Protocol `sweqa20-zg-rust-three-modes-mcp-full-v8` uses report schema 7. Code Entity scoring v3 counts single-line targets on either result boundary and ignores columns. Distinct definitions on the same line can receive credit together. Compare matching protocols and Gold versions; legacy SWE-QA20 File nDCG retains its repository macro average.

### Reading the reviewed scores

- [Pilot schema 4](expansion/README.md#gold-and-scoring) requires exact relative paths for reviewed scores. Quarry and DuRetrieval also show published scores. Of 20 Quarry queries, 18 are eligible. Each metric averages only the queries it can score.
- **Evidence roles v1** reports direct and supporting Recall@10 separately for [five queries](metrics/evidence-roles.mjs). Matching any alternative satisfies its group once per call. These AI judgments await owner review and leave Entity scores unchanged.
- **PDF review v1** adds Page Recall@10 excluding #201 and #206 (48 small or 316 full). The [review notes](reports/pdf.mjs) explain why the cited quantities differ from those requested. Official scores are unchanged. The review covers only a subset of questions.

See [SWE-QA20 design](zg-retrieval-only-sweqa20-design.md), [pilot data and scoring](expansion/README.md), [QA labels](gold/qa-pairs.md) and [matching / nDCG reference](../docs/retrieval-only-qa-reference.md) for full definitions.

## Gold coverage by retrieval stage

This section describes the four code/text suites. PDF's shared HTML view contains native entity, selected entity and page ranks, plus original page Gold and raw-response identities. It does not observe internal FTS/vector pools or RRF/rule stages, and a page reference alone does not prove complete text extraction.

PR comparisons enable capture automatically. For a single-version run, enable `gold_stages`; locally, pass `--gold-stages` to the SWE-QA20 or expansion runner. **The engine must support stage capture. Older binaries, including a baseline without that support, show N/A.** Missing stage data does not invalidate otherwise valid retrieval scores.

| HTML row | Meaning |
| --- | --- |
| Gold covered by index | Gold has a searchable indexed Entity. |
| Gold recalled by FTS / Vector | Coverage in the route's complete recall pool, across adaptive attempts. |
| Before rule ranking (RRF) | Gold within Top K of the loaded candidate pool in RRF order. |
| After rule ranking (actual) | Gold within the actual Top K after static rules and same-file decay. |

Both ranking rows use the **same loaded pool**, with K = 10. Rules act on the full pool before selecting results. The HTML also shows candidate-pool sizes and per-call Gold ranks; complete intermediate Gold coverage remains in `gold-stages.json`.

Stage counts average each question's five observations, then sum across questions. Each question's Gold enters the denominator **once**: five identical observations of 45/88 display **45/88**, not 225/440. Varying observations may produce fractional counts; unknown coverage remains explicit. Formal, diagnostic and ineligible Gold are kept separate.

**Capture adds bookkeeping and metadata transfer to measured latency.** Compare normal search performance separately with capture disabled on both versions.

<details>
<summary>Capture transport and historical reports</summary>

- The runner starts its isolated daemon with `ZG_TRACE_STAGES=1` and `ZG_TRACE_PATHS` (repository-relative watched paths, without Gold labels or target coordinates). Setting only the client environment does not reconfigure an existing daemon.
- The engine looks up paths directly and returns captures in MCP `_meta.zg_stage_trace`; CLI capture uses `[ZG_STAGE]` records on stderr. ZG writes no diagnostic files. The benchmark retains `gold-stages.json` outside the searchable corpus.
- Stage summary schema 2 counts Gold once per question. Schema 1 accumulated target-call counts; rebuild from saved calls instead of dividing by an assumed repeat count. The old `static_top10` field kept static rules enabled and cannot be relabeled as the current RRF comparison.
- After rescoring, rebuild traces from captures covering the revised paths. The viewer checks Gold identity, targets, eligibility and `responses_sha256`, a digest of raw response hashes by query, mode and repetition. Pilot schema 4 requires this digest. Older traces without it require a matching summary in the original report. A mismatch makes stage coverage N/A and leaves retrieval scores unchanged.
- Keep historical artifacts and identify the scorer commit when rescoring. Earlier stage range handling could overcount a following line; the current scorer uses Rust's half-open coordinates. Stage diagnostics use the same line or byte ranges as final scoring. SciFact requires a complete accepted evidence group. See the [stage scorer](metrics/gold-stages.mjs) and [matching reference](../docs/retrieval-only-qa-reference.md). Rescoring is not a new retrieval run.

</details>

## Run SWE-QA20 locally

Use Node.js, npm, Git, Rust and a platform supported by the packed product. Python 3.12 is needed for HR source preparation and offline scoring-reference tests. The first run downloads repositories, build dependencies and model files. From the repository root:

```sh
python3.12 -m venv .cache/pdf-hr-venv
.cache/pdf-hr-venv/bin/python -m pip install -r benchmarks/zg-retrieval/pdf/hr/requirements.txt
.cache/pdf-hr-venv/bin/python benchmarks/zg-retrieval/pdf/hr/prepare.py \
  --sources-only --cache .cache/pdf-hr-downloads
node --test benchmarks/zg-retrieval/test/*.test.mjs
retrieval_work="$(mktemp -d)"
mkdir -p "$retrieval_work/package"
(cd rust && npm ci && npm run pack:local)
cp rust/dist/npm/*.tgz "$retrieval_work/package/"

node benchmarks/zg-retrieval/run.mjs \
  --package "$retrieval_work/package" \
  --output "$retrieval_work/results" \
  --corpus "$retrieval_work/corpus" \
  --model-cache "$retrieval_work/model-cache" \
  --candidate-commit "$(git rev-parse HEAD)" \
  --gold-stages

node benchmarks/zg-retrieval/report.mjs "$retrieval_work/results"
```

The test setup downloads only pinned annotation/metadata records, not PDFs or
models. On Windows, use `.cache/pdf-hr-venv/Scripts/python.exe` for the virtual
environment commands. See [HR preparation](pdf/hr/README.md#prepare-and-verify)
for offline caches and custom source directories.

`--package` accepts a tarball or a directory containing exactly one `.tgz`. Use a new output directory and fresh corpus; existing indexes are rejected. Model downloads and compiled packages may be cached, but corpus indexes are not reused. See [pilot local commands](expansion/README.md) for the three expansion suites and [complete HR preparation and local CI commands](pdf/hr/README.md) for PDF.

Add `--repository reflex-dev/reflex` or `--tasks reflex:6` for a subset smoke run. All three modes still execute; standalone `report.mjs` and CI require the complete 20-question suite.

<details>
<summary>Remote embedding</summary>

Manual CI runs can select `embedding: remote` to use `qwen/qwen3.7-text-embedding` for every suite. Configure repository secret `QWEN_EMBEDDING_API_KEY` and variable `QWEN_EMBEDDING_ENDPOINT`. Locally, set `RETRIEVAL_EMBEDDING=remote`, `ZVEC_GREP_API_KEY` and an HTTPS `ZVEC_GREP_ENDPOINT` before the runner and report commands.

Fresh corpus indexing dominates remote API load, even with few queries. BEIR builds six indexes (92,473 document files) because ArguAna excludes each selected query's own document; Quarry builds each preimage separately. Parallel suites and overlapping runs share provider quota. PR comparisons use local embedding.

</details>

## Replay saved evidence

Download `retrieval-zg-evidence`, then use the matching scorer checkout:

```sh
node benchmarks/zg-retrieval/report.mjs /absolute/path/to/downloaded-shards
node benchmarks/zg-retrieval/compare.mjs baseline/report.json candidate/report.json NEW_OUTPUT_DIR
node benchmarks/zg-retrieval/ci-report.mjs \
  --zg /absolute/path/to/report.json \
  --output /absolute/path/to/overview
```

These commands rescore saved SWE-QA20 responses; they do not rerun retrieval. Preserve earlier results when changing Gold or scoring rules, and rescore both versions under the same rules.

## Code map

| Directory | Responsibility |
| --- | --- |
| `core/`, `engines/zg/` | Frozen inputs, public requests/responses, runner and evidence audits |
| `metrics/` | File/Entity matching, ranking scores and stage coverage |
| `reports/` | Validation, comparisons and HTML rendering |
| `expansion/` | Pilot configuration, corpus preparation and runners |
| `pdf/hr/`, `pdf/ci-run.mjs` | Frozen complete HR source records, verified preparation and the fifth CI suite |
| `pdf/page-*.mjs`, `pdf/page-score.py` | Dataset-independent native-to-page acquisition/replay and pinned page scoring |
| `configs/`, `data/`, `gold/` | Pinned protocol, source/query records and labels |
