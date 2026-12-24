import assert from "node:assert/strict";
import test from "node:test";
import { buildCombined } from "../expansion/combined.mjs";
import { loadPilot, targetsForTask } from "../expansion/datasets.mjs";
import {
  LEGACY_PILOT_QA_SCORING,
  PILOT_PROTOCOL,
  PILOT_QA_SCORING,
} from "../expansion/config.mjs";
import { summarizePilotEntity } from "../expansion/gold.mjs";
import {
  additionalPilotScores,
  markdownPilotReport,
  summarizePilotBreakdown,
  summarizePilotRows,
} from "../expansion/run.mjs";
import { scoreFileRetrieval } from "../metrics/files.mjs";
import { scoreNdcg } from "../metrics/ndcg.mjs";
import { summarizeRepeatedQuality } from "../metrics/repetitions.mjs";
import { buildTraceData } from "../reports/trace-data.mjs";

const candidateCommit = "a".repeat(40);

async function fixture(name, reviewedGoldId) {
  const pilot = await loadPilot(name, { reviewedGoldId });
  const { lock, gold, modes } = pilot;
  const rows = lock.tasks.flatMap((task) =>
    modes.map((mode) => {
      const targets = targetsForTask(pilot, task);
      const entry = gold.tasks[task.id];
      // Only disputed questions have an exact-path hit at rank one.
      const items = entry.dispute
        ? [
            {
              rank: 1,
              path: targets[0].path,
              range: { kind: "text", start_line: 1, end_line: 2 },
              matched_by: null,
            },
          ]
        : [];
      if (name === "quarry" && task === lock.tasks[0] && mode === "hybrid") {
        // A basename only hits the legacy File scorer. Missing line numbers at
        // rank two leave Entity Recall@10 unknown while Hit@1 is known.
        const { path } = entry.targets[0];
        items.push(
          {
            rank: 1,
            path: path.split("/").at(-1),
            range: { kind: "file" },
            matched_by: null,
          },
          {
            rank: 2,
            path,
            range: { kind: "file" },
            matched_by: null,
          },
        );
      }
      const calls = [1, 2, 3, 4, 5].map((repetition) => ({
        repetition,
        status: "success",
        latency_ms: 1,
        items,
        visible_output_bytes: repetition * 20 * 1024,
      }));
      return {
        task_id: task.id,
        query: task.query,
        mode,
        targets,
        calls,
        items,
        status: "success",
        ...(entry.dispute ? { dispute: entry.dispute } : {}),
        output_bytes: calls[4].visible_output_bytes,
        group_integrity: "verified",
        file: scoreFileRetrieval(items, targets, { exactPaths: true }),
        ndcg: scoreNdcg(items, targets, { exactPaths: true }),
        quality_mean: summarizeRepeatedQuality(calls, targets, {
          includeFileRecall: true,
          exactPaths: true,
        }),
        qa_quality_mean: summarizePilotEntity(calls, entry, name),
        ...additionalPilotScores(pilot, task, calls),
      };
    }),
  );
  return {
    schema_version: 4,
    quality_aggregation: "mean_of_five",
    protocol: PILOT_PROTOCOL,
    preview: "full",
    qa_gold: gold.identity,
    original_qa_gold: gold.originalIdentity,
    qa_scoring: PILOT_QA_SCORING[name],
    suite: lock.suite,
    model: pilot.model,
    candidate_commit: candidateCommit,
    status: "success",
    failures: [],
    rows,
    summary: summarizePilotRows(rows, modes, lock.tasks.length),
    breakdown: summarizePilotBreakdown(pilot, rows),
  };
}

test("schema 3 and 4 keep distinct File rules even with identical BEIR Gold", async () => {
  const report = await fixture("beir");
  const check = async () =>
    (await buildCombined({ beir: report, candidateCommit })).pilots.beir;
  assert.equal((await check()).status, "success");
  report.schema_version = 3;
  assert.match((await check()).error, /scoring rules changed/);
  report.qa_scoring = LEGACY_PILOT_QA_SCORING.beir;
  assert.equal((await check()).status, "success");
});

