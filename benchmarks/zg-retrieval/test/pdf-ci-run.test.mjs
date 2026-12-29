import test from "node:test";
import assert from "node:assert/strict";
import {
  copyFile,
  mkdtemp,
  mkdir,
  readFile,
  rm,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  normalizePdfCall,
  executePdfSuite,
  verifyScoreIdentity,
  recordInvocation,
  validateAcquisitionPopulation,
  prepareProfileInputs,
} from "../pdf/ci-run.mjs";
import { candidateIdentity } from "../pdf/page-run.mjs";
import { fileHash } from "../core/io.mjs";
import { PDF_MODES, validatePdfReport } from "../reports/pdf.mjs";
import { getPdfProfile, serializeProfileJson } from "../pdf/hr/profiles.mjs";
import { sourceDirectory } from "../pdf/hr/select-small.mjs";

const PDF_QUERIES = getPdfProfile("full").queries;

async function temporary(t) {
  const path = await mkdtemp(join(tmpdir(), "pdf-ci-"));
  t.after(() => rm(path, { recursive: true, force: true }));
  return path;
}

test("PDF acquisition requires every original query in all three modes exactly once", () => {
  const acquisition = {
    protocol: { modes: [...PDF_MODES], repetitions: 1 },
    calls: PDF_MODES.flatMap((mode) =>
      PDF_QUERIES.map(({ id }) => ({ query_id: id, mode, repetition: 1 })),
    ),
    runs: PDF_MODES.map((mode) => ({ mode, repetition: 1 })),
  };
  assert.equal(acquisition.calls.length, 954);
  assert.equal(acquisition.runs.length, 3);
  assert.doesNotThrow(() => validateAcquisitionPopulation(acquisition));
  for (const mutate of [
    (r) => (r.protocol.repetitions = 5),
    (r) => r.protocol.modes.pop(),
    (r) => r.calls.pop(),
    (r) => r.calls.push({ ...r.calls[0] }),
    (r) => (r.calls[1] = { ...r.calls[0] }),
    (r) => (r.calls[0].query_id = "unknown"),
    (r) => (r.calls[0].mode = "other"),
    (r) => (r.calls[0].repetition = 5),
    (r) => r.runs.pop(),
    (r) => r.runs.push({ ...r.runs[0] }),
    (r) => (r.runs[1].mode = r.runs[0].mode),
    (r) => (r.runs[0].repetition = 5),
  ]) {
    const changed = structuredClone(acquisition);
    mutate(changed);
    assert.throws(() => validateAcquisitionPopulation(changed));
  }
});

test("small acquisition uses the frozen 50 IDs and cannot be scored as full", () => {
  const profile = getPdfProfile("small");
  const acquisition = {
    protocol: { modes: [...PDF_MODES], repetitions: 1 },
    calls: PDF_MODES.flatMap((mode) =>
      profile.queries.map(({ id }) => ({ query_id: id, mode, repetition: 1 })),
    ),
    runs: PDF_MODES.map((mode) => ({ mode, repetition: 1 })),
  };
  assert.equal(acquisition.calls.length, 150);
  validateAcquisitionPopulation(acquisition, "small");
  assert.throws(() => validateAcquisitionPopulation(acquisition, "full"));
  const selected = new Set(profile.queries.map(({ id }) => id));
  acquisition.calls[0].query_id = PDF_QUERIES.find(
    ({ id }) => !selected.has(id),
  ).id;
  assert.throws(
    () => validateAcquisitionPopulation(acquisition, "small"),
    /unknown acquisition query/,
  );
});

async function fullPreparedFixture(root) {
  const input = join(root, "inputs"),
    records = join(input, "source-records");
  await mkdir(records, { recursive: true });
  for (const name of [
    "source.lock.json",
    "manifest.frozen.json",
    "queries.raw.json",
    "qrels.raw.json",
    "corpus-map.json",
  ])
    await copyFile(
      ["source.lock.json", "corpus-map.json"].includes(name)
        ? new URL(`../pdf/hr/${name}`, import.meta.url)
        : join(sourceDirectory(), name),
      join(records, name),
    );
  await copyFile(
    join(records, "manifest.frozen.json"),
    join(input, "manifest.json"),
  );
  const full = getPdfProfile("full");
  await writeFile(
    join(input, "queries.json"),
    serializeProfileJson(full.queries),
  );
  await writeFile(join(input, "qrels.json"), serializeProfileJson(full.qrels));
  await writeFile(
    join(input, "provenance.json"),
    JSON.stringify({ status: "success", counts: { english_queries: 318 } }),
  );
  return input;
}

