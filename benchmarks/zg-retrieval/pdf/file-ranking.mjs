import assert from "node:assert/strict";

/** Rank each PDF once, at its first occurrence in the complete CLI result. */
export function scorePdfFiles(entities, targets) {
  const relevant = new Set(targets.map(({ path }) => path));
  assert.ok(relevant.size, "PDF file scoring requires positive judgments");
  const seen = new Set();
  const files = [];
  for (const [index, { rank, path }] of entities.entries()) {
    assert.equal(rank, index + 1, "PDF native ranks must be consecutive");
    if (seen.has(path)) continue;
    seen.add(path);
    files.push({ path, native_rank: rank });
  }
  const first = files.findIndex(({ path }) => relevant.has(path));
  return {
    files,
    first_hit_rank: first < 0 ? null : first + 1,
    rr_at_10: first >= 0 && first < 10 ? 1 / (first + 1) : 0,
  };
}