test("Quarry v2 reports retain their original scoring and cannot be relabeled as v3", async () => {
  const report = await fixture("quarry", "quarry20-entity-v2");
  assert.match(markdownPilotReport(report), /quarry20-entity-v2/);
  const check = async () =>
    (await buildCombined({ quarry: report, candidateCommit })).pilots.quarry;
  assert.equal((await check()).status, "success");
  report.qa_gold.sha256 = "0".repeat(64);
  assert.match((await check()).error, /Pilot Gold changed/);
  report.qa_gold = (await loadPilot("quarry")).gold.identity;
  assert.match((await check()).error, /QA scores differ from Gold/);
});

test("Quarry runs all 20 questions and excludes disputes only in reviewed means", async () => {
  const report = await fixture("quarry");
  const check = async () =>
    (await buildCombined({ quarry: report, candidateCommit })).pilots.quarry;
  const result = await check();
  assert.equal(result.status, "success", result.error);
  for (const row of report.summary) {
    assert.equal(row.completed, 20);
    assert.equal(row.qa_retrieval.planned_tasks, 18);
    assert.equal(row.measurements.output_bytes_mean, 100 * 1024);
    const { file, entity } = row.qa_retrieval.diagnostic;
    assert.equal(file.metric_task_counts.hit_at_1, 18);
    assert.equal(entity.metric_task_counts.hit_at_1, 18);
    assert.equal(
      entity.metric_task_counts.recall_at_10,
      row.mode === "hybrid" ? 17 : 18,
    );
    assert.equal(row.metrics.file_hit_at_1, 0);
    assert.equal(
      row.original.metrics.file_hit_at_1,
      row.mode === "hybrid" ? 0.15 : 0.1,
    );
    assert.equal(row.original.qa_retrieval.planned_tasks, 20);
  }
  const markdown = markdownPilotReport(report);
  assert.match(markdown, /quarry20-entity-v3/);
  assert.match(markdown, /Disputed \(excluded\)/);
  // The only C query was completed but excluded from quality metrics.
  assert.ok(
    markdown.includes(
      "| C | zg-hybrid | 1/1 | 1/1 | N/A | N/A | N/A | N/A | N/A | 100.00 |",
    ),
  );
  assert.doesNotMatch(markdown, /Queries scored/);
  assert.match(
    markdown,
    /zg-hybrid \| Published \| 15\.00% \| 0\.00% \| 0\.00% \|/,
  );
  assert.match(
    markdown,
    /zg-hybrid \| Reviewed \| 0\.00% \| 0\.00% \| 0\.00% \|/,
  );
  const row = report.rows.find((row) => row.dispute);
  const { suites } = await buildTraceData({
    candidate: { reports: { quarry: report } },
  });
  const tasks = suites.find((suite) => suite.id === "quarry").candidate.tasks;
  assert.equal(
    tasks.filter((t) => t.qualification === "diagnostic").length,
    18,
  );
  assert.equal(
    tasks.find((t) => t.id === row.task_id).excludedReason,
    row.dispute,
  );
  delete row.calls[0].visible_output_bytes;
  assert.match((await check()).error, /Missing MCP byte count/);
  row.calls[0].visible_output_bytes = 20 * 1024;
  delete row.dispute;
  assert.match((await check()).error, /Changed dispute/);
});

test("combined report rechecks corrected, historical and support scores", async () => {
  const report = await fixture("duretrieval");
  const check = async () =>
    (await buildCombined({ duretrieval: report, candidateCommit })).pilots
      .duretrieval;
  const result = await check();
  assert.equal(result.status, "success", result.error);
  const row = report.rows.find((row) => row.evidence_roles);
  for (const key of ["original", "evidence_roles"]) {
    const saved = row[key];
    delete row[key];
    assert.match((await check()).error, new RegExp("Changed " + key));
    row[key] = saved;
  }
  delete report.original_qa_gold;
  assert.match((await check()).error, /Original pilot Gold changed/);
});
