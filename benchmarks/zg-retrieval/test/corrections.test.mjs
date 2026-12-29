import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { sha256 } from "../core/io.mjs";
import { applyCorrections } from "../expansion/corrections.mjs";
import {
  loadPilot,
  originalTargetsForTask,
  targetsForTask,
} from "../expansion/datasets.mjs";
import {
  summarizePilotEntity,
  verifyPilotGoldSources,
} from "../expansion/gold.mjs";

const source = (path) =>
  readFile(new URL(`../expansion/${path}.json`, import.meta.url));
const quarry = await loadPilot("quarry", { embedding: "local" });
const quarryV2 = await loadPilot("quarry", {
  reviewedGoldId: "quarry20-entity-v2",
});
const du = await loadPilot("duretrieval", { embedding: "local" });

function score(entry, target, name = "quarry") {
  return scoreTargets(entry, [target], name);
}

function scoreTargets(entry, targets, name = "quarry") {
  const items = targets.map(
    ({ path, start_line, end_line, start_byte, end_byte }, index) => ({
      rank: index + 1,
      path,
      range: { kind: "text", start_line, end_line },
      source_bytes: { start_byte, end_byte },
    }),
  );
  const calls = [1, 2, 3, 4, 5].map((repetition) => ({
    repetition,
    status: "success",
    items,
  }));
  return summarizePilotEntity(calls, entry, name);
}

test("v2 corrections bind the original Gold and preserve upstream labels", async () => {
  for (const { name, lock, gold } of [quarryV2, du]) {
    const original = await source(`gold/${name}`);
    const patch = await source(`gold/corrections-${name}-v2`);
    assert.deepEqual(lock, JSON.parse(await source(`data/${lock.suite}`)));
    assert.deepEqual(gold.originalTasks, JSON.parse(original).tasks);
    assert.equal(gold.originalIdentity.sha256, sha256(original));
    assert.equal(gold.identity.id, `${lock.suite}-entity-v2`);
    assert.equal(gold.identity.sha256, sha256(patch));
    const base = { identity: gold.originalIdentity, tasks: gold.originalTasks };
    const changed = JSON.parse(patch);
    changed.base_gold_sha256 = "f".repeat(64);
    assert.throws(() => applyCorrections(base, lock, changed, 2), /pinned/);
    const invalid = JSON.parse(patch);
    const addition = Object.values(invalid.tasks).find((t) => t.add_targets);
    addition.add_targets[0].path = "other";
    assert.throws(() => applyCorrections(base, lock, invalid, 2), /Wrong/);
  }
});

test("Quarry v3 pins v2 and changes only questions 2 and 3", async () => {
  const { lock, gold } = quarry;
  const patch = await source("gold/corrections-quarry-v3");
  assert.deepEqual(gold.identity, {
    id: "quarry20-entity-v3",
    sha256: sha256(patch),
  });
  assert.equal(
    JSON.parse(patch).base_gold_sha256,
    quarryV2.gold.identity.sha256,
  );
  assert.deepEqual(gold.originalTasks, quarryV2.gold.originalTasks);
  assert.deepEqual(gold.originalIdentity, quarryV2.gold.originalIdentity);
  for (const [index, task] of lock.tasks.entries()) {
    if (![1, 2].includes(index))
      assert.deepEqual(gold.tasks[task.id], quarryV2.gold.tasks[task.id]);
  }
  const entries = Object.values(gold.tasks);
  assert.equal(entries.flatMap((entry) => entry.targets).length, 105);
  assert.equal(
    entries.filter((entry) => !entry.dispute).flatMap((entry) => entry.targets)
      .length,
    102,
  );
});

test("Quarry #2 includes the stored dial callback as well as its declaration and wiring", () => {
  const id = quarry.lock.tasks[1].id;
  const entry = quarry.gold.tasks[id];
  const previous = quarryV2.gold.tasks[id];
  assert.equal(previous.targets.length, 4);
  const declaration = previous.targets.at(-1);
  assert.equal(declaration.symbol, "RoundTripper.Dial");
  assert.deepEqual([declaration.start_line, declaration.end_line], [44, 47]);
  assert.deepEqual(entry.targets.slice(0, -1), previous.targets);
  assert.deepEqual(entry.files, previous.files);
  const field = entry.targets.at(-1);
  assert.equal(field.path, "http3/client.go");
  assert.equal(field.symbol, "client.dialer");
  assert.deepEqual(
    [field.start_line, field.end_line, field.start_byte, field.end_byte],
    [40, 40, 758, 857],
  );
  assert.equal(
    field.sha256,
    sha256(
      "dialer       func(network, addr string, tlsCfg *tls.Config, cfg *quic.Config) (quic.Session, error)",
    ),
  );
  assert.equal(score(previous, field).entity.hit_at_1, 0);
  assert.equal(score(entry, field).entity.recall_at_10, 1 / 5);
  // Code matches the entire line even when the last byte is omitted.
  assert.equal(
    score(entry, { ...field, end_byte: field.end_byte - 1 }).entity.hit_at_1,
    1,
  );
  assert.equal(
    score(entry, { ...field, start_line: 41, end_line: 41 }).entity.hit_at_1,
    0,
  );
});

