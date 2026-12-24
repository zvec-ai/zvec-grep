import assert from "node:assert/strict";
import { isDeepStrictEqual } from "node:util";
import { loadSuite, QA_SCORING } from "../core/suite.mjs";
import {
  LEGACY_PILOT_QA_SCORING,
  PILOT_NAMES,
  PILOT_QA_SCORING,
  PILOT_SUITES,
} from "../expansion/config.mjs";
import { loadPilot } from "../expansion/datasets.mjs";
import { pilotQaTargets } from "../expansion/gold.mjs";
import { GOLD_STAGES, summarizeGoldStages } from "../metrics/gold-stages.mjs";
import { goldStageSummary, validateGoldStageSummary } from "./gold-stages.mjs";
import { validatePdfReport } from "./pdf.mjs";
import { getPdfProfile } from "../pdf/hr/profiles.mjs";

const MODES = ["fts", "vector", "hybrid"];

function validateCalls(calls, tasks, repetitions, pairs) {
  assert.ok(Array.isArray(calls), "Stage calls must be an array");
  const known = new Map(
    tasks.map(({ id, qualification }) => {
      const targets = new Map();
      for (const level of ["file", "entity"])
        for (const target of pairs[id][`${level}_targets`])
          targets.set(`${level}/${target.id}`, target);
      return [id, { qualification, targets }];
    }),
  );
  const groups = new Map();
  for (const call of calls) {
    const task = known.get(call.task_id);
    assert.ok(task, "Unknown stage task");
    assert.ok(MODES.includes(call.mode), "Unknown stage mode");
    assert.equal(
      call.qualification,
      task.qualification,
      "Stage qualification differs from the report",
    );
    assert.ok(
      ["observed", "unobserved", "index_unobserved", "invalid"].includes(
        call.state,
      ),
      "Unknown stage capture state",
    );
    const key = `${call.task_id}/${call.mode}`;
    const rows = groups.get(key) ?? [];
    rows.push(call.repetition);
    groups.set(key, rows);
    assert.ok(Array.isArray(call.targets), "Missing stage targets");
    assert.ok(
      call.targets.length === task.targets.size,
      `Stage targets for ${call.task_id} differ from Gold (${call.targets.length} recorded, ${task.targets.size} expected).`,
    );
    const ids = new Set();
    for (const target of call.targets) {
      assert.ok(
        ["file", "entity"].includes(target.level),
        "Invalid target level",
      );
      assert.ok(
        typeof target.id === "string" && target.id,
        "Missing target ID",
      );
      const id = `${target.level}/${target.id}`;
      assert.ok(!ids.has(id), "Duplicate stage target");
      ids.add(id);
      const expected = task.targets.get(id);
      assert.ok(
        expected &&
          expected.path === target.path &&
          expected.symbol === target.symbol,
        "Stage target differs from Gold",
      );
      for (const { id: stage } of GOLD_STAGES) {
        if (
          (stage === "fts" && call.mode === "vector") ||
          (stage === "vector" && call.mode === "fts")
        )
          continue;
        const covered = target.coverage?.[stage];
        assert.ok(
          covered === null ||
            (call.state === "observed" && typeof covered === "boolean"),
          "Missing or invalid stage coverage",
        );
      }
      if (call.state !== "observed")
        assert.ok(
          Object.values(target.ranks ?? {}).every(
            (rank) => rank === "unobserved",
          ),
          "Unobserved call has stage ranks",
        );
    }
  }
  const expected = Array.from({ length: repetitions }, (_, index) => index + 1);
  for (const task of tasks)
    for (const mode of MODES)
      assert.ok(
        groups.has(`${task.id}/${mode}`),
        "Incomplete stage task/mode matrix",
      );
  for (const rows of groups.values())
    assert.deepEqual(
      rows.sort((a, b) => a - b),
      expected,
      "Incomplete or duplicate stage repetitions",
    );
}

