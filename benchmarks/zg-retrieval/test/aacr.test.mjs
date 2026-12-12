// SPDX-License-Identifier: Apache-2.0
import assert from "node:assert/strict";
import test from "node:test";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  loadPilot,
  pilotCorpusIds,
  targetsForTask,
} from "../expansion/datasets.mjs";
import {
  AACR_SHARDS,
  aacrCorpusId,
  aacrModelArtifactManifest,
  prepareAacrRepository,
  selectAacrShard,
  validateAacrLock,
  validateAacrSourceAudits,
} from "../expansion/aacr.mjs";
import {
  validatePilotGold,
  summarizePilotEntity,
  verifyPilotGoldSources,
} from "../expansion/gold.mjs";
import {
  createPilotReport,
  fillMissingRows,
  main as runPilot,
  pilotStageCalls,
  searchArguments,
  summarizePilotRows,
  summarizePilotBreakdown,
  writeReport,
} from "../expansion/run.mjs";
import { mergeAacr } from "../expansion/merge-aacr.mjs";
import { repositorySlug } from "../core/corpus.mjs";
import { summarizeIndexCounts } from "../core/index-counts.mjs";
import { writeGoldStages } from "../reports/gold-stages.mjs";
import { summarizeRepeatedQuality } from "../metrics/repetitions.mjs";
import { buildCombined } from "../expansion/combined.mjs";
import {
  PILOT_PROTOCOL,
  PILOT_PREVIEW,
  PILOT_QA_SCORING,
} from "../expansion/config.mjs";
import { scoreFileRetrieval } from "../metrics/files.mjs";
import { scoreNdcg } from "../metrics/ndcg.mjs";
import { objectHash, readJson, run, sha256, writeJson } from "../core/io.mjs";

const data = new URL("../expansion/data/aacr.json", import.meta.url);
const gold = new URL("../expansion/gold/aacr.json", import.meta.url);

test("AACR model identity follows model file contents across mirrors", async (t) => {
  const cache = await mkdtemp(join(tmpdir(), "aacr-model-identity-"));
  t.after(() => rm(cache, { recursive: true, force: true }));
  const snapshot = (namespace, revision) =>
    join(cache, namespace, "minishlab--potion-code-16M-v2", revision);
  const primary = snapshot("model2vec", "hf-revision");
  const fallback = snapshot("modelscope/model2vec", "ms-revision");
  const install = async (path) => {
    await mkdir(join(path, "tokenizer"), { recursive: true });
    await writeFile(join(path, "model.safetensors"), "weights");
    await writeFile(join(path, "tokenizer/tokenizer.json"), "tokenizer");
  };
  await assert.rejects(
    aacrModelArtifactManifest(cache),
    /model files are missing/,
  );
  await install(primary);
  const manifest = await aacrModelArtifactManifest(cache);
  assert.deepEqual(manifest.entries, [
    { path: "model.safetensors", sha256: sha256("weights") },
    { path: "tokenizer.json", sha256: sha256("tokenizer") },
  ]);
  await writeFile(join(cache, "unrelated"), "ignored");
  await writeFile(join(primary, "tokenizer/tokenizer_config.json"), "ignored");
  await install(fallback);
  assert.deepEqual(await aacrModelArtifactManifest(cache), manifest);
  await writeFile(join(fallback, "model.safetensors"), "different weights");
  await assert.rejects(aacrModelArtifactManifest(cache), /snapshots disagree/);
  await rm(primary, { recursive: true });
  assert.notEqual(
    (await aacrModelArtifactManifest(cache)).sha256,
    manifest.sha256,
  );
  await writeFile(join(fallback, "model.safetensors"), "weights");
  assert.deepEqual(await aacrModelArtifactManifest(cache), manifest);
});

