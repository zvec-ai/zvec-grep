# Model module micro-benchmark contract v6

One case is **model × input length L in words × batch size B × independent callers K × requested device**. One timed workload, `embedding`,
measures batch-call latency, throughput and external resource usage.

The measurement boundary is the existing private model module. It includes
runtime admission, input formatting, tokenization, native computation and the
engine's normal postprocessing. Scanning, chunking, storage and retrieval are
outside this boundary. Model correctness is covered by the model tests, not this
micro-benchmark: there are no token-length, vector-value, normalization,
repeatability or truncation checks, and no boundary-audit prerequisite. The
benchmark also snapshots optional backend-neutral execution diagnostics exposed
by the runtime; it does not call backend-specific measurement APIs.

## Matrix and input generation

Defaults:

- All local catalog models; no remote or paid models.
- Input lengths L (whitespace-separated words): `32 256 1024`.
- Batch sizes B: `1 4 16`.
- Independent callers K: `1 2 4 8`.
- Requested devices: `cpu metal`; CUDA is selectable with a CUDA build.
- One process round per executable case; use `--rounds` to request repeats.

Generate exactly L words per input. The model's tokenizer and truncation policy
apply when the engine embeds the request. Record unsupported batch sizes
above the catalog limit in the report. Case paths are:

```text
MODEL/DEVICE/lL/bBATCH/kCLIENTS/r01/result.json
```

Generate a deterministic pool of eight input variants, each containing L
whitespace-separated words. Use the same `EmbeddingPurpose::Document` format for
every call. Record generator identity, input hashes and byte counts. Do not run a
separate tokenizer probe. Native row/token counters describe actual execution;
they do not validate model outputs. Prefixes,
special tokens, token filtering and truncation remain ordinary engine behavior.

**L is the number of whitespace-separated words per generated input, not the
tokenizer's token count.** The report uses the compact label `L=32`. Input-word
throughput remains in raw and aggregate JSON but is not displayed in the table.
The raw field names `input_tokens` and
`nominal_tokens_per_second` are retained for compatibility. Identical L values
do not establish identical native token counts across models.

Timed workers draw batches from a deterministic shared queue. Keep B and K fixed
within a case. A successful batch means that the embedding API returned `Ok`;
record the number of returned vectors without asserting its size or contents.

## Concurrency and device configuration

Use `--clients K [K ...]` to set the number of independent callers. Each fresh
process starts one resident runtime manager and prepares the model once. Each
caller acquires its own operation lease on the shared model and submits one
batch at a time. As soon as its call finishes it submits another. Request
latency includes runtime admission and queuing. Every raw request records its
caller ID and submission/completion timestamps.

By default the resident engine uses its production settings. For a comparison,
launch separate experiments with the same L/B/K and corpus. Set any engine
overrides in the launch environment (for example
`ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM=8`) and use separate output directories.
The manifest fingerprints these settings. Backend session counts, context
budgets and native thread settings are diagnostic information.

The requested and observed provider appear in the report when diagnostics exist.
A reported CPU fallback is based on the backend observation. Device-wide GPU
utilization includes activity from other applications.
Production batching preserves request boundaries; the catalog determines the
maximum input rows per call.

Reports record session count, global intra-op configuration, effective execution
concurrency, admission and native batch shape. They never multiply shared thread
configuration by session count. Each shape case uses a fresh process and shares its model across the K callers.

The known CPU-only model2vec capability can skip non-CPU cases. Save a bound
`case-status.json` with the reason, keep its table row, and omit its measurement
rounds. A skip record cannot coexist with measured rounds. Other backends are not
preclassified as unsupported from their names.

## Timing and rounds

Each round uses a fresh process and runtime manager. Prepare the model and input
pool, then warm at least three worker waves while covering the input-pool batch
cycle. Warmup calls exercise the engine without comparing outputs; call failures
remain execution failures. Preparation and warmup are outside measurement.

Run one continuous closed-loop phase. Each caller that receives a response immediately takes
its next batch. The baseline targets both **15 seconds** and **100 completed
batches**, ending at a balanced input-cycle boundary. Stop new submissions after
**120 seconds** and drain already-issued calls. Preserve an unmet sample target
when the cap fires. The cap does not cancel native work or bound total wall time.
The process watchdog defaults to **1,800 seconds**.

