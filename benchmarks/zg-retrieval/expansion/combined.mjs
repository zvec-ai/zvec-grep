import assert from "node:assert/strict";
import { mkdir, writeFile } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { readJson, writeJson } from "../core/io.mjs";
import { validateIndexCounts } from "../core/index-counts.mjs";
import { validateIndexSettings } from "../core/index-settings.mjs";
import { buildCiSummary, markdownCiSummary } from "../reports/ci.mjs";
import {
  PDF_MODEL,
  validatePdfReport,
  markdownPdfReport,
} from "../reports/pdf.mjs";
import { scoreFileRetrieval } from "../metrics/files.mjs";
import { scoreNdcg } from "../metrics/ndcg.mjs";
import { validateSearchRoute } from "../engines/zg/parse.mjs";
import { summarizeRepeatedQuality } from "../metrics/repetitions.mjs";
import {
  LEGACY_PILOT_QA_SCORING,
  PILOT_NAMES,
  PILOT_SUITES,
  PILOT_PROTOCOL,
  PILOT_QA_SCORING,
} from "./config.mjs";
import { summarizePilotEntity } from "./gold.mjs";
import {
  loadPilot,
  originalTargetsForTask,
  pilotCorpusIds,
  targetsForTask,
} from "./datasets.mjs";
import { aacrCorpusId, validateAacrSourceAudits } from "./aacr.mjs";
import {
  markdownPilotReport,
  additionalPilotScores,
  summarizePilotBreakdown,
  summarizePilotRows,
} from "./run.mjs";

