import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { PAGE_PROTOCOL } from "../pdf/page-ranking.mjs";
import { getPdfProfile } from "../pdf/hr/profiles.mjs";
import { sourceDirectory } from "../pdf/hr/select-small.mjs";
import {
  validateIndexCounts,
  indexCountsMarkdown,
} from "../core/index-counts.mjs";
import { validateIndexSettings } from "../core/index-settings.mjs";
import { indexSettingsMarkdown } from "./index-settings.mjs";

export const PDF_MODES = Object.freeze(["hybrid", "fts", "vector"]);
export const PDF_METRIC_LABELS = Object.freeze([
  ["File MRR@10", "file_mrr_at_10"],
  ["Page Recall@10", "page_recall_at_10"],
  ["Page MRR@10", "page_mrr_at_10"],
  ["Page nDCG@10", "page_ndcg_at_10"],
  ["Page Recall@100", "page_recall_at_100"],
  ["Page MRR@100", "page_recip_rank"],
]);
export const PDF_METRICS = Object.freeze(
  PDF_METRIC_LABELS.map(([, key]) => key),
);
export const PDF_PROTOCOL = "vidore-v3-hr-retrieval-only-v3";
export const PDF_REPETITIONS = 1;
export const PDF_MODEL = "local/bekko-256-int8";
const hash = (bytes) => createHash("sha256").update(bytes).digest("hex");
export const PDF_SCORING = Object.freeze({
  backend: { name: "pytrec-eval-terrier", version: "0.5.11" },
  scorer_sha256: hash(
    readFileSync(new URL("../pdf/page-score.py", import.meta.url)),
  ),
  file_scorer_sha256: hash(
    readFileSync(new URL("../metrics/files.mjs", import.meta.url)),
  ),
});
// The optional strict path mode changed files.mjs without changing its PDF
// defaults. Preserve the exact source identity when replaying earlier runs.
const LEGACY_PDF_FILE_SCORER =
  "055ad3204d69605fd5ae4437261b1e24f826ca2c3affc50059c3cfeb6e1987c4";
const trustedBytes = (name) =>
  readFileSync(new URL(`../pdf/hr/${name}`, import.meta.url));
const lockBytes = trustedBytes("source.lock.json");
const lock = JSON.parse(lockBytes);
function frozen(name) {
  const bytes = readFileSync(join(sourceDirectory(), name));
  assert.equal(
    hash(bytes),
    lock.frozen_files[name].sha256,
    `PDF frozen input changed: ${name}`,
  );
  assert.equal(
    bytes.length,
    lock.frozen_files[name].bytes,
    `PDF frozen input size changed: ${name}`,
  );
  return JSON.parse(bytes);
}
export const PDF_CORPUS_ID = `${lock.dataset.id}@${lock.dataset.revision}`;
const pages = new Map();
function trustedPages() {
  const directory = sourceDirectory();
  if (pages.has(directory)) return pages.get(directory);
  const manifest = frozen("manifest.frozen.json");
  const { queries, corpus, gold } = getPdfProfile("full");
  const loaded = new Map(manifest.pages.map((page) => [page.id, page]));
  assert.equal(queries.length, corpus.queries);
  assert.equal(new Set(queries.map(({ id }) => id)).size, corpus.queries);
  assert.equal(manifest.documents.length, corpus.documents);
  assert.equal(loaded.size, corpus.pages);
  assert.equal(
    [...gold.values()].reduce((n, targets) => n + targets.length, 0),
    corpus.positive_qrels,
  );
  pages.set(directory, loaded);
  return loaded;
}

const mean = (values) =>
  values.length ? values.reduce((sum, n) => sum + n, 0) / values.length : null;
const finiteScore = (value) =>
  Number.isFinite(value) && value >= 0 && value <= 1;
const nonnegative = (value) => Number.isFinite(value) && value >= 0;
const knownCall = (call) =>
  ["success", "product_error"].includes(call.status) &&
  PDF_METRICS.every((key) => finiteScore(call.metrics?.[key]));
const completeRow = (row) =>
  row.calls?.length === PDF_REPETITIONS && row.calls.every(knownCall);
const percentile50 = (values) => {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b),
    middle = Math.floor(sorted.length / 2);
  return sorted.length % 2
    ? sorted[middle]
    : (sorted[middle - 1] + sorted[middle]) / 2;
};

