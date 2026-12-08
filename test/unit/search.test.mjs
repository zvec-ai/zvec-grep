import assert from "node:assert/strict";
import test from "node:test";
import {
  diagnoseEntitySearch,
  diagnoseFileSearch,
  searchWorkspaceIndex,
} from "../../dist/engine/pipeline/search/index.js";
import { refreshRankingWeightsEnabled } from "../../dist/engine/pipeline/search/scoring.js";
import { FakeEmbeddingModel } from "../helpers/fake-embedding.mjs";

function file(id, relativePath, lastModifiedTime = 100) {
  return {
    id,
    absolutePath: `/repo/${relativePath}`,
    relativePath,
    rootPath: "/repo",
    sizeBytes: 10,
    lastModifiedTime,
    kind: "code",
    format: "typescript",
  };
}

function entity(id, fileId, symbolName) {
  return {
    id,
    fileId,
    range: {
      kind: "text",
      startLine: 1,
      endLine: 3,
      startOffset: 0,
      endOffset: 30,
    },
    content: { kind: "text", text: `export function ${symbolName}() {}` },
    metadata: {
      kind: "code",
      symbolType: "function",
      symbolName,
      scope: null,
      nodeType: "function_declaration",
      signature: `function ${symbolName}()`,
      doc: null,
      modifiers: ["exported"],
    },
  };
}

function fragment(storedEntity, options = {}) {
  return {
    id: options.id ?? storedEntity.id,
    group: options.group,
    fileId: storedEntity.fileId,
    range: storedEntity.range,
    content: storedEntity.content,
    metadata: storedEntity.metadata,
  };
}

function createFixture() {
  const files = [
    file("file-a", "src/a.ts", 100),
    file("file-b", "src/b.test.ts", 200),
    file("file-c", "docs/c.ts", 300),
  ];
  const entities = [
    entity("entity-a", "file-a", "AlphaSymbol"),
    entity("entity-b", "file-b", "BetaSymbol"),
    entity("entity-c", "file-c", "GammaSymbol"),
  ];
  const calls = { fts: [], vector: [] };

  function stored(id) {
    const found = entities.find((item) => item.id === id);
    if (!found) return null;
    return {
      entity: found,
      file: files.find((item) => item.id === found.fileId),
      vector: [1, 0],
    };
  }

  function hits(path, filter) {
    return entities
      .filter(
        (item) => !filter?.fileIds || filter.fileIds.includes(item.fileId),
      )
      .filter((item) => !filter?.groupIds || filter.groupIds.includes(item.id))
      .filter(
        (item) =>
          !filter?.symbolNames ||
          filter.symbolNames.includes(item.metadata.symbolName),
      )
      .filter(
        (item) =>
          !filter?.symbolTypes ||
          filter.symbolTypes.includes(item.metadata.symbolType),
      )
      .map((item, index) => ({
        fragment:
          item.id === "entity-a" && path === "vector"
            ? fragment(item, { id: "entity-a-fragment", group: "entity-a" })
            : fragment(item),
        file: files.find((candidate) => candidate.id === item.fileId),
        path,
        score: 1 - index * 0.1,
      }));
  }

  const storage = {
    getFileById: (id) => files.find((item) => item.id === id) ?? null,
    getFileByPath: (path) =>
      files.find((item) => item.absolutePath === path) ?? null,
    listFiles: () => files,
    listEntitiesByFile: (fileId, options = {}) =>
      entities
        .filter((item) => item.fileId === fileId)
        .slice(
          options.offset ?? 0,
          (options.offset ?? 0) + (options.limit ?? 99),
        )
        .map((item) => ({
          entity: item,
          file: files.find((candidate) => candidate.id === item.fileId),
        })),
    getEntity: (id) => stored(id),
    upsertFile: () => {},
    markFileFailed: () => {},
    deleteFile: () => {},
    searchFts: (query, limit, filter) => {
      calls.fts.push({ query, limit, filter });
      return hits("fts", filter).slice(0, limit);
    },
    searchVector: (queryVector, limit, filter) => {
      calls.vector.push({ queryVector, limit, filter });
      return hits("vector", filter).reverse().slice(0, limit);
    },
    optimize: () => {},
    close: () => {},
  };
  return {
    files,
    entities,
    calls,
    storage,
    context: {
      workspaceIndex: {
        id: "workspace-index-1",
        name: "docs",
        path: "/tmp/index",
        rootPaths: [{ absolutePath: "/repo", recursive: true }],
        createdTime: 1,
        updatedTime: 1,
      },
      storage,
      embeddingModel: new FakeEmbeddingModel(),
    },
  };
}