test("AACR reuses pilot contracts for seven inputs and their reviewed targets", async () => {
  const pilot = await loadPilot("aacr");
  assert.deepEqual(
    pilot.lock.tasks.map((t) => t.id),
    ["Q02", "Q03", "Q04", "Q05", "Q07", "Q09", "E01"],
  );
  assert.equal(pilotCorpusIds(pilot).length, 4);
  assert.deepEqual(pilot.modes, ["hybrid", "fts", "vector"]);
  // Seven queries, three modes and five calls per question and mode.
  assert.equal(pilot.modes.length * pilot.lock.tasks.length * 5, 105);
  assert.deepEqual(
    Object.values(pilot.gold.tasks).map((t) => t.targets.length),
    [6, 4, 4, 1, 4, 1, 4],
  );
  const review = JSON.parse(
    await readFile(
      new URL("../expansion/gold/aacr-review.json", import.meta.url),
    ),
  );
  assert.match(review.evidence_archive.sha256, /^[a-f0-9]{64}$/);
  for (const task of pilot.lock.tasks) {
    assert.deepEqual(
      review.queries[task.id].target_ids,
      pilot.gold.tasks[task.id].targets.map((t) => t.source_id),
    );
    assert.deepEqual(
      targetsForTask(pilot, task).map((t) => t.path),
      pilot.gold.tasks[task.id].files.map((t) => t.path),
    );
    for (const mode of pilot.modes) {
      const args = searchArguments(task, "/corpus", mode);
      assert.equal(mode === "hybrid" ? args.query : args[mode][0], task.query);
      assert.equal(args.limit, 10);
      assert.equal(args.preview, "full");
    }
  }
  const bytes = await readFile(data);
  const labels = JSON.parse(await readFile(gold));
  validatePilotGold(labels, pilot.lock, bytes);
  const changed = structuredClone(pilot.lock);
  changed.tasks[0].query += " changed";
  assert.throws(() => validateAacrLock(changed));
  const wrongRole = structuredClone(pilot.lock);
  wrongRole.tasks.find((task) => task.id === "Q09").evaluation_role =
    "semantic";
  assert.throws(() => validateAacrLock(wrongRole));
  labels.source_lock_sha256 = "0".repeat(64);
  assert.throws(
    () => validatePilotGold(labels, pilot.lock, bytes),
    /source lock/,
  );
});

test("AACR upstream license texts match their checksums and pinned commits", async () => {
  const pilot = await loadPilot("aacr");
  const { sources } = JSON.parse(
    await readFile(
      new URL("../expansion/gold/aacr-source-licenses.json", import.meta.url),
    ),
  );
  const pinned = new Map(
    pilot.lock.repositories.map((repo) => [repo.repository, repo.commit]),
  );
  assert.ok(sources.length > 0);
  for (const source of sources) {
    assert.equal(pinned.get(source.repository), source.commit);
    assert.match(source.path ?? "", /^[\w./+-]+$/);
    assert.equal(sha256(source.text), source.sha256, source.path);
  }
  // Every indexed repository ships at least one recorded license or notice.
  assert.deepEqual(
    [...new Set(sources.map((source) => source.repository))].sort(),
    [...pinned.keys()].sort(),
  );
});

