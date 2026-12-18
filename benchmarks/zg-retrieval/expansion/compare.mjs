import assert from "node:assert/strict";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { loadSuite } from "../core/lib.mjs";
import { REMOTE_EMBEDDING_MODEL } from "../core/embedding.mjs";
import { validateIndexCounts } from "../core/index-counts.mjs";
import { validateIndexSettings } from "../core/index-settings.mjs";
import { buildTraceData } from "../reports/trace-data.mjs";
import { renderGoldTrace } from "../reports/trace-html.mjs";
import { getPdfProfile } from "../pdf/hr/profiles.mjs";
import { indexSettingsComparisonMarkdown } from "../reports/index-settings.mjs";
import { QA_SCORING } from "../core/suite.mjs";
import { buildCombined } from "./combined.mjs";
import { pilotDisputes } from "./datasets.mjs";
import {
  AACR_LOOKUP_CONTROLS,
  PILOT_FILE_RECALL_METRICS,
  PILOT_NAMES,
  PILOT_QA_SCORING,
  PILOT_SUITES,
} from "./config.mjs";
import { compareReports } from "../reports/compare.mjs";
import { QUALITY_METRICS } from "../reports/ci.mjs";
import {
  PDF_METRICS,
  PDF_METRIC_LABELS,
  markdownPdfReview,
  pdfComparisonIdentity,
  pdfReviewDiagnostic,
  validatePdfReport,
} from "../reports/pdf.mjs";
import {
  QA_ENTITY_METRICS,
  QA_RECALL_METRICS,
  qaPercentCell,
} from "../reports/zg.mjs";

const MODES = ["hybrid", "fts", "vector"];
const identity = (repository, commit) => ({ repository, commit });
const SUITE_TITLES = [
  ["sweqa", "SWE-QA20"],
  ...PILOT_NAMES.map((name) => [name, PILOT_SUITES[name].report.comparison]),
  ["pdf", "ViDoRe v3 HR · PDF"],
];

export const QA_DIAGNOSTICS = {
  file: {
    title: "File retrieval",
    metrics: QA_RECALL_METRICS,
    optionalMetrics: QA_ENTITY_METRICS.filter(
      ([, metric]) => !metric.startsWith("recall_"),
    ),
  },
  entity: { title: "Entity retrieval", metrics: QA_ENTITY_METRICS },
};

function diagnosticFor(row, level) {
  const group = row.qa_retrieval?.diagnostic;
  return group?.[level]
    ? { eligible_tasks: group.eligible_tasks, [level]: group[level] }
    : null;
}

export function validateLookupScores(value, taskId) {
  const { file_recall_at_10, entity_recall_at_10 } = value ?? {};
  const score = (n) => Number.isFinite(n) && n >= 0 && n <= 1;
  assert.ok(score(file_recall_at_10), `Invalid ${taskId} File Recall@10`);
  assert.ok(
    entity_recall_at_10 === null || score(entity_recall_at_10),
    `Invalid ${taskId} Entity Recall@10`,
  );
  return { file_recall_at_10, entity_recall_at_10 };
}

function lookupScores(row) {
  assert.deepEqual(
    Object.keys(row.lookup_controls ?? {}).sort(),
    AACR_LOOKUP_CONTROLS,
    "Wrong AACR lookup controls",
  );
  assert.equal(
    row.completed,
    PILOT_SUITES.aacr.taskCount,
    "Incomplete AACR run",
  );
  assert.equal(
    row.qa_retrieval.planned_tasks,
    row.completed - AACR_LOOKUP_CONTROLS.length,
    "Invalid AACR semantic query count",
  );
  return row.lookup_controls;
}

function checkIdentity(value) {
  assert.match(value.repository ?? "", /^[\w.-]+\/[\w.-]+$/);
  assert.match(value.commit ?? "", /^[a-f0-9]{40}$/);
}