test("limit-based weighting skips tail candidates without changing results", async () => {
  const { context } = createFixture();

  // The visible window is the contract: pruning may leave tail candidates
  // unweighted, but everything the caller sees must be identical.
  const limited = await searchWorkspaceIndex(
    {
      routes: [
        { mode: "fts", query: "Symbol" },
        { mode: "vector", query: "Symbol" },
      ],
      limit: 1,
    },
    context,
  );
  const full = await searchWorkspaceIndex(
    {
      routes: [
        { mode: "fts", query: "Symbol" },
        { mode: "vector", query: "Symbol" },
      ],
      limit: 99,
    },
    context,
  );

  assert.equal(limited.hits.length, 1);
  assert.equal(limited.hits[0].entity.id, full.hits[0].entity.id);
  assert.equal(limited.hits[0].score, full.hits[0].score);
});

test("skips scoring candidates that cannot reach the visible window", async () => {
  // The three-entity fixture keeps every candidate within reach of the cutoff,
  // so it never exercises the skip itself. Build a deep tail instead, and make
  // symbolType observable to prove the tail is not merely ranked low but never
  // scored at all.
  const TAIL = 200;
  const files = [];
  const entities = [];
  const scored = new Set();

  for (let index = 0; index < TAIL; index++) {
    const id = `entity-${String(index).padStart(3, "0")}`;
    files.push(file(`file-${index}`, `src/f${index}.ts`, 100));

    const base = entity(id, `file-${index}`, `Symbol${index}`);
    // Reading symbolType is the first thing scoring does with code metadata.
    entities.push({
      ...base,
      metadata: Object.defineProperty({ ...base.metadata }, "symbolType", {
        get() {
          scored.add(id);
          return "function";
        },
        enumerable: true,
      }),
    });
  }

  const fileOf = (item) =>
    files.find((candidate) => candidate.id === item.fileId);
  const ranked = (path) =>
    entities.map((item, index) => ({
      fragment: fragment(item),
      file: fileOf(item),
      path,
      score: 1 - index * 0.001,
    }));

  const storage = {
    getFileById: (id) => files.find((item) => item.id === id) ?? null,
    getFileByPath: (path) =>
      files.find((item) => item.absolutePath === path) ?? null,
    listFiles: () => files,
    listEntitiesByFile: () => [],
    getEntity: (id) => {
      const found = entities.find((item) => item.id === id);
      if (!found) return null;
      return { entity: found, file: fileOf(found), vector: [1, 0] };
    },
    upsertFile: () => {},
    markFileFailed: () => {},
    deleteFile: () => {},
    searchFts: (_query, limit) => ranked("fts").slice(0, limit),
    searchVector: (_vector, limit) => ranked("vector").slice(0, limit),
    optimize: () => {},
    close: () => {},
  };

  const context = {
    workspaceIndex: {
      id: "workspace-index-1",
      name: "docs",
      path: "/tmp/index",
      rootPaths: [{ absolutePath: "/repo", recursive: true }],
      createdTime: 1,
      updatedTime: 1,
    },
    storage,
    embeddingModel: new FakeEmbeddingModel(),
  };

  const routes = [
    { mode: "fts", query: "Symbol" },
    { mode: "vector", query: "Symbol" },
  ];

  const limited = await searchWorkspaceIndex({ routes, limit: 5 }, context);
  assert.equal(limited.hits.length, 5);

  const deepTail = `entity-${String(TAIL - 1).padStart(3, "0")}`;
  assert.ok(
    !scored.has(deepTail),
    `${deepTail} cannot reach the window and should never be scored`,
  );
  assert.ok(
    scored.size < TAIL,
    `pruning should skip the tail, but all ${TAIL} candidates were scored`,
  );

  // The window itself must still match a full, unpruned scoring pass.
  scored.clear();
  const full = await searchWorkspaceIndex({ routes, limit: TAIL }, context);
  assert.deepEqual(
    limited.hits.map((hit) => hit.entity.id),
    full.hits.slice(0, 5).map((hit) => hit.entity.id),
  );
});

