import assert from "node:assert/strict";
import { posix } from "node:path";

export const PAGE_PROTOCOL = Object.freeze({
  id: "pdf-matched-pages-v2",
  entity_limit: 1000,
  page_limit: 100,
  page_selection:
    "explicit Matched pages when present; otherwise complete entity Pages with fallback provenance",
  ordering:
    "native entity rank, then ascending selected physical page; best native rank wins; retain all supporting entities without vote boosting",
  score: "1 / independent page rank",
  missing_pages:
    "never append context-only pages, infer intermediate pages, or fill with unreturned corpus pages",
  limitation:
    "Matched describes the displayed evidence fragment, not all matching fragments or answer pages; absent Matched does not establish per-page relevance",
});

const positiveInteger = (n, label) =>
  assert.ok(
    Number.isSafeInteger(n) && n > 0,
    `${label} must be a positive integer`,
  );
const pageKey = (path, page) => `${path}\0${page}`;

/** Corpus identity only. Queries and relevance judgments live in separate files. */
export function validateManifest(manifest) {
  assert.equal(manifest.schema_version, 1, "unsupported page manifest schema");
  assert.ok(
    !("qrels" in manifest) && !("answers" in manifest),
    "Gold belongs outside the corpus manifest",
  );
  assert.ok(
    typeof manifest.dataset?.id === "string" && manifest.dataset.id.trim(),
    "dataset id required",
  );
  assert.ok(
    typeof manifest.dataset?.revision === "string" &&
      manifest.dataset.revision.trim(),
    "pinned dataset revision required",
  );
  assert.ok(
    Array.isArray(manifest.documents) && manifest.documents.length,
    "documents required",
  );
  assert.ok(
    Array.isArray(manifest.pages) && manifest.pages.length,
    "page mappings required",
  );
  const documents = new Map();
  for (const d of manifest.documents) {
    assert.ok(
      typeof d.path === "string" && d.path.endsWith(".pdf"),
      "document path must end in .pdf",
    );
    assert.ok(
      !d.path.includes("\\") &&
        !d.path.includes("\0") &&
        !posix.isAbsolute(d.path) &&
        !d.path.split("/").some((p) => p === ".." || p === "." || !p),
      "document path must be a normalized relative path",
    );
    assert.ok(!documents.has(d.path), "duplicate document path");
    positiveInteger(d.pages, "PDF page count");
    assert.match(d.sha256, /^[a-f0-9]{64}$/, "document SHA-256 required");
    documents.set(d.path, d);
  }
  const ids = new Set(),
    locations = new Set();
  for (const p of manifest.pages) {
    assert.ok(
      typeof p.id === "string" && p.id.trim() && !p.id.includes("\0"),
      "page id must be a nonempty string",
    );
    assert.ok(!ids.has(p.id), "duplicate page id");
    const d = documents.get(p.path);
    assert.ok(d, `unrecognized mapped file: ${p.path}`);
    positiveInteger(p.page, "physical page");
    assert.ok(p.page <= d.pages, "mapped page exceeds PDF page count");
    const key = pageKey(p.path, p.page);
    assert.ok(!locations.has(key), "duplicate physical page mapping");
    ids.add(p.id);
    locations.add(key);
  }
  for (const d of documents.values())
    for (let page = 1; page <= d.pages; page++) {
      assert.ok(
        locations.has(pageKey(d.path, page)),
        `missing page mapping: ${d.path}:${page}`,
      );
    }
  return manifest;
}

export function validateQueries(queries) {
  assert.ok(Array.isArray(queries) && queries.length, "queries required");
  const ids = new Set();
  for (const q of queries) {
    assert.ok(
      typeof q.id === "string" && q.id.trim() && !q.id.includes("\0"),
      "query id required",
    );
    assert.ok(!ids.has(q.id), "duplicate query id");
    assert.ok(
      typeof q.query === "string" && q.query.trim(),
      "nonempty original query required",
    );
    assert.ok(
      !("qrels" in q) && !("answers" in q) && !("targets" in q),
      "Gold belongs outside retrieval queries",
    );
    ids.add(q.id);
  }
  return queries;
}