async function checkPilot(name, report, candidateCommit) {
  const pilot = await loadPilot(name, {
    reviewedGoldId:
      report?.schema_version === 4 ? report.qa_gold?.id : undefined,
  });
  if (!report)
    return {
      status: "unavailable",
      report: null,
      model: pilot.model,
      error: "report artifact missing",
    };
  try {
    const indexCounts =
      report.index_counts === undefined
        ? undefined
        : validateIndexCounts(report.index_counts);
    if (indexCounts)
      assert.deepEqual(
        indexCounts.corpora.map(({ id }) => id).sort(),
        pilotCorpusIds(pilot).sort(),
        "indexed corpus coverage differs from the pilot",
      );
    const indexSettings =
      report.index_settings === undefined
        ? undefined
        : validateIndexSettings(report.index_settings);
    if (indexSettings) {
      for (const corpus of indexSettings.corpora)
        if (corpus.model !== null)
          assert.equal(
            corpus.model,
            pilot.model,
            "indexed model differs from the pilot",
          );
      assert.deepEqual(
        indexSettings.corpora.map(({ id }) => id).sort(),
        pilotCorpusIds(pilot).sort(),
        "index settings coverage differs from the pilot",
      );
    }
    assert.ok(
      [2, 3, 4].includes(report.schema_version),
      "Unknown pilot report schema",
    );
    const hasQa = report.schema_version >= 3;
    const current = report.schema_version === 4;
    assert.deepEqual(
      report.original_qa_gold,
      current ? pilot.gold.originalIdentity : undefined,
      "Original pilot Gold changed",
    );
    const originalTasks = pilot.gold.originalTasks ?? pilot.gold.tasks;
    const originalIdentity = pilot.gold.originalIdentity ?? pilot.gold.identity;
    if (hasQa) {
      assert.deepEqual(
        report.qa_gold,
        current ? pilot.gold.identity : originalIdentity,
        "Pilot Gold changed",
      );
      assert.deepEqual(
        report.qa_scoring,
        current ? PILOT_QA_SCORING : LEGACY_PILOT_QA_SCORING,
        "Pilot scoring rules changed",
      );
    } else {
      assert.equal(
        report.qa_gold,
        undefined,
        "Legacy report has unexpected Gold",
      );
      assert.equal(
        report.qa_scoring,
        undefined,
        "Legacy report has unexpected QA rules",
      );
    }
    assert.equal(report.preview, "full", "pilot full preview required");
    assert.equal(report.protocol, PILOT_PROTOCOL, "pilot protocol mismatch");
    assert.equal(report.quality_aggregation, "mean_of_five");
    assert.equal(report.suite, pilot.lock.suite);
    assert.equal(report.model, pilot.model);
    assert.equal(report.candidate_commit, candidateCommit);
    assert.ok(Array.isArray(report.rows) && Array.isArray(report.failures));
    assert.ok(Array.isArray(report.summary) && report.summary.length === 3);
    const expected = new Set(
      pilot.lock.tasks.flatMap((task) =>
        pilot.modes.map((mode) => `${task.id}:${mode}`),
      ),
    );
    const actual = report.rows.map((row) => `${row.task_id}:${row.mode}`);
    assert.equal(
      new Set(actual).size,
      actual.length,
      "duplicate query/mode results",
    );
    assert.ok(
      actual.every((key) => expected.has(key)),
      "unknown query/mode result",
    );
    assert.equal(actual.length, expected.size, "incomplete per-query report");
    for (const row of report.rows) {
      const task = pilot.lock.tasks.find((item) => item.id === row.task_id);
      assert.equal(row.query, task.query, `rewritten query ${row.task_id}`);
      if (name === "aacr" && row.status === "success")
        assert.equal(
          row.corpus_id,
          aacrCorpusId({ repository: task.repository, commit: task.revision }),
          `Wrong AACR corpus for ${row.task_id}`,
        );
      assert.equal(
        row.evaluation_role,
        task.evaluation_role,
        "Changed query role",
      );
      assert.deepEqual(
        row.targets,
        current
          ? targetsForTask(pilot, task)
          : originalTargetsForTask(pilot, task),
        `changed gold ${row.task_id}`,
      );
      const entry = (current ? pilot.gold.tasks : originalTasks)[row.task_id];
      assert.equal(row.dispute, entry.dispute, "Changed dispute");
      if (!hasQa || row.status !== "success")
        assert.equal(
          row.qa_quality_mean,
          undefined,
          "Unexpected pilot QA score",
        );
      assert.ok(row.calls.length <= 5);
      assert.deepEqual(
        row.calls.map((call) => call.repetition),
        [1, 2, 3, 4, 5].slice(0, row.calls.length),
      );
      for (const call of row.calls) {
        assert.ok(["success", "failed"].includes(call.status));
        if (current && call.status === "success")
          assert.ok(
            Number.isSafeInteger(call.visible_output_bytes) &&
              call.visible_output_bytes >= 0,
            "Missing MCP byte count",
          );
        assert.ok(Number.isFinite(call.latency_ms) && call.latency_ms >= 0);
      }
      if (row.status === "success") {
        assert.equal(row.calls.length, 5);
        assert.ok(row.calls.every((call) => call.status === "success"));
        for (const call of row.calls) {
          assert.ok(Array.isArray(call.items));
          validateSearchRoute(call.items, row.mode);
          if (hasQa) {
            assert.equal(row.group_integrity, "verified");
            for (const item of call.items) {
              if (item.source_bytes === undefined) continue;
              const { start_byte, end_byte } = item.source_bytes;
              assert.equal(item.range?.kind, "text");
              assert.ok(Number.isSafeInteger(start_byte) && start_byte >= 0);
              assert.ok(
                Number.isSafeInteger(end_byte) && end_byte > start_byte,
              );
              const file =
                entry.files.find(({ path }) => item.path === path) ??
                originalTasks[row.task_id].files.find(
                  ({ path }) => item.path === path,
                );
              // The file may instead be labeled by another question in the same group.
              if (file)
                assert.ok(
                  end_byte <= file.bytes,
                  "Entity range exceeds source file",
                );
            }
          }
        }
        assert.ok(
          Number.isSafeInteger(row.output_bytes) && row.output_bytes >= 0,
        );
        assert.deepEqual(row.items, row.calls[4].items);
        if (current)
          assert.equal(row.output_bytes, row.calls[4].visible_output_bytes);
        const fileRules = { exactPaths: current };
        assert.deepEqual(
          row.file,
          scoreFileRetrieval(row.items, row.targets, fileRules),
        );
        assert.deepEqual(
          row.ndcg,
          scoreNdcg(row.items, row.targets, fileRules),
        );
        assert.deepEqual(
          row.quality_mean,
          summarizeRepeatedQuality(row.calls, row.targets, {
            includeFileRecall: hasQa,
            ...fileRules,
          }),
        );
        if (hasQa)
          assert.deepEqual(
            row.qa_quality_mean,
            summarizePilotEntity(row.calls, entry),
            `QA scores differ from Gold for ${row.task_id}/${row.mode}`,
          );
      } else {
        assert.equal(row.status, "failed");
        if (row.calls.length < 5)
          assert.ok(typeof row.reason === "string" && row.reason.length);
      }
      const extra =
        current && row.status === "success"
          ? additionalPilotScores(pilot, task, row.calls)
          : {};
      for (const key of ["original", "evidence_roles"])
        assert.deepEqual(
          row[key],
          extra[key],
          `Changed ${key} for ${row.task_id}`,
        );
    }
    assert.deepEqual(
      report.summary,
      summarizePilotRows(report.rows, pilot.modes, pilot.lock.tasks.length),
      "cached pilot summary differs from rows",
    );
    assert.deepEqual(
      report.breakdown,
      summarizePilotBreakdown(pilot, report.rows),
    );
    assert.ok(["success", "failed"].includes(report.status));
    let sourceAudits;
    if (report.status === "success") {
      assert.equal(report.failures.length, 0);
      assert.ok(
        report.summary.every(
          (row) => row.completed === pilot.lock.tasks.length,
        ),
      );
      if (name === "aacr")
        sourceAudits = validateAacrSourceAudits(
          report.source_audits,
          pilot.lock,
          pilot.model,
        );
    }
    return {
      status: report.status,
      report: {
        ...report,
        ...(indexCounts === undefined ? {} : { index_counts: indexCounts }),
        ...(indexSettings === undefined
          ? {}
          : { index_settings: indexSettings }),
        ...(sourceAudits === undefined ? {} : { source_audits: sourceAudits }),
      },
      model: pilot.model,
      error: null,
    };
  } catch (error) {
    return {
      status: "invalid",
      report: null,
      model: pilot.model,
      error: error.message,
    };
  }
}

