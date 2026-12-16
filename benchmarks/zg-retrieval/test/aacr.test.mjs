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
  aacrCorpusId,
  aacrModelArtifactManifest,
  prepareAacrRepository,
  validateAacrLock,
  validateAacrSourceAudits,
} from "../expansion/aacr.mjs";
import {
  validatePilotGold,
  summarizePilotEntity,
  verifyPilotGoldSources,
} from "../expansion/gold.mjs";
import {
  searchArguments,
  summarizePilotRows,
  summarizePilotBreakdown,
} from "../expansion/run.mjs";
import { summarizeRepeatedQuality } from "../metrics/repetitions.mjs";
import { buildCombined } from "../expansion/combined.mjs";
import {
  PILOT_PROTOCOL,
  PILOT_PREVIEW,
  LEGACY_PILOT_QA_SCORING,
  PILOT_QA_SCORING,
} from "../expansion/config.mjs";
import { scoreFileRetrieval } from "../metrics/files.mjs";
import { scoreNdcg } from "../metrics/ndcg.mjs";
import { objectHash, run, sha256 } from "../core/io.mjs";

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

test("AACR reuses pilot contracts for its pinned inputs and reviewed targets", async () => {
  const pilot = await loadPilot("aacr");
  assert.equal(pilot.lock.suite, "aacr");
  assert.deepEqual(
    pilot.lock.tasks.map((t) => t.id),
    ["Q02", "Q03", "Q04", "Q05", "Q07", "Q09", "E01", "Q100", "Q42", "Q213"],
  );
  assert.equal(pilotCorpusIds(pilot).length, 7);
  assert.deepEqual(pilot.modes, ["hybrid", "fts", "vector"]);
  assert.deepEqual(
    Object.values(pilot.gold.tasks).map((t) => t.targets.length),
    [6, 4, 4, 1, 4, 1, 4, 1, 10, 1],
  );
  const review = JSON.parse(
    await readFile(
      new URL("../expansion/gold/aacr-review.json", import.meta.url),
    ),
  );
  assert.match(review.evidence_archive.sha256, /^[a-f0-9]{64}$/);
  for (const id of ["Q100", "Q42", "Q213"]) {
    const task = pilot.lock.tasks.find((task) => task.id === id);
    const { query_origin, evidence_archive } = review.queries[id];
    assert.equal(sha256(query_origin.tool_input), query_origin.sha256);
    assert.equal(JSON.parse(query_origin.tool_input).query, task.query);
    assert.match(evidence_archive.sha256, /^[a-f0-9]{64}$/);
  }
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

test("lookup controls cannot lift semantic quality or alter native ranks", async () => {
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
  const result = summarizePilotRows(
    rows,
    ["hybrid"],
    pilot.lock.tasks.length,
  )[0];
  assert.equal(result.completed, pilot.lock.tasks.length);
  assert.equal(result.qa_retrieval.planned_tasks, 8);
  assert.equal(result.metrics.file_hit_at_10, 0);
  assert.deepEqual(Object.keys(result.lookup_controls), ["Q09", "Q213"]);
  assert.equal(result.lookup_controls.Q09.file_recall_at_10, 1);
  assert.equal(result.lookup_controls.Q213.file_recall_at_10, 1);
  assert.equal(result.measurements.latency_sample_count, 5 * rows.length);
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
      const calls = Array.from({ length: 5 }, (_, i) => ({
        repetition: i + 1,
        status: "success",
        latency_ms: 1,
        items: [],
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
        items: [],
        file: scoreFileRetrieval([], targets),
        ndcg: scoreNdcg([], targets),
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
    qa_scoring: LEGACY_PILOT_QA_SCORING,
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
    summary: summarizePilotRows(rows, pilot.modes, pilot.lock.tasks.length),
    breakdown: summarizePilotBreakdown(pilot, rows),
  };
}

test("combined reports bind the control role and Gold identity to frozen inputs", async () => {
  const report = await successfulAacrReport();
  const { rows, candidate_commit: candidateCommit } = report;
  const check = async () =>
    (await buildCombined({ aacr: report, candidateCommit })).pilots.aacr;
  assert.equal((await check()).status, "success");
  report.qa_scoring = PILOT_QA_SCORING;
  assert.match((await check()).error, /scoring rules changed/);
  report.qa_scoring = LEGACY_PILOT_QA_SCORING;
  for (const taskId of ["Q09", "Q213"]) {
    const row = rows.find((row) => row.task_id === taskId);
    row.evaluation_role = "semantic";
    assert.match((await check()).error, /Changed query role/);
    row.evaluation_role = "lookup_control";
  }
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
  const wrongCorpus = report.rows.map((row) =>
    row.task_id === "Q100" && row.mode === "hybrid"
      ? { ...row, corpus_id: first }
      : row,
  );
  await rejects({ rows: wrongCorpus }, /Wrong AACR corpus for Q100/);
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
