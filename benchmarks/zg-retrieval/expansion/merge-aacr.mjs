// SPDX-License-Identifier: Apache-2.0
import assert from "node:assert/strict";
import { mkdir, readFile } from "node:fs/promises";
import { basename, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { repositorySlug } from "../core/corpus.mjs";
import { objectHash, readJson, sha256 } from "../core/io.mjs";
import { readStageTrace } from "../core/gold-stage-capture.mjs";
import { summarizeIndexCounts } from "../core/index-counts.mjs";
import { summarizeIndexSettings } from "../core/index-settings.mjs";
import {
  parseVisibleResponse,
  validateSearchRoute,
} from "../engines/zg/parse.mjs";
import { summarizeGoldStages } from "../metrics/gold-stages.mjs";
import { rankedLocations } from "../metrics/repetitions.mjs";
import { writeGoldStages } from "../reports/gold-stages.mjs";
import {
  AACR_SHARDS,
  aacrCorpusId,
  selectAacrShard,
  validateAacrSourceAudits,
} from "./aacr.mjs";
import { checkPilot } from "./combined.mjs";
import { loadPilot, pilotCorpusIds } from "./datasets.mjs";
import {
  createPilotReport,
  fillMissingRows,
  pilotStageCalls,
  searchArguments,
  writeReport,
} from "./run.mjs";

function verifyCall({ request, response }, task, row, call, name) {
  // Each runner has its own absolute path. The checkout name is deterministic.
  const root = request?.arguments?.root;
  assert.ok(
    typeof root === "string" &&
      isAbsolute(root) &&
      basename(root) === repositorySlug(task.repository),
    `wrong AACR corpus: ${name}`,
  );
  assert.deepEqual(
    request,
    {
      name: "zvec_grep_search",
      arguments: searchArguments(task, root, row.mode),
    },
    `wrong AACR request: ${name}`,
  );
  if (call.status !== "success") return;
  assert.notEqual(response?.isError, true, `AACR product error: ${name}`);
  const parsed = parseVisibleResponse(response);
  validateSearchRoute(parsed.items, row.mode);
  assert.deepEqual(
    rankedLocations(call.items),
    rankedLocations(parsed.items),
    `wrong AACR ranking: ${name}`,
  );
  if (row.status === "success" && call === row.calls.at(-1))
    assert.equal(
      row.output_bytes,
      Buffer.byteLength(parsed.text),
      `wrong AACR output size: ${name}`,
    );
}

async function readShard(root, shard, pilot, commit, capture) {
  const directory = join(root, "merge");
  const part = await readJson(join(directory, "report.json"));
  assert.equal(part.aacr_shard, shard, "wrong AACR shard");
  assert.equal(part.schema_version, 3);
  const checked = checkPilot(pilot, part, commit);
  assert.ok(checked.report, checked.error);
  const ids = pilotCorpusIds(pilot);
  const captures = new Map();
  for (const row of part.rows) {
    if (!row.calls.length) continue;
    // Derive paths from the locked task, never from artifact-supplied paths.
    const task = pilot.lock.tasks.find(({ id }) => id === row.task_id);
    const id = aacrCorpusId({
      repository: task.repository,
      commit: task.revision,
    });
    assert.equal(row.corpus_id, id);
    assert.ok(pilot.modes.includes(row.mode));
    const raw = join(root, "evidence", id, "raw");
    for (const call of row.calls) {
      const name = `${task.id}-${row.mode}-${call.repetition}.json`;
      const bytes = await readFile(join(raw, name));
      assert.equal(
        sha256(bytes),
        call.raw_sha256,
        `changed AACR evidence: ${name}`,
      );
      const evidence = JSON.parse(bytes);
      verifyCall(evidence, task, row, call, name);
      if (capture)
        captures.set(
          `${task.id}/${row.mode}/${call.repetition}`,
          readStageTrace(evidence.response),
        );
    }
  }
  for (const field of ["index_seconds", "source_audits"]) {
    const keys = Object.keys(part[field]);
    assert.ok(
      keys.every((id) => ids.includes(id)),
      `foreign ${field}`,
    );
    if (part.status === "success") assert.equal(keys.length, ids.length);
  }
  if (part.status === "success" || part.package) {
    assert.equal(part.package?.runtime, "rust-native");
    assert.equal(part.package.name, "@zvec/zvec-grep");
    assert.ok(part.package.version);
    assert.match(part.package.tarball_sha256, /^[a-f0-9]{64}$/);
    assert.match(part.package.consumer_lock_sha256, /^[a-f0-9]{64}$/);
  }
  assert.equal(
    !!part.gold_stages,
    capture,
    "AACR stage capture settings differ",
  );
  assert.equal(!!part.gold_stage_source_offsets, capture);
  if (!capture) return { part };
  assert.ok(
    Object.keys(part.gold_stage_source_offsets).every((id) => ids.includes(id)),
  );
  const { summary, calls } = await readJson(
    join(directory, "gold-stages.json"),
  );
  assert.deepEqual(summary, part.gold_stages);
  assert.deepEqual(summary, summarizeGoldStages(calls));
  assert.equal(
    objectHash(calls),
    objectHash(pilotStageCalls(pilot, part, captures)),
    "AACR stage calls differ from raw evidence",
  );
  return { part, calls };
}

export async function mergeAacr(input, output, commit, capture = false) {
  assert.match(commit, /^[a-f0-9]{40}$/, "expected a full candidate SHA");
  const pilot = await loadPilot("aacr");
  await mkdir(output); // Never replace a previous comparison.
  const report = createPilotReport(pilot, commit, capture);
  const stages = [];
  for (const shard of AACR_SHARDS) {
    const selected = selectAacrShard(pilot, shard);
    const failShard = (reason) => {
      for (const task of selected.lock.tasks)
        report.failures.push({ task_id: task.id, reason });
    };
    try {
      const { part, calls } = await readShard(
        join(input, shard),
        shard,
        selected,
        commit,
        capture,
      );
      if (report.package && part.package)
        assert.deepEqual(report.package, part.package, "AACR packages differ");
      const combine = (field) =>
        report[field].corpora.map(
          (entry) =>
            part[field].corpora.find(({ id }) => id === entry.id) ?? entry,
        );
      const counts = summarizeIndexCounts(combine("index_counts"));
      const settings = summarizeIndexSettings(combine("index_settings"));
      const audits = { ...report.source_audits, ...part.source_audits };
      if (Object.keys(audits).length === pilot.lock.repositories.length)
        validateAacrSourceAudits(audits, pilot.lock, pilot.model);

      report.package ??= part.package;
      if (part.started_at < report.started_at) {
        report.started_at = part.started_at;
        report.environment = part.environment;
      }
      report.index_counts = counts;
      report.index_settings = settings;
      report.source_audits = audits;
      Object.assign(report.index_seconds, part.index_seconds);
      report.rows.push(...part.rows);
      for (const failure of part.failures) {
        if (failure.task_id === "suite") failShard(failure.reason);
        else report.failures.push(failure);
      }
      if (part.status === "failed" && !part.failures.length)
        failShard(`${shard} failed`);
      if (calls) {
        stages.push(...calls);
        Object.assign(
          report.gold_stage_source_offsets,
          part.gold_stage_source_offsets,
        );
      }
    } catch (error) {
      failShard(`${shard}: ${error.message}`);
    }
  }
  // Preserve the full denominator and diagnose missing shards as unknown.
  const received = report.rows.length;
  fillMissingRows(pilot, report);
  if (capture) {
    const missing = report.rows.slice(received);
    stages.push(...pilotStageCalls(pilot, { rows: missing }));
    report.gold_stages = await writeGoldStages(output, stages);
  }
  await writeReport(output, report, pilot);
  return report;
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  const { values } = parseArgs({
    options: {
      input: { type: "string" },
      output: { type: "string" },
      "candidate-commit": { type: "string" },
      "gold-stages": { type: "boolean", default: false },
    },
  });
  assert.ok(values.input && values.output, "requires --input and --output");
  const report = await mergeAacr(
    values.input,
    values.output,
    values["candidate-commit"],
    values["gold-stages"],
  );
  if (report.status !== "success") {
    console.error(report.failures);
    process.exitCode = 1;
  }
}