test("tracking a deep-tail entity bypasses pruning and reports its weighted score", async () => {
  // Build a 200-entity fixture so the tracked entity sits deep in the prunable
  // tail (rank 199), proving trackEntityId truly disables pruning rather than
  // succeeding only because all 3 candidates were within reach of the cutoff.
  const TAIL = 200;
  const files = [];
  const entities = [];

  for (let index = 0; index < TAIL; index++) {
    const id = `entity-${String(index).padStart(3, "0")}`;
    files.push(file(`file-${index}`, `src/f${index}.ts`, 100));
    entities.push(entity(id, `file-${index}`, `Symbol${index}`));
  }

  const targetId = `entity-${String(TAIL - 1).padStart(3, "0")}`;
  const targetSymbol = `Symbol${TAIL - 1}`;
  const fileOf = (item) =>
    files.find((candidate) => candidate.id === item.fileId);
  const ranked = (path) =>
    entities.map((item, index) => ({
      fragment: fragment(item),
      file: fileOf(item),
      path,
      score: 1 - index * 0.001,
    }));

  const storage = {
    getFileById: (id) => files.find((item) => item.id === id) ?? null,
    getFileByPath: (path) =>
      files.find((item) => item.absolutePath === path) ?? null,
    listFiles: () => files,
    listEntitiesByFile: () => [],
    getEntity: (id) => {
      const found = entities.find((item) => item.id === id);
      if (!found) return null;
      return { entity: found, file: fileOf(found), vector: [1, 0] };
    },
    upsertFile: () => {},
    markFileFailed: () => {},
    deleteFile: () => {},
    searchFts: (_query, limit) => ranked("fts").slice(0, limit),
    searchVector: (_vector, limit) => ranked("vector").slice(0, limit),
    optimize: () => {},
    close: () => {},
  };

  const context = {
    workspaceIndex: {
      id: "workspace-index-1",
      name: "docs",
      path: "/tmp/index",
      rootPaths: [{ absolutePath: "/repo", recursive: true }],
      createdTime: 1,
      updatedTime: 1,
    },
    storage,
    embeddingModel: new FakeEmbeddingModel(),
  };

  const routes = [
    { mode: "fts", query: targetSymbol },
    { mode: "vector", query: targetSymbol },
  ];

  const tracked = await searchWorkspaceIndex(
    { routes, limit: 1, trackEntityId: targetId },
    context,
  );
  const full = await searchWorkspaceIndex({ routes, limit: TAIL }, context);

  const fromFull = full.hits.find((hit) => hit.entity.id === targetId);
  assert.ok(tracked.trackedHit, "tracked hit should be present");
  assert.equal(tracked.trackedHit.score, fromFull.score);
  assert.ok(
    tracked.trackedHit.trace?.ranking &&
      tracked.trackedHit.trace.ranking.score >
        tracked.trackedHit.trace.fusion.score,
    "deep-tail tracked hit must receive its exact weighted score",
  );
});

test("populates distinct fusion and ranking traces when ranking reweights hits", async () => {
  const { context } = createFixture();

  const result = await searchWorkspaceIndex(
    {
      routes: [
        { mode: "fts", query: "AlphaSymbol" },
        { mode: "vector", query: "AlphaSymbol" },
      ],
      limit: 3,
      trace: true,
    },
    context,
  );

  assert.ok(result.hits.length > 0, "hits should be returned");
  const hitWithTrace = result.hits[0];
  assert.equal(hitWithTrace.entity.id, "entity-a");
  assert.ok(hitWithTrace.trace, "trace should be present on hit");
  assert.ok(hitWithTrace.trace.fusion, "fusion trace should be present");
  assert.ok(
    hitWithTrace.trace.ranking,
    "ranking trace must be populated when multiplier alters score",
  );
  assert.ok(
    hitWithTrace.trace.ranking.score > hitWithTrace.trace.fusion.score,
    `ranking score (${hitWithTrace.trace.ranking.score}) should strictly exceed fusion score (${hitWithTrace.trace.fusion.score})`,
  );

  // When ranking weights are disabled, trace omits the ranking stage.
  const previous = process.env.ZVEC_GREP_RANKING_WEIGHTS;
  try {
    process.env.ZVEC_GREP_RANKING_WEIGHTS = "0";
    refreshRankingWeightsEnabled();
    const stock = await searchWorkspaceIndex(
      {
        routes: [
          { mode: "fts", query: "AlphaSymbol" },
          { mode: "vector", query: "AlphaSymbol" },
        ],
        limit: 3,
        trace: true,
      },
      context,
    );
    assert.equal(stock.hits[0].trace?.ranking, undefined);
    assert.equal(stock.hits[0].trace?.fusion?.score, stock.hits[0].score);
  } finally {
    if (previous === undefined) {
      delete process.env.ZVEC_GREP_RANKING_WEIGHTS;
    } else {
      process.env.ZVEC_GREP_RANKING_WEIGHTS = previous;
    }
    refreshRankingWeightsEnabled();
  }
});

