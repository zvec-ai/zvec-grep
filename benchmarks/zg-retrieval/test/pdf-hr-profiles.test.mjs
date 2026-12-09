import assert from "node:assert/strict";
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import test from "node:test";
import {
  getPdfProfile,
  PDF_CORPUS_ID,
  PDF_PROFILES,
  serializeProfileJson,
} from "../pdf/hr/profiles.mjs";
import {
  buildSmallSelection,
  loadFrozenInputs,
  selectionMetadata,
  sha256,
  sourceDirectory,
  summarizeSelection,
} from "../pdf/hr/select-small.mjs";

const source = loadFrozenInputs();
const selectionBytes = readFileSync(
  new URL("../pdf/hr/small.json", import.meta.url),
);
const selection = JSON.parse(selectionBytes);

test("full HR profile preserves the original serialized input identities", () => {
  const full = getPdfProfile();
  assert.equal(full.name, "full");
  assert.deepEqual(full.corpus, {
    documents: 14,
    pages: 1110,
    queries: 318,
    positive_qrels: 1731,
  });
  assert.equal(
    PDF_CORPUS_ID,
    `${source.lock.dataset.id}@${source.lock.dataset.revision}`,
  );
  assert.equal(full.inputs.selection_sha256, null);
  assert.equal(full.inputs.source_lock_sha256, source.source_lock_sha256);
  for (const key of ["queries", "qrels"]) {
    const serialized = serializeProfileJson(full[key]);
    assert.equal(sha256(serialized), source.lock.outputs[`${key}.json`].sha256);
    assert.equal(
      Buffer.byteLength(serialized),
      source.lock.outputs[`${key}.json`].bytes,
    );
  }
  assert.equal(
    full.inputs.manifest_sha256,
    source.lock.outputs["manifest.json"].sha256,
  );
});

test("small profile keeps every original selected query and judgment with separate hashes", () => {
  const full = getPdfProfile("full"),
    small = getPdfProfile("small");
  assert.deepEqual(small.corpus, {
    documents: 14,
    pages: 1110,
    queries: 50,
    positive_qrels: 247,
  });
  assert.deepEqual(
    small.queries.map((q) => q.id),
    selection.query_ids,
  );
  const ids = new Set(selection.query_ids);
  assert.deepEqual(
    small.queries,
    full.queries.filter((q) => ids.has(q.id)),
  );
  assert.deepEqual(
    small.qrels,
    Object.fromEntries(
      Object.entries(full.qrels).filter(([id]) => ids.has(id)),
    ),
  );
  assert.deepEqual(
    [...small.gold],
    [...full.gold].filter(([id]) => ids.has(id)),
  );
  for (const q of small.queries)
    assert.deepEqual(Object.keys(q), ["id", "query"]);
  assert.equal(small.inputs.selection_sha256, sha256(selectionBytes));
  assert.equal(
    small.inputs.queries_sha256,
    "d446be82034152ae201ae9d59e799fc4c09ab786c931425bc1caeabc4c187524",
  );
  assert.equal(
    small.inputs.qrels_sha256,
    "469244b78e37fe1b11589a9db600cba2443221eb8f7f1d259ea4c53d6d76e375",
  );
  assert.notEqual(small.inputs.queries_sha256, full.inputs.queries_sha256);
  assert.notEqual(small.inputs.qrels_sha256, full.inputs.qrels_sha256);
});

test("frozen sample covers all Gold documents and query types plus sparse multi-file cases", () => {
  const rows = selectionMetadata(source),
    ids = new Set(selection.query_ids);
  const selected = rows.filter((r) => ids.has(r.id)),
    coverage = summarizeSelection(selected);
  assert.deepEqual(coverage, selection.coverage);
  assert.deepEqual(
    Object.keys(coverage.gold_document_coverage).sort(),
    source.manifest.documents.map((d) => d.path).sort(),
  );
  assert.deepEqual(
    Object.keys(coverage.query_types).sort(),
    [...new Set(rows.flatMap((r) => r.types))].sort(),
  );
  assert.equal(Object.keys(coverage.query_types).length, 7);
  assert.deepEqual(coverage.query_formats, {
    instruction: 13,
    keyword: 8,
    question: 29,
  });
  assert.deepEqual(coverage.gold_file_counts, { 1: 47, 2: 2, 3: 1 });
  assert.deepEqual(coverage.gold_page_bins, {
    1: 11,
    "10+": 8,
    "2-3": 15,
    "4-9": 16,
  });
  assert.equal(coverage.unique_gold_pages, 202);
});

test("metadata-only selection reproduces the committed IDs independently of input order or text", () => {
  assert.deepEqual(buildSmallSelection(source), selection);
  const reordered = {
    ...source,
    queries: [...source.queries].reverse().map((q) => ({
      ...q,
      query: "unread replacement",
      answer: "unread replacement",
      raw_answers: [],
      retrieval_score: 1,
    })),
    qrels: [...source.qrels].reverse(),
    manifest: {
      ...source.manifest,
      pages: [...source.manifest.pages].reverse(),
      documents: [...source.manifest.documents].reverse(),
    },
  };
  assert.deepEqual(buildSmallSelection(reordered), selection);
});

test("selection CLI and profile readers accept verified sources in a custom directory", (t) => {
  const directory = mkdtempSync(join(tmpdir(), "pdf-hr-sources-"));
  const previous = process.env.ZG_PDF_HR_SOURCE_DIR;
  t.after(() => {
    if (previous === undefined) delete process.env.ZG_PDF_HR_SOURCE_DIR;
    else process.env.ZG_PDF_HR_SOURCE_DIR = previous;
    rmSync(directory, { recursive: true, force: true });
  });
  for (const name of [
    "manifest.frozen.json",
    "queries.raw.json",
    "qrels.raw.json",
  ])
    copyFileSync(join(sourceDirectory(), name), join(directory, name));
  const expected = getPdfProfile("small").inputs;
  process.env.ZG_PDF_HR_SOURCE_DIR = directory;
  assert.deepEqual(getPdfProfile("small").inputs, expected);
  const result = spawnSync(
    process.execPath,
    [
      fileURLToPath(new URL("../pdf/hr/select-small.mjs", import.meta.url)),
      "--check",
    ],
    { encoding: "utf8" },
  );
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /selection is reproducible/);
  process.env.ZG_PDF_HR_SOURCE_DIR = join(directory, "missing");
  mkdirSync(process.env.ZG_PDF_HR_SOURCE_DIR);
  assert.throws(() => getPdfProfile("small"), /HR sources are not prepared/);
});

test("profile names are explicit and returned data cannot mutate another profile", () => {
  assert.deepEqual(Object.keys(PDF_PROFILES).sort(), ["full", "small"]);
  assert.throws(() => getPdfProfile("unknown"), /Unknown PDF profile/);
  const small = getPdfProfile("small"),
    first = small.queries[0].id;
  small.queries[0].query = "modified";
  small.gold.get(first).pop();
  delete small.qrels[first];
  assert.notEqual(getPdfProfile("small").queries[0].query, "modified");
  assert.ok(getPdfProfile("small").qrels[first]);
  assert.deepEqual(
    getPdfProfile("small").gold.get(first),
    getPdfProfile("full").gold.get(first),
  );
});
