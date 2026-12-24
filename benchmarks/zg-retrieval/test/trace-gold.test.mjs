import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { objectHash } from "../core/io.mjs";
import {
  LEGACY_PILOT_QA_SCORING,
  PILOT_QA_SCORING,
} from "../expansion/config.mjs";
import { loadPilot } from "../expansion/datasets.mjs";
import { pilotStageCalls } from "../expansion/run.mjs";
import { summarizeGoldStages } from "../metrics/gold-stages.mjs";
import {
  goldStageSummary,
  goldStagesMarkdown,
  writeGoldStages,
} from "../reports/gold-stages.mjs";
import { buildTraceData } from "../reports/trace-data.mjs";

const { gold, lock, modes } = await loadPilot("quarry");

function fixture(legacy = false) {
  const tasks = legacy ? gold.originalTasks : gold.tasks;
  const report = {
    schema_version: legacy ? 3 : 4,
    qa_gold: legacy ? gold.originalIdentity : gold.identity,
    qa_scoring: legacy
      ? LEGACY_PILOT_QA_SCORING.quarry
      : PILOT_QA_SCORING.quarry,
    gold_stage_source_offsets: {},
    rows: lock.tasks.flatMap(({ id, query }) =>
      modes.map((mode) => ({
        task_id: id,
        mode,
        query,
        dispute: tasks[id].dispute,
        group_integrity: "verified",
        calls: [1, 2, 3, 4, 5].map((repetition) => ({
          repetition,
          status: "success",
          raw_sha256: objectHash([id, mode, repetition]),
        })),
      })),
    ),
  };
  const calls = pilotStageCalls(report, tasks, new Map());
  if (legacy) for (const call of calls) delete call.raw_sha256;
  report.gold_stages = legacy
    ? {
        ...summarizeGoldStages(calls),
        qa_scoring: report.qa_scoring,
        calls_sha256: objectHash(calls),
      }
    : goldStageSummary(calls, report);
  return {
    reports: { quarry: report },
    traces: { quarry: { summary: report.gold_stages, calls } },
  };
}

async function build(candidate, baseline) {
  const { suites } = await buildTraceData({ candidate, baseline });
  return suites.find(({ id }) => id === "quarry");
}

function unavailable(side) {
  assert.match(side.error, /Stage evidence unavailable/);
  assert.equal(side.summary, null);
  for (const task of side.tasks) {
    assert.deepEqual(task.groups, {});
    assert.deepEqual(task.variants, {});
  }
  assert.deepEqual(
    side.tasks
      .filter((t) => t.qualification === "unavailable")
      .map((t) => t.id),
    [lock.tasks[4].id, lock.tasks[18].id],
  );
}