export async function buildCombined({
  zg,
  pdf = null,
  includePdf = true,
  jobResults = {},
  candidateCommit = null,
  candidateRef = null,
  harnessCommit = null,
  runUrl = null,
  ...pilotReports
}) {
  const sweqa = await buildCiSummary({
    zg,
    jobResults,
    candidateCommit,
    candidateRef,
    harnessCommit,
    runUrl,
  });
  const pilots = Object.fromEntries(
    await Promise.all(
      PILOT_NAMES.map(async (name) => [
        name,
        await checkPilot(name, pilotReports[name], candidateCommit),
      ]),
    ),
  );
  const errors = [...sweqa.errors];
  let pdfResult;
  if (includePdf) {
    try {
      assert.ok(pdf, "report artifact missing");
      const checked = validatePdfReport(pdf, { candidateCommit });
      pdfResult = {
        status: checked.status,
        report: checked,
        model: checked.model,
        error: null,
      };
      if (checked.status !== "success")
        errors.push("pdf: failed or incomplete calls; see PDF evidence");
    } catch (error) {
      pdfResult = {
        status: pdf ? "invalid" : "unavailable",
        report: null,
        model: pdf?.model ?? PDF_MODEL,
        error: error.message,
      };
      errors.push(`pdf: ${error.message}`);
    }
    if (Object.keys(jobResults).length && jobResults.pdf?.result !== "success")
      errors.push(`pdf job: ${jobResults.pdf?.result ?? "missing"}`);
  }
  for (const name of PILOT_NAMES) {
    const result = pilots[name];
    if (result.status !== "success")
      errors.push(
        `${name}: ${result.error ?? result.report?.failures.length + " failed task/call records"}`,
      );
    if (
      Object.keys(jobResults).length &&
      jobResults[name]?.result !== "success"
    )
      errors.push(`${name} job: ${jobResults[name]?.result ?? "missing"}`);
  }
  return {
    schema_version: includePdf ? 2 : 1,
    status: errors.length ? "failed" : "success",
    candidate: { ref: candidateRef, commit: candidateCommit },
    harness_commit: harnessCommit,
    run_url: runUrl,
    sweqa,
    pilots,
    ...(includePdf ? { pdf: pdfResult } : {}),
    errors,
  };
}

