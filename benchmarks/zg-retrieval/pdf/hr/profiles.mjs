import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  loadFrozenInputs,
  sourceDirectory,
  SMALL_SEED,
  selectionMetadata,
  sha256,
  serializeProfileJson,
  summarizeSelection,
} from "./select-small.mjs";

export { serializeProfileJson };
const lockBytes = readFileSync(new URL("source.lock.json", import.meta.url));
const lock = JSON.parse(lockBytes);
const selectionBytes = readFileSync(new URL("small.json", import.meta.url));
const selection = JSON.parse(selectionBytes);
assert.equal(selection.schema_version, 1);
assert.equal(selection.profile, "small");
assert.equal(selection.selection_version, "hr-small-metadata-v1");
assert.equal(selection.seed, SMALL_SEED);
assert.equal(selection.source_lock_sha256, sha256(lockBytes));
assert.deepEqual(selection.dataset, lock.dataset);
assert.equal(selection.query_ids.length, 50);
assert.equal(new Set(selection.query_ids).size, 50);
const selectedIds = new Set(selection.query_ids);

export const PDF_CORPUS_ID = `${lock.dataset.id}@${lock.dataset.revision}`;
export const PDF_PROFILES = Object.freeze({
  small: Object.freeze({ name: "small", label: selection.label }),
  full: Object.freeze({
    name: "full",
    label: "ViDoRe v3 HR · all 318 English queries",
  }),
});

const frozen = new Map();
function frozenInputs() {
  const directory = sourceDirectory();
  if (frozen.has(directory)) return frozen.get(directory);
  const loaded = loadFrozenInputs(directory);
  const metadata = selectionMetadata(loaded);
  const selectedMetadata = metadata.filter((r) => selectedIds.has(r.id));
  assert.equal(
    selectedMetadata.length,
    50,
    "Unknown query in HR small profile",
  );
  assert.deepEqual(
    selection.query_ids,
    selectedMetadata.map((r) => r.id),
    "HR small IDs must be in original numeric order",
  );
  assert.deepEqual(
    selection.coverage,
    summarizeSelection(selectedMetadata),
    "HR small coverage changed",
  );
  // Validate the full projection even when the first requested profile is small.
  profileFromInputs("full", loaded);
  frozen.set(directory, loaded);
  return loaded;
}

function profileFromInputs(name, frozen) {
  const { manifest } = frozen;
  const queries = frozen.queries
    .filter((q) => name === "full" || selectedIds.has(String(q.query_id)))
    .map(({ query_id, query }) => ({ id: String(query_id), query }));
  const qrels = Object.fromEntries(queries.map((q) => [q.id, {}]));
  const pages = new Map(manifest.pages.map((p) => [String(p.id), p]));
  const gold = new Map(queries.map((q) => [q.id, []]));
  for (const row of frozen.qrels) {
    const id = String(row.query_id),
      pageId = String(row.corpus_id);
    if (!Object.hasOwn(qrels, id)) continue;
    assert.ok(!Object.hasOwn(qrels[id], pageId), "Duplicate original HR qrel");
    qrels[id][pageId] = row.score;
    const page = pages.get(pageId);
    assert.ok(page, "Unknown original HR Gold page");
    if (row.score > 0)
      gold.get(id).push({
        id: page.id,
        path: page.path,
        page: page.page,
        grade: row.score,
      });
  }
  const inputs = {
    source_lock_sha256: frozen.source_lock_sha256,
    manifest_sha256: lock.outputs["manifest.json"].sha256,
    queries_sha256: sha256(serializeProfileJson(queries)),
    qrels_sha256: sha256(serializeProfileJson(qrels)),
    selection_sha256: name === "small" ? sha256(selectionBytes) : null,
  };
  if (name === "full") {
    for (const key of ["queries", "qrels"])
      assert.equal(
        inputs[`${key}_sha256`],
        lock.outputs[`${key}.json`].sha256,
        `Full HR ${key} bytes changed`,
      );
  }
  return {
    ...PDF_PROFILES[name],
    queries,
    qrels,
    gold,
    inputs,
    corpus: {
      documents: manifest.documents.length,
      pages: manifest.pages.length,
      queries: queries.length,
      positive_qrels: [...gold.values()].reduce(
        (sum, targets) => sum + targets.length,
        0,
      ),
    },
  };
}

export function getPdfProfile(name = "full") {
  assert.ok(Object.hasOwn(PDF_PROFILES, name), `Unknown PDF profile: ${name}`);
  return profileFromInputs(name, frozenInputs());
}