/** One call per question, with equal question weights. Unknown evidence stays N/A. */
export function summarizePdfRows(rows, profile = "full") {
  const { corpus } = getPdfProfile(profile);
  return PDF_MODES.map((mode) => {
    const selected = rows.filter((row) => row.mode === mode);
    const scored = selected.filter(completeRow);
    const successful = selected
      .flatMap((row) => row.calls ?? [])
      .filter((call) => call.status === "success");
    const latencies = successful
      .map((call) => call.latency_ms)
      .filter(nonnegative);
    const output = successful
      .filter((call) => call.repetition === PDF_REPETITIONS)
      .map((call) => call.output_bytes)
      .filter(nonnegative);
    const productErrors = selected
      .flatMap((row) => row.calls ?? [])
      .filter((call) => call.status === "product_error").length;
    return {
      mode,
      completed: scored.length,
      planned: corpus.queries,
      status:
        scored.length !== corpus.queries
          ? "partial"
          : productErrors
            ? "product_error"
            : "success",
      metrics: Object.fromEntries(
        PDF_METRICS.map((key) => [
          key,
          mean(
            scored.map((row) =>
              mean(row.calls.map((call) => call.metrics[key])),
            ),
          ),
        ]),
      ),
      // A single observation cannot establish ranking repeatability.
      ranking_repeatable_cases: null,
      measurements: {
        latency_ms_mean: mean(latencies),
        latency_ms_p50: percentile50(latencies),
        latency_sample_count: latencies.length,
        output_bytes_mean: mean(output),
        output_sample_count: output.length,
      },
    };
  });
}

function checksum(value, label) {
  assert.match(value ?? "", /^[a-f0-9]{64}$/, `Invalid PDF ${label} hash`);
}
function rank(value, label, max = 1000) {
  assert.ok(
    value === null ||
      (Number.isSafeInteger(value) && value >= 1 && value <= max),
    `Invalid PDF ${label}`,
  );
}
function sameScore(actual, expected, label) {
  assert.ok(
    finiteScore(actual) && Math.abs(actual - expected) < 1e-10,
    `PDF ${label} differs from saved ranks`,
  );
}

// Independent of the frozen queries, qrels and official score. These two
// judgments do not establish the measure requested in the question.
const PDF_REVIEW = Object.freeze({
  201: "Joint Employment Report 2025, PDF p. 24 gives growth in total hours (0.9%) and the part-time employment share (17.1%). Neither measures growth in part-time hours.",
  206: "Annual Report on Intra-EU Labour Mobility, PDF pp. 146–147, Table 23 reports HU counts in thousands. The question asks for a mobility rate. Page 53 concerns labour participation.",
});
const excludedIds = Object.keys(PDF_REVIEW);

/** Derive only from complete, validated rows. Never resample a partial run. */
export function pdfReviewDiagnostic(report, mode) {
  if (report.status !== "success") return null;
  const rows = report.rows.filter((row) => row.mode === mode);
  const scores = new Map(
    rows.map((row) => [row.task_id, row.calls[0].metrics.page_recall_at_10]),
  );
  const { queries } = getPdfProfile(report.profile);
  assert.ok(
    rows.length === queries.length && queries.every(({ id }) => scores.has(id)),
    "Incomplete PDF review population",
  );
  const kept = queries.filter(({ id }) => !Object.hasOwn(PDF_REVIEW, id));
  return {
    version: 1,
    queries: kept.length,
    excluded: Object.fromEntries(excludedIds.map((id) => [id, scores.get(id)])),
    page_recall_at_10: mean(kept.map(({ id }) => scores.get(id))),
  };
}

/** Reconcile the PR diagnostic with the official mean and each excluded score. */
export function validatePdfReview(review, profile, official) {
  const { gold, queries } = getPdfProfile(profile);
  const count = queries.length - excludedIds.length;
  assert.equal(review?.version, 1, "Unknown PDF review version");
  assert.equal(review.queries, count, "Incorrect PDF review denominator");
  assert.deepEqual(Object.keys(review.excluded), excludedIds);
  let total = official * queries.length;
  for (const id of excludedIds) {
    const score = review.excluded[id];
    assert.ok(
      finiteScore(score) && Number.isInteger(score * gold.get(id).length),
      "Invalid excluded PDF score",
    );
    total -= score;
  }
  sameScore(review.page_recall_at_10, total / count, "review mean");
  return {
    version: 1,
    queries: count,
    excluded: { ...review.excluded },
    page_recall_at_10: review.page_recall_at_10,
  };
}