// Inputs to this function have already been rebuilt from validated suite rows.
export function compareCombinedResults(baseline, candidate, metadata) {
  for (const side of ["baseline", "candidate"]) {
    checkIdentity(metadata[side]);
    const report = side === "baseline" ? baseline : candidate;
    assert.equal(report.status, "success", `${side}: incomplete results`);
    assert.equal(
      report.candidate.commit,
      metadata[side].commit,
      `${side}: wrong commit`,
    );
    assert.match(report.harness_commit ?? "", /^[a-f0-9]{40}$/);
  }
  assert.equal(
    baseline.harness_commit,
    candidate.harness_commit,
    "different benchmark harnesses",
  );
  const hasQa = [baseline.sweqa, candidate.sweqa].some(
    (suite) => suite.qa_scoring || suite.rows?.some((row) => row.qa_retrieval),
  );
  if (hasQa)
    for (const [side, report] of Object.entries({ baseline, candidate }))
      assert.deepEqual(
        report.sweqa.qa_scoring,
        QA_SCORING,
        `${side}: QA scoring rules differ; rescore both reports from saved evidence`,
      );
  const rows = [];
  const pilotQaGold = {};
  const indexCounts = {};
  const indexSettings = {};
  for (const name of ["sweqa", ...PILOT_NAMES]) {
    const before = name === "sweqa" ? baseline.sweqa : baseline.pilots[name];
    const after = name === "sweqa" ? candidate.sweqa : candidate.pilots[name];
    assert.equal(before.status, "success", `${name}: baseline incomplete`);
    assert.equal(after.status, "success", `${name}: candidate incomplete`);
    for (const suite of [before, after])
      assert.equal(
        name === "sweqa" ? suite.preview : suite.report.preview,
        "full",
        `${name}: full preview required for both versions`,
      );
    assert.equal(
      before.model,
      after.model,
      `${name}: different embedding models`,
    );
    if (name === "aacr") {
      assert.notEqual(
        before.model,
        REMOTE_EMBEDDING_MODEL,
        "AACR version comparison requires verified local model artifacts",
      );
      assert.ok(
        before.report.source_audits && after.report.source_audits,
        "Missing AACR source audits for version comparison",
      );
      assert.deepEqual(
        after.report.source_audits,
        before.report.source_audits,
        "AACR source or local model identity differs between versions",
      );
    }
    const counts = (suite) => {
      const value = (name === "sweqa" ? suite : suite.report).index_counts;
      return value === undefined ? null : validateIndexCounts(value);
    };
    indexCounts[name] = { baseline: counts(before), candidate: counts(after) };
    const settings = (suite) => {
      const value = (name === "sweqa" ? suite : suite.report).index_settings;
      if (value === undefined) return null;
      const checked = validateIndexSettings(value);
      for (const corpus of checked.corpora)
        if (corpus.model !== null)
          assert.equal(
            corpus.model,
            suite.model,
            `${name}: indexed model differs from the suite`,
          );
      return checked;
    };
    indexSettings[name] = {
      baseline: settings(before),
      candidate: settings(after),
    };
    const hasPilotQa =
      name !== "sweqa" && (before.report.qa_gold || after.report.qa_gold);
    if (hasPilotQa) {
      assert.deepEqual(
        before.report.qa_gold,
        after.report.qa_gold,
        `${name}: different pilot Gold`,
      );
      for (const pilot of [before, after])
        assert.deepEqual(
          pilot.report.qa_scoring,
          PILOT_QA_SCORING,
          `${name}: different pilot scoring rules`,
        );
      pilotQaGold[name] = before.report.qa_gold;
    }
    for (const mode of MODES) {
      const select = (suite) =>
        name === "sweqa"
          ? suite.rows.find((row) => row.label === `zg-${mode}`)
          : suite.report.summary.find((row) => row.mode === mode);
      const oldRow = select(before),
        newRow = select(after);
      assert.ok(oldRow && newRow, `${name}/${mode}: missing mode`);
      const metrics = {};
      for (const metric of [
        ...QUALITY_METRICS,
        ...(hasPilotQa ? PILOT_FILE_RECALL_METRICS : []),
      ]) {
        const a = oldRow.metrics?.[metric],
          b = newRow.metrics?.[metric];
        assert.ok(
          [a, b].every(
            (value) => Number.isFinite(value) && value >= 0 && value <= 1,
          ),
          `${name}/${mode}: invalid ${metric}`,
        );
        metrics[metric] = { baseline: a, candidate: b, delta: b - a };
      }
      const row = { suite: name, mode, model: before.model, metrics };
      if (name === "aacr") {
        const baseline = lookupScores(oldRow);
        const candidate = lookupScores(newRow);
        const [lookup_control, ...additional_lookup_controls] =
          AACR_LOOKUP_CONTROLS.map((taskId) => ({
            task_id: taskId,
            baseline: validateLookupScores(baseline[taskId], taskId),
            candidate: validateLookupScores(candidate[taskId], taskId),
          }));
        Object.assign(row, { lookup_control, additional_lookup_controls });
      }
      if (name === "sweqa" || hasPilotQa) {
        for (const level of name === "sweqa"
          ? ["file", "entity"]
          : ["entity"]) {
          const baseline = diagnosticFor(oldRow, level);
          const candidate = diagnosticFor(newRow, level);
          if (baseline || candidate)
            row[`${level}_diagnostic`] = { baseline, candidate };
        }
      }
      rows.push(row);
    }
  }
  const aacr = baseline.pilots.aacr.report.summary[0];
  const hasPdf =
    baseline.schema_version >= 2 ||
    candidate.schema_version >= 2 ||
    baseline.pdf !== undefined ||
    candidate.pdf !== undefined;
  let pdfIdentity;
  if (hasPdf) {
    const checked = {};
    for (const [side, combined] of Object.entries({ baseline, candidate })) {
      assert.equal(combined.pdf?.status, "success", `${side}: PDF incomplete`);
      checked[side] = validatePdfReport(combined.pdf.report, {
        candidateCommit: metadata[side].commit,
      });
    }
    pdfIdentity = pdfComparisonIdentity(checked.baseline);
    assert.deepEqual(
      pdfComparisonIdentity(checked.candidate),
      pdfIdentity,
      "PDF profile, inputs, page protocol, scorer or model identity differs between versions",
    );
    for (const field of ["index_counts", "index_settings"]) {
      const validate =
        field === "index_counts" ? validateIndexCounts : validateIndexSettings;
      const target = field === "index_counts" ? indexCounts : indexSettings;
      target.pdf = Object.fromEntries(
        Object.entries(checked).map(([side, report]) => [
          side,
          report[field] === undefined ? null : validate(report[field]),
        ]),
      );
    }
    for (const mode of MODES) {
      const before = checked.baseline.summary.find((row) => row.mode === mode);
      const after = checked.candidate.summary.find((row) => row.mode === mode);
      rows.push({
        suite: "pdf",
        mode,
        model: checked.baseline.model,
        review_diagnostic: {
          baseline: pdfReviewDiagnostic(checked.baseline, mode),
          candidate: pdfReviewDiagnostic(checked.candidate, mode),
        },
        metrics: Object.fromEntries(
          PDF_METRICS.map((metric) => [
            metric,
            {
              baseline: before.metrics[metric],
              candidate: after.metrics[metric],
              delta: after.metrics[metric] - before.metrics[metric],
            },
          ]),
        ),
      });
    }
  }
  return {
    schema_version: hasPdf ? 3 : 2,
    kind: "retrieval-version-comparison",
    status: "success",
    preview: "full",
    ...metadata,
    aacr_scope: {
      run_queries: aacr.completed,
      semantic_queries: aacr.qa_retrieval.planned_tasks,
    },
    ...(hasQa ? { qa_scoring: { ...QA_SCORING } } : {}),
    ...(Object.keys(pilotQaGold).length
      ? {
          pilot_qa_gold: pilotQaGold,
          pilot_qa_scoring: { ...PILOT_QA_SCORING },
        }
      : {}),
    harness_commit: baseline.harness_commit,
    ...(hasPdf ? { pdf_identity: pdfIdentity } : {}),
    index_counts: indexCounts,
    index_settings: indexSettings,
    rows,
    errors: [],
  };
}

