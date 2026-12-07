import assert from "node:assert/strict";
import { copyFile, cp, mkdir, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { embeddingModel } from "../core/embedding.mjs";
import { fileHash, readJson, run, writeJson } from "../core/io.mjs";
import { summarizeIndexCounts } from "../core/index-counts.mjs";
import { summarizeIndexSettings } from "../core/index-settings.mjs";
import { packageCandidate } from "../engines/zg/run.mjs";
import { scoreFileRetrieval } from "../metrics/files.mjs";
import {
  PDF_CORPUS_ID,
  PDF_MODEL,
  PDF_MODES,
  PDF_PROTOCOL,
  PDF_REPETITIONS,
  summarizePdfRows,
  validatePdfReport,
  markdownPdfReport,
} from "../reports/pdf.mjs";
import { PAGE_PROTOCOL } from "./page-ranking.mjs";
import { executePageRun } from "./page-run.mjs";
import { getPdfProfile, serializeProfileJson } from "./hr/profiles.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const suiteRoot = resolve(here, "..");

// These are scoring-side artifacts. The acquisition only receives PDFs,
// manifest and the unchanged original queries, never qrels or reference answers.
const INPUT_FILES = ["manifest.json", "queries.json", "qrels.json"];
const HARNESS_FILES = [
  "pdf/ci-run.mjs",
  "pdf/page-score.py",
  "pdf/page-score-requirements.txt",
  "pdf/hr/prepare.py",
  "pdf/hr/pdfs.json",
  "pdf/hr/corpus-map.json",
  "pdf/hr/source.lock.json",
  "pdf/hr/requirements.txt",
  "pdf/hr/profiles.mjs",
  "pdf/hr/small.json",
  "pdf/hr/select-small.mjs",
  "reports/pdf.mjs",
  "metrics/files.mjs",
  "metrics/ndcg.mjs",
  "core/io.mjs",
  "core/embedding.mjs",
  "core/index-counts.mjs",
  "core/index-settings.mjs",
  "engines/zg/run.mjs",
];

export async function recordInvocation(invoke, command, args, path) {
  try {
    const result = await invoke(command, args);
    await writeJson(path, { command: [command, ...args], result });
    return result;
  } catch (error) {
    await writeJson(path, {
      command: [command, ...args],
      result: error.result ?? null,
      error: String(error),
    });
    throw error;
  }
}

/** Preserve native file positions and separate whole-entity and selected pages. */
export function normalizePdfCall(call, score, manifest, judgments) {
  const byId = new Map(manifest.pages.map((page) => [page.id, page]));
  const targets = Object.entries(judgments)
    .filter(([, grade]) => grade > 0)
    .map(([id, grade]) => {
      assert.ok(byId.has(id), `unknown Gold page ${id}`);
      return { ...byId.get(id), grade };
    });
  const fileTargets = [...new Set(targets.map((page) => page.path))].map(
    (path) => ({ path }),
  );
  const file = scoreFileRetrieval(call.entities, fileTargets);
  const pages = call.pages;
  const status =
    call.execution_status === "success" ? "success" : "product_error";
  assert.ok(
    ["success", "product_failure"].includes(call.execution_status),
    "unscorable acquisition call",
  );
  assert.ok(score, `missing pytrec score for ${call.query_id}`);
  const positiveFileRanks = file.target_ranks.filter((rank) => rank !== null);
  return {
    repetition: call.repetition,
    status,
    ...(call.error ? { error: call.error } : {}),
    metrics: {
      file_mrr_at_10: file.rr_at_10,
      page_recall_at_10: score.recall_10,
      page_mrr_at_10: score.rr_at_10,
      page_ndcg_at_10: score.ndcg_cut_10,
      page_recall_at_100: score.recall_100,
      page_recip_rank: score.recip_rank,
    },
    native_top10: call.entities
      .slice(0, 10)
      .map(({ rank, path }) => ({ rank, path })),
    // The full acquisition can locate a file beyond rank 10; only Top 10 earns MRR credit.
    file_first_hit_rank: positiveFileRanks.length
      ? Math.min(...positiveFileRanks)
      : null,
    latency_ms: call.elapsed_ms,
    output_bytes: call.output_bytes,
    evidence: {
      path: `acquisition/${call.evidence.path}`,
      sha256: call.evidence.sha256,
    },
    ordered_page_ids: pages.map((page) => page.id),
    pages: pages
      .slice(0, 10)
      .map(({ id, path, page, rank, source_entity_rank, source }) => ({
        id,
        path,
        page,
        rank,
        source_entity_rank,
        source,
      })),
    gold: targets.map((target) => {
      const selected = call.entities.find(
        (entity) =>
          entity.path === target.path &&
          (entity.matched_pages ?? entity.pages).includes(target.page),
      );
      return {
        ...target,
        page_rank: pages.find((page) => page.id === target.id)?.rank ?? null,
        native_entity_rank:
          call.entities.find(
            (entity) =>
              entity.path === target.path && entity.pages.includes(target.page),
          )?.rank ?? null,
        selected_entity_rank: selected?.rank ?? null,
        source: selected
          ? selected.matched_pages === undefined
            ? "entity_fallback"
            : "matched"
          : null,
      };
    }),
  };
}

export async function verifyScoreIdentity(
  score,
  paths,
  expectedScorerHash,
  profileName = "full",
) {
  const profile = getPdfProfile(profileName);
  assert.equal(score.kind, "pdf-independent-page-score");
  assert.equal(score.protocol, "pdf-page-pytrec-eval-v1");
  assert.equal(score.input_hash_kind, "file-bytes");
  assert.equal(score.backend.distribution, "pytrec-eval-terrier");
  assert.equal(score.backend.version, "0.5.11");
  assert.equal(score.scorer_sha256, expectedScorerHash);
  for (const [key, path] of Object.entries(paths))
    assert.equal(
      score.input_sha256[key],
      await fileHash(path),
      `scorer ${key} identity differs`,
    );
  assert.equal(score.query_count, profile.corpus.queries);
  assert.equal(score.run_query_count, profile.corpus.queries);
  assert.deepEqual(score.missing_run_queries, []);
  assert.deepEqual(score.extra_run_queries, []);
  assert.deepEqual(score.queries_without_positive_qrels, []);
  assert.deepEqual(
    Object.keys(score.per_query).sort(),
    profile.queries.map((q) => q.id).sort(),
  );
}

/** Reject incomplete, duplicated or legacy repeated acquisitions before scoring. */
export function validateAcquisitionPopulation(
  acquisition,
  profileName = "full",
) {
  const profile = getPdfProfile(profileName);
  assert.equal(acquisition.protocol.repetitions, PDF_REPETITIONS);
  assert.deepEqual(acquisition.protocol.modes, PDF_MODES);
  assert.equal(
    acquisition.calls.length,
    profile.corpus.queries * PDF_MODES.length * PDF_REPETITIONS,
    "incomplete acquisition",
  );
  const queries = new Set(profile.queries.map(({ id }) => id));
  const calls = new Set();
  for (const call of acquisition.calls) {
    assert.ok(queries.has(call.query_id), "unknown acquisition query");
    assert.ok(PDF_MODES.includes(call.mode), "unknown acquisition mode");
    assert.equal(call.repetition, 1, "PDF acquisition must use repetition 1");
    const key = `${call.query_id}/${call.mode}`;
    assert.ok(!calls.has(key), "duplicate acquisition call");
    calls.add(key);
  }
  assert.equal(
    acquisition.runs.length,
    PDF_MODES.length * PDF_REPETITIONS,
    "PDF requires three page runs",
  );
  const modes = new Set();
  for (const run of acquisition.runs) {
    assert.ok(PDF_MODES.includes(run.mode), "unknown page run mode");
    assert.equal(run.repetition, 1, "PDF page run must use repetition 1");
    assert.ok(!modes.has(run.mode), "duplicate page run mode");
    modes.add(run.mode);
  }
}

/** Keep full source provenance separate from the selected scoring inputs. */
export async function prepareProfileInputs(input, output, profileName) {
  const full = getPdfProfile("full"),
    profile = getPdfProfile(profileName);
  await mkdir(output);
  for (const name of INPUT_FILES)
    await copyFile(join(input, name), join(output, name));
  await copyFile(
    join(here, "hr/source.lock.json"),
    join(output, "source.lock.json"),
  );
  await cp(join(input, "source-records"), join(output, "source-records"), {
    recursive: true,
  });
  for (const name of ["manifest", "queries", "qrels", "source.lock"])
    assert.equal(
      await fileHash(join(output, `${name}.json`)),
      full.inputs[`${name === "source.lock" ? "source_lock" : name}_sha256`],
      `full source ${name} differs`,
    );
  await copyFile(
    join(input, "provenance.json"),
    join(output, "source-preparation.json"),
  );
  if (profile.name !== "full") {
    await writeFile(
      join(output, "queries.json"),
      serializeProfileJson(profile.queries),
    );
    await writeFile(
      join(output, "qrels.json"),
      serializeProfileJson(profile.qrels),
    );
  }
  for (const name of ["manifest", "queries", "qrels"])
    assert.equal(
      await fileHash(join(output, `${name}.json`)),
      profile.inputs[`${name}_sha256`],
      `selected ${name} differs`,
    );
  const provenance = {
    schema_version: 1,
    kind: "pdf-query-selection",
    profile: profile.name,
    source_preparation: {
      path: "source-preparation.json",
      sha256: await fileHash(join(output, "source-preparation.json")),
    },
    source_inputs: full.inputs,
    inputs: profile.inputs,
    corpus: profile.corpus,
  };
  await writeJson(join(output, "provenance.json"), provenance);
  return provenance;
}

export async function executePdfSuite(
  options,
  {
    invoke = run,
    acquire = executePageRun,
    install = packageCandidate,
    environment = process.env,
  } = {},
) {
  for (const key of [
    "package",
    "input",
    "output",
    "model-cache",
    "candidate-commit",
  ])
    assert.ok(
      typeof options[key] === "string" && options[key],
      `--${key} required`,
    );
  assert.match(
    options["candidate-commit"],
    /^[a-f0-9]{40}$/,
    "candidate commit must be a full SHA",
  );
  const output = resolve(options.output),
    input = resolve(options.input);
  const python = options.python ?? "python3";
  const profile = getPdfProfile(options.profile ?? "small");
  const model = embeddingModel(
    PDF_MODEL,
    environment.RETRIEVAL_EMBEDDING ?? "local",
  );
  await mkdir(dirname(output), { recursive: true });
  await mkdir(output); // Existing results and indexes are never reused.
  const report = {
    schema_version: 1,
    kind: "pdf-retrieval-suite",
    suite: "vidore-v3-hr",
    profile: profile.name,
    protocol: PDF_PROTOCOL,
    page_protocol: {
      ...PAGE_PROTOCOL,
      modes: PDF_MODES,
      repetitions: PDF_REPETITIONS,
    },
    model,
    candidate_commit: options["candidate-commit"],
    repetitions: PDF_REPETITIONS,
    inputs: profile.inputs,
    corpus: profile.corpus,
    queries: profile.queries,
    scoring: {
      backend: { name: "pytrec-eval-terrier", version: "0.5.11" },
      scorer_sha256: await fileHash(join(here, "page-score.py")),
      file_scorer_sha256: await fileHash(join(suiteRoot, "metrics/files.mjs")),
    },
    stage_capture: {
      requested: options["gold-stages"] ?? false,
      available: false,
      reason:
        "PDF CLI adapter does not capture internal retrieval stages; the shared trace shows native-to-page projection.",
    },
    status: "failed",
    rows: [],
    failures: [],
    started_at: new Date().toISOString(),
    environment: {
      node: process.version,
      platform: process.platform,
      arch: process.arch,
    },
  };
  try {
    await recordInvocation(
      invoke,
      python,
      [join(here, "hr/prepare.py"), "--output", input, "--verify-only"],
      join(output, "input-verification.json"),
    );
    const inputs = join(output, "input");
    report.preparation = await prepareProfileInputs(
      input,
      inputs,
      profile.name,
    );
    const manifest = await readJson(join(inputs, "manifest.json"));
    const qrels = await readJson(join(inputs, "qrels.json"));
    report.suite_harness = {};
    for (const name of HARNESS_FILES) {
      const target = join(output, "suite-harness", name);
      await mkdir(dirname(target), { recursive: true });
      await copyFile(join(suiteRoot, name), target);
      report.suite_harness[name] = await fileHash(target);
    }
    if (profile.name === "small")
      assert.equal(
        report.suite_harness["pdf/hr/small.json"],
        profile.inputs.selection_sha256,
        "selected query list changed before the harness snapshot",
      );
    const candidate = await install(resolve(options.package), output);
    report.package_identity = candidate.identity;
    const acquisition = await acquire(
      {
        cli: candidate.cli,
        corpus: join(input, "corpus"),
        manifest: join(inputs, "manifest.json"),
        queries: join(inputs, "queries.json"),
        output: join(output, "acquisition"),
        "model-cache": resolve(options["model-cache"]),
        embedding: model,
        modes: PDF_MODES.join(","),
        repetitions: String(PDF_REPETITIONS),
        "entity-limit": "1000",
        "page-limit": "100",
        "candidate-label": options["candidate-commit"],
      },
      { environment },
    );
    assert.equal(
      acquisition.integrity,
      "verified",
      "acquisition integrity was not verified",
    );
    assert.equal(
      acquisition.inputs.manifest_sha256,
      profile.inputs.manifest_sha256,
    );
    assert.equal(
      acquisition.inputs.queries_sha256,
      profile.inputs.queries_sha256,
    );
    validateAcquisitionPopulation(acquisition, profile.name);
    report.page_protocol = acquisition.protocol;
    report.acquisition = {
      path: "acquisition/report.json",
      sha256: await fileHash(join(output, "acquisition/report.json")),
      status: acquisition.status,
      integrity: acquisition.integrity,
    };
    report.model_identity = acquisition.remote_embedding
      ? {
          kind: "provider-alias",
          model,
          endpoint: acquisition.remote_embedding.endpoint,
        }
      : { kind: "local-artifacts", sha256: acquisition.models.sha256 };
    report.index_counts = summarizeIndexCounts([
      {
        id: PDF_CORPUS_ID,
        entities: acquisition.index_before.entities ?? null,
        fragments: acquisition.index_before.fragments ?? null,
      },
    ]);
    report.index_settings = summarizeIndexSettings([
      { id: PDF_CORPUS_ID, ...acquisition.index_before.index_settings },
    ]);
    report.index_seconds = acquisition.index_seconds;
    report.scoring_runs = [];
    const scores = new Map();
    for (const entry of acquisition.runs) {
      const runPath = join(output, "acquisition", entry.path);
      assert.equal(
        await fileHash(runPath),
        entry.sha256,
        "acquired page run changed",
      );
      const metricName = `metrics/${entry.mode}-rep-${entry.repetition}.json`;
      const paths = {
        qrels: join(inputs, "qrels.json"),
        run: runPath,
        manifest: join(inputs, "manifest.json"),
        queries: join(inputs, "queries.json"),
      };
      await recordInvocation(
        invoke,
        python,
        [
          join(here, "page-score.py"),
          ...Object.entries(paths).flatMap(([key, path]) => [`--${key}`, path]),
          "--output",
          join(output, metricName),
        ],
        join(output, metricName.replace(/\.json$/, ".log.json")),
      );
      const score = await readJson(join(output, metricName));
      await verifyScoreIdentity(
        score,
        paths,
        report.scoring.scorer_sha256,
        profile.name,
      );
      const key = `${entry.mode}/${entry.repetition}`;
      assert.ok(!scores.has(key), "duplicate scoring run");
      scores.set(key, score);
      report.scoring_runs.push({
        mode: entry.mode,
        repetition: entry.repetition,
        path: metricName,
        sha256: await fileHash(join(output, metricName)),
        backend: score.backend,
      });
    }
    const calls = new Map();
    for (const call of acquisition.calls) {
      const key = `${call.query_id}/${call.mode}/${call.repetition}`;
      assert.ok(!calls.has(key), "duplicate acquisition call");
      calls.set(key, call);
    }
    for (const mode of PDF_MODES)
      for (const query of profile.queries) {
        const row = { task_id: query.id, query: query.query, mode, calls: [] };
        for (let repetition = 1; repetition <= PDF_REPETITIONS; repetition++) {
          const call = calls.get(`${query.id}/${mode}/${repetition}`);
          assert.ok(call, "missing acquisition call");
          const normalized = normalizePdfCall(
            call,
            scores.get(`${mode}/${repetition}`).per_query[query.id],
            manifest,
            qrels[query.id],
          );
          row.calls.push(normalized);
          if (normalized.status !== "success")
            report.failures.push({
              task_id: query.id,
              mode,
              repetition,
              error: normalized.error,
            });
        }
        report.rows.push(row);
      }
    for (const [name, hash] of Object.entries(report.suite_harness))
      assert.equal(
        await fileHash(join(suiteRoot, name)),
        hash,
        `suite harness changed during run: ${name}`,
      );
    report.status = report.failures.length ? "failed" : "success";
    report.summary = summarizePdfRows(report.rows, profile.name);
    validatePdfReport(report);
  } catch (error) {
    report.status = "failed";
    report.error = String(error);
    report.failures.push({
      kind: "incomplete_or_invalid_evidence",
      error: String(error),
    });
    if (error.result)
      await writeJson(join(output, "failure-process.json"), error.result);
    // A failed integrity check cannot retain plausible-looking scored rows.
    report.rows = [];
  } finally {
    report.summary = summarizePdfRows(report.rows, profile.name);
    report.finished_at = new Date().toISOString();
    await writeJson(join(output, "report.json"), report);
    await writeFile(join(output, "report.md"), markdownPdfReport(report));
  }
  return report;
}

async function main() {
  const { values } = parseArgs({
    options: {
      package: { type: "string" },
      input: { type: "string" },
      output: { type: "string" },
      "model-cache": { type: "string" },
      "candidate-commit": { type: "string" },
      python: { type: "string" },
      profile: { type: "string", default: "small" },
      "gold-stages": { type: "boolean", default: false },
      help: { type: "boolean", default: false },
    },
  });
  if (values.help) {
    console.log(
      "node benchmarks/zg-retrieval/pdf/ci-run.mjs --package CANDIDATE.tgz --input PREPARED_HR --output NEW_DIR --model-cache CACHE --candidate-commit FULL_SHA [--profile small|full] [--python PYTHON] [--gold-stages]\nKeeps all 14 PDFs; small (default) uses 50 fixed English queries / 150 calls, full uses all 318 / 954 calls. Three modes, one call per query/mode; RETRIEVAL_EMBEDDING=local (default) or remote.",
    );
    return;
  }
  const report = await executePdfSuite(values);
  console.log(
    JSON.stringify({
      output: resolve(values.output),
      status: report.status,
      error: report.error,
      summary: report.summary,
    }),
  );
  if (report.status !== "success") process.exitCode = 1;
}
if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
)
  await main();
