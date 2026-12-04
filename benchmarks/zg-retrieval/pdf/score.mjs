import assert from "node:assert/strict";
import { scoreFileRetrieval } from "../metrics/files.mjs";
export const CUTOFFS = [1, 5, 10];
export const pageKey = (path, page) => `${path}\0${page}`;
import { textTokens, matchSpans } from "./text-normalize.mjs";

export const CONTRACT = "vidore-hr-text20-file-page-entity-text-v4";
export const SCORING = Object.freeze({
  version: 4,
  entity_target: "query-file-page-evidence-group",
  entity_match:
    "one-entity-Source-contains-all-source-native-spans-of-every-box-of-any-one-annotator",
  containment:
    "exact-contiguous-normalized-token-sequence-per-span; distinct-occurrences-within-each-Gold-box",
  gold_selection:
    "unchanged-Gold-box-word-centers; original-character-flow-contiguous-runs; wrapped-boundary-word-completion",
  normalization:
    "text-normalize-v1; preserve-content-words-numbers-signs-percent-and-punctuation",
  entity_boxes: "diagnostic-only",
  entity_pages: "diagnostic-only; full-file-path-required",
  missing_reference_or_source: "unknown",
  minimum_text_coverage: 1,
});

export function textIndex(manifest) {
  assert.equal(manifest.schema_version, 1);
  const tasks = new Map();
  for (const task of manifest.tasks) {
    assert.ok(!tasks.has(task.id), "duplicate text task");
    const targets = new Map();
    for (const t of task.targets) {
      const key = pageKey(t.path, t.page);
      assert.ok(!targets.has(key), "duplicate text target");
      targets.set(key, t);
    }
    tasks.set(task.id, targets);
  }
  return tasks;
}

export function matchTarget(items, target, reference) {
  const candidates = [];
  for (const item of items) {
    // Text alone is decisive within the correct file. Page ranges and entity
    // boxes remain useful diagnostics, but cannot veto complete Source text.
    if (item.rank > 10 || item.path !== target.path) continue;
    const tokens =
      typeof item.source === "string"
        ? textTokens(item.source, { source: true })
        : null;
    const alternatives = target.alternatives.map((gold) => {
      const ref = reference?.alternatives.find(
        (a) => a.annotator === gold.annotator,
      );
      const checks = gold.boxes.map((box, i) => {
        const b = ref?.boxes[i];
        if (
          !b ||
          !tokens ||
          !["verified_geometry", "verified_visual"].includes(b.status)
        )
          return {
            status: "unknown",
            reason: !b
              ? "missing_reference"
              : !tokens
                ? "missing_Source"
                : b.reason,
          };
        assert.deepEqual(b.box, box, "reference Gold drift");
        assert.equal(
          b.word_count,
          b.spans.reduce((n, s) => n + s.word_indices.length, 0),
          "dropped reference words",
        );
        if (!b.spans.length)
          return { status: "unknown", reason: "empty_reference" };
        const spans = b.spans
          .map((s) => textTokens(s.text))
          .filter((s) => s.length);
        if (!spans.length)
          return { status: "unknown", reason: "empty_normalized_reference" };
        const result = matchSpans(tokens, spans);
        return {
          ...result,
          word_count: b.word_count,
          span_count: b.spans.length,
        };
      });
      const fail = checks.some((c) => c.status === "miss"),
        unknown = !fail && checks.some((c) => c.status === "unknown");
      return {
        annotator: gold.annotator,
        matched: !fail && !unknown,
        unknown,
        checks,
        complete_boxes: checks.filter((c) => c.status === "match").length,
        box_count: checks.length,
      };
    });
    alternatives.sort(
      (a, b) =>
        Number(b.matched) - Number(a.matched) ||
        b.complete_boxes / b.box_count - a.complete_boxes / a.box_count ||
        a.annotator - b.annotator,
    );
    const matched = alternatives.some((a) => a.matched);
    candidates.push({
      rank: item.rank,
      matched,
      unknown: !matched && alternatives.some((a) => a.unknown),
      ...{
        annotator: alternatives[0].annotator,
        checks: alternatives[0].checks,
        complete_boxes: alternatives[0].complete_boxes,
        box_count: alternatives[0].box_count,
      },
      alternatives,
      cites_gold_page: item.pages.includes(target.page),
    });
  }
  const confirmed = candidates.filter((c) => c.matched).map((c) => c.rank);
  return {
    path: target.path,
    page: target.page,
    first_confirmed_rank: confirmed.length ? Math.min(...confirmed) : null,
    unknown_ranks: candidates.filter((c) => c.unknown).map((c) => c.rank),
    best_match:
      [...candidates].sort(
        (a, b) =>
          Number(b.matched) - Number(a.matched) ||
          b.complete_boxes / b.box_count - a.complete_boxes / a.box_count ||
          a.rank - b.rank,
      )[0] ?? null,
    candidates,
  };
}