export function markdownPdfReview(total, rows) {
  return [
    "",
    "**Page Recall@10 review v1 (diagnostic only)**",
    "",
    `| Mode | Official (${total} queries) | Excluding queries ${excludedIds.join(" and ")} (${total - excludedIds.length} queries) |`,
    "| --- | ---: | ---: |",
    ...rows.map(
      ({ mode, official, reviewed }) =>
        `| ${mode} | ${official} | ${reviewed} |`,
    ),
    "",
    ...Object.entries(PDF_REVIEW).map(
      ([id, reason]) => `- Query ${id} · ${reason}`,
    ),
  ];
}

function checkEvidence(evidence) {
  assert.ok(
    typeof evidence?.path === "string" &&
      evidence.path.length &&
      !/[\x00-\x1f]/.test(evidence.path),
    "Missing PDF raw evidence path",
  );
  checksum(evidence.sha256, "raw evidence");
}

export function pdfComparisonIdentity(report) {
  return {
    protocol: report.protocol,
    profile: report.profile,
    page_protocol: report.page_protocol,
    inputs: report.inputs,
    scoring: report.scoring,
    corpus: report.corpus,
    repetitions: report.repetitions,
    model: report.model,
    model_identity: report.model_identity ?? null,
  };
}

export function validatePdfIdentity(value) {
  assert.equal(value.protocol, PDF_PROTOCOL, "PDF suite protocol changed");
  assert.ok(
    ["small", "full"].includes(value.profile),
    "Missing or unknown PDF profile",
  );
  const profile = getPdfProfile(value.profile);
  assert.deepEqual(
    value.inputs,
    profile.inputs,
    "PDF frozen input identities changed",
  );
  assert.deepEqual(
    value.corpus,
    profile.corpus,
    "PDF profile population changed",
  );
  assert.equal(
    value.repetitions,
    PDF_REPETITIONS,
    "PDF requires one call per query/mode",
  );
  for (const [key, expected] of Object.entries(PAGE_PROTOCOL))
    assert.deepEqual(
      value.page_protocol?.[key],
      expected,
      `PDF page protocol changed: ${key}`,
    );
  assert.deepEqual(
    value.page_protocol.modes,
    PDF_MODES,
    "PDF requires all three modes",
  );
  assert.equal(value.page_protocol.repetitions, PDF_REPETITIONS);
  assert.equal(value.page_protocol.entity_limit, 1000);
  assert.equal(value.page_protocol.page_limit, 100);
  assert.deepEqual(
    value.scoring?.backend,
    { name: "pytrec-eval-terrier", version: "0.5.11" },
    "PDF scoring backend changed",
  );
  checksum(value.scoring.scorer_sha256, "page scorer");
  checksum(value.scoring.file_scorer_sha256, "file scorer");
  assert.deepEqual(
    value.scoring,
    value.scoring.file_scorer_sha256 === LEGACY_PDF_FILE_SCORER
      ? { ...PDF_SCORING, file_scorer_sha256: LEGACY_PDF_FILE_SCORER }
      : PDF_SCORING,
    "PDF scorer source differs from this harness",
  );
  assert.ok(
    typeof value.model === "string" &&
      /^[A-Za-z0-9][A-Za-z0-9._:/@+-]*$/.test(value.model),
    "Invalid PDF embedding model",
  );
  if (value.model_identity != null) {
    if (value.model_identity.kind === "local-artifacts") {
      checksum(value.model_identity.sha256, "model artifacts");
      assert.ok(
        value.model.startsWith("local/"),
        "PDF local identity has a remote model",
      );
    } else {
      assert.equal(
        value.model_identity.kind,
        "provider-alias",
        "Unknown PDF model identity",
      );
      assert.equal(
        value.model_identity.model,
        value.model,
        "PDF provider model identity differs",
      );
      const url = new URL(value.model_identity.endpoint);
      assert.ok(
        url.protocol === "https:" &&
          !url.username &&
          !url.password &&
          !url.search &&
          !url.hash,
        "Invalid PDF provider endpoint",
      );
    }
  }
  return pdfComparisonIdentity(value);
}