Smoke uses one second, at least three completed batches and a ten-second dispatch
cap. Label it as a short validation run; it is excluded from performance
comparison even when multiple rounds are requested.

Shuffle cases independently per round using the saved seed. Default idle time
between processes is two seconds. Keep inference serial across cases, and finish
builds/downloads before measurement. Idle time does not establish temperature
control. Preparation may warm filesystem caches, so load timing is not
storage-cold timing.

## Metrics and resource collection

- **Batch latency:** time the whole embedding call, including runtime waiting and
  preprocessing. Compute p50/p95/p99 over successful batches; never divide a batch
  percentile by B or K.
- **Vector throughput:** returned vectors from successful calls divided by the
  entire measured phase duration, including tail drain.
- **Input-word throughput:** successful batches × B × L divided by that same
  duration. Retain this `words/s` metric in raw and aggregate JSON only; it is not
  measured native token throughput.
- **Counts:** completed, failed and timed-out batches. Process watchdog timeouts
  are separate from known batch timeout counts. Missing batch evidence is N/A or
  explicitly partial, never an invented zero or one. Report completed and failed request counts in the table and preserve the detailed breakdown in JSON.
- **Execution diagnostics:** retain snapshots immediately before and after the
  measured phase. Subtract cumulative prepared-batch, native-run, native-row,
  padded-token and preparation/inference/postprocessing/queue-wait nanosecond
  counters to exclude warmup. Native shape and in-flight peaks are explicitly
  scoped to the entire runtime, including warmup. Phase timers are summed work,
  not elapsed phase time; concurrent work can exceed wall time. Queue wait is
  submission-to-native-start and includes preparation, so these timers
  are not additive. Session count is the live end-of-phase gauge; before/after
  snapshots retain session initialization counts. `global_intra_threads` is the
  shared ORT intra-op configuration, not a per-session or total process thread count.
  Preserve per-round values in aggregate JSON.
- **RSS:** process RSS sampling peak during embedding. It includes the harness,
  request records and allocator caches, and is not an exact allocation peak.
- **GPU memory:** embedding-phase process GPU memory peak when observable.
  Apple unified memory is not dedicated VRAM; unavailable values are N/A, never
  inferred from RSS.
- **CPU:** process mean and fixed nonoverlapping one-second peak; 100% is one
  logical core. Sample every 20 ms and at phase transitions. Interpolate CPU time
  only across gaps of at most 250 ms; invalid windows and phases shorter than one
  second have no peak. Keep raw evidence rather than clipping impossible values.
- **GPU utilization:** device-wide mean/peak, sampled every 500 ms through
  IORegistry on macOS (including CPU cases) or `nvidia-smi` on CUDA. It includes other applications and
  is not process-attributed utilization.

Resource workers use the same OS monotonic clock. On macOS, bracket
`proc_pid_rusage` with that clock, use the midpoint and convert CPU ticks with
`mach_timebase_info`. Record sampling gaps and coverage. Observe external process
CPU separately using PID/name/creation time, without arguments or environment.
Flag phases with more than one external CPU core for at least 10% of observed
time. These warnings do not prove performance loss. Do not stop other processes;
record thermal state only when observed.

Compute metrics per round, then aggregate independent rounds. The table displays
p50 and p95 request latency. JSON also includes p99. p95 requires 100 successful batches
and p99 requires 1,000; otherwise record N/A. The table shows the median of round
metrics; non-percentile metrics also show min–max ranges, which are not confidence
intervals. Preserve failed rounds and their counts/logs.

## Reproducibility and measurement checks

Record binary/source/lockfile/input hashes, catalog/artifact revisions, build
profile/features/compiler, ORT library version/hash, machine model, CPU/GPU models,
OS/RAM and numerical thread environment. Use Rust 1.98.0 release and pinned ORT
1.21.0. Artifact setup
and SHA256 checks happen before timing and identify the files being measured;
they are not model correctness tests.

The manifest fingerprints the complete matrix, policy, profile, duration/sample
limits, rounds/order/seed/cooldown/timeout, cache and provenance. Each round has a
case fingerprint including L and B. Changed configurations cannot resume an
existing experiment. Keep interrupted partial directories with an incomplete
suffix; retain completed failures instead of silently rerunning them. Publish
`result.json` after saving raw evidence. Resume and verification flag rounds
whose completion marker exists but required evidence files are missing.