test("Quarry #3 scores the two public API comments, never implementation functions alone", () => {
  const task = quarry.lock.tasks[2];
  const published = quarry.gold.originalTasks[task.id];
  const entry = quarry.gold.tasks[task.id];
  assert.deepEqual(targetsForTask(quarry, task), [
    { path: "http3/roundtrip.go" },
  ]);
  assert.deepEqual(
    entry.targets.map((t) => [t.symbol, t.start_line, t.end_line]),
    [
      ["RoundTripper", 22, 23],
      ["RoundTripper.Dial", 49, 52],
    ],
  );
  assert.equal(published.targets.length, 7);
  assert.equal(
    scoreTargets(published, published.targets).entity.recall_at_10,
    1,
  );
  assert.equal(scoreTargets(entry, published.targets).entity.recall_at_10, 0);
  const writer = published.targets.find(
    (t) => t.path === "http3/request_writer.go",
  );
  const miss = score(entry, writer);
  assert.equal(miss.file.hit_at_1, 0);
  assert.equal(miss.entity.hit_at_1, 0);
  assert.equal(miss.entity.rr_at_10, 0);
  const [type, dial] = entry.targets;
  assert.equal(score(entry, dial).entity.recall_at_10, 0.5);
  assert.equal(scoreTargets(entry, [type, dial]).entity.recall_at_10, 1);
  assert.equal(scoreTargets(entry, [writer, type, dial]).entity.rr_at_10, 0.5);
});

test("Quarry scores the requested error class and preserves disputed labels", () => {
  const { lock, gold } = quarry;
  const revised = lock.tasks.map((task) => gold.tasks[task.id]);
  const error = lock.tasks[14];
  const old = gold.originalTasks[error.id];
  assert.deepEqual(originalTargetsForTask(quarry, error), [
    { path: "lib/EntryModuleNotFoundError.js" },
  ]);
  assert.deepEqual(targetsForTask(quarry, error), [
    { path: "lib/ModuleNotFoundError.js" },
    { path: "lib/Compilation.js" },
  ]);
  const [ctor] = revised[14].targets;
  assert.equal(score(old, ctor).entity.hit_at_1, 0);
  assert.equal(score(revised[14], ctor).entity.hit_at_1, 1);
  assert.equal(score(revised[14], ctor).entity.recall_at_10, 0.5);
  assert.equal(score(revised[14], old.targets[0]).file.hit_at_1, 0);
  for (const [i, { dispute, ...entry }] of revised.entries()) {
    assert.equal(Boolean(dispute), [4, 18].includes(i));
    if (dispute) assert.deepEqual(entry, gold.originalTasks[lock.tasks[i].id]);
  }
});

test("DuRetrieval preserves school File relevance and adds exact damage evidence", () => {
  const { gold, lock } = du;
  const school = gold.tasks[lock.tasks[0].id];
  assert.deepEqual(school.files, gold.originalTasks[lock.tasks[0].id].files);
  assert.equal(school.targets.length, 1);
  assert.equal(
    school.unresolved.at(-1).source_id,
    "a2635150b429b5f2e7f6a19161e5cd48",
  );
  const task = lock.tasks[9];
  const damage = gold.tasks[task.id];
  const answer = damage.targets.at(-1);
  assert.equal(originalTargetsForTask(du, task).length, 6);
  assert.equal(targetsForTask(du, task).length, 7);
  assert.equal(
    answer.sha256,
    sha256("黄字伤害是指伤害增加数值,而白字是指伤害附加数值"),
  );
  assert.equal(score(damage, answer, du.name).entity.hit_at_1, 1);
  const partial = score(
    damage,
    { ...answer, end_byte: answer.end_byte - 1 },
    du.name,
  );
  assert.equal(partial.file.hit_at_1, 1);
  assert.equal(partial.entity.hit_at_1, 0);
});

test("source checks cover both removed and added files and spans", async (t) => {
  const root = await mkdtemp(join(tmpdir(), "zg-correction-"));
  t.after(() => rm(root, { recursive: true, force: true }));
  const group = { root, tasks: [{ id: "id" }] };
  async function entry(path) {
    const text = "foo\nbar";
    await writeFile(join(root, path), text);
    const target = {
      path,
      start_line: 1,
      end_line: 1,
      start_byte: 0,
      end_byte: 3,
      sha256: sha256("foo"),
    };
    return {
      files: [{ path, sha256: sha256(text), bytes: text.length }],
      targets: [target],
    };
  }
  const old = await entry("old");
  const current = await entry("new");
  const verify = () =>
    verifyPilotGoldSources(
      { tasks: { id: current }, originalTasks: { id: old } },
      group,
    );
  assert.deepEqual([...(await verify()).keys()].sort(), ["new", "old"]);
  current.targets[0].end_line = 2;
  await assert.rejects(verify, /positions disagree/);
  current.targets[0].end_line = 1;
  current.targets[0].end_byte = 2;
  await assert.rejects(verify, /Changed Gold span/);
  current.targets[0].end_byte = 3;
  await writeFile(join(root, "old"), "baz\nbar");
  await assert.rejects(verify, /Changed Gold file/);
});
