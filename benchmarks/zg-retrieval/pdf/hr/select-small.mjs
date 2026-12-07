import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const SMALL_SEED = "vidore-v3-hr-pr-regression-v1";
export const SMALL_QUERY_COUNT = 50;
export const serializeProfileJson = (value) =>
  JSON.stringify(value, null, 2) + "\n";
export const sha256 = (bytes) =>
  createHash("sha256").update(bytes).digest("hex");
const sorted = (values) => [...values].sort();
const compareText = (a, b) => (a < b ? -1 : a > b ? 1 : 0);
const count = (values) =>
  Object.fromEntries(
    sorted(new Set(values)).map((v) => [
      v,
      values.filter((x) => x === v).length,
    ]),
  );

export const sourceDirectory = () =>
  process.env.ZG_PDF_HR_SOURCE_DIR
    ? resolve(process.env.ZG_PDF_HR_SOURCE_DIR)
    : fileURLToPath(new URL(".generated/", import.meta.url));

export function loadFrozenInputs(directory = sourceDirectory()) {
  const bytes = (name) => readFileSync(new URL(name, import.meta.url));
  const lockBytes = bytes("source.lock.json"),
    lock = JSON.parse(lockBytes);
  const readFrozen = (name) => {
    let value;
    try {
      value = readFileSync(join(directory, name));
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      throw new Error(
        `HR sources are not prepared in ${directory}. Run python3 benchmarks/zg-retrieval/pdf/hr/prepare.py --sources-only --cache .cache/pdf-hr-downloads; set ZG_PDF_HR_SOURCE_DIR when using a custom --source-output directory.`,
        { cause: error },
      );
    }
    const identity = lock.frozen_files[name];
    assert.equal(
      value.length,
      identity.bytes,
      `Frozen HR size changed: ${name}`,
    );
    assert.equal(
      sha256(value),
      identity.sha256,
      `Frozen HR hash changed: ${name}`,
    );
    return JSON.parse(value);
  };
  return {
    lock,
    source_lock_sha256: sha256(lockBytes),
    manifest: readFrozen("manifest.frozen.json"),
    queries: readFrozen("queries.raw.json"),
    qrels: readFrozen("qrels.raw.json"),
  };
}

export function contentGroup(types) {
  const labels = new Set(types);
  if (labels.size === 1 && labels.has("Text")) return "text_only";
  if (labels.has("Chart") && labels.has("Table")) return "chart_table";
  if (labels.has("Table")) return "table_no_chart";
  if (labels.has("Chart")) return "chart_no_table";
  return "other_visual";
}

const goldBin = (n) =>
  n === 1 ? "1" : n <= 3 ? "2-3" : n <= 9 ? "4-9" : "10+";

/** Only source metadata enters selection; query/answer text and retrieval results do not. */
export function selectionMetadata({ queries, qrels, manifest }) {
  const pages = new Map(manifest.pages.map((p) => [String(p.id), p]));
  const judgments = new Map(queries.map((q) => [String(q.query_id), []]));
  for (const row of qrels) {
    assert.ok(
      judgments.has(String(row.query_id)) && pages.has(String(row.corpus_id)),
    );
    if (row.score > 0) judgments.get(String(row.query_id)).push(row);
  }
  return queries
    .map((q) => {
      const gold = judgments.get(String(q.query_id));
      assert.ok(gold.length, `No positive Gold for ${q.query_id}`);
      return {
        id: String(q.query_id),
        content: contentGroup(q.content_type),
        format: q.query_format,
        types: sorted(q.query_types),
        primary_type: q.query_type_for_generation,
        generator: q.query_generator,
        gold_bin: goldBin(gold.length),
        gold_pages: sorted(new Set(gold.map((r) => String(r.corpus_id)))),
        files: sorted(
          new Set(gold.map((r) => pages.get(String(r.corpus_id)).path)),
        ),
      };
    })
    .sort((a, b) => Number(a.id) - Number(b.id));
}

/** Largest-remainder allocation; lexical category order breaks exact ties. */
export function proportionalQuotas(population, total) {
  const counts = count(population),
    denominator = population.length;
  const quotas = Object.fromEntries(
    Object.entries(counts).map(([k, n]) => [
      k,
      Math.floor((total * n) / denominator),
    ]),
  );
  const remainder = total - Object.values(quotas).reduce((a, b) => a + b, 0);
  const order = Object.keys(counts).sort(
    (a, b) =>
      ((total * counts[b]) % denominator) -
        ((total * counts[a]) % denominator) || compareText(a, b),
  );
  for (const key of order.slice(0, remainder)) quotas[key]++;
  return quotas;
}

export function summarizeSelection(rows) {
  return {
    queries: rows.length,
    content_groups: count(rows.map((r) => r.content)),
    query_formats: count(rows.map((r) => r.format)),
    query_types: count(rows.flatMap((r) => r.types)),
    primary_query_types: count(rows.map((r) => r.primary_type)),
    query_generators: count(rows.map((r) => r.generator)),
    gold_page_bins: count(rows.map((r) => r.gold_bin)),
    gold_file_counts: count(rows.map((r) => String(r.files.length))),
    gold_document_coverage: count(rows.flatMap((r) => r.files)),
    unique_gold_pages: new Set(rows.flatMap((r) => r.gold_pages)).size,
    positive_qrels: rows.reduce((sum, r) => sum + r.gold_pages.length, 0),
  };
}

