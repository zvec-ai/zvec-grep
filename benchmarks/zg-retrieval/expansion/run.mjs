import assert from "node:assert/strict";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { arch, cpus, platform } from "node:os";
import { delimiter, join, resolve } from "node:path";
import { performance } from "node:perf_hooks";
import { parseArgs } from "node:util";
import { fileURLToPath, pathToFileURL } from "node:url";
import { fileHash, run, writeJson } from "../core/io.mjs";
import { embeddingRuntime } from "../core/embedding.mjs";
import {
  stageTraceEnvironment,
  readStageTrace,
} from "../core/gold-stage-capture.mjs";
import { scoreGoldStages } from "../metrics/gold-stages.mjs";
import {
  goldStagesMarkdown,
  writeGoldStages,
} from "../reports/gold-stages.mjs";
import { corpusManifest } from "../core/corpus.mjs";
import { scoreFileRetrieval } from "../metrics/files.mjs";
import { scoreNdcg } from "../metrics/ndcg.mjs";
import {
  rankedLocations,
  summarizeRepeatedQuality,
} from "../metrics/repetitions.mjs";
import {
  aacrModelArtifactManifest,
  prepareAacrRepository,
  selectAacrShard,
} from "./aacr.mjs";
import { summarizeQaRetrieval } from "../metrics/entities.mjs";
import { QA_ENTITY_METRICS, qaPercentCell } from "../reports/zg.mjs";
import {
  indexedSourceOffsets,
  pilotQaTargets,
  summarizePilotEntity,
  verifyPilotGoldSources,
} from "./gold.mjs";
import {
  locateFullEntity,
  parseVisibleResponse,
  validateSearchRoute,
} from "../engines/zg/parse.mjs";
import {
  assertFullPreviewSchema,
  benchmarkFtsArguments,
  freePort,
  packageCandidate,
} from "../engines/zg/run.mjs";
import { snapshotIndex } from "../engines/zg/snapshot.mjs";
import {
  PILOT_FILE_RECALL_METRICS,
  PILOT_PREVIEW,
  PILOT_QA_SCORING,
  PILOT_PROTOCOL,
  PILOT_SUITES_BY_ID,
} from "./config.mjs";
import {
  loadPilot,
  pilotCorpusIds,
  prepareBeirDataset,
  prepareDuRetrieval,
  prepareQuarryTask,
  targetsForTask,
  verifyQuarrySource,
} from "./datasets.mjs";
import {
  summarizeIndexCounts,
  indexCountsMarkdown,
} from "../core/index-counts.mjs";
import { summarizeIndexSettings } from "../core/index-settings.mjs";
import { indexSettingsMarkdown } from "../reports/index-settings.mjs";

const REPETITIONS = 5;
const LIMIT = 10;

export function searchArguments(task, root, mode) {
  return {
    root,
    ...(mode === "hybrid" ? { query: task.query } : { [mode]: [task.query] }),
    limit: LIMIT,
    preview: PILOT_PREVIEW,
    autoUpdate: false,
    freshness: "eventual",
    preferSymbol: false,
  };
}

function median(values) {
  if (!values.length) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const center = Math.floor(sorted.length / 2);
  return sorted.length % 2
    ? sorted[center]
    : (sorted[center - 1] + sorted[center]) / 2;
}

function measuredCallLatencies(row) {
  if (row.group_integrity === "failed") return [];
  return row.calls
    .filter((call) => call.status === "success")
    .map((call) => call.latency_ms);
}