test("weightingCutoff handles unsorted candidates, large limits (>32), and edge-case limits safely", async () => {
  const TAIL = 120;
  const files = [];
  const entities = [];

  for (let index = 0; index < TAIL; index++) {
    const id = `entity-${String(index).padStart(3, "0")}`;
    files.push(file(`file-${index}`, `src/m${index}.ts`, 100));
    entities.push(entity(id, `file-${index}`, `Symbol${index}`));
  }

  const fileOf = (item) =>
    files.find((candidate) => candidate.id === item.fileId);

  // Rotate vector relative to fts so the first 5 candidates are NOT descending
  // AND later candidates exceed minTop — exercising both weightingCutoff's
  // initial sort swaps and its insertion loop (`if (s > minTop)`).
  const ftsOrder = [...entities];
  const vecOrder = [
    entities[4],
    entities[110],
    entities[80],
    entities[3],
    ...entities
      .filter(
        (e) =>
          e !== entities[4] &&
          e !== entities[110] &&
          e !== entities[80] &&
          e !== entities[3],
      )
      .reverse(),
  ];

  const storage = {
    getFileById: (id) => files.find((item) => item.id === id) ?? null,
    getFileByPath: (path) =>
      files.find((item) => item.absolutePath === path) ?? null,
    listFiles: () => files,
    listEntitiesByFile: () => [],
    getEntity: (id) => {
      const found = entities.find((item) => item.id === id);
      if (!found) return null;
      return { entity: found, file: fileOf(found), vector: [1, 0] };
    },
    upsertFile: () => {},
    markFileFailed: () => {},
    deleteFile: () => {},
    searchFts: (_query, limit) =>
      ftsOrder.slice(0, limit).map((item, i) => ({
        fragment: fragment(item),
        file: fileOf(item),
        path: "fts",
        score: 1 - i * 0.001,
      })),
    searchVector: (_vector, limit) =>
      vecOrder.slice(0, limit).map((item, i) => ({
        fragment: fragment(item),
        file: fileOf(item),
        path: "vector",
        score: 1 - i * 0.001,
      })),
    optimize: () => {},
    close: () => {},
  };

  const context = {
    workspaceIndex: {
      id: "workspace-index-1",
      name: "docs",
      path: "/tmp/index",
      rootPaths: [{ absolutePath: "/repo", recursive: true }],
      createdTime: 1,
      updatedTime: 1,
    },
    storage,
    embeddingModel: new FakeEmbeddingModel(),
  };

  const routes = [
    { mode: "fts", query: "Symbol110" },
    { mode: "vector", query: "Symbol110" },
  ];

  // Small window (<= 32) with unsorted RRF scores must match full unpruned order.
  const smallPruned = await searchWorkspaceIndex({ routes, limit: 5 }, context);
  const smallFull = await searchWorkspaceIndex(
    { routes, limit: 5, trace: true },
    context,
  );
  assert.deepEqual(
    smallPruned.hits.map((h) => h.entity.id),
    smallFull.hits.map((h) => h.entity.id),
  );

  // Large window (> 32 fallback sort) must also match full unpruned order.
  const largePruned = await searchWorkspaceIndex(
    { routes, limit: 40 },
    context,
  );
  const largeFull = await searchWorkspaceIndex(
    { routes, limit: 40, trace: true },
    context,
  );
  assert.deepEqual(
    largePruned.hits.map((h) => h.entity.id),
    largeFull.hits.map((h) => h.entity.id),
  );

  // Edge-case limits (0, negative, fractional, NaN) must not throw RangeError/TypeError.
  for (const edgeLimit of [0, -1, 2.5, Number.NaN]) {
    const res = await searchWorkspaceIndex(
      { routes, limit: edgeLimit },
      context,
    );
    assert.ok(Array.isArray(res.hits));
  }
});

