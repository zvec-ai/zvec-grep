# PDF retrieval benchmark · current Bekko result

The [ViDoRe v3 HR CI suite](hr/README.md) searches all 14 PDFs and 1,110 pages
through the shared manual, PR and base/head workflows. PRs use its fixed
stratified `small` profile (50 English queries, 150 calls per candidate);
manual runs can select `full` (318 queries, 954 calls). Both retain the complete
corpus and original page judgments for every selected query. Their page-qrel scores
are separate from this older 8-PDF, 20-query text-evidence pilot.

For new datasets, use the [independent page evaluation tool](page-evaluation.md).
It accepts explicit corpus/query/qrels inputs and counts distinct page ranks.
This page documents the existing frozen text-evidence pilot and its results.

Retrieval-only: original PDFs → native ZG index → public direct CLI → full
Source text matching. Only the latest result is retained, as requested by the
benchmark owner. The current report is
`.cache/pdf-retrieval-latest/report.html`; the compact aggregate is
[baseline.json](baseline.json). Raw responses, PDFs, reference text, model and
binary hashes, scoring snapshots and source-page reviews needed to reproduce
this result stay in that directory. Historical result tables are not retained.

The latest experiment is
`.cache/pdf-retrieval-latest/ablation/report.html` (machine-readable comparison:
`ablation/report.json`). It changes only `FILE_DECAY` from `0.50` to `0.0`
in an isolated copy of the native source. Both arms search all eight PDFs using
the same persisted index, Bekko model, original queries, Gold, scorer, limit 10,
and five repetitions. The rebuilt control binary is byte-identical to the
frozen original and reproduces all 300 original calls; the disabled arm adds
another 300 calls. The two arms are evidence for this one current comparison,
not historical scorer versions. `report.json` and `baseline.json` above remain
the default-ranking control. Build commands, source archive, single-line patch,
binaries, manifests and raw responses are retained under `ablation/`; the
run-specific drivers are `ablation-run.mjs` and `ablation-report.mjs` in the
latest-result directory. This experiment does not modify the PDF PR source.

## Frozen input and execution

