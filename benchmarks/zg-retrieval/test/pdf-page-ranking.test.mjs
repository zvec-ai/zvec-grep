import test from "node:test";
import assert from "node:assert/strict";
import { validateManifest, rankPages } from "../pdf/page-ranking.mjs";

function manifest(documents = [["a.pdf", 12]]) {
  return {
    schema_version: 1,
    dataset: { id: "toy", revision: "fixed" },
    documents: documents.map(([path, pages]) => ({
      path,
      pages,
      sha256: "a".repeat(64),
    })),
    pages: documents.flatMap(([path, pages], document) =>
      Array.from({ length: pages }, (_, i) => ({
        id: `${document + 1}:${i + 1}`,
        path,
        page: i + 1,
      })),
    ),
  };
}

const entity = (rank, pages, path = "a.pdf", summary = "score=0.9000") => ({
  rank,
  path,
  pages,
  summary,
});

test("missing Matched falls back to explicit entity pages and records the ambiguity", () => {
  const result = rankPages(
    [entity(1, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11])],
    manifest(),
    { entityLimit: 1000, pageLimit: 10 },
  );
  assert.equal(result.pages.length, 10);
  assert.equal(result.pages[0].id, "1:1");
  assert.deepEqual(result.pages.at(-1), {
    rank: 10,
    id: "1:10",
    path: "a.pdf",
    page: 10,
    source_entity_rank: 1,
    source: "entity_fallback",
    supporting_entities: [{ entity_rank: 1, source: "entity_fallback" }],
    score: 0.1,
  });
  assert.equal(Object.hasOwn(result.run, "1:11"), false);
  assert.equal(result.diagnostics.candidate_page_count, 11);
  assert.equal(result.diagnostics.returned_page_count, 10);
  assert.equal(result.diagnostics.page_shortfall, 0);
  assert.equal(result.diagnostics.matched_entity_count, 0);
  assert.equal(result.diagnostics.fallback_entity_count, 1);
  assert.equal(result.diagnostics.multi_page_fallback_entity_count, 1);
});

test("Matched replaces a whole entity span without appending contextual pages", () => {
  const input = [
    { ...entity(1, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]), matched_pages: [11] },
    entity(2, [1]),
  ];
  const original = structuredClone(input);
  const result = rankPages(input, manifest());
  assert.deepEqual(
    result.pages.map((p) => p.page),
    [11, 1],
  );
  assert.deepEqual(result.pages[0].supporting_entities, [
    { entity_rank: 1, source: "matched" },
  ]);
  assert.equal(result.diagnostics.matched_entity_count, 1);
  assert.equal(result.diagnostics.fallback_entity_count, 1);
  assert.equal(result.diagnostics.multi_page_fallback_entity_count, 0);
  assert.equal(result.diagnostics.excluded_context_page_references, 10);
  assert.equal(result.diagnostics.full_entity_candidate_page_count, 11);
  assert.equal(result.diagnostics.candidate_page_count, 2);
  assert.equal(result.diagnostics.page_shortfall, 98);
  assert.deepEqual(input, original);
});

test("sparse Matched pages stay sparse even when the entity includes intervening pages", () => {
  const result = rankPages(
    [{ ...entity(1, [5, 6, 7]), matched_pages: [7, 5] }],
    manifest(),
  );
  assert.deepEqual(
    result.pages.map((p) => p.page),
    [5, 7],
  );
  assert.equal(Object.hasOwn(result.run, "1:6"), false);
  assert.equal(result.diagnostics.excluded_context_page_references, 1);
});

test("same-page evidence is retained without a chunk-count boost or duplicate ranks", () => {
  const result = rankPages(
    [
      entity(1, [2]),
      { ...entity(2, [1, 2]), matched_pages: [1] },
      { ...entity(3, [1, 3]), matched_pages: [1] },
      entity(4, [1]),
    ],
    manifest(),
    { pageLimit: 2 },
  );
  assert.deepEqual(
    result.pages.map((p) => p.page),
    [2, 1],
  );
  assert.equal(result.pages[1].source_entity_rank, 2);
  assert.equal(result.pages[1].source, "matched");
  assert.deepEqual(result.pages[1].supporting_entities, [
    { entity_rank: 2, source: "matched" },
    { entity_rank: 3, source: "matched" },
    { entity_rank: 4, source: "entity_fallback" },
  ]);
  assert.deepEqual(result.run, { "1:2": 1, "1:1": 0.5 });
});

test("sparse entity page references stay sparse and use physical page order", () => {
  const result = rankPages([entity(1, [7, 5])], manifest(), {
    entityLimit: 1000,
    pageLimit: 100,
  });
  assert.deepEqual(
    result.pages.map(({ rank, page, score }) => ({ rank, page, score })),
    [
      { rank: 1, page: 5, score: 1 },
      { rank: 2, page: 7, score: 0.5 },
    ],
  );
  assert.equal(Object.hasOwn(result.run, "1:6"), false);
  assert.equal(result.diagnostics.page_shortfall, 98);
});

test("repeat page references retain their earliest entity and consume no second page slot", () => {
  const result = rankPages(
    [entity(1, [2, 3]), entity(2, [1, 2]), entity(3, [3, 4])],
    manifest(),
    { entityLimit: 1000, pageLimit: 100 },
  );
  assert.deepEqual(
    result.pages.map(({ page, source_entity_rank }) => [
      page,
      source_entity_rank,
    ]),
    [
      [2, 1],
      [3, 1],
      [1, 2],
      [4, 3],
    ],
  );
  assert.deepEqual(result.run, {
    "1:2": 1,
    "1:3": 0.5,
    "1:1": 1 / 3,
    "1:4": 0.25,
  });
  assert.equal(result.diagnostics.entity_count, 3);
  assert.equal(result.diagnostics.candidate_page_count, 4);
});