export async function compareRuns(baseline, candidate, metadata) {
  const rebuild = async (bundle, side) => {
    const expected = metadata[side];
    assert.equal(bundle.summary.status, "success", `${side}: run incomplete`);
    assert.equal(
      bundle.summary.candidate.commit,
      expected.commit,
      `${side}: wrong artifact commit`,
    );
    assert.ok(
      bundle.reports.zg?.repositories?.length,
      `${side}: missing repositories`,
    );
    for (const repository of bundle.reports.zg.repositories)
      assert.equal(
        repository.candidate_commit,
        expected.commit,
        `${side}: wrong SWE-QA candidate`,
      );
    return buildCombined({
      ...bundle.reports,
      includePdf:
        bundle.summary.schema_version >= 2 || bundle.reports.pdf !== undefined,
      candidateCommit: expected.commit,
      candidateRef: expected.commit,
      harnessCommit: bundle.summary.harness_commit,
    });
  };
  const before = await rebuild(baseline, "baseline");
  const after = await rebuild(candidate, "candidate");
  // Validate equal source, protocol, file targets, task sets and scoring eligibility.
  // This also recomputes the SWE-QA scores from every saved repetition.
  compareReports(baseline.reports.zg, candidate.reports.zg, {
    suite: await loadSuite(),
  });
  return compareCombinedResults(before, after, metadata);
}

