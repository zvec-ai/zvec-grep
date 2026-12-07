import assert from "node:assert/strict";

/** Validate normalized CLI box metadata without interpreting relevance. */
export function validateBox(box) {
  assert.ok(
    Array.isArray(box) && box.length === 4,
    "box must have four coordinates",
  );
  assert.ok(
    box.every((n) => Number.isFinite(n) && n >= 0 && n <= 1),
    "box outside normalized page",
  );
  assert.ok(box[0] < box[2] && box[1] < box[3], "empty or reversed box");
}
