import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { loadPilot } from "../expansion/datasets.mjs";
import { pilotQaTargets } from "../expansion/gold.mjs";
import { scoreQaRetrieval } from "../metrics/entities.mjs";
import { reviewedEvidence } from "../metrics/evidence-roles.mjs";

const gold = (path) =>
  JSON.parse(readFileSync(new URL("../" + path, import.meta.url)));
const qa = gold("gold/qa-pairs-v1.json").tasks;
const du = (await loadPilot("duretrieval", { embedding: "local" })).gold;
const aacr = (await loadPilot("aacr")).gold;
const response = (...targets) => ({
  items: targets.map((t, i) => ({
    rank: i + 1,
    path: t.path,
    range: { kind: "text", start_line: t.start_line, end_line: t.end_line },
    source_bytes: { start_byte: t.start_byte, end_byte: t.end_byte },
  })),
});
const repeats = (...targets) =>
  Array.from({ length: 5 }, () => response(...targets));

test("either SIP implementation completes one diagnostic group without changing QA recall", () => {
  const id = "astropy:38";
  const pair = qa[id];
  const [python, c] = pair.entity_targets;
  const calls = [
    response(c),
    response(python),
    response(c, python),
    response(),
    response(),
  ];
  calls[0].items[0].source_bytes = null;
  const result = reviewedEvidence(calls, id, pair);
  assert.equal(result.direct_recall_at_10, 3 / 5);
  assert.equal(result.support_recall_at_10, null);
  assert.equal(result.direct_groups.length, 1);
  assert.deepEqual(
    result.direct_groups[0].map((t) => t.symbol),
    ["SIP.evaluate", "sip_compute"],
  );
  assert.equal(
    scoreQaRetrieval(calls[0].items, pair).entity.recall_at_10,
    1 / 2,
  );
  assert.equal(
    reviewedEvidence(calls, "xarray:46", qa["xarray:46"]),
    undefined,
  );
});

test("legacy examples need their complete source span and only score as support", () => {
  for (const [id, start_line, end_line] of [
    ["xarray:32", 771, 782],
    ["pylint:10", 1731, 1752],
  ]) {
    const pair = qa[id];
    const source = "gold/v1/" + id.replace(":", "-") + ".json";
    const old = gold(source);
    assert.equal(old.repository_commit, pair.repository_commit);
    const example = old.targets.find((t) =>
      ["factory-pattern-test", "annotation-node-discriminator"].includes(t.id),
    );
    const span = { ...example, start_line, end_line };
    const result = reviewedEvidence(repeats(span), id, pair);
    assert.equal(result.support_groups[0][0].source, source);
    assert.equal(result.support_groups[0][0].symbol, example.symbol);
    assert.equal(result.support_recall_at_10, id === "xarray:32" ? 0.5 : 1);
    assert.equal(result.direct_recall_at_10, 0);
    assert.equal(
      reviewedEvidence(repeats({ ...span, end_line: end_line - 1 }), id, pair)
        .support_recall_at_10,
      0,
    );
    assert.equal(
      scoreQaRetrieval(response(span).items, pair).entity.recall_at_10,
      0,
    );
  }
});

test("the Pandas factory does not demonstrate coordinate-transform materialization", () => {
  const pair = qa["xarray:32"];
  const pandas = pair.entity_targets.find(
    (t) => t.symbol === "PandasIndex.from_variables",
  );
  const result = reviewedEvidence(repeats(pandas), "xarray:32", pair);
  assert.equal(result.direct_groups.length, 8);
  assert.equal(result.direct_recall_at_10, 0);
  assert.equal(result.support_recall_at_10, 0.5);
});

test("Q07 separates the column order from the three creation steps at native ranks", () => {
  const pair = pilotQaTargets(aacr.tasks.Q07);
  const [direct, bridge] = pair.entity_targets;
  const calls = repeats(...Array(10).fill(bridge), direct);
  const result = reviewedEvidence(calls, "Q07", pair);
  assert.equal(result.direct_recall_at_10, 0);
  assert.equal(result.support_recall_at_10, 1 / 3);
  assert.equal(result.direct_groups[0][0].id, "Q07/column-groups");
  assert.equal(
    reviewedEvidence(calls, "Q05", pilotQaTargets(aacr.tasks.Q05)),
    undefined,
  );
});

test("DuRetrieval counts near-duplicate answers once and keeps the added answer traceable", () => {
  const id = "e8221a1951cf82d67fa29bbd4ac9b367";
  const pair = pilotQaTargets(du.tasks[id]);
  const copies = pair.entity_targets.filter((t) =>
    /^(13b78|519e79)/.test(t.id),
  );
  const result = reviewedEvidence(repeats(...copies), id, pair);
  assert.equal(result.direct_groups.length, 6);
  assert.equal(result.direct_recall_at_10, 1 / 6);
  assert.equal(pair.entity_targets.length, 7);
  const added = result.direct_groups
    .flat()
    .find((t) => t.id.startsWith("1daf29"));
  assert.equal(added.source, "expansion/gold/corrections-duretrieval-v2.json");
  const calls = repeats(...copies);
  delete calls[0].items[0].source_bytes;
  assert.equal(reviewedEvidence(calls, id, pair).direct_recall_at_10, 1 / 6);
  calls[0].items[1].source_bytes.end_byte--;
  assert.equal(reviewedEvidence(calls, id, pair).direct_recall_at_10, null);
});

test("a Casio-only passage cannot satisfy the comparison or get credit from line numbers alone", () => {
  const id = "b6c7f92a161053116e216da1e53f9be8";
  const pair = pilotQaTargets(du.tasks[id]);
  const support = pair.entity_targets.find((t) => t.id.startsWith("ee6740"));
  const calls = repeats(support);
  const score = () => reviewedEvidence(calls, id, pair);
  assert.equal(score().direct_recall_at_10, 0);
  assert.equal(score().support_recall_at_10, 1);
  calls[0].items[0].source_bytes.start_byte++;
  assert.equal(score().support_recall_at_10, 4 / 5);
  calls[1].status = "failed";
  assert.equal(score().support_recall_at_10, null);
  assert.equal(score().direct_recall_at_10, null);
  calls.splice(1, 1);
  assert.equal(score().support_recall_at_10, null);
});