test("mixed code, markdown, and test files rank fairly through searchWorkspaceIndex", async () => {
  const files = [
    {
      ...file("f-doc", "docs/rate-limiting.md", 100),
      kind: "markdown",
      format: "markdown",
    },
    file("f-impl", "src/limiter.ts", 100),
    file("f-test", "tests/limiter.test.ts", 100),
  ];
  const docEntity = {
    id: "e-doc",
    fileId: "f-doc",
    range: {
      kind: "text",
      startLine: 1,
      endLine: 5,
      startOffset: 0,
      endOffset: 50,
    },
    content: { kind: "text", text: "## Rate Limiting\nToken bucket details." },
    metadata: {
      kind: "markdown",
      heading: "Rate Limiting",
      level: 2,
      scope: "Architecture",
    },
  };
  const implEntity = entity("e-impl", "f-impl", "rateLimiter");
  const testEntity = entity(
    "e-test",
    "f-test",
    "test_rate_limiting_token_bucket_burst",
  );
  const entities = [docEntity, testEntity, implEntity];
  const fileOf = (item) => files.find((f) => f.id === item.fileId);

  const storage = {
    getFileById: (id) => files.find((f) => f.id === id) ?? null,
    getFileByPath: (p) => files.find((f) => f.absolutePath === p) ?? null,
    listFiles: () => files,
    listEntitiesByFile: () => [],
    getEntity: (id) => {
      const found = entities.find((e) => e.id === id);
      return found
        ? { entity: found, file: fileOf(found), vector: [1, 0] }
        : null;
    },
    upsertFile: () => {},
    markFileFailed: () => {},
    deleteFile: () => {},
    searchFts: (_q, limit) =>
      entities.slice(0, limit).map((item, i) => ({
        fragment: fragment(item),
        file: fileOf(item),
        path: "fts",
        score: 1 - i * 0.05,
      })),
    searchVector: (_v, limit) =>
      entities.slice(0, limit).map((item, i) => ({
        fragment: fragment(item),
        file: fileOf(item),
        path: "vector",
        score: 1 - i * 0.05,
      })),
    optimize: () => {},
    close: () => {},
  };

  const context = {
    workspaceIndex: {
      id: "workspace-index-mixed",
      name: "mixed",
      path: "/tmp/index",
      rootPaths: [{ absolutePath: "/repo", recursive: true }],
      createdTime: 1,
      updatedTime: 1,
    },
    storage,
    embeddingModel: new FakeEmbeddingModel(),
  };

  // Doc query matching the Markdown heading must keep the doc at #1 over code/test hits.
  const docRes = await searchWorkspaceIndex(
    {
      routes: [
        { mode: "fts", query: "rate limiting" },
        { mode: "vector", query: "rate limiting" },
      ],
      limit: 3,
    },
    context,
  );
  assert.equal(docRes.hits[0].entity.id, "e-doc");

  // Non-test implementation query must rank src/limiter.ts ahead of tests/limiter.test.ts.
  const implRes = await searchWorkspaceIndex(
    {
      routes: [
        { mode: "fts", query: "rateLimiter token bucket" },
        { mode: "vector", query: "rateLimiter token bucket" },
      ],
      limit: 3,
    },
    context,
  );
  assert.equal(implRes.hits[0].entity.id, "e-impl");

  // Explicit test query allows the test file to be boosted to #1.
  const testRes = await searchWorkspaceIndex(
    {
      routes: [
        { mode: "fts", query: "test rate limiting token bucket burst" },
        { mode: "vector", query: "test rate limiting token bucket burst" },
      ],
      limit: 3,
    },
    context,
  );
  assert.equal(testRes.hits[0].entity.id, "e-test");
});

test("search plan rejects malformed routes, filters, time ranges, and missing models", async () => {
  const { context } = createFixture();
  await assert.rejects(searchWorkspaceIndex({ routes: [] }, context), /route/);
  await assert.rejects(
    searchWorkspaceIndex(
      { routes: [{ mode: "unsupported", query: "value" }] },
      context,
    ),
    /unsupported mode/,
  );
  await assert.rejects(
    searchWorkspaceIndex({ routes: [{ mode: "fts", query: " " }] }, context),
    /non-empty query/,
  );
  await assert.rejects(
    searchWorkspaceIndex(
      { routes: [{ mode: "fts", query: "value" }], includePaths: "src" },
      context,
    ),
    /must be arrays/,
  );
  await assert.rejects(
    searchWorkspaceIndex(
      { routes: [{ mode: "fts", query: "value" }], excludePaths: [1] },
      context,
    ),
    /contain strings/,
  );
  await assert.rejects(
    searchWorkspaceIndex(
      { routes: [{ mode: "fts", query: "value" }], modifiedAfter: -1 },
      context,
    ),
    /non-negative/,
  );
  await assert.rejects(
    searchWorkspaceIndex(
      {
        routes: [{ mode: "fts", query: "value" }],
        modifiedAfter: 20,
        modifiedBefore: 10,
      },
      context,
    ),
    /must not be later/,
  );
  await assert.rejects(
    searchWorkspaceIndex(
      { routes: [{ mode: "vector", query: "value" }] },
      { ...context, embeddingModel: undefined },
    ),
    /requires an embedding model/,
  );
});