export function summarizePilotRows(
  rows,
  modes = ["hybrid", "fts", "vector"],
  planned = 10,
) {
  return modes.map((mode) => {
    const selected = rows.filter((row) => row.mode === mode);
    const valid = selected.filter((row) => row.status === "success");
    const qualityRows = selected.filter(
      (row) => row.evaluation_role !== "lookup_control",
    );
    const qualityValid = valid.filter(
      (row) => row.evaluation_role !== "lookup_control",
    );
    const controls = selected.filter(
      (row) => row.evaluation_role === "lookup_control",
    );
    const average = (select) =>
      valid.length
        ? valid.reduce((sum, row) => sum + select(row), 0) / valid.length
        : null;
    const qualityAverage = (select) =>
      qualityValid.length
        ? qualityValid.reduce((sum, row) => sum + select(row), 0) /
          qualityValid.length
        : null;
    const latencies = selected.flatMap(measuredCallLatencies);
    const hasQa = selected.some((row) => row.qa_quality_mean);
    return {
      mode,
      completed: valid.length,
      planned,
      metrics: {
        file_hit_at_1: qualityAverage((row) => row.quality_mean.file.hit_at_1),
        file_hit_at_5: qualityAverage((row) => row.quality_mean.file.hit_at_5),
        file_hit_at_10: qualityAverage(
          (row) => row.quality_mean.file.hit_at_10,
        ),
        file_mrr_at_10: qualityAverage((row) => row.quality_mean.file.rr_at_10),
        ndcg_at_10: qualityAverage((row) => row.quality_mean.ndcg_at_10),
        ...(hasQa
          ? Object.fromEntries(
              PILOT_FILE_RECALL_METRICS.map((metric) => [
                metric,
                qualityAverage(
                  (row) => row.quality_mean.file[metric.slice("file_".length)],
                ),
              ]),
            )
          : {}),
      },
      ...(hasQa ? { qa_retrieval: summarizeQaRetrieval(qualityRows) } : {}),
      ...(controls.length
        ? {
            lookup_control: {
              task_ids: controls.map(({ task_id }) => task_id),
              ...summarizePilotRows(
                controls.map((row) => ({
                  ...row,
                  evaluation_role: "semantic",
                })),
                [mode],
                controls.length,
              )[0],
            },
          }
        : {}),
      ranking_repeatable_cases: valid.filter(
        (row) => row.quality_mean.ranking_repeatable,
      ).length,
      measurements: {
        output_bytes_mean: average((row) => row.output_bytes),
        output_sample_count: valid.length,
        latency_ms_mean: latencies.length
          ? latencies.reduce((sum, value) => sum + value, 0) / latencies.length
          : null,
        latency_ms_p50: median(latencies),
        latency_sample_count: latencies.length,
      },
    };
  });
}

export function summarizePilotBreakdown(pilot, rows) {
  const field = pilot.config.breakdownBy;
  if (!field) return [];
  const groups = [...new Set(pilot.lock.tasks.map((task) => task[field]))];
  return groups.map((name) => {
    const tasks = pilot.lock.tasks.filter((task) => task[field] === name);
    const ids = new Set(tasks.map((task) => task.id));
    return {
      name,
      summary: summarizePilotRows(
        rows.filter((row) => ids.has(row.task_id)),
        pilot.modes,
        tasks.length,
      ),
    };
  });
}

function formatNumber(value, places = 4) {
  return Number.isFinite(value) ? value.toFixed(places) : "—";
}

const tableCell = (value) =>
  String(value).replaceAll("|", "\\|").replaceAll(/\r?\n/g, " ");

export function fillMissingRows(pilot, report) {
  for (const task of pilot.lock.tasks) {
    const targets = targetsForTask(pilot, task);
    for (const mode of pilot.modes) {
      let row = report.rows.find(
        (item) => item.task_id === task.id && item.mode === mode,
      );
      if (!row) {
        row = {
          task_id: task.id,
          ...(task.evaluation_role
            ? { evaluation_role: task.evaluation_role }
            : {}),
          mode,
          query: task.query,
          targets,
          calls: [],
          status: "failed",
        };
        report.rows.push(row);
      }
      if (row.status === "pending") row.status = "failed";
      if (row.status === "failed" && row.calls.length < REPETITIONS)
        row.reason ??=
          report.failures.find(
            (item) => item.task_id === task.id || item.task_id === "suite",
          )?.reason ?? "run stopped before this query";
    }
  }
}

export function invalidateGroupRows(rows, reason) {
  for (const row of rows) {
    row.status = "failed";
    row.group_integrity = "failed";
    row.reason = reason;
    delete row.file;
    delete row.ndcg;
    delete row.output_bytes;
    delete row.items;
    delete row.quality_mean;
    delete row.qa_quality_mean;
  }
}