export function score(items, targets, reference) {
  const base = scoreFilePages(items, targets);
  const matches = targets.map((t) =>
    matchTarget(items, t, reference?.get(pageKey(t.path, t.page))),
  );
  const ranks = matches
      .map((m) => m.first_confirmed_rank)
      .filter((r) => r !== null),
    first = ranks.length ? Math.min(...ranks) : null;
  const unknownFirst = matches.some((m) =>
    m.unknown_ranks.some((r) => first === null || r < first),
  );
  const entity = {
    rr_at_10: unknownFirst ? null : first === null ? 0 : 1 / first,
    first_hit_rank: unknownFirst ? "unknown" : (first ?? "not_in_top10"),
    n_relevant: targets.length,
    target_matches: matches,
  };
  for (const k of CUTOFFS) {
    const hit = (m) =>
      m.first_confirmed_rank !== null && m.first_confirmed_rank <= k;
    const unknown = matches.some(
      (m) => !hit(m) && m.unknown_ranks.some((r) => r <= k),
    );
    entity[`recall_at_${k}`] = unknown
      ? null
      : matches.filter(hit).length / targets.length;
  }
  return { file: base.file, page: base.page, entity };
}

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

function scoreFilePages(items, targets) {
  assert.ok(targets.length > 0);
  for (const target of targets) {
    assert.ok(Number.isInteger(target.page) && target.page >= 1);
    assert.ok(
      target.alternatives.length,
      "gold target needs annotator alternatives",
    );
    for (const alternative of target.alternatives) {
      assert.ok(alternative.boxes.length, "empty gold alternative");
      alternative.boxes.forEach(validateBox);
    }
  }
  assert.equal(
    new Set(targets.map((t) => pageKey(t.path, t.page))).size,
    targets.length,
    "duplicate gold page",
  );
  const fileTargets = [...new Set(targets.map((t) => t.path))].map((path) => ({
    path,
  }));
  const fileScore = scoreFileRetrieval(items, fileTargets);
  const file = {
    rr_at_10: fileScore.rr_at_10,
    first_hit_rank: fileScore.first_hit_rank,
  };
  for (const item of items) {
    assert.ok(
      item.pages.length > 0 &&
        item.pages.every((p) => Number.isInteger(p) && p >= 1),
    );
    for (const b of item.boxes) {
      assert.ok(item.pages.includes(b.page));
      validateBox(b.box);
    }
  }
  const ranks = targets.map(
    (t) =>
      items.find((item) => item.path === t.path && item.pages.includes(t.page))
        ?.rank ?? null,
  );
  const found = ranks.filter((r) => r != null && r <= 10);
  const first = found.length ? Math.min(...found) : null;
  const page = {
    rr_at_10: first ? 1 / first : 0,
    first_hit_rank: first,
    target_ranks: ranks,
    n_relevant: targets.length,
  };
  for (const k of CUTOFFS) {
    page[`recall_at_${k}`] =
      ranks.filter((r) => r != null && r <= k).length / targets.length;
  }
  return { file, page };
}