const percentage = (value) => `${(value * 100).toFixed(2)}%`;
const scoreCell = (value) =>
  Number.isFinite(value) ? percentage(value) : "N/A";

function comparisonCell(values) {
  const baseline = values?.baseline;
  const candidate = values?.candidate;
  return baseline === candidate
    ? scoreCell(baseline)
    : `${scoreCell(baseline)} → ${scoreCell(candidate)}`;
}

function qaComparisonCell(pair, level, metric) {
  const before = pair?.baseline;
  const after = pair?.candidate;
  const cell = (group) =>
    qaPercentCell(group?.[level], metric, group?.eligible_tasks);
  const beforeCell = cell(before),
    afterCell = cell(after);
  // Preserve score changes hidden by rounding. Counts stay in the JSON report.
  const same =
    beforeCell === afterCell &&
    (beforeCell === "N/A" ||
      before?.[level]?.[metric] === after?.[level]?.[metric]);
  return same ? beforeCell : `${beforeCell} → ${afterCell}`;
}

function indexCountComparison(pair) {
  const count = (value) =>
    Number.isSafeInteger(value) && value >= 0
      ? value.toLocaleString("en-US")
      : "N/A";
  const cell = (key) => {
    const baseline = pair?.baseline?.[key] ?? null;
    const candidate = pair?.candidate?.[key] ?? null;
    return baseline === candidate
      ? count(baseline)
      : `${count(baseline)} → ${count(candidate)}`;
  };
  return `Indexed corpus: **${cell("entities")} Entities · ${cell("fragments")} Fragments**.`;
}