async function buildSide(
  side,
  { name, tasks: definitions, gold },
  repetitions,
) {
  const tasks = definitions.map((task) => ({
    ...task,
    variants: {},
    groups: {},
  }));
  try {
    const report =
      side?.reports?.[name] ??
      (name === "zg"
        ? side?.summary?.sweqa
        : side?.summary?.pilots?.[name]?.report);
    for (const row of report?.[name === "zg" ? "tasks" : "rows"] ?? []) {
      const task = tasks.find(({ id }) => id === row.task_id);
      assert.ok(task, "Unknown report task");
      const query = name === "zg" ? row.request?.arguments?.query : row.query;
      if (query !== undefined)
        assert.equal(
          query,
          task.query,
          "Report query differs from original query",
        );
      if (row.corpus_id) task.corpus = row.corpus_id;
      if (row.dispute) {
        task.qualification = "unavailable";
        task.excludedReason = row.dispute;
      }
    }
    const trace = side?.traces?.[name];
    const cached = report?.gold_stages;
    if (!trace && !cached) return { summary: null, tasks };
    assert.ok(report?.qa_gold, "Missing report Gold identity");
    const scoring =
      report.schema_version === 3 ? LEGACY_PILOT_QA_SCORING : PILOT_QA_SCORING;
    assert.deepEqual(
      report.qa_scoring,
      name === "zg" ? QA_SCORING : scoring[name],
      "Unsupported report scoring rules",
    );
    if (name !== "zg") {
      if (report.schema_version === 3 && gold.originalTasks)
        gold = { identity: gold.originalIdentity, tasks: gold.originalTasks };
      else if (
        report.schema_version === 4 &&
        report.qa_gold.id !== gold.identity.id
      )
        gold = (await loadPilot(name, { reviewedGoldId: report.qa_gold.id }))
          .gold;
    }
    assert.deepEqual(
      report.qa_gold,
      gold.identity,
      "Report Gold differs from pinned Gold",
    );
    const pairs =
      name === "zg"
        ? gold.tasks
        : Object.fromEntries(
            tasks.map(({ id, excludedReason }) => {
              const entry = gold.tasks[id];
              assert.equal(
                excludedReason,
                entry.dispute,
                "Report exclusions differ from Gold",
              );
              return [id, pilotQaTargets(entry)];
            }),
          );
    const summary = trace ? trace.summary : cached;
    validateGoldStageSummary(summary, report);
    if (!trace) return { summary, tasks };
    if (cached)
      assert.ok(
        isDeepStrictEqual(summary, cached),
        "Stage summary differs from the main report",
      );
    validateCalls(trace.calls, tasks, repetitions, pairs);
    const rebuilt = goldStageSummary(trace.calls, report);
    if (summary.responses_sha256 === undefined) {
      // Older traces require the report's original summary and call hash.
      assert.ok(cached, "Missing stage response hashes");
      delete rebuilt.qa_gold;
      delete rebuilt.responses_sha256;
    }
    assert.ok(
      isDeepStrictEqual(rebuilt, summary),
      "Cached stage summary differs from per-call evidence",
    );
    for (const task of tasks) {
      const calls = trace.calls.filter(({ task_id }) => task_id === task.id);
      if (task.qualification === "unavailable")
        task.excludedReason ??= "Gold is not eligible for aggregate coverage.";
      // Ineligible questions retain their own trace without entering suite totals.
      const groups = summarizeGoldStages(
        calls.map((call) => ({ ...call, qualification: "diagnostic" })),
      ).groups;
      for (const group of groups) {
        task.groups[group.mode] ??= {};
        task.groups[group.mode][group.level] = group;
      }
      for (const call of calls.sort((a, b) => a.repetition - b.repetition)) {
        task.variants[call.mode] ??= [];
        task.variants[call.mode].push({
          repetitions: [call.repetition],
          state: call.state,
          error: call.error,
          sizes: call.sizes,
          routes: call.routes,
          targets: call.targets,
        });
      }
    }
    return { summary, tasks };
  } catch (error) {
    // A diagnostic failure must not change retrieval quality or imply a miss.
    return {
      summary: null,
      tasks: tasks.map((task) => ({ ...task, variants: {}, groups: {} })),
      error: `Stage evidence unavailable: ${error.message}`,
    };
  }
}