Python checks measurement records: case identity, request IDs, input scheduling,
timestamps, counts, throughput arithmetic, percentile calculations and planned
coverage. When execution diagnostics exist, check snapshot deltas, resource
identity, peak scope, actual admission workers and fixed-batch shape limits. This
checks recorded evidence, not model outputs or independent provider correctness.
`protocol_pass` means execution and measurement-accounting success, not model
correctness. Performance-comparison eligibility additionally requires the
baseline profile and adequate resource sampling. Unavailable metrics stay N/A.

Schema 6 uses new result directories and records independent callers under
`kK`. The renderer and verifier also read historical v5 shared-operation
datasets with their original `cC` identities. Each manifest binds the workload,
source, SDK and engine settings to its own experiment.

## Single-table output

HTML, Markdown and summary JSON display L/B/K, device, request p50/p95,
vectors per second, memory, CPU and GPU usage, completed and failed request
counts, and visible quality notes. Failed request counts include timeouts.
When the child cannot report complete counts, the counts are N/A. Failed or
incomplete cases retain counts and warnings while performance cells display
`-`. Each case links to its aggregate and raw rounds.

## Invocation

The runner supports macOS and Linux and requires Python 3.9+. Install its only
third-party Python dependency in a virtual environment (tested with `psutil`
7.2.2). CUDA additionally requires `nvidia-smi` and a CUDA-enabled Rust build.

```sh
cd rust
python3 -m venv .venv
. .venv/bin/activate
python3 -m pip install psutil==7.2.2
python3 -m unittest discover -s micro-bench/model -p 'test_benchmark.py'
cargo +1.98.0 test -p zg-engine --release --lib --no-run --message-format=json > build-v6.jsonl
python3 micro-bench/model/suite.py --build-json build-v6.jsonl --cache /absolute/cache --output /absolute/setup-v6 --prepare-only
python3 micro-bench/model/suite.py --build-json build-v6.jsonl --cache /absolute/cache --output /absolute/results-v6 --lengths 32 256 1024 --batch-sizes 1 4 16 --clients 1 2 4 8 --devices cpu metal
python3 micro-bench/model/verify.py /absolute/results-v6
```

For a MiniLM CUDA execution comparison, append
`--models local/all-minilm-l6-v2 --devices cuda --clients 1 2`.

Use `--models` for a subset, `--devices cpu` for CPU-only execution and `--smoke`
for bounded runner validation. Build and runner tests precede performance runs;
no correctness audit is required to start a measurement.

## Timing diagnostics

`backend_to_native_ns` sums each request's time from backend submission to native
inference start. It includes preparation and scheduling, and excludes waiting for
runtime/backend admission. It overlaps `preparation_ns`: do not add these fields
to reconstruct latency. Preparation/inference/postprocessing are summed work time,
not a disjoint wall-time breakdown. Use `call_latency` for the full runtime call,
including admission. `session_initializations` counts
native Session creations; `pool_fallbacks` counts successful whole-pool GPU-to-CPU
transitions. Neither should increase during a steady measured phase.

To validate archived reports with an older execution format, use the harness
from the recorded commit.

## Optional mixed MiniLM regression

The ignored `models::tests::model_micro_bench::mixed_minilm::cached_minilm_documents_and_queries`
test uses the same pinned cache and a release build. Set `ZG_MODEL_BENCH_MODEL=local/all-minilm-l6-v2`,
`ZG_MODEL_BENCH_CACHE`, `ZG_MODEL_BENCH_DEVICE=cpu|cuda`,
`ZVEC_GREP_EMBEDDING_CONCURRENCY=4` and optionally `ZVEC_GREP_ORT_THREAD_BUDGET`.
It runs eight document clients and one query client through resident runtime leases,
with full-capacity/full-capacity, full-capacity/one-session and one-session/one-session operations.
Each scenario lasts at least 15 seconds and collects at least 100 query calls;
every result is checked against fixed-batch reference vectors. All scenarios
must reuse the same initialized Sessions without rebuilding them.
`ZG_MIXED_RESULT` contains request timestamps, p50/p95 latency, shared thread
configuration and initialization counts. The separate
`cached_minilm_fixed_session_pool_matches_single_session` test checks C=1/8/1/16/1
requests against pools of 1/2/4 Sessions, including correctness and cancellation.
This is a correctness/latency regression, not a performance-only shape case or
an end-to-end indexing/storage/retrieval benchmark.
