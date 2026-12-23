import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { readJson } from "../core/io.mjs";
import { loadPilot } from "../expansion/datasets.mjs";
import { pilotQaTargets } from "../expansion/gold.mjs";
import { scoreGoldStages } from "../metrics/gold-stages.mjs";
import {
  goldStagesMarkdown,
  writeGoldStages,
} from "../reports/gold-stages.mjs";
import { buildTraceData } from "../reports/trace-data.mjs";

test("Quarry traces must match the main report, scoring rules and per-call evidence", async (t) => {
  const directory = await mkdtemp(join(tmpdir(), "zg-gold-stages-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const pilot = await loadPilot("quarry");
  const calls = [];
  for (const { id: taskId } of pilot.lock.tasks)
    for (const mode of ["fts", "vector", "hybrid"])
      for (let repetition = 1; repetition <= 5; repetition++)
        calls.push(
          scoreGoldStages({
            capture: null,
            items: [],
            mode,
            repetition,
            taskId,
            pair: pilotQaTargets(pilot.gold.tasks[taskId]),
            qualification: "diagnostic",
          }),
        );
  const scoring = pilot.config.qaScoring;
  const summary = await writeGoldStages(directory, calls, scoring);
  const evidence = await readJson(join(directory, "gold-stages.json"));
  const report = { qa_scoring: scoring, gold_stages: summary };
  const baseline = {
    reports: { quarry: report },
    traces: { quarry: evidence },
  };
  const compare = async (candidate) =>
    (await buildTraceData({ baseline, candidate })).suites.find(
      (s) => s.id === "quarry",
    );
  const cached = { summary: { pilots: { quarry: { report } } } };
  const result = await compare(cached);
  assert.deepEqual(evidence.summary.qa_scoring, scoring);
  assert.deepEqual(result.baseline.summary, summary, result.baseline.error);
  assert.deepEqual(result.candidate.summary, summary, result.candidate.error);
  assert.equal(result.baseline.tasks[0].variants.fts.length, 5);

  const legacy = {
    version: 2,
    entity_match: "contains",
    range: "source_bytes",
    evidence_sets: "any_complete_set",
  };
  assert.match(goldStagesMarkdown(summary, scoring).join("\n"), /Entity Gold/);
  assert.match(
    goldStagesMarkdown(summary, legacy).join("\n"),
    /N\/A — missing or mismatched/,
  );
  for (const change of [
    (side) => delete side.traces.quarry.summary,
    (side) => delete side.traces.quarry.summary.qa_scoring,
    (side) => {
      side.traces.quarry.summary.qa_scoring = legacy;
    },
    (side) => {
      side.reports.quarry.qa_scoring = legacy;
    },
    (side) => {
      side.reports.quarry.gold_stages.groups[0].targets++;
    },
    (side) => {
      side.traces.quarry.calls[0].error =
        "different evidence, identical totals";
    },
    (side) => {
      delete side.traces;
      delete side.reports.quarry.gold_stages.qa_scoring;
    },
  ]) {
    const side = structuredClone(baseline);
    change(side);
    const { candidate } = await compare(side);
    assert.equal(candidate.summary, null);
    assert.match(candidate.error, /Stage evidence unavailable/);
    assert.deepEqual(candidate.tasks[0].variants, {});
  }
});