/** Validate fixed inputs and all saved per-call scores; never trust cached means. */
export function validatePdfReport(
  report,
  { candidateCommit = report?.candidate_commit } = {},
) {
  assert.equal(report?.schema_version, 1, "Unknown PDF suite report schema");
  assert.equal(report.kind, "pdf-retrieval-suite", "Not a PDF suite report");
  assert.equal(report.suite, "vidore-v3-hr", "Wrong PDF suite");
  validatePdfIdentity(report);
  const profile = getPdfProfile(report.profile);
  const pages = trustedPages();
  const documentPaths = new Set([...pages.values()].map((page) => page.path));
  assert.match(
    report.candidate_commit ?? "",
    /^[a-f0-9]{40}$/,
    "Missing PDF candidate identity",
  );
  assert.equal(report.candidate_commit, candidateCommit, "Wrong PDF candidate");
  assert.deepEqual(
    report.queries,
    profile.queries,
    "PDF queries differ from frozen originals",
  );
  assert.ok(
    ["success", "failed"].includes(report.status),
    "Invalid PDF status",
  );
  assert.ok(
    Array.isArray(report.rows) && Array.isArray(report.failures),
    "Missing PDF rows/failures",
  );
  assert.equal(
    report.stage_capture?.available,
    false,
    "PDF internal stages are unavailable",
  );
  assert.equal(typeof report.stage_capture.requested, "boolean");
  if (report.index_counts !== undefined)
    assert.deepEqual(
      validateIndexCounts(report.index_counts).corpora.map(({ id }) => id),
      [PDF_CORPUS_ID],
      "Wrong PDF index corpus",
    );
  if (report.index_settings !== undefined) {
    const settings = validateIndexSettings(report.index_settings);
    assert.deepEqual(
      settings.corpora.map(({ id }) => id),
      [PDF_CORPUS_ID],
      "Wrong PDF settings corpus",
    );
    if (settings.model !== null)
      assert.equal(settings.model, report.model, "Wrong PDF indexed model");
  }
  const seen = new Set(),
    queries = new Map(profile.queries.map((q) => [q.id, q.query]));
  let failedCalls = 0;
  for (const row of report.rows) {
    assert.ok(
      queries.has(row.task_id) && PDF_MODES.includes(row.mode),
      "Unknown PDF query/mode",
    );
    const key = `${row.task_id}/${row.mode}`;
    assert.ok(!seen.has(key), "Duplicate PDF query/mode");
    seen.add(key);
    assert.equal(row.query, queries.get(row.task_id), "Rewritten PDF query");
    assert.ok(
      Array.isArray(row.calls) && row.calls.length <= PDF_REPETITIONS,
      "Invalid PDF call count",
    );
    assert.deepEqual(
      row.calls.map((call) => call.repetition),
      Array.from({ length: row.calls.length }, (_, i) => i + 1),
      "Missing or duplicate PDF repetition",
    );
    for (const call of row.calls) {
      assert.ok(
        ["success", "product_error", "harness_invalid"].includes(call.status),
        "Unknown PDF call status",
      );
      if (call.status !== "success") failedCalls++;
      if (call.status === "harness_invalid") {
        assert.equal(
          call.metrics,
          null,
          "Invalid PDF evidence cannot earn quality credit",
        );
        assert.ok(
          call.error || call.reason,
          "Missing PDF invalid evidence reason",
        );
        continue;
      }
      checkEvidence(call.evidence);
      assert.ok(nonnegative(call.latency_ms), "Invalid PDF query latency");
      assert.ok(
        Number.isSafeInteger(call.output_bytes) && call.output_bytes >= 0,
        "Invalid PDF output size",
      );
      assert.ok(
        Array.isArray(call.ordered_page_ids) &&
          call.ordered_page_ids.length <= 100,
        "Invalid PDF page run",
      );
      assert.equal(
        new Set(call.ordered_page_ids).size,
        call.ordered_page_ids.length,
        "Duplicate PDF page result",
      );
      assert.ok(
        call.ordered_page_ids.every((id) => pages.has(id)),
        "Unknown PDF page result",
      );
      const gold = profile.gold.get(row.task_id);
      assert.ok(Array.isArray(call.gold), "Missing PDF Gold diagnostics");
      assert.deepEqual(
        call.gold
          .map(({ id, path, page, grade }) => ({ id, path, page, grade }))
          .sort((a, b) => a.id.localeCompare(b.id)),
        [...gold].sort((a, b) => a.id.localeCompare(b.id)),
        "PDF Gold differs from frozen qrels",
      );
      rank(call.file_first_hit_rank, "first file rank");
      assert.ok(
        Array.isArray(call.native_top10) && call.native_top10.length <= 10,
        "Missing or invalid PDF native Top 10",
      );
      for (const [index, item] of call.native_top10.entries()) {
        assert.equal(
          item?.rank,
          index + 1,
          "PDF native Top 10 ranks are not consecutive",
        );
        assert.ok(
          documentPaths.has(item.path),
          "Unknown PDF native result file",
        );
      }
      const goldFiles = new Set(gold.map((target) => target.path));
      const firstFileTop10 =
        call.native_top10.find((item) => goldFiles.has(item.path))?.rank ??
        null;
      assert.equal(
        call.file_first_hit_rank !== null && call.file_first_hit_rank <= 10
          ? call.file_first_hit_rank
          : null,
        firstFileTop10,
        "PDF first file rank differs from native Top 10",
      );
      // Beyond Top 10, this field is a diagnostic from the full raw acquisition.
      // The compact evidence proves its cutoff and bounds, not its exact deeper rank.
      if (call.native_top10.length < 10)
        assert.ok(
          call.file_first_hit_rank === null ||
            call.file_first_hit_rank <= call.native_top10.length,
          "PDF first file rank exceeds the complete native result list",
        );
      for (const target of call.gold) {
        rank(target.page_rank, "page rank", 100);
        rank(target.native_entity_rank, "native rank");
        rank(target.selected_entity_rank, "selected native rank");
        if (target.native_entity_rank !== null) {
          assert.ok(
            call.file_first_hit_rank !== null &&
              call.file_first_hit_rank <= target.native_entity_rank,
            "PDF first file rank follows a retrieved Gold page",
          );
          if (target.native_entity_rank <= 10)
            assert.equal(
              call.native_top10[target.native_entity_rank - 1]?.path,
              target.path,
              "PDF Gold native rank differs from native Top 10",
            );
        }
        assert.equal(
          target.page_rank,
          call.ordered_page_ids.includes(target.id)
            ? call.ordered_page_ids.indexOf(target.id) + 1
            : null,
          "PDF Gold page rank differs from run",
        );
        if (target.selected_entity_rank !== null)
          assert.ok(
            target.native_entity_rank !== null &&
              target.native_entity_rank <= target.selected_entity_rank,
            "PDF selected rank precedes native rank",
          );
        if (target.page_rank !== null)
          assert.notEqual(
            target.selected_entity_rank,
            null,
            "PDF page has no selected entity",
          );
      }
      const retrieved = call.gold.filter((g) => g.page_rank !== null);
      const top10 = retrieved.filter((g) => g.page_rank <= 10);
      const first = retrieved.length
        ? Math.min(...retrieved.map((g) => g.page_rank))
        : null;
      const ideal = [...gold]
        .sort((a, b) => b.grade - a.grade)
        .slice(0, 10)
        .reduce((sum, g, i) => sum + g.grade / Math.log2(i + 2), 0);
      const expected = {
        file_mrr_at_10: firstFileTop10 === null ? 0 : 1 / firstFileTop10,
        page_recall_at_10: top10.length / gold.length,
        page_mrr_at_10: first !== null && first <= 10 ? 1 / first : 0,
        page_ndcg_at_10:
          top10.reduce(
            (sum, g) => sum + g.grade / Math.log2(g.page_rank + 1),
            0,
          ) / ideal,
        page_recall_at_100: retrieved.length / gold.length,
        page_recip_rank: first === null ? 0 : 1 / first,
      };
      for (const metric of PDF_METRICS)
        sameScore(call.metrics?.[metric], expected[metric], metric);
      if (call.status === "product_error") {
        assert.equal(
          call.ordered_page_ids.length,
          0,
          "Failed PDF call returned pages",
        );
        assert.equal(
          call.native_top10.length,
          0,
          "Failed PDF call returned native results",
        );
        assert.equal(call.file_first_hit_rank, null);
        assert.ok(
          call.gold.every(
            (g) =>
              g.native_entity_rank === null && g.selected_entity_rank === null,
          ),
          "Failed PDF call returned native evidence",
        );
        assert.ok(
          call.error || call.reason,
          "Missing PDF product failure reason",
        );
      }
    }
  }
  const summary = summarizePdfRows(report.rows, report.profile);
  assert.deepEqual(
    report.summary,
    summary,
    "Cached PDF summary differs from per-call evidence",
  );
  if (report.status === "success") {
    assert.ok(report.model_identity, "Missing PDF model identity");
    assert.ok(
      Array.isArray(report.scoring_runs) &&
        report.scoring_runs.length === PDF_MODES.length,
      "PDF requires three scoring runs",
    );
    assert.deepEqual(
      report.scoring_runs.map((run) => run.mode).sort(),
      [...PDF_MODES].sort(),
      "Missing or duplicate PDF scoring mode",
    );
    for (const run of report.scoring_runs) {
      assert.equal(run.repetition, 1, "PDF scoring run must use repetition 1");
      checksum(run.sha256, "scoring run");
    }
    assert.equal(
      report.rows.length,
      profile.corpus.queries * PDF_MODES.length,
      "Incomplete PDF query population",
    );
    assert.ok(
      summary.every((row) => row.status === "success"),
      "Incomplete PDF repetitions",
    );
    assert.equal(failedCalls, 0, "Successful PDF report contains failed calls");
    assert.deepEqual(
      report.failures,
      [],
      "Successful PDF report contains failures",
    );
  } else
    assert.ok(
      report.failures.length ||
        report.error ||
        failedCalls ||
        summary.some((row) => row.status !== "success"),
      "Unexplained PDF report failure",
    );
  return { ...report, summary };
}