export function markdownCombined(result) {
  const sweqaCompleted = Math.min(
    ...result.sweqa.rows.map((row) => row.questions ?? 0),
  );
  const lines = [
    "# Retrieval-only results",
    "",
    `**${result.status === "success" ? "✅ Complete" : "❌ Failed / incomplete"}** · Rust candidate \`${result.candidate.ref ?? "?"}\` at \`${result.candidate.commit ?? "?"}\``,
    "",
    "| Suite | Status | Queries | Model |",
    "| --- | --- | ---: | --- |",
    `| SWE-QA20 | ${result.sweqa.status === "success" ? "✅ Complete" : "❌ Incomplete"} | ${sweqaCompleted}/20 | \`${result.sweqa.model}\` |`,
  ];
  for (const name of PILOT_NAMES) {
    const pilot = result.pilots[name];
    const config = PILOT_SUITES[name];
    const complete = pilot.report?.summary?.length
      ? Math.min(...pilot.report.summary.map((row) => row.completed))
      : 0;
    lines.push(
      `| ${config.report.overview} | ${pilot.status === "success" ? "✅ Complete" : "❌ Incomplete"} | ${complete}/${config.taskCount} | \`${pilot.model}\` |`,
    );
  }
  if (result.pdf) {
    const completed = result.pdf.report?.summary?.length
      ? Math.min(...result.pdf.report.summary.map((row) => row.completed))
      : 0;
    lines.push(
      `| ViDoRe v3 HR · PDF${result.pdf.report ? ` · ${result.pdf.report.profile}` : ""} | ${result.pdf.status === "success" ? "✅ Complete" : "❌ Incomplete"} | ${result.pdf.report ? `${completed}/${result.pdf.report.corpus.queries}` : "N/A"} | \`${result.pdf.model}\` |`,
    );
  }
  lines.push(
    "",
    markdownCiSummary(result.sweqa).replace(
      /^# SWE-QA20 Retrieval-only results/,
      "## SWE-QA20",
    ),
  );
  for (const name of PILOT_NAMES) {
    const pilot = result.pilots[name];
    lines.push(
      pilot.report
        ? markdownPilotReport(pilot.report)
        : `## ${PILOT_SUITES[name].report.overview} · ❌ ${pilot.status}\n\n${pilot.error}.\n`,
    );
  }
  if (result.pdf)
    lines.push(
      result.pdf.report
        ? markdownPdfReport(result.pdf.report)
        : `## ViDoRe v3 HR · PDF · ❌ ${result.pdf.status}\n\n${result.pdf.error}. Scores: N/A.\n`,
    );
  if (result.errors.length) {
    lines.push(
      "## Incomplete jobs and reports",
      "",
      ...result.errors.map((error) => `- ${error.replaceAll(/\r?\n/g, " ")}`),
      "",
    );
  }
  if (result.run_url)
    lines.push(`[Open this run and artifacts](${result.run_url})`, "");
  return lines.join("\n");
}

export async function main(args = process.argv.slice(2)) {
  const { values } = parseArgs({
    args,
    options: Object.fromEntries(
      ["zg", ...PILOT_NAMES, "pdf", "output"].map((name) => [
        name,
        { type: "string" },
      ]),
    ),
  });
  assert.ok(
    ["zg", ...PILOT_NAMES, "pdf", "output"].every((name) => values[name]),
  );
  const maybeRead = async (path) => {
    try {
      return await readJson(path);
    } catch {
      return null;
    }
  };
  const reports = {
    zg: await maybeRead(values.zg),
    pdf: await maybeRead(values.pdf),
    ...Object.fromEntries(
      await Promise.all(
        PILOT_NAMES.map(async (name) => [name, await maybeRead(values[name])]),
      ),
    ),
  };
  const result = await buildCombined({
    ...reports,
    jobResults: JSON.parse(process.env.RETRIEVAL_JOB_RESULTS ?? "{}"),
    candidateCommit: process.env.RETRIEVAL_CANDIDATE_COMMIT ?? null,
    candidateRef: process.env.RETRIEVAL_CANDIDATE_REF ?? null,
    harnessCommit: process.env.RETRIEVAL_HARNESS_COMMIT ?? null,
    runUrl: process.env.GITHUB_RUN_ID
      ? `${process.env.GITHUB_SERVER_URL}/${process.env.GITHUB_REPOSITORY}/actions/runs/${process.env.GITHUB_RUN_ID}`
      : null,
  });
  const output = resolve(values.output);
  await mkdir(output, { recursive: true });
  await mkdir(join(output, "reports"), { recursive: true });
  for (const [name, report] of Object.entries(reports)) {
    await writeJson(join(output, "reports", `${name}.json`), report);
    if (name === "pdf") continue; // Projection trace is carried by the suite report.
    const trace = await maybeRead(
      join(dirname(values[name]), "gold-stages.json"),
    );
    // Replace earlier evidence even when this run did not capture stages.
    await writeJson(join(output, "reports", `${name}-gold-stages.json`), trace);
  }
  await writeJson(join(output, "summary.json"), result);
  await writeFile(join(output, "summary.md"), markdownCombined(result));
  if (result.status !== "success") process.exitCode = 1;
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
)
  await main();