test("profile projection keeps full source provenance and all selected original judgments", async (t) => {
  const root = await temporary(t),
    input = await fullPreparedFixture(root);
  for (const name of ["small", "full"]) {
    const profile = getPdfProfile(name),
      output = join(root, name);
    const provenance = await prepareProfileInputs(input, output, name);
    assert.deepEqual(provenance.inputs, profile.inputs);
    assert.deepEqual(provenance.corpus, profile.corpus);
    assert.equal(provenance.profile, name);
    assert.deepEqual(
      JSON.parse(await readFile(join(output, "queries.json"))),
      profile.queries,
    );
    assert.deepEqual(
      JSON.parse(await readFile(join(output, "qrels.json"))),
      profile.qrels,
    );
    assert.deepEqual(
      await readFile(join(output, "source-preparation.json")),
      await readFile(join(input, "provenance.json")),
    );
    assert.equal(
      await fileHash(join(output, "manifest.json")),
      getPdfProfile("full").inputs.manifest_sha256,
    );
    assert.equal(
      provenance.source_inputs.queries_sha256,
      getPdfProfile("full").inputs.queries_sha256,
    );
    if (name === "full")
      for (const file of ["queries.json", "qrels.json"])
        assert.deepEqual(
          await readFile(join(output, file)),
          await readFile(join(input, file)),
        );
  }
  assert.equal(
    JSON.parse(await readFile(join(input, "queries.json"))).length,
    318,
  );
  // Even an unselected source judgment must not silently change during projection.
  const fullQrels = JSON.parse(await readFile(join(input, "qrels.json")));
  const selected = new Set(getPdfProfile("small").queries.map(({ id }) => id));
  delete fullQrels[PDF_QUERIES.find(({ id }) => !selected.has(id)).id];
  await writeFile(join(input, "qrels.json"), serializeProfileJson(fullQrels));
  await assert.rejects(
    prepareProfileInputs(input, join(root, "bad"), "small"),
    /full source qrels differs/,
  );
});

test("preparation/scorer failures retain complete stdout, stderr and exit evidence", async (t) => {
  const root = await temporary(t),
    path = join(root, "score.log.json");
  const result = {
    stdout: "original scoring diagnostics",
    stderr: "x".repeat(15000),
    code: 2,
    signal: null,
    timed_out: false,
  };
  const error = Object.assign(new Error("short failure"), { result });
  await assert.rejects(
    recordInvocation(
      async () => {
        throw error;
      },
      "python3",
      ["page-score.py"],
      path,
    ),
    /short failure/,
  );
  const saved = JSON.parse(await readFile(path, "utf8"));
  assert.deepEqual(saved.result, result);
  assert.deepEqual(saved.command, ["python3", "page-score.py"]);
  assert.match(saved.error, /short failure/);
});

const manifest = {
  pages: [
    { id: "a1", path: "a.pdf", page: 1 },
    { id: "b1", path: "b.pdf", page: 1 },
    { id: "b3", path: "b.pdf", page: 3 },
  ],
};
const score = {
  recall_10: 0.5,
  rr_at_10: 0.5,
  ndcg_cut_10: 0.35,
  recall_100: 0.5,
  recip_rank: 0.5,
};
function call() {
  return {
    query_id: "q",
    repetition: 1,
    execution_status: "success",
    elapsed_ms: 17,
    output_bytes: 100,
    evidence: { path: "evidence/query-1.json.gz", sha256: "a".repeat(64) },
    entities: [
      { rank: 1, path: "a.pdf", pages: [1] },
      { rank: 2, path: "a.pdf", pages: [1] },
      { rank: 3, path: "b.pdf", pages: [1, 3], matched_pages: [3] },
    ],
    pages: [
      {
        ...manifest.pages[0],
        rank: 1,
        source_entity_rank: 1,
        source: "entity_fallback",
      },
      {
        ...manifest.pages[2],
        rank: 2,
        source_entity_rank: 3,
        source: "matched",
      },
    ],
  };
}