export function markdownVersionComparison(result, { traceUrl } = {}) {
  const server = result.server_url ?? "https://github.com";
  const version = (side) => {
    const value = result[side];
    return `[${value.commit.slice(0, 8)}](${server}/${value.repository}/commit/${value.commit})`;
  };
  const hasQa = result.rows.some(
    (row) =>
      row.suite === "sweqa" && (row.file_diagnostic || row.entity_diagnostic),
  );
  const hasPdf = result.rows.some((row) => row.suite === "pdf");
  const lines = [
    "## Retrieval-only",
    "",
    `**${result.status === "success" ? "✅ Complete" : "❌ Failed / incomplete"}** · Baseline ${version("baseline")} · Candidate ${version("candidate")}`,
    "",
    "Quality scores are percentages. Different values show **baseline → candidate**; identical values are shown once. Both versions use the same queries, Gold and embedding identities. " +
      (hasPdf
        ? "Code/text suites use five calls per question and mode; PDF uses one call per question and mode, so repeat stability is not measured."
        : "Each question and mode uses five calls."),
    "Indexed corpus totals count each independently built index once; modes and repetitions do not multiply them. N/A means the count was not recorded.",
    "ZG input limits are per embedding input, not measured token use. Fragment length and overlap budgets use UTF-16 units, before metadata allowance. Missing settings are N/A.",
  ];
  if (result.preview === "full")
    lines.push(
      "",
      hasPdf
        ? 'Both versions explicitly request `preview: "full"` for the code/text suites. PDF uses public CLI detail.'
        : 'Both versions explicitly request `preview: "full"`.',
    );
  if (result.rows.length) {
    const fileMetrics = {
      hit_at_1: "file_hit_at_1",
      hit_at_5: "file_hit_at_5",
      hit_at_10: "file_hit_at_10",
      mrr_at_10: "file_mrr_at_10",
      ndcg_at_10: "ndcg_at_10",
    };
    for (const [suite, title] of SUITE_TITLES) {
      if (!result.rows.some((row) => row.suite === suite)) continue;
      if (suite === "pdf") {
        const { name, corpus } = getPdfProfile(result.pdf_identity.profile);
        lines.push(
          "",
          `### ${title}`,
          "",
          indexCountComparison(result.index_counts?.pdf),
          "",
          indexSettingsComparisonMarkdown(
            result.index_settings?.pdf,
            result.rows.find((row) => row.suite === "pdf")?.model,
          ),
          "",
          `${name} profile · ${corpus.queries} original English queries · ${corpus.documents} complete PDFs · ${corpus.pages.toLocaleString("en-US")} pages · ${corpus.positive_qrels.toLocaleString("en-US")} graded page judgments · one call per query/mode (${corpus.queries * MODES.length} calls; three page-scoring runs). Repeat stability is N/A. File MRR retains native entity ranks; page metrics use the same Matched/fallback projection and linear graded nDCG on both versions. Page MRR@100 and Page MRR@10 average reciprocal ranks across queries at cutoffs of 100 and 10 pages. Internal retrieval stages are unavailable; the trace contains observed native-to-page ranks.`,
          "",
          `| Mode | ${PDF_METRIC_LABELS.map(([label]) => label).join(" | ")} |`,
          `| --- | ${PDF_METRICS.map(() => "---:").join(" | ")} |`,
        );
        const reviews = [];
        for (const mode of ["fts", "vector", "hybrid"]) {
          const row = result.rows.find(
            (item) => item.suite === suite && item.mode === mode,
          );
          lines.push(
            `| ${mode} | ${PDF_METRICS.map((metric) => comparisonCell(row?.metrics?.[metric])).join(" | ")} |`,
          );
          const review = row?.review_diagnostic;
          if (review)
            reviews.push({
              mode,
              official: comparisonCell(row.metrics.page_recall_at_10),
              reviewed: comparisonCell({
                baseline: review.baseline.page_recall_at_10,
                candidate: review.candidate.page_recall_at_10,
              }),
            });
        }
        if (reviews.length === MODES.length)
          lines.push(...markdownPdfReview(corpus.queries, reviews));
        continue;
      }
      const qa = suite === "sweqa" && hasQa;
      const pilotQa = result.rows.some(
        (row) => row.suite === suite && row.entity_diagnostic,
      );
      const disputes = pilotDisputes(suite, result.pilot_qa_gold?.[suite]?.id);
      lines.push(
        "",
        `### ${title}`,
        "",
        ...(disputes?.excluded.length
          ? [
              `${PILOT_SUITES[suite].taskCount} queries run. ${disputes.eligible} are eligible for File and Entity means after excluding disputed queries ${disputes.excluded.map((n) => `#${n}`).join(", ")}.`,
              "",
            ]
          : []),
        ...(suite === "aacr" && result.aacr_scope
          ? [
              `${result.aacr_scope.run_queries} queries run per mode. The semantic means cover ${result.aacr_scope.semantic_queries} queries. Exact-lookup scores are reported separately.`,
              "",
            ]
          : []),
        indexCountComparison(result.index_counts?.[suite]),
        "",
        indexSettingsComparisonMarkdown(
          result.index_settings?.[suite],
          result.rows.find((row) => row.suite === suite)?.model,
        ),
        "",
        qa
          ? "**Diagnostic QA results.** Entity hits require Gold containment in the returned Entity, independently of preview. Cells show percentages. N/A means unscored or missing QA data."
          : pilotQa
            ? "**Diagnostic Entity results.** File metrics require exact relative paths. Entity metrics use verified source spans and may cover fewer questions. N/A means unscored."
            : "Original File metrics. File Recall and Entity evaluation data are not provided for this run and are shown as N/A.",
        "",
        `| Mode | Level | ${QA_ENTITY_METRICS.map(([label]) => label).join(" | ")} |`,
        `| --- | --- | ${QA_ENTITY_METRICS.map(() => "---:").join(" | ")} |`,
      );
      for (const mode of ["fts", "vector", "hybrid"]) {
        const row = result.rows.find(
          (item) => item.suite === suite && item.mode === mode,
        );
        for (const [level, label] of [
          ["file", "File"],
          ["entity", "Entity"],
        ]) {
          const scores = QA_ENTITY_METRICS.map(([, metric]) =>
            qa || (pilotQa && level === "entity")
              ? qaComparisonCell(row?.[`${level}_diagnostic`], level, metric)
              : level === "file"
                ? comparisonCell(
                    row?.metrics?.[fileMetrics[metric] ?? `file_${metric}`],
                  )
                : "N/A",
          );
          lines.push(`| ${mode} | ${label} | ${scores.join(" | ")} |`);
        }
      }
      if (suite === "aacr" && result.aacr_scope) {
        lines.push(
          "",
          "#### Exact-lookup controls",
          "",
          "| Query | Mode | Baseline File Recall@10 | Candidate File Recall@10 | Baseline Entity Recall@10 | Candidate Entity Recall@10 |",
          "| --- | --- | ---: | ---: | ---: | ---: |",
        );
        for (const row of result.rows.filter((row) => row.suite === "aacr"))
          for (const { task_id, baseline, candidate } of [
            row.lookup_control,
            ...(row.additional_lookup_controls ?? []),
          ]) {
            const scores = [
              baseline.file_recall_at_10,
              candidate.file_recall_at_10,
              baseline.entity_recall_at_10,
              candidate.entity_recall_at_10,
            ];
            lines.push(
              `| ${task_id} | ${row.mode} | ${scores.map(scoreCell).join(" | ")} |`,
            );
          }
      }
    }
    lines.push(
      "",
      "QA metrics weight each scored question equally. Legacy SWE-QA20 File nDCG averages repositories. The Quarry and DuRetrieval suite reports retain the published-label scores for comparison. Quality scores are report-only.",
    );
  }
  if (result.errors.length)
    lines.push(
      "",
      "No complete comparison is available. Missing or invalid results are not zero scores.",
      "",
      ...result.errors.map(
        (error) =>
          `- ${String(error)
            .replaceAll("|", "\\|")
            .replace(/[\r\n]+/g, " ")}`,
      ),
    );
  if (traceUrl) lines.push("", `[Download stage trace (HTML)](${traceUrl})`);
  if (result.run_url)
    lines.push("", `[Full reports and per-call evidence](${result.run_url})`);
  return `${lines.join("\n")}\n`;
}