The eight shortest complete PDFs in [ViDoRe v3 HR](https://huggingface.co/datasets/vidore/vidore_v3_hr)
at `0cdf0979f2c5a0fd3e335e6373b9da48a9fe3bc3` provide 314 pages. The first six
documents by `(page_count, doc_id)` form the question-selection pool; the other
two are distractors. Select unchanged English Text questions whose every
positive Text qrel has nonempty boxes and belongs to that pool. Of 42 eligible
queries sorted by ID, select positions `floor(i * 41 / 19)` for `i=0..19`.
There are 20 questions, 85 query/file/page targets over 56 distinct Gold pages.
Twelve queries are synthetic and eight human-written; source relevance labels
and annotator alternatives are preserved. The dataset and EU reports are
CC BY 4.0; original document URLs and licenses remain in `source.lock.json`.

- Default embedding: `local/bekko-256-int8`, CPU, fresh native index.
- Modes: hybrid, fts, vector; five consecutive calls per original question.
- Limit 10, detail preview, refresh off, original ranks and query text unchanged.
- Timing includes direct CLI/process/model startup. Index time includes extraction,
  layout, embedding and storage; the latest acquisition includes first Bekko download.
- Product failures retain zero retrieval credit; malformed output/invalid reference
  is a harness failure, not a retrieval miss. Missing evidence remains unknown.
- All calls, raw stdout/stderr, command lines, identities and failure records of
  the current run are retained. Reference text stays outside the searchable root.

## Full-text scoring

`score.mjs` implements contract `vidore-hr-text20-file-page-entity-text-v4`.
Every original Gold box of any one annotator must be completely present in
**one entity's actual Source in the same file**. Do not pool entities, mix
annotators, remove titles or footnotes, or replace completeness with answer
sufficiency. Entity boxes and cited page ranges are diagnostic only.

`prepare-words.py` selects native words by closed-boundary word centers in the
unchanged Gold boxes, using pinned pdfplumber 0.11.4 and pdfminer.six 20231228.
`prepare-text.py` orders them by the original PDF character stream, splitting
spans where non-Gold words intervene. Every span must occur as a contiguous
normalized token sequence; separate spans of one Gold box require distinct,
nonoverlapping occurrences. Separate spans may occur in a different order.
If a boundary cuts a physical line-break word, complete that same word from
the immediate source neighbor; never drop content or permit arbitrary suffixes.
Two completions and one explicit raster-heading transcription are recorded in
the current reference. The transcription is model-assisted original-page review,
not independent human adjudication or text added to the retrieval corpus.

`text-normalize.mjs` normalizes NFKC, lowercase, typographic quotes/dashes,
alphabetic hyphenation, English thousands separators and recognized Source
Markdown/HTML presentation. It preserves word boundaries, negation, numbers,
decimals, numeric signs, percentages and ordinary punctuation. No semantic or
fuzzy matching is used. Missing reference/Source or ambiguous matching is unknown;
confirmed missing text is a miss. Empty retrieval is a confirmed miss.

File MRR@10 uses the first relevant full file path. Page Recall@1/5/10 and
MRR@10 use returned physical page numbers. Entity Recall@1/5/10 uses the same
85 fixed query/file/page targets with complete Source containment. Each target
counts once at its earliest hit; K counts original returned entity ranks.
MRR is the reciprocal of the first relevant rank. Average five repetitions
within each query, then queries equally. All repetitions must be known for a
query/metric to enter its mean; per-metric eligibility is recorded in JSON.

## Reproduce

From the repository root, replay the current 300 saved responses without calling ZG:

```sh
node --test benchmarks/zg-retrieval/test/pdf.test.mjs benchmarks/zg-retrieval/test/pdf-text.test.mjs
node benchmarks/zg-retrieval/pdf/rescore.mjs --run .cache/pdf-retrieval-latest --output .cache/pdf-replay-check
node benchmarks/zg-retrieval/pdf/render-html.mjs --run .cache/pdf-retrieval-latest
```

The replay verifies response/PDF/reference hashes, reparses actual Source and
asserts identical per-call scores and aggregates. Its temporary output can be
removed after verification. Raw records retain their original execution cwd,
even if artifacts have subsequently been consolidated into the latest directory.

For a new acquisition, explicitly supply the verified scoring-side reference:

```sh
node benchmarks/zg-retrieval/pdf/run.mjs --cli .cache/pdf-retrieval-candidate/zg --embedding local/bekko-256-int8 --reference .cache/pdf-retrieval-latest --output .cache/pdf-new-run --model-cache .cache/pdf-retrieval-models-bekko --pdf-cache .cache/pdf-retrieval-latest/corpus
```

To regenerate reference text, use new output filenames:

```sh
.cache/pdf-retrieval-freeze/venv/bin/python benchmarks/zg-retrieval/pdf/prepare-words.py --lock .cache/pdf-retrieval-latest/reference.lock.json --corpus .cache/pdf-retrieval-latest/corpus --output .cache/pdf-words-replay.json
.cache/pdf-retrieval-freeze/venv/bin/python benchmarks/zg-retrieval/pdf/prepare-text.py --lock .cache/pdf-retrieval-latest/reference.lock.json --words .cache/pdf-words-replay.json --corpus .cache/pdf-retrieval-latest/corpus --visual-reference .cache/pdf-retrieval-latest/visual-reference.json --output .cache/pdf-text-replay.json
```

Both source-lock serializations are retained as input evidence because their byte
hashes differ; parsed Gold contents must be identical. This is one result with
one scoring rule. It is a small English text-evidence regression set, not the
official leaderboard or a test of general OCR/visual understanding. HTML validation
covers structure, embedded images and scores; no browser-rendered layout check
or independent human adjudication is claimed.