test("PDF CI ranks distinct files and keeps native evidence for selected and context pages", () => {
  const row = normalizePdfCall(call(), score, manifest, { b1: 1, b3: 2 });
  assert.equal(row.metrics.file_mrr_at_10, 1 / 2);
  assert.equal(row.file_first_hit_rank, 2);
  assert.deepEqual(row.file_ranking, [
    { path: "a.pdf", native_rank: 1 },
    { path: "b.pdf", native_rank: 3 },
  ]);
  assert.deepEqual(row.native_top10, [
    { rank: 1, path: "a.pdf" },
    { rank: 2, path: "a.pdf" },
    { rank: 3, path: "b.pdf" },
  ]);
  assert.equal(row.metrics.page_mrr_at_10, 0.5);
  assert.deepEqual(row.ordered_page_ids, ["a1", "b3"]);
  assert.deepEqual(
    row.gold.map(({ page_rank, native_entity_rank, selected_entity_rank }) => [
      page_rank,
      native_entity_rank,
      selected_entity_rank,
    ]),
    [
      [null, 3, null],
      [2, 3, 3],
    ],
  );
  assert.equal(row.evidence.path, "acquisition/evidence/query-1.json.gz");
});

test("PDF file evidence uses the first occurrence even on a non-Gold page", () => {
  const firstFile = call();
  firstFile.entities[0] = { rank: 1, path: "b.pdf", pages: [2] };
  const first = normalizePdfCall(firstFile, score, manifest, { b1: 1, b3: 2 });
  assert.equal(first.file_first_hit_rank, 1);
  assert.equal(first.metrics.file_mrr_at_10, 1);
  assert.ok(first.gold.every((target) => target.native_entity_rank === 3));
  assert.deepEqual(first.native_top10[0], { rank: 1, path: "b.pdf" });
  assert.deepEqual(first.file_ranking, [
    { path: "b.pdf", native_rank: 1 },
    { path: "a.pdf", native_rank: 2 },
  ]);
});

test("PDF file ranking includes native rank 11 after ten results from one file", () => {
  const deepFile = call();
  const nativeTop10 = Array.from({ length: 10 }, (_, index) => ({
    rank: index + 1,
    path: "a.pdf",
  }));
  deepFile.entities = [
    ...nativeTop10.map((hit) => ({ ...hit, pages: [1] })),
    { ...deepFile.entities[2], rank: 11 },
  ];
  deepFile.pages[1].source_entity_rank = 11;
  const deep = normalizePdfCall(deepFile, score, manifest, { b1: 1, b3: 2 });
  assert.equal(deep.file_first_hit_rank, 2);
  assert.equal(deep.metrics.file_mrr_at_10, 1 / 2);
  assert.deepEqual(deep.file_ranking, [
    { path: "a.pdf", native_rank: 1 },
    { path: "b.pdf", native_rank: 11 },
  ]);
  assert.deepEqual(deep.native_top10, nativeTop10);
});

test("PDF File RR@10 uses the earliest relevant file and preserves ranks past the cutoff", () => {
  const pages = Array.from({ length: 12 }, (_, i) => ({
    id: `p${i + 1}`,
    path: `${i + 1}.pdf`,
    page: 1,
  }));
  const hits = pages.slice(0, 11);
  const result = {
    ...call(),
    entities: hits.map(({ path }, i) => ({ rank: i + 1, path, pages: [1] })),
    pages: hits.map((page, i) => ({
      ...page,
      rank: i + 1,
      source_entity_rank: i + 1,
      source: "entity_fallback",
    })),
  };
  for (const [judgments, rank, rr] of [
    [{ p11: 2, p10: 1 }, 10, 1 / 10],
    [{ p11: 1 }, 11, 0],
    [{ p1: 0, p12: 1 }, null, 0],
  ]) {
    const row = normalizePdfCall(result, score, { pages }, judgments);
    assert.equal(row.file_first_hit_rank, rank);
    assert.equal(row.metrics.file_mrr_at_10, rr);
    assert.deepEqual(
      row.file_ranking,
      hits.map(({ path }, i) => ({ path, native_rank: i + 1 })),
    );
  }
});