/** Preserve public native ranks; displayed rounded scores never affect order. */
export function rankPages(
  items,
  manifest,
  {
    entityLimit = PAGE_PROTOCOL.entity_limit,
    pageLimit = PAGE_PROTOCOL.page_limit,
  } = {},
) {
  validateManifest(manifest);
  positiveInteger(entityLimit, "entityLimit");
  positiveInteger(pageLimit, "pageLimit");
  assert.ok(
    Array.isArray(items) && items.length <= entityLimit,
    "too many native entities",
  );
  const mapping = new Map(
    manifest.pages.map((p) => [pageKey(p.path, p.page), p]),
  );
  const candidates = [],
    seen = new Map(),
    entityPageIds = new Set();
  let matchedEntities = 0,
    fallbackEntities = 0,
    multiPageFallbacks = 0,
    excludedReferences = 0;
  const entities = [...items].sort((a, b) => a.rank - b.rank);
  for (const [index, entity] of entities.entries()) {
    assert.equal(
      entity.rank,
      index + 1,
      "native entity ranks must be contiguous from 1",
    );
    assert.ok(
      Array.isArray(entity.pages) && entity.pages.length,
      "entity has no page references",
    );
    assert.equal(
      new Set(entity.pages).size,
      entity.pages.length,
      "duplicate entity page reference",
    );
    for (const page of entity.pages) {
      positiveInteger(page, "entity physical page");
      const mapped = mapping.get(pageKey(entity.path, page));
      assert.ok(mapped, `unmapped result page: ${entity.path}:${page}`);
      entityPageIds.add(mapped.id);
    }
    const hasMatched = Object.hasOwn(entity, "matched_pages");
    const selected = hasMatched ? entity.matched_pages : entity.pages;
    if (hasMatched) {
      assert.ok(
        Array.isArray(selected) && selected.length,
        "matched pages must be a nonempty array",
      );
      assert.equal(
        new Set(selected).size,
        selected.length,
        "duplicate matched page",
      );
      assert.ok(
        selected.every((page) => entity.pages.includes(page)),
        "matched page outside entity range",
      );
      matchedEntities++;
      excludedReferences += entity.pages.length - selected.length;
    } else {
      fallbackEntities++;
      if (selected.length > 1) multiPageFallbacks++;
    }
    const source = hasMatched ? "matched" : "entity_fallback";
    for (const page of [...selected].sort((a, b) => a - b)) {
      const mapped = mapping.get(pageKey(entity.path, page));
      const support = { entity_rank: entity.rank, source };
      const existing = seen.get(mapped.id);
      if (existing) {
        existing.supporting_entities.push(support);
        continue;
      }
      const candidate = {
        id: mapped.id,
        path: mapped.path,
        page,
        source_entity_rank: entity.rank,
        source,
        supporting_entities: [support],
      };
      seen.set(mapped.id, candidate);
      candidates.push(candidate);
    }
  }
  const pages = candidates
    .slice(0, pageLimit)
    .map((p, i) => ({ ...p, rank: i + 1, score: 1 / (i + 1) }));
  return {
    pages,
    run: Object.fromEntries(pages.map((p) => [p.id, p.score])),
    diagnostics: {
      entity_count: entities.length,
      matched_entity_count: matchedEntities,
      fallback_entity_count: fallbackEntities,
      multi_page_fallback_entity_count: multiPageFallbacks,
      excluded_context_page_references: excludedReferences,
      full_entity_candidate_page_count: entityPageIds.size,
      candidate_page_count: candidates.length,
      returned_page_count: pages.length,
      at_entity_limit: entities.length === entityLimit,
      page_shortfall: Math.max(0, pageLimit - pages.length),
    },
  };
}
