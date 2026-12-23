import assert from "node:assert/strict";
import test from "node:test";
import { readJson } from "../core/io.mjs";
import { pilotQaTargets, summarizePilotEntity } from "../expansion/gold.mjs";
import {
  entityMatch,
  summarizeDiagnosticRetrieval,
} from "../metrics/entities.mjs";

function replay({ paths, targets, top10 }) {
  const entry = {
    files: [...new Set(targets.map(([index]) => paths[index]))].map((path) => ({
      path,
    })),
    targets: targets.map(
      ([index, symbol, start_line, end_line, start_byte, end_byte]) => ({
        source_id: `${paths[index]}:${symbol}:${start_line}-${end_line}`,
        path: paths[index],
        start_line,
        end_line,
        start_byte,
        end_byte,
      }),
    ),
  };
  const items = top10.map(
    ([index, start_line, end_line, start_byte, end_byte], rank) => ({
      rank: rank + 1,
      path: paths[index],
      range: { kind: "text", start_line, end_line },
      source_bytes: { start_byte, end_byte },
    }),
  );
  const calls = [1, 2, 3, 4, 5].map((repetition) => ({
    repetition,
    status: "success",
    items,
  }));
  const pair = pilotQaTargets(entry);
  const v2 = summarizeDiagnosticRetrieval(calls, pair, {
    entityByteRanges: true,
  });
  const v3 = summarizePilotEntity(calls, entry, "quarry");
  const hits = (useBytes) =>
    new Set(
      items.flatMap(
        (item) => entityMatch(item, pair.entity_targets, useBytes).hits,
      ),
    );
  assert.deepEqual(v2.file, v3.file);
  return {
    scores: [v2.entity.recall_at_10, v3.entity.recall_at_10],
    ids: pair.entity_targets.map((t) => t.id),
    before: hits(true),
    after: hits(false),
  };
}

test("the same eight JS/TS Top 10 lists explain the Quarry scoring delta", async () => {
  const { cases } = await readJson(
    new URL("./fixtures/quarry-js-ts.json", import.meta.url),
  );
  assert.equal(cases.length, 8);
  const totals = [0, 0];
  let added = 0;
  for (const sample of cases) {
    assert.equal(sample.top10.length, 10);
    const { scores, ids, before, after } = replay(sample);
    assert.equal(new Set(ids).size, sample.targets.length);
    for (const [i, id] of ids.entries()) {
      const firstHit = sample.targets[i].at(-1);
      const label = `${sample.query_id} ${id}`;
      assert.equal(before.has(id), firstHit === "v2", label);
      assert.equal(
        after.has(id),
        firstHit === "v2" || firstHit === "v3",
        label,
      );
      if (after.has(id) && !before.has(id)) added++;
    }
    for (const [index, hits] of [before, after].entries()) {
      assert.ok(
        Math.abs(scores[index] - hits.size / ids.length) < 1e-10,
        sample.query_id,
      );
      totals[index] += scores[index];
    }
  }
  assert.equal(added, 11);
  assert.deepEqual(
    totals.map((sum) => ((100 * sum) / cases.length).toFixed(2)),
    ["21.67", "52.08"],
  );
});

test("line scoring counts omitted export prefixes and adjacent definitions on one line", () => {
  // export function a() {} export function b() {}
  const paths = ["src/f.ts"];
  const a = [0, "a", 1, 1, 0, 22];
  const b = [0, "b", 1, 1, 23, 45];
  assert.deepEqual(
    replay({ paths, targets: [a], top10: [[0, 1, 1, 7, 22]] }).scores,
    [0, 1],
  );
  assert.deepEqual(
    replay({ paths, targets: [a, b], top10: [[0, 1, 1, 0, 22]] }).scores,
    [0.5, 1],
  );
});