test("PDF CI preserves confirmed product failures but refuses unknown output", () => {
  const failed = {
    ...call(),
    execution_status: "product_failure",
    error: "native exit 1",
    entities: [],
    pages: [],
  };
  const zero = Object.fromEntries(Object.keys(score).map((key) => [key, 0]));
  const row = normalizePdfCall(failed, zero, manifest, { b1: 1, b3: 2 });
  assert.equal(row.status, "product_error");
  assert.ok(Object.values(row.metrics).every((value) => value === 0));
  assert.equal(row.file_first_hit_rank, null);
  assert.deepEqual(row.native_top10, []);
  assert.deepEqual(row.file_ranking, []);
  assert.match(row.error, /exit 1/);
  assert.throws(
    () =>
      normalizePdfCall(
        { ...failed, execution_status: "harness_failure" },
        zero,
        manifest,
        { b1: 1 },
      ),
    /unscorable/,
  );
});

test("PDF CI fails visibly before candidate execution when prepared inputs are invalid", async (t) => {
  const root = await temporary(t),
    output = join(root, "results");
  let installed = false;
  const options = {
    package: join(root, "candidate.tgz"),
    input: join(root, "inputs"),
    output,
    "model-cache": join(root, "models"),
    "candidate-commit": "a".repeat(40),
  };
  const report = await executePdfSuite(options, {
    environment: {},
    invoke: async () => {
      throw new Error("prepared PDF SHA mismatch");
    },
    install: async () => {
      installed = true;
    },
  });
  assert.equal(installed, false);
  assert.equal(report.status, "failed");
  assert.equal(report.repetitions, 1);
  assert.equal(report.page_protocol.repetitions, 1);
  assert.equal(report.profile, "small");
  assert.equal(report.corpus.queries, 50);
  assert.match(report.error, /SHA mismatch/);
  assert.ok(
    report.summary.every(
      (row) =>
        row.completed === 0 &&
        Object.values(row.metrics).every((value) => value === null),
    ),
  );
  validatePdfReport(report);
  assert.equal(
    JSON.parse(await readFile(join(output, "report.json"), "utf8")).status,
    "failed",
  );
  assert.match(await readFile(join(output, "report.md"), "utf8"), /N\/A/);
  await assert.rejects(executePdfSuite(options), /EEXIST/);
});

test("PDF scoring output is tied to exact qrels/run/input bytes and frozen query population", async (t) => {
  const root = await temporary(t),
    paths = {},
    hashes = {};
  for (const name of ["qrels", "run", "manifest", "queries"]) {
    paths[name] = join(root, `${name}.json`);
    await writeFile(paths[name], `{"kind":"${name}"}\n`);
    hashes[name] = await fileHash(paths[name]);
  }
  const scored = {
    kind: "pdf-independent-page-score",
    protocol: "pdf-page-pytrec-eval-v1",
    input_hash_kind: "file-bytes",
    backend: { distribution: "pytrec-eval-terrier", version: "0.5.11" },
    scorer_sha256: "b".repeat(64),
    input_sha256: hashes,
    query_count: 318,
    run_query_count: 318,
    missing_run_queries: [],
    extra_run_queries: [],
    queries_without_positive_qrels: [],
    per_query: Object.fromEntries(PDF_QUERIES.map((query) => [query.id, {}])),
  };
  await verifyScoreIdentity(scored, paths, "b".repeat(64));
  const small = getPdfProfile("small");
  const smallScore = {
    ...scored,
    query_count: 50,
    run_query_count: 50,
    per_query: Object.fromEntries(small.queries.map(({ id }) => [id, {}])),
  };
  await verifyScoreIdentity(smallScore, paths, "b".repeat(64), "small");
  await assert.rejects(
    verifyScoreIdentity(smallScore, paths, "b".repeat(64), "full"),
  );
  await writeFile(paths.qrels, "changed Gold");
  await assert.rejects(
    verifyScoreIdentity(scored, paths, "b".repeat(64)),
    /qrels identity differs/,
  );
});

test("native package identity includes sibling lib runtime and detects changes", async (t) => {
  const root = await temporary(t),
    bin = join(root, "bin"),
    lib = join(root, "lib");
  await mkdir(bin);
  await mkdir(lib);
  const cli = join(bin, "zg");
  await writeFile(cli, "binary");
  await writeFile(join(lib, "libpdfium.dylib"), "original");
  const before = await candidateIdentity(cli);
  assert.deepEqual(
    before.files.map((file) => file.name),
    ["zg", "lib/libpdfium.dylib"],
  );
  await writeFile(join(lib, "libpdfium.dylib"), "changed");
  assert.notEqual((await candidateIdentity(cli)).sha256, before.sha256);
});