const lexLess = (a, b) => {
  for (let i = 0; i < a.length; i++) {
    if (a[i] !== b[i]) return a[i] < b[i];
  }
  return false;
};

export function buildSmallSelection(inputs) {
  const rows = selectionMetadata(inputs),
    total = SMALL_QUERY_COUNT;
  const stratum = (r) => `${r.content}/${r.format}`;
  const quotas = proportionalQuotas(rows.map(stratum), total);
  const tie = (r) =>
    sha256(`${SMALL_SEED}:${inputs.lock.dataset.revision}:${r.id}`);
  const byHash = [...rows].sort((a, b) => compareText(tie(a), tie(b)));
  const selected = new Set();
  for (const [key, n] of Object.entries(quotas))
    for (const row of byHash.filter((r) => stratum(r) === key).slice(0, n))
      selected.add(row.id);

  const fields = ["gold_bin", "primary_type", "generator"];
  const targets = Object.fromEntries(
    fields.map((f) => [
      f,
      proportionalQuotas(
        rows.map((r) => r[f]),
        total,
      ),
    ]),
  );
  const allFiles = new Set(rows.flatMap((r) => r.files));
  const allTypes = new Set(rows.flatMap((r) => r.types));
  const crossFileTarget = Math.round(
    (total * rows.filter((r) => r.files.length > 1).length) / rows.length,
  );
  const objective = (sample) => {
    const files = new Set(sample.flatMap((r) => r.files)),
      types = new Set(sample.flatMap((r) => r.types));
    const missing =
      allFiles.size -
      files.size +
      allTypes.size -
      types.size +
      Number(!sample.some((r) => r.files.length >= 3));
    const crossDistance = Math.abs(
      sample.filter((r) => r.files.length > 1).length - crossFileTarget,
    );
    const imbalance = fields.reduce((sum, field) => {
      const actual = count(sample.map((r) => r[field]));
      return (
        sum +
        Object.entries(targets[field]).reduce(
          (n, [key, expected]) => n + Math.abs((actual[key] ?? 0) - expected),
          0,
        )
      );
    }, 0);
    return [missing, crossDistance, imbalance];
  };

  let swaps = 0;
  for (;;) {
    const sample = byHash.filter((r) => selected.has(r.id));
    let bestCost = objective(sample),
      best;
    // Every swap preserves the content × format quotas. Iteration order is a
    // seeded hash order, including ties between equally good metadata repairs.
    for (const incoming of byHash.filter((r) => !selected.has(r.id))) {
      for (const outgoing of sample) {
        if (stratum(incoming) !== stratum(outgoing)) continue;
        const cost = objective(
          sample.map((r) => (r.id === outgoing.id ? incoming : r)),
        );
        if (lexLess(cost, bestCost)) {
          bestCost = cost;
          best = [outgoing, incoming];
        }
      }
    }
    if (!best) break;
    selected.delete(best[0].id);
    selected.add(best[1].id);
    swaps++;
  }
  const sample = rows.filter((r) => selected.has(r.id));
  const finalCost = objective(sample);
  assert.deepEqual(
    finalCost.slice(0, 2),
    [0, 0],
    "Metadata coverage constraints could not be satisfied",
  );
  assert.ok(
    sample.some((r) => r.gold_pages.length === 1) &&
      sample.some((r) => r.gold_pages.length > 1),
  );
  assert.equal(sample.length, total);
  return {
    schema_version: 1,
    profile: "small",
    label: "ViDoRe v3 HR · fixed 50-query regression",
    dataset: inputs.lock.dataset,
    source_lock_sha256: inputs.source_lock_sha256,
    selection_version: "hr-small-metadata-v1",
    seed: SMALL_SEED,
    rule: "Largest-remainder content-group × query-format quotas; SHA-256 seed/revision/query-ID order; deterministic within-stratum swaps minimize missing Gold-document/query-type/three-file coverage, then distance from proportional cross-file count, then Gold-page-bin/primary-query-type/generator marginal imbalance. No retrieval results, query text or answer text are used.",
    content_group_rule:
      "Exact Text only; otherwise Chart+Table, Table without Chart, Chart without Table, or remaining visual content. Original labels are retained separately.",
    query_ids: sample.map((r) => r.id),
    stratum_quotas: quotas,
    cross_file_target: crossFileTarget,
    swaps,
    marginal_imbalance: finalCost[2],
    coverage: summarizeSelection(sample),
    limitation:
      "Fixed smoke/regression subset, not full HR or an official full-dataset score; one three-file query is deliberately retained for coverage. Keep all original qrels for selected IDs and all 14 corpus PDFs.",
  };
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  const selection = buildSmallSelection(loadFrozenInputs());
  if (process.argv.includes("--check")) {
    assert.deepEqual(
      JSON.parse(readFileSync(new URL("small.json", import.meta.url))),
      selection,
    );
    process.stdout.write("Frozen HR small selection is reproducible.\n");
  } else process.stdout.write(serializeProfileJson(selection));
}