const cell = (value) =>
  String(value)
    .replaceAll("|", "\\|")
    .replaceAll(/[\r\n]+/g, " ");
const percent = (value) =>
  Number.isFinite(value) ? `${(value * 100).toFixed(2)}%` : "N/A";
export function markdownPdfReport(report) {
  const { corpus, name } = getPdfProfile(report.profile);
  const lines = [
    "## ViDoRe v3 HR · PDF",
    "",
    `**${report.status === "success" ? "✅ Complete" : "❌ Failed / incomplete"}** · ${name} profile · ${corpus.queries} original English queries · ${corpus.documents} complete PDFs · ${corpus.pages.toLocaleString("en-US")} pages · ${corpus.positive_qrels.toLocaleString("en-US")} graded page judgments · one call per query/mode (${corpus.queries * PDF_MODES.length} total).`,
    "",
    indexCountsMarkdown(report.index_counts),
    "",
    indexSettingsMarkdown(report.index_settings, report.model),
    "",
    `| Mode | Coverage | Stable page Top 10 | ${PDF_METRIC_LABELS.map(([label]) => label).join(" | ")} | Mean output (KiB) | Avg RT (ms) | P50 RT (ms) |`,
    `| --- | --- | ---: | ${PDF_METRICS.map(() => "---:").join(" | ")} | ---: | ---: | ---: |`,
  ];
  for (const row of report.summary)
    lines.push(
      `| ${row.mode} | ${row.completed}/${corpus.queries} | N/A | ${PDF_METRICS.map((key) => percent(row.metrics[key])).join(" | ")} | ${row.measurements.output_bytes_mean === null ? "N/A" : (row.measurements.output_bytes_mean / 1024).toFixed(2)} | ${row.measurements.latency_ms_mean?.toFixed(2) ?? "N/A"} | ${row.measurements.latency_ms_p50?.toFixed(2) ?? "N/A"} |`,
    );
  lines.push(
    "",
    "File MRR keeps native entity positions. Page scores use distinct pages selected by Matched, with whole-entity fallback when absent; 1,000 native entities project to at most 100 pages. Page nDCG uses linear grades. Page MRR@100 averages reciprocal ranks across queries using the first 100 returned pages; Page MRR@10 uses the first ten. Score one call per question and give questions equal weight. Stable page Top 10 is N/A: a single call cannot assess repeatability. Mean output and latency use successful single calls. Invalid or missing evidence is N/A; confirmed product failures retain zero credit and fail CI. Partial scores are diagnostic only.",
    "",
    "PDF CLI detail is distinct from the other suites' MCP full presentation. Latency includes CLI/process startup and excludes indexing. Internal retrieval stages are unavailable; the shared trace shows the observed native-to-page projection. Raw responses, commands and hashes are in the PDF evidence artifact.",
  );
  if (report.status === "success")
    lines.push(
      ...markdownPdfReview(
        corpus.queries,
        report.summary.map(({ mode, metrics }) => ({
          mode,
          official: percent(metrics.page_recall_at_10),
          reviewed: percent(
            pdfReviewDiagnostic(report, mode).page_recall_at_10,
          ),
        })),
      ),
    );
  for (const failure of report.failures ?? [])
    lines.push(
      `- ${cell(typeof failure === "string" ? failure : JSON.stringify(failure))}`,
    );
  if (report.error) lines.push(`- ${cell(report.error)}`);
  return `${lines.join("\n")}\n`;
}
