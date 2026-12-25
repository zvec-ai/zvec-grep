import assert from "node:assert/strict";
import { join } from "node:path";
import { objectHash, writeJson } from "../core/io.mjs";
import { GOLD_STAGES, summarizeGoldStages } from "../metrics/gold-stages.mjs";

const REPORT_ROWS = GOLD_STAGES.filter(({ label }) => label).map(
  ({ id, label }) => [id, label],
);
const MODES = ["fts", "vector", "hybrid"];
const LEVELS = ["file", "entity"];
const QUALIFICATIONS = ["formal", "diagnostic"];

const countWithin = (count, maximum = Number.MAX_SAFE_INTEGER) =>
  Number.isSafeInteger(count) && count >= 0 && count <= maximum;
const meanWithin = (count, maximum) =>
  Number.isFinite(count) && count >= 0 && count <= maximum + 1e-9;
const displayCount = (count) => Number(count.toFixed(6));

// Shard order can change on replay. Bind each response to its own position.
export function stageResponseHash(calls) {
  const inputs = [];
  for (const { task_id, mode, repetition, raw_sha256, state } of calls) {
    // The runner pads missing calls with unobserved stage records.
    if (state === "unobserved" && raw_sha256 === undefined) continue;
    if (typeof raw_sha256 !== "string" || !/^[a-f0-9]{64}$/.test(raw_sha256))
      return null;
    inputs.push(JSON.stringify([task_id, mode, repetition, raw_sha256]));
  }
  return inputs.length ? objectHash(inputs.sort()) : null;
}

function reportResponseHash(report) {
  // SWE-QA hashes all repetitions before compacting the observations.
  if (report.tasks) return report.responses_sha256;
  return stageResponseHash(
    report.rows.flatMap(({ task_id, mode, calls }) =>
      calls.map(({ repetition, raw_sha256 }) => ({
        task_id,
        mode,
        repetition,
        raw_sha256,
      })),
    ),
  );
}

// Validate coverage before rendering stage reports.
export function validateGoldStageSummary(summary, report) {
  assert.equal(
    summary?.version,
    2,
    "Unsupported Gold stage summary; rebuild from per-call evidence",
  );
  assert.ok(report.qa_scoring, "Missing report scoring rules");
  assert.deepEqual(
    summary.qa_scoring,
    report.qa_scoring,
    "Missing or mismatched stage scoring rules",
  );
  assert.match(
    summary.calls_sha256,
    /^[a-f0-9]{64}$/,
    "Missing stage call hash",
  );
  // Earlier summaries bound the scoring rules and calls but not the Gold
  // or raw responses. Schema 4 pilots always require both identities.
  if (
    report.schema_version === 4 ||
    report.responses_sha256 !== undefined ||
    summary.qa_gold !== undefined ||
    summary.responses_sha256 !== undefined
  ) {
    assert.ok(report.qa_gold, "Missing report Gold identity");
    assert.deepEqual(
      summary.qa_gold,
      report.qa_gold,
      "Stage Gold identity missing or different from the report",
    );
    const expected = reportResponseHash(report);
    assert.match(expected, /^[a-f0-9]{64}$/, "Missing report response hashes");
    assert.ok(
      summary.responses_sha256 === expected,
      "Stage responses differ from the report",
    );
  }
  const { calls, observed_calls, invalid_calls, groups } = summary;
  assert.ok(countWithin(calls), "Invalid Gold stage call count");
  assert.ok(
    countWithin(observed_calls, calls),
    "Invalid observed Gold stage call count",
  );
  assert.ok(
    countWithin(invalid_calls, calls - observed_calls),
    "Invalid failed Gold stage call count",
  );
  assert.ok(
    Array.isArray(groups) && groups.length <= 12,
    "Invalid Gold stage groups",
  );
  const seen = new Set();
  const validated = groups.map(
    ({ qualification, level, mode, targets, stages }) => {
      assert.ok(
        QUALIFICATIONS.includes(qualification) &&
          LEVELS.includes(level) &&
          MODES.includes(mode),
        "Invalid Gold stage group",
      );
      const group = `${qualification}/${level}/${mode}`;
      assert.ok(!seen.has(group), "Duplicate Gold stage group");
      seen.add(group);
      assert.ok(countWithin(targets), "Invalid Gold stage target count");
      const coverage = {};
      for (const [key] of REPORT_ROWS) {
        if (
          (key === "fts" && mode === "vector") ||
          (key === "vector" && mode === "fts")
        )
          continue;
        const { covered, unknown } = stages?.[key] ?? {};
        assert.ok(
          meanWithin(covered, targets) &&
            meanWithin(unknown, targets - covered),
          "Invalid Gold stage coverage",
        );
        coverage[key] = { covered, unknown };
      }
      return { qualification, level, mode, targets, stages: coverage };
    },
  );
  return {
    version: 2,
    calls,
    observed_calls,
    invalid_calls,
    groups: validated,
  };
}

export function goldStageSummary(calls, report) {
  return {
    ...summarizeGoldStages(calls),
    qa_scoring: report.qa_scoring,
    qa_gold: report.qa_gold,
    responses_sha256: stageResponseHash(calls),
    // Different per-task traces can produce the same aggregate counts.
    calls_sha256: objectHash(calls),
  };
}

export async function writeGoldStages(directory, calls, report) {
  const summary = goldStageSummary(calls, report);
  await writeJson(join(directory, "gold-stages.json"), { summary, calls });
  return summary;
}

function stageCell(group, key) {
  const entry = group?.stages[key];
  if (!entry) return "—";
  const { covered, unknown } = entry;
  if (unknown === group.targets) return "N/A";
  const value = `${displayCount(covered)}/${group.targets}`;
  return unknown ? `${value} (${displayCount(unknown)} unknown)` : value;
}

export function goldStageCaptureWarning(summary) {
  if (!summary || summary.observed_calls === summary.calls) return null;
  const { calls, observed_calls, invalid_calls } = summary;
  const unobserved = calls - observed_calls - invalid_calls;
  return `⚠️ Stage capture incomplete: **${observed_calls}/${calls}** verified, **${invalid_calls}** invalid, **${unobserved}** unobserved. Unverified stage coverage is unknown. Retrieval quality results are reported separately.`;
}

export function goldStagesMarkdown(report) {
  const summary = report.gold_stages;
  if (!summary) return [];
  try {
    validateGoldStageSummary(summary, report);
  } catch {
    return [
      "",
      "### Gold coverage by retrieval stage",
      "",
      "N/A — The stage summary is invalid or belongs to different scoring rules, Gold or responses.",
      "",
    ];
  }
  const captureWarning = goldStageCaptureWarning(summary);
  const lines = [
    "",
    "### Gold coverage by retrieval stage",
    "",
    ...(captureWarning ? [captureWarning, ""] : []),
  ];
  for (const qualification of QUALIFICATIONS) {
    for (const level of LEVELS) {
      const groups = summary.groups.filter(
        (group) =>
          group.qualification === qualification && group.level === level,
      );
      if (!groups.length) continue;
      lines.push(
        `#### ${level === "file" ? "File" : "Entity"} Gold (${qualification})`,
        "",
        "| Stage | FTS | Vector | Hybrid |",
        "| --- | ---: | ---: | ---: |",
      );
      for (const [key, name] of REPORT_ROWS) {
        const cells = MODES.map((mode) => {
          const group = groups.find((item) => item.mode === mode);
          return stageCell(group, key);
        });
        lines.push(`| ${name} | ${cells.join(" | ")} |`);
      }
      lines.push("");
    }
  }
  return lines;
}