test("hybrid search filters, deduplicates, fuses, traces, prefers symbols, and tracks hidden hits", async () => {
  const fixture = createFixture();
  const result = await searchWorkspaceIndex(
    {
      routes: [
        { mode: "fts", query: "find Namespace::AlphaSymbol" },
        { mode: "fts", query: "secondary" },
        { mode: "vector", query: "semantic alpha" },
        { mode: "vector", query: "semantic beta" },
      ],
      globs: ["src/**", "!**/*.test.ts"],
      fileTypes: ["ts"],
      modifiedAfter: 50,
      modifiedBefore: 250,
      symbolTypes: ["function"],
      preferSymbol: true,
      trace: true,
      limit: 1,
      trackEntityId: "entity-c",
    },
    fixture.context,
  );
  assert.equal(
    result.plan.routes.map((route) => route.id).join(","),
    "fts,fts-2,vector,vector-2",
  );
  assert.equal(result.hits[0].entity.id, "entity-a");
  assert.equal(result.hits[0].matchedBy, "fts+vector");
  assert.ok(result.hits[0].evidence.length >= 2);
  assert.equal(result.hits[0].trace.final.returnedByLimit, true);
  assert.equal(result.trackedHit?.entity.id, "entity-c");
  assert.equal(result.trackedHit?.trace.final.returnedByLimit, false);
  assert.ok(
    result.trackedHit?.trace.recall.every(
      (recall) =>
        recall.reason === "Target entity file was excluded by the path filters",
    ),
  );
  assert.ok(
    fixture.calls.fts.some((call) =>
      call.filter?.symbolNames?.includes("Namespace::AlphaSymbol"),
    ),
  );
  assert.equal(fixture.calls.vector.length >= 2, true);
  assert.ok(result.timings.some((entry) => entry.name === "search_total"));
});

test("search plans short-circuit empty path filters and force-track no-file reasons", async () => {
  const fixture = createFixture();
  const result = await searchWorkspaceIndex(
    {
      routes: [
        { mode: "fts", query: "nothing" },
        { mode: "vector", query: "nothing" },
      ],
      includePaths: ["missing/**"],
      trackEntityId: "entity-a",
      trace: true,
    },
    fixture.context,
  );
  assert.equal(fixture.calls.fts.length, 0);
  assert.equal(fixture.calls.vector.length, 0);
  assert.equal(result.hits.length, 1);
  assert.ok(
    result.hits[0].trace.recall.every(
      (recall) => recall.reason === "No files matched the path filters",
    ),
  );
});

test("indexed rg-style globs match nested basenames and honor later overrides", async () => {
  const fixture = createFixture();
  const result = await searchWorkspaceIndex(
    {
      routes: [{ mode: "fts", query: "symbol" }],
      globs: ["!*.ts", "a.ts"],
    },
    fixture.context,
  );

  assert.deepEqual(
    result.hits.map((hit) => hit.file.relativePath),
    ["src/a.ts"],
  );
});

test("entity and file diagnosis handle missing targets and fallback entity selection", async () => {
  const fixture = createFixture();
  await assert.rejects(
    diagnoseEntitySearch("query", "missing", fixture.context),
    /Entity not found/,
  );
  assert.equal(
    await diagnoseFileSearch("query", "/repo/missing.ts", fixture.context),
    null,
  );
  const diagnosis = await diagnoseFileSearch(
    "query",
    fixture.files[0].absolutePath,
    fixture.context,
  );
  assert.equal(diagnosis.entityId, "entity-a");
  assert.equal(diagnosis.file.id, "file-a");

  const emptyFixture = createFixture();
  emptyFixture.storage.searchFts = () => [];
  emptyFixture.storage.searchVector = () => [];
  const fallback = await diagnoseFileSearch(
    "query",
    emptyFixture.files[1].absolutePath,
    emptyFixture.context,
  );
  assert.equal(fallback.entityId, "entity-b");

  emptyFixture.storage.listEntitiesByFile = () => [];
  assert.equal(
    await diagnoseFileSearch(
      "query",
      emptyFixture.files[1].absolutePath,
      emptyFixture.context,
    ),
    null,
  );
});