export async function readComparisonInput(directory) {
  const json = async (path) => JSON.parse(await readFile(path, "utf8"));
  const summary = await json(join(directory, "summary.json"));
  const names = [
    "zg",
    ...PILOT_NAMES,
    ...(summary.schema_version >= 2 ? ["pdf"] : []),
  ];
  return {
    summary,
    reports: Object.fromEntries(
      await Promise.all(
        names.map(async (name) => [
          name,
          await json(join(directory, "reports", `${name}.json`)),
        ]),
      ),
    ),
    traces: Object.fromEntries(
      await Promise.all(
        names.map(async (name) => {
          try {
            return [
              name,
              await json(
                join(directory, "reports", `${name}-gold-stages.json`),
              ),
            ];
          } catch (error) {
            return [
              name,
              error.code === "ENOENT" ? null : { error: error.message },
            ];
          }
        }),
      ),
    ),
  };
}

export async function main(args = process.argv.slice(2)) {
  const { values } = parseArgs({
    args,
    options: Object.fromEntries(
      ["baseline", "candidate", "output"].map((key) => [
        key,
        { type: "string" },
      ]),
    ),
  });
  assert.ok(values.baseline && values.candidate && values.output);
  const env = process.env;
  const metadata = {
    baseline: identity(
      env.RETRIEVAL_BASELINE_REPOSITORY,
      env.RETRIEVAL_BASELINE_COMMIT,
    ),
    candidate: identity(
      env.RETRIEVAL_CANDIDATE_REPOSITORY,
      env.RETRIEVAL_CANDIDATE_COMMIT,
    ),
    server_url: env.GITHUB_SERVER_URL ?? "https://github.com",
    run_url: env.GITHUB_RUN_ID
      ? `${env.GITHUB_SERVER_URL}/${env.GITHUB_REPOSITORY}/actions/runs/${env.GITHUB_RUN_ID}`
      : null,
  };
  let result;
  let baseline;
  let candidate;
  try {
    for (const side of ["baseline", "candidate"]) checkIdentity(metadata[side]);
    const jobs = JSON.parse(env.RETRIEVAL_COMPARISON_JOBS ?? "{}");
    if (Object.keys(jobs).length)
      for (const side of ["baseline", "candidate"])
        assert.equal(
          jobs[side]?.result,
          "success",
          `${side}: benchmark job failed or was cancelled`,
        );
    [baseline, candidate] = await Promise.all([
      readComparisonInput(values.baseline),
      readComparisonInput(values.candidate),
    ]);
    result = await compareRuns(baseline, candidate, metadata);
  } catch (error) {
    // Rejected bundles must not be displayed under the requested commit IDs.
    baseline = undefined;
    candidate = undefined;
    result = {
      schema_version: 3,
      kind: "retrieval-version-comparison",
      status: "failed",
      ...metadata,
      rows: [],
      errors: [error.message],
    };
  }
  await mkdir(resolve(values.output), { recursive: true });
  await writeFile(
    join(values.output, "summary.json"),
    `${JSON.stringify(result, null, 2)}\n`,
  );
  const trace = await buildTraceData({
    baseline,
    candidate,
    metadata: {
      ...metadata,
      ...(result.status !== "success"
        ? {
            note: "Comparison incomplete. Missing or invalid evidence is shown as N/A.",
          }
        : {}),
    },
  });
  await writeFile(
    join(values.output, "retrieval-trace.html"),
    await renderGoldTrace(trace),
  );
  await writeFile(
    join(values.output, "summary.md"),
    markdownVersionComparison(result, {
      traceUrl: metadata.run_url
        ? `${metadata.run_url}#artifacts`
        : "retrieval-trace.html",
    }),
  );
  if (result.status !== "success") process.exitCode = 1;
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
)
  await main();