test("AACR rejects wrong trees, changed files and stale indexes", async (t) => {
  const directory = await mkdtemp(join(tmpdir(), "aacr-source-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const root = join(directory, "corpus", "example__repo");
  await mkdir(root, { recursive: true });
  await run("git", ["init", "--quiet", root]);
  await writeFile(join(root, "sample.rs"), "fn sample() {}\n");
  await run("git", ["-C", root, "add", "sample.rs"]);
  await run("git", [
    "-C",
    root,
    "-c",
    "user.name=Fixture",
    "-c",
    "user.email=fixture@example.invalid",
    "-c",
    "core.hooksPath=/dev/null",
    "commit",
    "--quiet",
    "-m",
    "fixture",
  ]);
  const repo = {
    repository: "example/repo",
    commit: (await run("git", ["-C", root, "rev-parse", "HEAD"])).stdout.trim(),
    tree_oid: (
      await run("git", ["-C", root, "rev-parse", "HEAD^{tree}"])
    ).stdout.trim(),
  };
  const pilot = await loadPilot("aacr");
  pilot.lock.tasks = [
    { id: "fixture", repository: repo.repository, revision: repo.commit },
  ];
  pilot.gold.tasks = { fixture: { files: [{ path: "sample.rs" }] } };
  const group = await prepareAacrRepository(pilot, repo, directory);
  assert.equal(group.tasks.length, 1);
  assert.ok(group.indexArguments.includes("--iglob"));
  await assert.rejects(
    prepareAacrRepository(
      pilot,
      { ...repo, tree_oid: "0".repeat(40) },
      directory,
    ),
  );
  await writeFile(join(root, "sample.rs"), "fn changed() {}\n");
  await assert.rejects(
    prepareAacrRepository(pilot, repo, directory),
    /pristine/,
  );
  await writeFile(join(root, "sample.rs"), "fn sample() {}\n");
  await mkdir(join(root, ".zvec-grep"));
  await assert.rejects(
    prepareAacrRepository(pilot, repo, directory),
    /fresh index/,
  );
});

test("shared verification rejects changed evidence bytes", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "aacr-evidence-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const bytes = Buffer.from("fn sample() {}\n");
  await writeFile(join(root, "sample.rs"), bytes);
  const labels = {
    tasks: {
      fixture: {
        files: [
          { path: "sample.rs", bytes: bytes.length, sha256: sha256(bytes) },
        ],
        targets: [
          {
            source_id: "sample",
            path: "sample.rs",
            start_line: 1,
            end_line: 1,
            start_byte: 0,
            end_byte: bytes.length,
            sha256: sha256(bytes),
          },
        ],
      },
    },
  };
  const group = { root, tasks: [{ id: "fixture" }] };
  await verifyPilotGoldSources(labels, group);
  await writeFile(join(root, "sample.rs"), "fn changed() {}\n");
  await assert.rejects(verifyPilotGoldSources(labels, group), /Changed Gold/);
});

test("lookup control cannot lift semantic quality or alter native ranks", async () => {
  const pilot = await loadPilot("aacr");
  const rows = pilot.lock.tasks.map((task) => {
    const entry = pilot.gold.tasks[task.id];
    const targets = targetsForTask(pilot, task);
    const items =
      task.evaluation_role === "lookup_control"
        ? [{ path: targets[0].path, rank: 1 }]
        : [];
    const calls = Array.from({ length: 5 }, (_, i) => ({
      repetition: i + 1,
      status: "success",
      latency_ms: 10,
      items,
    }));
    return {
      task_id: task.id,
      mode: "hybrid",
      evaluation_role: task.evaluation_role,
      status: "success",
      output_bytes: 10,
      calls,
      quality_mean: summarizeRepeatedQuality(calls, targets, {
        includeFileRecall: true,
      }),
      qa_quality_mean: summarizePilotEntity(calls, entry),
    };
  });
  const result = summarizePilotRows(rows, ["hybrid"], 7)[0];
  assert.equal(result.completed, 7);
  assert.equal(result.metrics.file_hit_at_10, 0);
  assert.equal(result.lookup_control.metrics.file_hit_at_10, 1);
  assert.equal(result.measurements.latency_sample_count, 35);
  const entry = pilot.gold.tasks.Q09;
  const target = entry.targets[0];
  const items = [
    ...Array.from({ length: 10 }, (_, i) => ({
      path: "other.rs",
      rank: i + 1,
    })),
    ...target.evidence_sets[0].spans.map((range, index) => ({
      path: target.path,
      rank: 11 + index,
      start_byte: range.start_byte,
      end_byte: range.end_byte,
    })),
  ];
  const calls = Array.from({ length: 5 }, (_, i) => ({
    repetition: i + 1,
    status: "success",
    items,
  }));
  assert.ok(summarizePilotEntity(calls, entry));
  assert.equal(calls[0].items[10].rank, 11);
});

async function successfulAacrReport() {
  const pilot = await loadPilot("aacr");
  const candidateCommit = "a".repeat(40);
  const rows = pilot.lock.tasks.flatMap((task) =>
    pilot.modes.map((mode) => {
      const targets = targetsForTask(pilot, task);
      const items =
        task.id === "E01" && mode === "hybrid"
          ? [
              {
                rank: 1,
                path: "Task.java",
                range: { kind: "text", start_line: 3, end_line: 3 },
                matched_by: "fts",
              },
            ]
          : [];
      const calls = Array.from({ length: 5 }, (_, i) => ({
        repetition: i + 1,
        status: "success",
        latency_ms: 1,
        items,
      }));
      return {
        task_id: task.id,
        corpus_id: aacrCorpusId({
          repository: task.repository,
          commit: task.revision,
        }),
        query: task.query,
        evaluation_role: task.evaluation_role,
        mode,
        targets,
        calls,
        status: "success",
        group_integrity: "verified",
        output_bytes: 0,
        items,
        file: scoreFileRetrieval(items, targets),
        ndcg: scoreNdcg(items, targets),
        quality_mean: summarizeRepeatedQuality(calls, targets, {
          includeFileRecall: true,
        }),
        qa_quality_mean: summarizePilotEntity(calls, pilot.gold.tasks[task.id]),
      };
    }),
  );
  return {
    schema_version: 3,
    protocol: PILOT_PROTOCOL,
    preview: PILOT_PREVIEW,
    quality_aggregation: "mean_of_five",
    qa_gold: pilot.gold.identity,
    qa_scoring: PILOT_QA_SCORING,
    suite: pilot.lock.suite,
    model: pilot.model,
    candidate_commit: candidateCommit,
    status: "success",
    source_audits: Object.fromEntries(
      pilot.lock.repositories.map((repo) => [
        aacrCorpusId(repo),
        {
          commit: repo.commit,
          source_sha256: sha256(repo.commit),
          model_sha256: sha256(pilot.model),
          verified: true,
        },
      ]),
    ),
    rows,
    failures: [],
    summary: summarizePilotRows(rows, pilot.modes, 7),
    breakdown: summarizePilotBreakdown(pilot, rows),
  };
}

test("AACR shard selection is opt-in and restricted to the two pinned groups", async () => {
  const pilot = await loadPilot("aacr");
  const parts = AACR_SHARDS.map((name) => selectAacrShard(pilot, name));
  assert.deepEqual(parts.flatMap(pilotCorpusIds), pilotCorpusIds(pilot));
  assert.deepEqual(
    parts.flatMap((p) => p.lock.tasks),
    pilot.lock.tasks,
  );
  assert.deepEqual(
    parts[1].lock.tasks.map((task) => task.id),
    ["E01"],
  );
  const args = ["--package", "unused", "--output", "unused", "--suite"];
  await assert.rejects(
    runPilot([...args, "quarry", "--aacr-shard", "other"]),
    /requires --suite aacr/,
  );
  await assert.rejects(
    runPilot([...args, "aacr", "--aacr-shard", "all"]),
    /unknown AACR shard/,
  );
});

async function aacrShards(t, capture) {
  const input = await mkdtemp(join(tmpdir(), "aacr-shards-"));
  t.after(() => rm(input, { recursive: true, force: true }));
  const full = await successfulAacrReport();
  const pilot = await loadPilot("aacr");
  const commit = full.candidate_commit;
  const captures = new Map();
  for (const shard of AACR_SHARDS) {
    const selected = selectAacrShard(pilot, shard);
    const directory = join(input, shard, "merge");
    const part = createPilotReport(selected, commit, capture);
    part.aacr_shard = shard;
    part.package = {
      name: "@zvec/zvec-grep",
      version: "1.0.0",
      runtime: "rust-native",
      tarball_sha256: sha256("tarball"),
      consumer_lock_sha256: sha256("lock"),
    };
    const ids = pilotCorpusIds(selected);
    for (const id of ids) {
      part.index_seconds[id] = 10;
      part.source_audits[id] = full.source_audits[id];
    }
    part.index_counts = summarizeIndexCounts(
      ids.map((id) => ({ id, entities: 30, fragments: 40 })),
    );
    part.rows = full.rows.filter((row) => ids.includes(row.corpus_id));
    for (const row of part.rows) {
      const raw = join(input, shard, "evidence", row.corpus_id, "raw");
      await mkdir(raw, { recursive: true });
      const task = selected.lock.tasks.find(({ id }) => id === row.task_id);
      const root = join(input, "corpus", repositorySlug(task.repository));
      const request = {
        name: "zvec_grep_search",
        arguments: searchArguments(task, root, row.mode),
      };
      const text = row.items.length
        ? "freshness: fresh\n#1 matchedBy=fts Task.java:3\n3\t示例"
        : "freshness: fresh\nNo matches.";
      row.output_bytes = Buffer.byteLength(text);
      for (const call of row.calls) {
        call.latency_ms = shard === "elasticsearch" ? 50 : 1;
        const name = `${row.task_id}-${row.mode}-${call.repetition}.json`;
        const response = { content: [{ type: "text", text }] };
        if (capture && name === "E01-fts-1.json") {
          const trace = {
            version: 1,
            group_id: "Q1",
            limit: 10,
            index_observed: true,
            index_read_ms: 1,
            routes: { fts: {} },
            files: {},
            watched_paths: row.targets.map(({ path }) => path),
            sizes: { merged: 0, fused: 0, loaded: 0, selected: 0 },
          };
          response._meta = { zg_stage_trace: [trace] };
          captures.set("E01/fts/1", trace);
        }
        const bytes = JSON.stringify({ request, response });
        await writeFile(join(raw, name), bytes);
        call.raw_sha256 = sha256(bytes);
      }
    }
    if (capture)
      part.gold_stages = await writeGoldStages(
        directory,
        pilotStageCalls(selected, part, captures),
      );
    await writeReport(directory, part, selected);
  }
  return { input, full, pilot, commit, captures };
}

test("merging AACR shards recomputes the seven-query summary and all stage calls", async (t) => {
  const { input, full, pilot, commit, captures } = await aacrShards(t, true);
  const output = join(input, "output");
  await mergeAacr(input, output, commit, true);
  const report = await readJson(join(output, "report.json"));
  assert.equal(report.status, "success");
  assert.equal(report.aacr_shard, undefined);
  assert.deepEqual(report.rows, JSON.parse(JSON.stringify(full.rows)));
  assert.deepEqual(
    report.summary,
    summarizePilotRows(full.rows, pilot.modes, 7),
  );
  assert.deepEqual(report.breakdown, summarizePilotBreakdown(pilot, full.rows));
  assert.equal(report.summary[0].measurements.latency_ms_mean, 8);
  assert.deepEqual(report.source_audits, full.source_audits);
  assert.equal(report.index_counts.entities, 120);
  assert.equal(report.index_counts.fragments, 160);
  assert.equal(report.gold_stages.calls, 105);
  assert.equal(report.gold_stages.observed_calls, 1);
  const stages = await readJson(join(output, "gold-stages.json"));
  assert.deepEqual(stages.summary, report.gold_stages);
  assert.equal(
    objectHash(stages.calls),
    objectHash(pilotStageCalls(pilot, full, captures)),
  );
  assert.match(await readFile(join(output, "report.md"), "utf8"), /7\/7/);
  await assert.rejects(mergeAacr(input, output, commit, true), /EEXIST/);
});

test("AACR checks the public request, ranking and fifth output even with matching raw hashes", async (t) => {
  const { input, commit } = await aacrShards(t, false);
  const shard = join(input, "elasticsearch");
  const path = join(shard, "merge", "report.json");
  const part = await readJson(path);
  const row = part.rows.find((r) => r.mode === "hybrid");
  const raw = join(shard, "evidence", row.corpus_id, "raw");
  const original = await readFile(join(raw, "E01-hybrid-1.json"), "utf8");
  const text = JSON.parse(original).response.content[0].text;
  for (const [key, change] of Object.entries({
    query: (r) => (r.request.arguments.query = "wrong query"),
    corpus: (r) => (r.request.arguments.root = "/tmp/corpus/another__repo"),
    error: (r) => (r.response.isError = true),
    malformed: (r) => (r.response = {}),
    path: (r) => (r.response.content[0].text = text.replace("Task", "Test")),
    range: (r) => (r.response.content[0].text = text.replace(":3", ":3-4")),
    route: (r) => (r.response.content[0].text = text.replace("fts", "vector")),
    bytes: (r) => (r.response.content[0].text += "!"),
  })) {
    const evidence = JSON.parse(original);
    change(evidence);
    const bytes = JSON.stringify(evidence);
    const repetition = key === "bytes" ? 5 : 1;
    const file = join(raw, `E01-hybrid-${repetition}.json`);
    await writeFile(file, bytes);
    row.calls[repetition - 1].raw_sha256 = sha256(bytes);
    await writeJson(path, part);
    const result = await mergeAacr(input, join(input, key), commit);
    assert.equal(result.status, "failed", key);
    assert.equal(result.summary[0].completed, 6);
    await writeFile(file, original);
    row.calls[repetition - 1].raw_sha256 = sha256(original);
  }
});

test("AACR keeps failed MCP calls even without a parseable response", async (t) => {
  const { input, pilot, commit } = await aacrShards(t, false);
  const shard = join(input, "elasticsearch");
  const part = await readJson(join(shard, "merge", "report.json"));
  const row = part.rows.find((r) => r.mode === "fts");
  const file = join(shard, "evidence", row.corpus_id, "raw", "E01-fts-1.json");
  const { request } = await readJson(file);
  const bytes = JSON.stringify({ request, response: { isError: true } });
  await writeFile(file, bytes);
  const reason = "MCP product error";
  Object.assign(row.calls[0], {
    status: "failed",
    items: null,
    error: reason,
    raw_sha256: sha256(bytes),
  });
  row.status = "failed";
  delete row.qa_quality_mean;
  delete row.quality_mean;
  part.failures.push({ task_id: "E01", mode: "fts", repetition: 1, reason });
  await writeReport(
    join(shard, "merge"),
    part,
    selectAacrShard(pilot, "elasticsearch"),
  );
  const report = await mergeAacr(input, join(input, "result"), commit);
  assert.equal(report.status, "failed");
  assert.deepEqual(report.failures, part.failures);
  assert.deepEqual(
    report.rows.find((r) => r.task_id === "E01" && r.mode === "fts"),
    row,
  );
});

test("AACR keeps each shard's preparation failure and specific row diagnostics", async (t) => {
  const input = await mkdtemp(join(tmpdir(), "aacr-failures-"));
  t.after(() => rm(input, { recursive: true, force: true }));
  const pilot = await loadPilot("aacr");
  const commit = "a".repeat(40);
  for (const shard of AACR_SHARDS) {
    const selected = selectAacrShard(pilot, shard);
    const part = createPilotReport(selected, commit, false);
    part.aacr_shard = shard;
    part.failures.push({ task_id: "suite", reason: `${shard} install failed` });
    fillMissingRows(selected, part);
    if (shard === "other") part.rows[0].reason = "specific failure";
    await writeReport(join(input, shard, "merge"), part, selected);
  }
  const report = await mergeAacr(input, join(input, "result"), commit);
  assert.equal(report.status, "failed");
  assert.deepEqual(
    report.failures.map(({ task_id }) => task_id),
    pilot.lock.tasks.map(({ id }) => id),
  );
  assert.equal(report.rows[0].reason, "specific failure");
  for (const row of report.rows.slice(1)) {
    const shard = row.task_id === "E01" ? "elasticsearch" : "other";
    assert.equal(row.reason, `${shard} install failed`);
  }
});

test("AACR merge rejects missing shards or stage calls without dropping questions", async (t) => {
  const { input, commit } = await aacrShards(t, true);
  const path = join(input, "elasticsearch", "merge", "gold-stages.json");
  const stages = await readJson(path);
  await writeJson(path, { ...stages, calls: stages.calls.slice(1) });
  const invalid = await mergeAacr(input, join(input, "invalid"), commit, true);
  assert.equal(invalid.status, "failed");
  assert.equal(invalid.gold_stages.calls, 105);
  await rm(join(input, "other"), { recursive: true });
  await writeJson(path, stages);
  const partial = await mergeAacr(input, join(input, "partial"), commit, true);
  assert.equal(partial.status, "failed");
  assert.equal(partial.rows.length, 21);
  assert.equal(partial.summary[0].completed, 1);
  assert.equal(partial.summary[0].planned, 7);
  assert.equal(partial.index_counts.entities, null);
  assert.ok(
    partial.failures.some((failure) => failure.reason.includes("ENOENT")),
  );
});

test("AACR merge verifies run identities, source audits, rows and failures without stage capture", async (t) => {
  const { input, commit } = await aacrShards(t, false);
  const valid = await mergeAacr(input, join(input, "valid"), commit);
  assert.equal(valid.status, "success");
  assert.equal(valid.gold_stages, undefined);
  const missingStages = await mergeAacr(
    input,
    join(input, "no-stages"),
    commit,
    true,
  );
  assert.equal(missingStages.status, "failed");
  assert.equal(missingStages.gold_stages.observed_calls, 0);
  const path = join(input, "elasticsearch", "merge", "report.json");
  const original = await readJson(path);
  for (const [key, change] of Object.entries({
    commit: (p) => (p.candidate_commit = "b".repeat(40)),
    package: (p) => (p.package.tarball_sha256 = sha256("different")),
    model: (p) =>
      (Object.values(p.source_audits)[0].model_sha256 = sha256("different")),
    source: (p) => (Object.values(p.source_audits)[0].verified = false),
    evidence: (p) => (p.rows[0].calls[0].raw_sha256 = sha256("different")),
    duplicate: (p) => p.rows.push(p.rows[0]),
    missing: (p) => p.rows[0].calls.pop(),
    failure: (p) => {
      p.failures.push({ task_id: "E01", reason: "failed fixture" });
      p.status = "failed";
    },
  })) {
    const part = structuredClone(original);
    change(part);
    await writeJson(path, part);
    const result = await mergeAacr(input, join(input, key), commit);
    assert.equal(result.status, "failed", key);
    assert.equal(result.rows.length, 21);
    assert.ok(result.failures.length);
    if (key === "failure")
      assert.equal(result.failures[0].reason, "failed fixture");
  }
});

test("combined reports bind the control role and Gold identity to frozen inputs", async () => {
  const report = await successfulAacrReport();
  const { rows, candidate_commit: candidateCommit } = report;
  const check = async () =>
    (await buildCombined({ aacr: report, candidateCommit })).pilots.aacr;
  assert.equal((await check()).status, "success");
  rows.find((row) => row.task_id === "Q09").evaluation_role = "semantic";
  assert.match((await check()).error, /Changed query role/);
  rows.find((row) => row.task_id === "Q09").evaluation_role = "lookup_control";
  report.qa_gold.sha256 = "0".repeat(64);
  assert.match((await check()).error, /Gold changed/);
});

test("successful AACR aggregates require pinned source audits and query corpus bindings", async () => {
  const report = await successfulAacrReport();
  const check = async (aacr) =>
    (await buildCombined({ aacr, candidateCommit: report.candidate_commit }))
      .pilots.aacr;
  const audits = report.source_audits;
  const [first, other] = Object.keys(audits);
  const { [first]: audit, ...otherAudits } = audits;
  const verified = await check(report);
  assert.equal(verified.status, "success");
  assert.deepEqual(verified.report.source_audits, audits);
  const rejects = async (overrides, error) => {
    const result = await check({ ...report, ...overrides });
    assert.equal(result.status, "invalid");
    assert.match(result.error, error);
  };
  await rejects({ source_audits: undefined }, /Missing AACR source audits/);
  await rejects({ source_audits: otherAudits }, /pinned repositories/);
  await rejects(
    { source_audits: { ...audits, extra: audit } },
    /pinned repositories/,
  );
  for (const [fields, error] of [
    [{ verified: false }, /unverified AACR source audit/],
    [{ commit: audits[other].commit }, /wrong AACR source commit/],
    [{ source_sha256: "invalid" }, /invalid AACR source hash/],
    [{ model_sha256: objectHash([]) }, /empty AACR local model manifest/],
    [
      { model_sha256: sha256("another model") },
      /model hash differs across repositories/,
    ],
  ]) {
    await rejects(
      { source_audits: { ...audits, [first]: { ...audit, ...fields } } },
      error,
    );
  }
  const [row, ...otherRows] = report.rows;
  await rejects(
    { rows: [{ ...row, corpus_id: first }, ...otherRows] },
    /Wrong AACR corpus for Q02/,
  );
});

test("remote AACR reports leave the model artifact identity unavailable", async () => {
  const { lock, model } = await loadPilot("aacr", { embedding: "remote" });
  const { source_audits: audits } = await successfulAacrReport();
  for (const audit of Object.values(audits))
    audit.model_sha256 = objectHash([]);
  const normalized = validateAacrSourceAudits(audits, lock, model);
  assert.ok(
    Object.values(normalized).every((audit) => audit.model_sha256 === null),
  );
  assert.deepEqual(
    validateAacrSourceAudits(normalized, lock, model),
    normalized,
  );
});

test("E01 preserves its derived query and requires both spans of each evidence group", async () => {
  const pilot = await loadPilot("aacr");
  const task = pilot.lock.tasks.find((task) => task.id === "E01");
  const review = JSON.parse(
    await readFile(
      new URL("../expansion/gold/aacr-review.json", import.meta.url),
    ),
  );
  const origin = review.queries.E01.query_origin;
  assert.equal(sha256(origin.tool_input), origin.sha256);
  assert.deepEqual(JSON.parse(origin.tool_input), [task.query]);
  assert.equal(origin.backend_normalization, "unknown");
  assert.equal(
    pilot.lock.tasks.some((task) => task.id === "C01"),
    false,
  );
  const entry = pilot.gold.tasks.E01;
  const spans = entry.targets.flatMap((target) =>
    (target.evidence_sets?.[0].spans ?? [target]).map((span) => ({
      sourceId: target.source_id,
      path: target.path,
      span,
    })),
  );
  assert.equal(spans.length, 6);
  // Independent byte ranges from the pinned source for all five F2–F4 spans.
  const evidenceBytes = new Map([
    [174, { start_byte: 8789, end_byte: 8928 }],
    [209, { start_byte: 11431, end_byte: 11731 }],
    [312, { start_byte: 15431, end_byte: 15844 }],
    [391, { start_byte: 18423, end_byte: 18875 }],
    [403, { start_byte: 18887, end_byte: 19610 }],
  ]);
  for (const { sourceId, span } of spans) {
    if (sourceId === "E01-F1") continue;
    assert.equal(span.source_text, span.source_text.trim(), sourceId);
    assert.deepEqual(
      { start_byte: span.start_byte, end_byte: span.end_byte },
      evidenceBytes.get(span.start_line),
      sourceId,
    );
  }
  const items = spans.map(({ path, span }, index) => ({
    path,
    rank: index + 1,
    range: {
      kind: "text",
      start_line: span.start_line,
      end_line: span.end_line,
    },
    source_bytes: {
      start_byte: span.start_byte,
      end_byte: span.end_byte,
    },
  }));
  const score = (items) =>
    summarizePilotEntity(
      Array.from({ length: 5 }, (_, index) => ({
        repetition: index + 1,
        status: "success",
        items,
      })),
      entry,
    ).entity.recall_at_10;
  assert.equal(score(items), 1);
  for (const index of [1, 2, 4, 5]) {
    assert.equal(
      score(
        items.map((item, i) =>
          i === index ? { ...item, path: "unrelated.java" } : item,
        ),
      ),
      0.75,
    );
    const partial = structuredClone(items);
    partial[index].source_bytes.end_byte -= 1;
    assert.equal(score(partial), 0.75);
  }
  assert.equal(
    score([
      ...Array.from({ length: 10 }, (_, i) => ({
        path: "unrelated.java",
        rank: i + 1,
      })),
      ...items.map((item) => ({ ...item, rank: item.rank + 10 })),
    ]),
    0,
  );
});