test("native ranks determine page order regardless of file grouping or displayed scores", () => {
  const m = manifest([
    ["a.pdf", 3],
    ["nested/a.pdf", 2],
  ]);
  const input = [
    entity(3, [3], "a.pdf", "score=1.0000"),
    entity(1, [2], "a.pdf", "score=0.1000"),
    entity(2, [1], "nested/a.pdf", "score=0.1000"),
  ];
  const original = structuredClone({ input, m });
  const result = rankPages(input, m, { entityLimit: 1000, pageLimit: 100 });
  assert.deepEqual(
    result.pages.map((p) => p.id),
    ["1:2", "2:1", "1:3"],
  );
  assert.deepEqual({ input, m }, original);
});

test("identical physical page numbers and basenames from different files remain distinct", () => {
  const m = manifest([
    ["a.pdf", 1],
    ["nested/a.pdf", 1],
  ]);
  const result = rankPages(
    [entity(1, [1]), entity(2, [1], "nested/a.pdf")],
    m,
    { entityLimit: 2, pageLimit: 100 },
  );
  assert.deepEqual(
    result.pages.map((p) => p.id),
    ["1:1", "2:1"],
  );
  assert.equal(result.diagnostics.at_entity_limit, true);
  assert.equal(result.diagnostics.page_shortfall, 98);
});

test("empty retrieval stays empty without filling from the corpus", () => {
  const result = rankPages([], manifest(), {
    entityLimit: 1000,
    pageLimit: 100,
  });
  assert.deepEqual(result.pages, []);
  assert.deepEqual(result.run, {});
  assert.deepEqual(result.diagnostics, {
    entity_count: 0,
    matched_entity_count: 0,
    fallback_entity_count: 0,
    multi_page_fallback_entity_count: 0,
    excluded_context_page_references: 0,
    full_entity_candidate_page_count: 0,
    candidate_page_count: 0,
    returned_page_count: 0,
    at_entity_limit: false,
    page_shortfall: 100,
  });
});

test("manifest requires a complete one-to-one mapping for every document page", () => {
  assert.doesNotThrow(() => validateManifest(manifest()));
  for (const change of [
    (m) => m.pages.pop(),
    (m) => m.pages.push({ ...m.pages[0], id: "another-id" }),
    (m) => {
      m.pages[1].id = m.pages[0].id;
    },
    (m) => {
      m.pages[0].page = 0;
    },
    (m) => {
      m.pages[0].page = 13;
    },
    (m) => {
      m.pages[0].path = "unknown.pdf";
    },
    (m) => m.documents.push({ ...m.documents[0] }),
    (m) => {
      m.documents[0].sha256 = "not-a-hash";
    },
  ]) {
    const m = manifest();
    change(m);
    assert.throws(() => validateManifest(m));
  }
});

test("scoring-side gold and answers cannot be embedded in the searchable manifest", () => {
  assert.throws(() =>
    validateManifest({ ...manifest(), qrels: { q1: { "1:1": 2 } } }),
  );
  assert.throws(() =>
    validateManifest({ ...manifest(), answers: ["secret answer"] }),
  );
});

test("malformed native ranks and page references fail instead of silently dropping evidence", () => {
  const invalid = [
    [entity(0, [1])],
    [entity(2, [1])],
    [entity(1, [1]), entity(1, [2])],
    [entity(1, [1]), entity(3, [2])],
    [entity(1, [])],
    [entity(1, [1, 1])],
    [entity(1, [0])],
    [entity(1, [13])],
    [entity(1, [1.5])],
    [entity(1, [1], "unknown.pdf")],
    [{ ...entity(1, [1, 2]), matched_pages: [] }],
    [{ ...entity(1, [1, 2]), matched_pages: undefined }],
    [{ ...entity(1, [1, 2]), matched_pages: null }],
    [{ ...entity(1, [1, 2]), matched_pages: [1, 1] }],
    [{ ...entity(1, [1, 2]), matched_pages: [3] }],
    [{ ...entity(1, [1, 2]), matched_pages: [0] }],
    [{ ...entity(1, [1, 2]), matched_pages: [1.5] }],
    [{ ...entity(1, [1, 13]), matched_pages: [1] }],
  ];
  for (const items of invalid)
    assert.throws(() =>
      rankPages(items, manifest(), { entityLimit: 1000, pageLimit: 100 }),
    );
  assert.throws(() =>
    rankPages([entity(1, [1]), entity(2, [2])], manifest(), {
      entityLimit: 1,
      pageLimit: 100,
    }),
  );
});

test("ranking limits must be positive finite integers", () => {
  for (const bad of [0, -1, 1.5, Infinity, NaN]) {
    assert.throws(() =>
      rankPages([], manifest(), { entityLimit: bad, pageLimit: 100 }),
    );
    assert.throws(() =>
      rankPages([], manifest(), { entityLimit: 1000, pageLimit: bad }),
    );
  }
});

test("corpus ids are opaque strings, including special object property names", () => {
  const m = manifest([["a.pdf", 2]]);
  m.pages[0].id = "__proto__";
  m.pages[1].id = "constructor";
  const result = rankPages([entity(1, [1, 2])], m, {
    entityLimit: 1000,
    pageLimit: 100,
  });
  assert.equal(Object.hasOwn(result.run, "__proto__"), true);
  assert.equal(result.run["__proto__"], 1);
  assert.equal(Object.hasOwn(result.run, "constructor"), true);
  assert.equal(result.run.constructor, 0.5);
  assert.equal(JSON.parse(JSON.stringify(result.run))["__proto__"], 1);
});
