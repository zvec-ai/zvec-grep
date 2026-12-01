// Replay the current text scorer against saved, hash-verified responses.
import assert from "node:assert/strict";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { readJson, writeJson, fileHash, inside } from "../core/io.mjs";
import { validateLock } from "./prepare.mjs";
import { parseDetailWithSources } from "./parse-source.mjs";
import { score, CONTRACT, SCORING } from "./score.mjs";
import { loadReference, copyReference, HARNESS_FILES } from "./reference.mjs";
import { summarize } from "./report.mjs";
import { html } from "./html-report.mjs";

const { values } = parseArgs({
  options: { run: { type: "string" }, output: { type: "string" } },
});
assert.ok(values.run && values.output, "--run and --output required");
const input = resolve(values.run),
  output = resolve(values.output);
const report = await readJson(join(input, "report.json")),
  lock = await readJson(join(input, "source.lock.json"));
validateLock(lock);
assert.equal(
  await fileHash(join(input, "source.lock.json")),
  report.lock_sha256,
);
assert.equal(report.protocol.id, CONTRACT);
assert.deepEqual(report.protocol.scoring, SCORING);
assert.equal(report.status, "success");
assert.equal(report.integrity, "verified");
assert.deepEqual(report.protocol.modes, ["hybrid", "fts", "vector"]);
assert.equal(report.protocol.limit, 10);
assert.equal(report.protocol.repetitions, 5);
const reference = await loadReference(input, lock),
  evidenceRoot = resolve(report.evidence_root ?? input);
for (const d of lock.documents)
  assert.equal(await fileHash(join(evidenceRoot, "corpus", d.path)), d.sha256);
assert.equal(report.calls.length, lock.tasks.length * 15);
const seen = new Set();
for (const call of report.calls) {
  const key = `${call.mode}/${call.task_id}/${call.repetition}`;
  assert.ok(!seen.has(key));
  seen.add(key);
  assert.ok(report.protocol.modes.includes(call.mode));
  assert.ok(
    Number.isInteger(call.repetition) &&
      call.repetition >= 1 &&
      call.repetition <= 5,
  );
  const task = lock.tasks.find((t) => t.id === call.task_id);
  assert.ok(task);
  const file = resolve(evidenceRoot, call.evidence.path);
  assert.ok(inside(evidenceRoot, file));
  assert.equal(await fileHash(file), call.evidence.sha256);
  const raw = await readJson(file);
  for (const field of [
    "task_id",
    "mode",
    "repetition",
    "command",
    "cwd",
    "elapsed_ms",
    "execution_status",
  ])
    assert.deepEqual(raw[field], call[field]);
  assert.equal(raw.execution_status, "success");
  assert.equal(raw.result.code, 0);
  assert.deepEqual(raw.command.slice(1, 3), [`--${call.mode}`, task.query]);
  const items = parseDetailWithSources(raw.result.stdout, {
    root: raw.cwd,
    documents: lock.documents,
  });
  assert.deepEqual(items, call.items, "saved Source or metadata drift");
  assert.deepEqual(
    score(items, task.targets, reference.index.get(task.id)),
    call.score,
    "saved text score drift",
  );
}
assert.deepEqual(summarize(report, lock), report.summary);
report.evidence_root = evidenceRoot;
report.reference = reference.hashes;
report.scoring = {
  new_retrieval: false,
  replayed_at: new Date().toISOString(),
  raw_calls_verified: report.calls.length,
};
await mkdir(output);
await copyReference(reference, output);
await writeFile(
  join(output, "source.lock.json"),
  await readFile(join(input, "source.lock.json")),
);
await mkdir(join(output, "harness-snapshot"));
report.harness = {};
for (const name of HARNESS_FILES) {
  report.harness[name] = await fileHash(new URL(name, import.meta.url));
  await writeFile(
    join(output, "harness-snapshot", name),
    await readFile(new URL(name, import.meta.url)),
  );
}
await writeJson(join(output, "report.json"), report);
await writeFile(join(output, "report.html"), html(report, lock));
console.log(
  JSON.stringify({
    output,
    model: report.protocol.model,
    calls: report.calls.length,
    all_scores_identical: true,
  }),
);