test("stage evidence is bound to the Gold used for scoring each side", async (t) => {
  const directory = await mkdtemp(join(tmpdir(), "zg-trace-gold-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const current = fixture();
  const report = current.reports.quarry;
  report.gold_stages = await writeGoldStages(
    directory,
    current.traces.quarry.calls,
    report,
  );
  current.traces.quarry = JSON.parse(
    await readFile(join(directory, "gold-stages.json")),
  );
  assert.deepEqual(current.traces.quarry.summary.qa_gold, report.qa_gold);
  assert.deepEqual(current.traces.quarry.summary.qa_scoring, report.qa_scoring);
  assert.deepEqual(current.traces.quarry.summary, report.gold_stages);
  assert.equal(
    current.traces.quarry.calls[0].raw_sha256,
    report.rows[0].calls[0].raw_sha256,
  );
  const older = fixture(true);
  const { baseline, candidate } = await build(current, older);
  for (const [side, calls, count] of [
    [baseline, 100, 107],
    [candidate, 90, 102],
  ]) {
    assert.equal(side.error, undefined);
    const groups = side.summary.groups.filter(
      ({ level }) => level === "entity",
    );
    assert.equal(groups.length, 3);
    for (const group of groups) {
      assert.equal(group.calls, calls);
      assert.equal(group.targets, count);
    }
    assert.equal(side.tasks[4].variants.hybrid.length, 5);
  }
  // A re-score can leave the original run's sidecar on disk.
  current.traces = older.traces;
  delete report.gold_stages;
  unavailable((await build(current)).candidate);
  assert.equal(report.rows.filter((row) => row.dispute).length, 6);
});

test("trace rejects changes to eligibility, targets, repetitions or Gold hash even with a consistent summary", async () => {
  for (const mutate of [
    (calls) => {
      for (const c of calls) c.qualification = "diagnostic";
    },
    (calls) => {
      for (const c of calls) c.targets[0].id = "changed";
    },
    (calls) => {
      calls[0].targets[0].path = "wrong.go";
    },
    (calls) => {
      calls[0].repetition = 6;
    },
    (calls) => {
      calls.splice(0, 5);
    },
    (_, identity) => {
      identity.sha256 = "0".repeat(64);
    },
  ]) {
    const side = fixture();
    const trace = side.traces.quarry;
    const identity = { ...gold.identity };
    mutate(trace.calls, identity);
    trace.summary = goldStageSummary(trace.calls, {
      ...side.reports.quarry,
      qa_gold: identity,
    });
    delete side.reports.quarry.gold_stages;
    unavailable((await build(side)).candidate);
  }
});

test("same-Gold traces belong to the exact responses, including early repetitions", async () => {
  const side = fixture();
  const report = side.reports.quarry;
  const cached = report.gold_stages;
  delete report.gold_stages;
  report.rows.reverse();
  assert.equal((await build(side)).candidate.error, undefined);

  // Different response, identical Gold, targets, final repetition and coverage.
  const other = structuredClone(side);
  other.reports.quarry.rows[0].calls[0].raw_sha256 = "f".repeat(64);
  const { baseline, candidate } = await build(other, side);
  assert.equal(baseline.error, undefined);
  unavailable(candidate);
  other.reports.quarry.gold_stages = cached;
  unavailable((await build(other)).candidate);
  delete other.traces;
  unavailable((await build(other)).candidate);
  assert.match(goldStagesMarkdown(other.reports.quarry).join("\n"), /N\/A/);

  const trace = side.traces.quarry;
  const [first, second] = trace.calls;
  [first.raw_sha256, second.raw_sha256] = [second.raw_sha256, first.raw_sha256];
  unavailable((await build(side)).candidate);
});

test("unbound traces cannot be attached to a rescore without its original cache", async () => {
  const side = fixture();
  delete side.reports.quarry.gold_stages;
  const trace = side.traces.quarry;
  delete trace.summary.responses_sha256;
  unavailable((await build(side)).candidate);
  const legacy = fixture(true);
  delete legacy.reports.quarry.gold_stages;
  assert.match(
    (await build(legacy)).candidate.error,
    /Missing stage response hashes/,
  );
});

test("a missing call can have a placeholder but cannot claim observed coverage", async () => {
  const side = fixture();
  const report = side.reports.quarry;
  const trace = side.traces.quarry;
  report.rows[0].calls.shift();
  trace.calls = pilotStageCalls(report, gold.tasks, new Map());
  trace.summary = goldStageSummary(trace.calls, report);
  delete report.gold_stages;
  assert.equal((await build(side)).candidate.error, undefined);
  const target = trace.calls[0].targets[0];
  target.coverage.actual_top10 = true;
  trace.summary = goldStageSummary(trace.calls, report);
  unavailable((await build(side)).candidate);
  target.coverage.actual_top10 = null;
  target.ranks.selected = 1;
  trace.summary = goldStageSummary(trace.calls, report);
  unavailable((await build(side)).candidate);
  target.ranks.selected = "unobserved";
  trace.calls[0].state = "observed";
  trace.summary = goldStageSummary(trace.calls, report);
  unavailable((await build(side)).candidate);
});

test("cached pilot stage summaries require matching Gold without a sidecar", async () => {
  const side = fixture();
  const report = side.reports.quarry;
  delete side.traces;
  assert.deepEqual((await build(side)).candidate.summary, report.gold_stages);
  assert.match(goldStagesMarkdown(report).join("\n"), /Gold covered by index/);
  report.gold_stages = fixture(true).reports.quarry.gold_stages;
  unavailable((await build(side)).candidate);
  const markdown = goldStagesMarkdown(report).join("\n");
  assert.match(markdown, /N\/A/);
  assert.doesNotMatch(markdown, /Gold covered by index/);
});