export function markdownPilotReport(report) {
  const config = PILOT_SUITES_BY_ID[report.suite];
  assert.ok(config, `unknown pilot suite: ${report.suite}`);
  const planned = report.summary[0].planned;
  const lines = [
    `## ${report.label} · ${report.status === "success" ? "✅ Complete" : "❌ Incomplete"}`,
    "",
    `${planned} ${report.suite === "aacr7" ? "queries (six semantic diagnostics, one exact-lookup control)" : "original queries"} · model \`${report.model}\` · Rust MCP full preview · five calls/query`,
    "",
    indexCountsMarkdown(report.index_counts),
    "",
    indexSettingsMarkdown(report.index_settings, report.model),
    "",
    "| Mode | Completed | Stable Top 10 | File Hit@1 | File Hit@5 | File Hit@10 | File MRR@10 | nDCG@10 | Mean output (KiB) | Avg RT (ms) | P50 RT (ms) |",
    "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
  ];
  for (const row of report.summary) {
    const hit = (cutoff) => {
      const value = row.metrics[`file_hit_at_${cutoff}`];
      return Number.isFinite(value) ? `${(value * 100).toFixed(1)}%` : "—";
    };
    lines.push(
      `| zg-${row.mode} | ${row.completed}/${row.planned} | ${row.ranking_repeatable_cases}/${row.completed} | ${hit(1)} | ${hit(5)} | ${hit(10)} | ${formatNumber(row.metrics.file_mrr_at_10)} | ${formatNumber(row.metrics.ndcg_at_10)} | ${formatNumber(row.measurements.output_bytes_mean == null ? null : row.measurements.output_bytes_mean / 1024, 2)} | ${formatNumber(row.measurements.latency_ms_mean, 2)} | ${formatNumber(row.measurements.latency_ms_p50, 2)} |`,
    );
  }
  if (report.qa_gold) {
    lines.push(
      "",
      "### File Recall and Entity diagnostics",
      "",
      "File Recall uses the original positive paths. Entity metrics use verified source ranges. N/A means the score could not be established.",
      "",
      `| Mode | Level | ${QA_ENTITY_METRICS.map(([label]) => label).join(" | ")} |`,
      `| --- | --- | ${QA_ENTITY_METRICS.map(() => "---:").join(" | ")} |`,
    );
    const fileMetricNames = {
      hit_at_1: "file_hit_at_1",
      hit_at_5: "file_hit_at_5",
      hit_at_10: "file_hit_at_10",
      mrr_at_10: "file_mrr_at_10",
      ndcg_at_10: "ndcg_at_10",
    };
    for (const row of report.summary) {
      const group = row.qa_retrieval?.diagnostic;
      const fileScores = QA_ENTITY_METRICS.map(([, metric]) => {
        const score = row.metrics[fileMetricNames[metric] ?? `file_${metric}`];
        return Number.isFinite(score) ? `${(score * 100).toFixed(2)}%` : "N/A";
      });
      const entityScores = QA_ENTITY_METRICS.map(([, metric]) =>
        qaPercentCell(group?.entity, metric, group?.eligible_tasks),
      );
      lines.push(
        `| zg-${row.mode} | File | ${fileScores.join(" | ")} |`,
        `| zg-${row.mode} | Entity | ${entityScores.join(" | ")} |`,
      );
    }
  }
  if (report.summary.some((row) => row.lookup_control)) {
    lines.push(
      "",
      "### Exact-lookup control (excluded from semantic means)",
      "",
      "| Mode | Query | File Recall@10 | Entity Recall@10 |",
      "| --- | --- | ---: | ---: |",
    );
    for (const row of report.summary) {
      const control = row.lookup_control;
      if (!control) continue;
      const percent = (value) =>
        Number.isFinite(value) ? `${(value * 100).toFixed(2)}%` : "N/A";
      lines.push(
        `| zg-${row.mode} | ${control.task_ids.join(", ")} | ${percent(control.metrics.file_recall_at_10)} | ${percent(control.qa_retrieval?.diagnostic.entity.recall_at_10)} |`,
      );
    }
  }
  if (report.breakdown?.length) {
    lines.push(
      "",
      `### Scores by ${config.breakdownBy}`,
      "",
      "| Group | Mode | Completed | Stable Top 10 | File Hit@1 | File Hit@5 | File Hit@10 | File MRR@10 | nDCG@10 | Mean output (KiB) | Avg RT (ms) | P50 RT (ms) |",
      "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    );
    for (const group of report.breakdown)
      for (const row of group.summary) {
        const hit = (cutoff) => {
          const value = row.metrics[`file_hit_at_${cutoff}`];
          return Number.isFinite(value) ? `${(value * 100).toFixed(1)}%` : "—";
        };
        lines.push(
          `| ${tableCell(group.name)} | zg-${row.mode} | ${row.completed}/${row.planned} | ${row.ranking_repeatable_cases}/${row.completed} | ${hit(1)} | ${hit(5)} | ${hit(10)} | ${formatNumber(row.metrics.file_mrr_at_10)} | ${formatNumber(row.metrics.ndcg_at_10)} | ${formatNumber(row.measurements.output_bytes_mean == null ? null : row.measurements.output_bytes_mean / 1024, 2)} | ${formatNumber(row.measurements.latency_ms_mean, 2)} | ${formatNumber(row.measurements.latency_ms_p50, 2)} |`,
        );
      }
  }
  lines.push(
    "",
    config.report.note,
    "",
    "Each completed query/mode averages five call-level quality scores. Stable Top 10 means all five ordered public result locations match exactly. Incomplete queries are listed below and are never silently scored as zero. Output is public MCP text bytes from the fifth call; Avg RT and P50 RT cover successful calls from integrity-verified groups and exclude indexing.",
  );
  lines.push(
    "",
    "<details>",
    `<summary>Per-query results (all ${planned} queries × 3 modes)</summary>`,
    "",
    "| Query | Mode | Status | Stable Top 10 | Hit@10 calls | Hit@1 | Hit@5 | Hit@10 | RR@10 | nDCG@10 | Output (KiB) | Avg RT (ms) | P50 RT (ms) |",
    "| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
  );
  for (const row of [...report.rows].sort(
    (a, b) =>
      a.task_id.localeCompare(b.task_id) || a.mode.localeCompare(b.mode),
  )) {
    const callLatencies = measuredCallLatencies(row);
    const latency = median(callLatencies);
    const latencyMean = callLatencies.length
      ? callLatencies.reduce((sum, value) => sum + value, 0) /
        callLatencies.length
      : null;
    lines.push(
      `| ${tableCell(row.task_id)} | zg-${row.mode} | ${row.status === "success" ? (row.evaluation_role === "lookup_control" ? "✅ Scored control" : "✅ Scored") : `❌ ${tableCell(row.reason ?? row.calls.find((call) => call.error)?.error ?? "failed")}`} | ${row.quality_mean ? (row.quality_mean.ranking_repeatable ? "Yes" : "No") : "—"} | ${row.quality_mean ? `${row.quality_mean.hit_at_10_calls}/5` : "—"} | ${formatNumber(row.quality_mean?.file.hit_at_1)} | ${formatNumber(row.quality_mean?.file.hit_at_5)} | ${formatNumber(row.quality_mean?.file.hit_at_10)} | ${formatNumber(row.quality_mean?.file.rr_at_10)} | ${formatNumber(row.quality_mean?.ndcg_at_10)} | ${formatNumber(row.output_bytes == null ? null : row.output_bytes / 1024, 2)} | ${formatNumber(latencyMean, 2)} | ${formatNumber(latency, 2)} |`,
    );
  }
  lines.push("", "</details>");
  if (report.failures.length) {
    lines.push("", "### Failed tasks or calls", "");
    for (const failure of report.failures)
      lines.push(
        `- \`${String(failure.task_id).replaceAll("`", "")}\`: ${String(failure.reason).replaceAll(/\r?\n/g, " ")}`,
      );
  }
  lines.push(...goldStagesMarkdown(report.gold_stages));
  return `${lines.join("\n")}\n`;
}

export async function writeReport(output, report, pilot) {
  report.summary = summarizePilotRows(
    report.rows,
    pilot.modes,
    pilot.lock.tasks.length,
  );
  report.breakdown = summarizePilotBreakdown(pilot, report.rows);
  report.status =
    report.failures.length ||
    report.summary.some((row) => row.completed !== pilot.lock.tasks.length)
      ? "failed"
      : "success";
  report.finished_at = new Date().toISOString();
  await writeJson(join(output, "report.json"), report);
  if (!report.aacr_shard)
    await writeFile(join(output, "report.md"), markdownPilotReport(report));
}

async function runGroup(pilot, group, candidate, options, report, mcp) {
  const embedding = embeddingRuntime(pilot.model);
  const groupRows = [];
  const evidence = join(options.output, "evidence", group.id);
  await mkdir(evidence, { recursive: true });
  const root = resolve(group.root);
  const sourceBefore = group.captureSourceInventory
    ? await corpusManifest(root)
    : null;
  const goldSources = await verifyPilotGoldSources(pilot.gold, group);
  if (options.goldStages) {
    const offsets = indexedSourceOffsets(goldSources);
    if (Object.keys(offsets).length)
      report.gold_stage_source_offsets[group.id] = offsets;
  }
  const indexTimeoutMs = pilot.config.indexTimeoutMinutes * 60_000;
  const home = join(evidence, "runtime-home");
  const opencode = join(evidence, "opencode.json");
  await mkdir(home, { recursive: true });
  await writeJson(join(home, ".zvec-grep", "config.json"), {
    version: 1,
    server: { host: "127.0.0.1", port: await freePort() },
    defaults: {
      embedding: pilot.model,
      modelCacheDir: options.modelCache,
    },
    models: embedding.remote ? {} : { [pilot.model]: { device: "cpu" } },
  });
  const env = {
    ...process.env,
    HOME: home,
    USERPROFILE: home,
    OPENCODE_CONFIG: opencode,
    ZVEC_GREP_HOME: join(home, ".zvec-grep"),
    ZVEC_GREP_MODEL_CACHE: options.modelCache,
    ...(!embedding.remote ? { ZVEC_GREP_DEVICE: "cpu" } : {}),
    NO_COLOR: "1",
    FORCE_COLOR: "0",
    PATH: `${join(candidate.consumer, "node_modules/.bin")}${delimiter}${process.env.PATH ?? ""}`,
  };
  let client;
  try {
    const install = await run(
      candidate.cli,
      [
        "--install",
        "--target",
        "opencode",
        "--yes",
        "--mcp-transport",
        "stdio",
      ],
      { cwd: root, env },
    );
    await writeJson(join(evidence, "install.json"), install);
    const config = JSON.parse(await readFile(opencode, "utf8"));
    assert.equal(config.mcp?.zvec_grep?.type, "local");
    const command = config.mcp.zvec_grep.command;
    assert.ok(
      Array.isArray(command) &&
        command.length >= 3 &&
        command.every((part) => typeof part === "string"),
    );
    await run(candidate.cli, ["--server", "off"], { cwd: root, env });
    const ftsArgs = await benchmarkFtsArguments(candidate.cli, {
      cwd: root,
      env,
    });
    const indexStart = performance.now();
    try {
      const indexed = await run(
        candidate.cli,
        [
          "--index",
          root,
          "--mode",
          "direct",
          "--embedding",
          pilot.model,
          "--model-cache",
          options.modelCache,
          ...(!embedding.remote ? ["--device", "cpu"] : []),
          ...embedding.indexArguments,
          ...ftsArgs,
          ...(group.indexArguments ?? [
            "--max-filesize",
            "1000000",
            "--iglob",
            group.indexGlob,
          ]),
          "--debug",
        ],
        {
          cwd: root,
          env,
          timeout: indexTimeoutMs,
        },
      );
      await writeJson(join(evidence, "index.json"), {
        ...indexed,
        fts_args: ftsArgs,
      });
    } catch (error) {
      await writeJson(
        join(evidence, "index.json"),
        error.result ?? { error: error.message },
      );
      throw error;
    } finally {
      report.index_seconds[group.id] = (performance.now() - indexStart) / 1000;
    }
    if (embedding.remote)
      await run(candidate.cli, embedding.grantArguments(root), {
        cwd: root,
        env,
      });
    const before = await snapshotIndex({
      cli: candidate.cli,
      root,
      output: join(evidence, "status-before"),
      env,
    });
    assert.equal(before.failed_files.length, 0);
    assert.equal(
      before.index_settings.model,
      pilot.model,
      "indexed model differs from the suite",
    );
    assert.ok(before.files > 0);
    if (group.expectedIndexedFiles)
      assert.equal(
        before.files,
        group.expectedIndexedFiles,
        `${pilot.name} corpus was not fully indexed`,
      );
    const modelBefore =
      sourceBefore && !embedding.remote
        ? await aacrModelArtifactManifest(options.modelCache)
        : null;
    if (sourceBefore)
      await writeJson(join(evidence, "source-before.json"), sourceBefore);
    if (modelBefore)
      await writeJson(join(evidence, "model-before.json"), modelBefore);
    const transport = new mcp.StdioClientTransport({
      command: command[0],
      args: command.slice(1),
      cwd: root,
      env: {
        ...env,
        ...stageTraceEnvironment(
          options.goldStages,
          group.tasks.map((task) => pilotQaTargets(pilot.gold.tasks[task.id])),
        ),
      },
      stderr: "pipe",
    });
    client = new mcp.Client({ name: "zg-retrieval-pilots", version: "1.0.0" });
    await client.connect(transport, { timeout: 120_000 });
    const listed = await client.listTools();
    const search = listed.tools.find(
      (tool) => tool.name === "zvec_grep_search",
    );
    assert.ok(search, "candidate lacks the required public search endpoint");
    assertFullPreviewSchema(search.inputSchema);
    for (const mode of pilot.modes) {
      for (const task of group.tasks) {
        const row = {
          task_id: task.id,
          ...(task.evaluation_role
            ? { evaluation_role: task.evaluation_role }
            : {}),
          mode,
          query: task.query,
          targets: task.targets,
          corpus_id: group.id,
          status: "pending",
          calls: [],
        };
        report.rows.push(row);
        groupRows.push(row);
        for (let repetition = 1; repetition <= REPETITIONS; repetition++) {
          const args = searchArguments(task, root, mode);
          const started = performance.now();
          let response;
          let error = null;
          let parsedItems = null;
          try {
            response = await client.callTool(
              { name: "zvec_grep_search", arguments: args },
              undefined,
              { timeout: 120_000 },
            );
            assert.notEqual(response.isError, true, "MCP product error");
            const parsed = parseVisibleResponse(response);
            validateSearchRoute(parsed.items, mode);
            parsedItems = rankedLocations(parsed.items);
            for (const [index, item] of parsedItems.entries()) {
              const file = goldSources.get(item.path);
              if (!file) continue;
              const location = locateFullEntity(parsed.items[index], file);
              if (location) item.source_bytes = location;
              else
                item.range_unverified_reason = "full_entity_range_unverified";
            }
            if (repetition === REPETITIONS) {
              row.file = scoreFileRetrieval(parsed.items, task.targets);
              row.ndcg = scoreNdcg(parsed.items, task.targets);
              row.output_bytes = Buffer.byteLength(parsed.text, "utf8");
              row.items = parsedItems;
            }
          } catch (failure) {
            error = failure.message;
            response ??= {
              isError: true,
              content: [{ type: "text", text: error }],
            };
          }
          const latency = performance.now() - started;
          if (options.goldStages)
            options.stageCaptures.set(
              `${task.id}/${mode}/${repetition}`,
              readStageTrace(response),
            );
          const raw = join(
            evidence,
            "raw",
            `${encodeURIComponent(task.id)}-${mode}-${repetition}.json`,
          );
          await writeJson(raw, {
            request: { name: "zvec_grep_search", arguments: args },
            response,
          });
          row.calls.push({
            repetition,
            status: error ? "failed" : "success",
            latency_ms: latency,
            items: parsedItems,
            raw_sha256: await fileHash(raw),
            error,
          });
          if (error)
            report.failures.push({
              task_id: task.id,
              mode,
              repetition,
              reason: error,
            });
        }
        row.status =
          row.calls.length === REPETITIONS &&
          row.calls.every((call) => call.status === "success") &&
          row.file &&
          row.ndcg
            ? "success"
            : "failed";
        if (row.status === "success") {
          row.quality_mean = summarizeRepeatedQuality(row.calls, task.targets, {
            includeFileRecall: true,
          });
          row.qa_quality_mean = summarizePilotEntity(
            row.calls,
            pilot.gold.tasks[task.id],
          );
        }
      }
    }
    const after = await snapshotIndex({
      cli: candidate.cli,
      root,
      output: join(evidence, "status-after"),
      env,
    });
    assert.equal(
      after.logical_content_sha256,
      before.logical_content_sha256,
      "index changed during retrieval",
    );
    assert.deepEqual(
      after.index_settings,
      before.index_settings,
      "index settings changed during retrieval",
    );
    if (sourceBefore) {
      const sourceAfter = await corpusManifest(root);
      await writeJson(join(evidence, "source-after.json"), sourceAfter);
      const modelAfter = modelBefore
        ? await aacrModelArtifactManifest(options.modelCache)
        : null;
      if (modelAfter)
        await writeJson(join(evidence, "model-after.json"), modelAfter);
      assert.equal(
        sourceAfter.sha256,
        sourceBefore.sha256,
        "AACR source changed during retrieval",
      );
      assert.equal(
        modelAfter?.sha256,
        modelBefore?.sha256,
        "AACR embedding artifacts changed during retrieval",
      );
      assert.equal(
        (await run("git", ["-C", root, "rev-parse", "HEAD"])).stdout.trim(),
        group.sourceCommit,
        "AACR commit changed during retrieval",
      );
      report.source_audits[group.id] = {
        commit: group.sourceCommit,
        source_sha256: sourceAfter.sha256,
        model_sha256: modelAfter?.sha256 ?? null,
        verified: true,
      };
    }
    const counts = {
      id: group.id,
      entities: after.entities,
      fragments: after.fragments,
    };
    assert.ok(
      report.index_counts.corpora.some(({ id }) => id === group.id),
      "unknown indexed corpus",
    );
    report.index_counts = summarizeIndexCounts(
      report.index_counts.corpora.map((entry) =>
        entry.id === group.id ? counts : entry,
      ),
    );
    report.index_settings = summarizeIndexSettings(
      report.index_settings.corpora.map((entry) =>
        entry.id === group.id
          ? { id: group.id, ...after.index_settings }
          : entry,
      ),
    );
    for (const row of groupRows) row.group_integrity = "verified";
  } catch (error) {
    invalidateGroupRows(
      groupRows,
      `group integrity was not verified: ${error.message}`,
    );
    throw error;
  } finally {
    if (client) await client.close().catch(() => undefined);
    await run(candidate.cli, ["--server", "off"], { cwd: root, env }).catch(
      () => undefined,
    );
  }
}

export function createPilotReport(pilot, candidateCommit, goldStages) {
  return {
    schema_version: 3,
    protocol: PILOT_PROTOCOL,
    preview: PILOT_PREVIEW,
    quality_aggregation: "mean_of_five",
    qa_gold: pilot.gold.identity,
    qa_scoring: PILOT_QA_SCORING,
    suite: pilot.lock.suite,
    label: pilot.config.report.title,
    model: pilot.model,
    candidate_commit: candidateCommit,
    environment: {
      platform: platform(),
      architecture: arch(),
      cpus: cpus().length,
    },
    started_at: new Date().toISOString(),
    rows: [],
    failures: [],
    index_seconds: {},
    ...(pilot.name === "aacr" ? { source_audits: {} } : {}),
    ...(goldStages ? { gold_stage_source_offsets: {} } : {}),
    index_counts: summarizeIndexCounts(
      pilotCorpusIds(pilot).map((id) => ({
        id,
        entities: null,
        fragments: null,
      })),
    ),
    index_settings: summarizeIndexSettings(
      pilotCorpusIds(pilot).map((id) => ({
        id,
        model: pilot.model,
        input_budget: null,
      })),
    ),
  };
}

export function pilotStageCalls(pilot, report, stageCaptures = new Map()) {
  const calls = [];
  for (const row of report.rows) {
    const pair = pilotQaTargets(pilot.gold.tasks[row.task_id]);
    for (let repetition = 1; repetition <= REPETITIONS; repetition++) {
      const call = row.calls.find((item) => item.repetition === repetition);
      const capture =
        row.group_integrity === "verified" && call?.status === "success"
          ? stageCaptures.get(`${row.task_id}/${row.mode}/${repetition}`)
          : null;
      calls.push(
        scoreGoldStages({
          capture,
          pair,
          items: call?.items ?? [],
          taskId: row.task_id,
          mode: row.mode,
          repetition,
          qualification: "diagnostic",
          useBytes: true,
          sourceOffsets: report.gold_stage_source_offsets?.[row.corpus_id],
        }),
      );
    }
  }
  return calls;
}

export async function main(args = process.argv.slice(2)) {
  const { values } = parseArgs({
    args,
    options: {
      suite: { type: "string" },
      package: { type: "string" },
      output: { type: "string" },
      "model-cache": { type: "string" },
      "gold-stages": { type: "boolean", default: false },
      "candidate-commit": { type: "string", default: "unrecorded" },
      "aacr-shard": { type: "string" },
    },
  });
  assert.ok(
    values.suite && values.package && values.output,
    "requires --suite, --package and --output",
  );
  const shard = values["aacr-shard"];
  const suite = await loadPilot(values.suite);
  const pilot = shard === undefined ? suite : selectAacrShard(suite, shard);
  const output = resolve(values.output);
  await mkdir(output, { recursive: false });
  const options = {
    output,
    goldStages: values["gold-stages"],
    stageCaptures: new Map(),
    modelCache: resolve(values["model-cache"] ?? join(output, "model-cache")),
  };
  await mkdir(options.modelCache, { recursive: true });
  const report = createPilotReport(
    pilot,
    values["candidate-commit"],
    options.goldStages,
  );
  if (shard) report.aacr_shard = shard;
  try {
    const candidate = await packageCandidate(values.package, output);
    report.package = candidate.identity;
    const require = createRequire(join(candidate.consumer, "package.json"));
    const mcp = {
      Client: (
        await import(
          pathToFileURL(require.resolve("@modelcontextprotocol/client")).href
        )
      ).Client,
      StdioClientTransport: (
        await import(
          pathToFileURL(require.resolve("@modelcontextprotocol/client/stdio"))
            .href
        )
      ).StdioClientTransport,
    };
    if (pilot.name === "beir") {
      for (const dataset of pilot.lock.datasets) {
        let groups;
        try {
          groups = await prepareBeirDataset(dataset, output);
        } catch (error) {
          for (const task of dataset.tasks)
            report.failures.push({
              task_id: `${dataset.id}/${task.id}`,
              reason: error.message,
            });
          console.error(`${dataset.id}: ${error.message}`);
          continue;
        }
        for (const group of groups)
          try {
            await runGroup(pilot, group, candidate, options, report, mcp);
          } catch (error) {
            for (const task of group.tasks)
              report.failures.push({ task_id: task.id, reason: error.message });
            console.error(`${group.id}: ${error.message}`);
          }
      }
    } else if (pilot.name === "duretrieval") {
      for (const group of await prepareDuRetrieval(pilot, output))
        try {
          await runGroup(pilot, group, candidate, options, report, mcp);
        } catch (error) {
          for (const task of group.tasks)
            report.failures.push({ task_id: task.id, reason: error.message });
          console.error(`${group.id}: ${error.message}`);
        }
    } else if (pilot.name === "aacr") {
      for (const repo of pilot.lock.repositories) {
        try {
          const group = await prepareAacrRepository(pilot, repo, output);
          await runGroup(pilot, group, candidate, options, report, mcp);
        } catch (error) {
          for (const task of pilot.lock.tasks.filter(
            (task) =>
              task.repository === repo.repository &&
              task.revision === repo.commit,
          ))
            report.failures.push({ task_id: task.id, reason: error.message });
          console.error(`${repo.repository}: ${error.message}`);
        }
      }
    } else {
      await verifyQuarrySource(pilot, output);
      for (const task of pilot.lock.tasks) {
        try {
          const group = await prepareQuarryTask(pilot, task, output);
          await runGroup(pilot, group, candidate, options, report, mcp);
        } catch (error) {
          report.failures.push({ task_id: task.id, reason: error.message });
          console.error(`${task.id}: ${error.message}`);
        }
      }
    }
  } catch (error) {
    report.failures.push({ task_id: "suite", reason: error.message });
    console.error(`${pilot.name}: ${error.stack}`);
  }
  const directory = shard ? join(output, "merge") : output;
  fillMissingRows(pilot, report);
  if (options.goldStages)
    report.gold_stages = await writeGoldStages(
      directory,
      pilotStageCalls(pilot, report, options.stageCaptures),
    );
  await writeReport(directory, report, pilot);
  console.log(
    `Report: ${join(directory, shard ? "report.json" : "report.md")}`,
  );
  if (report.status !== "success") process.exitCode = 1;
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
)
  await main();