function buildPdfSide(side, profile) {
  const tasks = (profile?.queries ?? []).map(({ id, query }) => ({
    id,
    query,
    corpus: "ViDoRe v3 HR",
    qualification: "diagnostic",
    variants: {},
    groups: {},
  }));
  const population = profile
    ? { profile: profile.name, corpus: profile.corpus }
    : {};
  try {
    const report = side?.reports?.pdf;
    if (!report)
      return {
        summary: null,
        ...population,
        tasks,
        error: "PDF report unavailable; retrieval quality is unknown.",
      };
    validatePdfReport(report);
    assert.equal(report.profile, profile?.name, "PDF trace profiles differ");
    const byId = new Map(tasks.map((task) => [task.id, task]));
    for (const row of report.rows)
      byId.get(row.task_id).variants[row.mode] = row.calls.map((call) => ({
        repetitions: [call.repetition],
        state: call.status,
        error: call.error ?? call.reason,
        metrics: call.metrics,
        gold: call.gold,
        pages: call.pages,
        ordered_page_ids: call.ordered_page_ids,
        file_first_hit_rank: call.file_first_hit_rank,
        evidence: call.evidence,
      }));
    return {
      summary: report.summary,
      ...population,
      repetitions: report.repetitions,
      tasks,
      projection_protocol: report.page_protocol.id,
      stage_capture: report.stage_capture,
    };
  } catch (error) {
    return {
      summary: null,
      ...population,
      tasks,
      error: `PDF evidence unavailable: ${error.message}`,
    };
  }
}

function buildPdfPair(baseline, candidate) {
  const reports = [baseline?.reports?.pdf, candidate?.reports?.pdf];
  const checked = reports.map((report) => {
    try {
      return validatePdfReport(report);
    } catch {
      return null;
    }
  });
  if (checked.every(Boolean)) {
    try {
      assert.deepEqual(
        { profile: checked[0].profile, inputs: checked[0].inputs },
        { profile: checked[1].profile, inputs: checked[1].inputs },
        "PDF trace profiles or input identities differ",
      );
    } catch (error) {
      const unavailable = () => ({
        summary: null,
        tasks: [],
        error: `PDF comparison unavailable: ${error.message}`,
      });
      return { baseline: unavailable(), candidate: unavailable() };
    }
  }
  // Missing/invalid evidence inherits only a trusted population, never zero scores.
  const known =
    checked.find(Boolean) ??
    reports.find((report) => ["small", "full"].includes(report?.profile));
  try {
    const profile = known ? getPdfProfile(known.profile) : null;
    return {
      baseline: buildPdfSide(baseline, profile),
      candidate: buildPdfSide(candidate, profile),
    };
  } catch (error) {
    const unavailable = () => ({
      summary: null,
      tasks: [],
      error: `PDF population unavailable: ${error.message}`,
    });
    return { baseline: unavailable(), candidate: unavailable() };
  }
}

export async function buildTraceData({ baseline, candidate, metadata = {} }) {
  const suite = await loadSuite();
  const definitions = [
    {
      name: "zg",
      id: "sweqa",
      label: "SWE-QA20",
      gold: { identity: suite.qa_gold, tasks: suite.qa_pairs },
      tasks: suite.lock.tasks.map((task) => {
        const pair = suite.qa_pairs[task.task_id];
        return {
          id: task.task_id,
          query: task.query,
          corpus: task.repository,
          qualification: pair.scoring_eligible
            ? "formal"
            : pair.diagnostic_eligible
              ? "diagnostic"
              : "unavailable",
        };
      }),
    },
    ...(await Promise.all(
      PILOT_NAMES.map(async (name) => {
        const pilot = await loadPilot(name);
        return {
          name,
          id: name,
          label: PILOT_SUITES[name].report.comparison,
          gold: pilot.gold,
          tasks: pilot.lock.tasks.map((task) => ({
            id: task.id,
            query: task.query,
            corpus: task.repository ?? task.dataset ?? name,
            qualification: "diagnostic",
          })),
        };
      }),
    )),
  ];
  return {
    meta: {
      ...metadata,
      limit: suite.protocol.limit,
      repetitions: suite.protocol.repetitions,
    },
    suites: [
      ...(await Promise.all(
        definitions.map(async (definition) => ({
          id: definition.id,
          label: definition.label,
          baseline: await buildSide(
            baseline,
            definition,
            suite.protocol.repetitions,
          ),
          candidate: await buildSide(
            candidate,
            definition,
            suite.protocol.repetitions,
          ),
        })),
      )),
      {
        id: "pdf",
        kind: "pdf",
        label: "ViDoRe v3 HR · PDF",
        ...buildPdfPair(baseline, candidate),
      },
    ],
  };
}
