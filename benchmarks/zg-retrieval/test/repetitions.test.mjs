import assert from "node:assert/strict";
import test from "node:test";
import { scoreFileRetrieval } from "../metrics/files.mjs";
import { scoreNdcg } from "../metrics/ndcg.mjs";
import { summarizeRepeatedQuality } from "../metrics/repetitions.mjs";

const target = [{ path: "target.py" }];
const items = (rank, range = { kind: "text", start_line: 1, end_line: 3 }) =>
  [1, 2].map((position) => ({
    rank: position,
    path: position === rank ? "target.py" : `other-${position}.py`,
    range,
    matched_by: "fts",
  }));

test("five calls have one query vote and expose intermittent retrieval", () => {
  const calls = [1, 1, 2, null, 1].map((rank, index) => ({
    repetition: index + 1,
    items: items(rank),
  }));
  const quality = summarizeRepeatedQuality(calls, target);
  assert.equal(quality.file.hit_at_1, 3 / 5);
  assert.equal(quality.file.hit_at_5, 4 / 5);
  assert.equal(quality.file.hit_at_10, 4 / 5);
  assert.equal(quality.file.rr_at_10, 3.5 / 5);
  assert.equal(quality.hit_at_10_calls, 4);
  assert.equal(quality.ranking_repeatable, false);
  assert.equal(quality.unique_rankings, 3);
});

test("equal quality scores do not imply stable ranked locations", () => {
  const calls = [1, 2, 3, 4, 5].map((repetition) => ({
    repetition,
    items: items(1, {
      kind: "text",
      start_line: repetition,
      end_line: repetition + 2,
    }),
  }));
  const quality = summarizeRepeatedQuality(calls, target);
  assert.equal(quality.file.hit_at_1, 1);
  assert.equal(quality.ndcg_at_10, 1);
  assert.equal(quality.ranking_repeatable, false);
});

test("pilot File metrics distinguish client.go from http3/client.go at every native rank", () => {
  const targets = [{ path: "http3/client.go" }, { path: "roundtrip.go" }];
  const ranked = [
    "client.go",
    "client.go",
    "http3/roundtrip.go",
    "HTTP3/client.go",
    "http3/client.go",
  ].map((path, index) => ({ rank: index + 1, path }));
  const rules = { exactPaths: true, includeFileRecall: true };
  const calls = [1, 2, 3, 4, 5].map((repetition) => ({
    repetition,
    items: repetition === 1 ? ranked.slice(0, 4) : ranked,
  }));
  const file = scoreFileRetrieval(ranked, targets, rules);
  const ndcg = scoreNdcg(ranked, targets, rules);
  assert.deepEqual(file.target_ranks, [5, null]);
  assert.deepEqual(ndcg.target_ranks, file.target_ranks);
  const quality = summarizeRepeatedQuality(calls, targets, rules);
  assert.equal(quality.hit_at_10_calls, 4);
  assert.equal(quality.file.hit_at_1, 0);
  assert.equal(quality.file.hit_at_5, 4 / 5);
  assert.equal(quality.file.hit_at_10, 4 / 5);
  assert.equal(quality.file.recall_at_1, 0);
  assert.equal(quality.file.recall_at_5, 2 / 5);
  assert.equal(quality.file.recall_at_10, 2 / 5);
  assert.equal(quality.file.rr_at_10, 4 / 25);
  const ideal = 1 + 1 / Math.log2(3);
  assert.ok(
    Math.abs(quality.ndcg_at_10 - 4 / 5 / Math.log2(6) / ideal) < 1e-12,
  );
  // Schema 2/3 replays and SWE-QA's historical File scorer retain the oracle.
  assert.deepEqual(scoreNdcg(ranked, targets).target_ranks, [1, 3]);
  assert.equal(summarizeRepeatedQuality(calls, targets).file.hit_at_1, 1);
});
