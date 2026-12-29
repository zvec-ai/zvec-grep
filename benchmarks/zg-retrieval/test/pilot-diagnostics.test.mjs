import assert from "node:assert/strict";
import test from "node:test";
import { QA_SCORING } from "../core/suite.mjs";
import { PILOT_QA_SCORING, pilotUsesBytes } from "../expansion/config.mjs";
import { scoreGoldStages } from "../metrics/gold-stages.mjs";
import { summarizePilotEntity } from "../expansion/gold.mjs";
import {
  entityMatch,
  summarizeDiagnosticRetrieval,
  summarizeQaRetrieval,
  summarizeRepeatedQaRetrieval,
} from "../metrics/entities.mjs";

const entry = {
  files: [{ path: "docs/a.md" }, { path: "docs/b.md" }],
  targets: [
    {
      source_id: "a",
      path: "docs/a.md",
      start_line: 1,
      end_line: 3,
      start_byte: 0,
      end_byte: 30,
    },
  ],
  unresolved: [{ source_id: "b", reason: "No supported answer span" }],
};
const labels = {
  file_targets: entry.files.map((file) => ({ ...file, id: file.path })),
  entity_targets: entry.targets.map((target) => ({
    ...target,
    id: target.source_id,
  })),
};
const calls = () =>
  [1, 2, 3, 4, 5].map((repetition) => ({
    repetition,
    status: "success",
    items: [
      {
        rank: 1,
        path: "docs/a.md",
        range: { kind: "text", start_line: 1, end_line: 3 },
        source_bytes: { start_byte: 0, end_byte: 30 },
      },
    ],
  }));
const reviewedPair = (review, extra = {}) => ({
  ...labels,
  review,
  diagnostic_eligible: true,
  scoring_eligible: false,
  ...extra,
});
const diagnosticReview = {
  correctness: "reviewed",
  completeness: "not_reviewed",
};
const byteOptions = { entityByteRanges: true };

test("Quarry shares SWE-QA line containment while passage scores still require bytes", () => {
  assert.deepEqual(PILOT_QA_SCORING.quarry, {
    ...QA_SCORING,
    file_match: "exact_relative_path",
    evidence_roles_version: 1,
  });
  const score = (suite, observations) =>
    summarizePilotEntity(observations, entry, suite).entity.recall_at_10;
  const observations = calls();
  const items = observations.map((call) => call.items[0]);
  for (const item of items) item.source_bytes = { start_byte: 7, end_byte: 30 };
  assert.equal(score("quarry", observations), 1);
  assert.equal(score("beir", observations), 0);
  assert.equal(score("duretrieval", observations), 0);
  for (const item of items) delete item.source_bytes;
  assert.equal(score("quarry", observations), 1);
  assert.equal(score("beir", observations), null);
  for (const item of items) item.range.start_line++;
  assert.equal(score("quarry", observations), 0);
  for (const item of items) delete item.range;
  assert.equal(score("quarry", observations), null);
});

test("index and ranking stages use the same range units as returned results", () => {
  const [item] = calls()[0].items;
  item.source_bytes.start_byte = 7;
  const range = {
    text: {
      start: { line: 1, byte_column: 7, byte_offset: 7 },
      end: { line: 3, byte_column: 1, byte_offset: 30 },
    },
  };
  const entry = {
    range,
    loaded_range: range,
    searchable: true,
    merged: true,
    recall: { fts: 1 },
    rrf_rank: 1,
    loaded_rrf_rank: 1,
    final_rank: 1,
  };
  const capture = {
    version: 1,
    limit: 10,
    index_observed: true,
    routes: { fts: {} },
    sizes: { merged: 1, fused: 1, loaded: 1, selected: 1 },
    watched_paths: labels.file_targets.map((t) => t.path),
    files: { [item.path]: { first: entry } },
  };
  for (const name of ["quarry", "beir", "duretrieval"]) {
    const result = scoreGoldStages({
      capture,
      pair: labels,
      items: [item],
      mode: "fts",
      useBytes: pilotUsesBytes(name),
    });
    assert.equal(result.state, "observed", result.error);
    const { coverage } = result.targets.find((t) => t.level === "entity");
    assert.equal(coverage.index, name === "quarry");
    assert.equal(coverage.actual_top10, name === "quarry");
  }
});

test("an unranked index candidate needs both line endpoints to cover an Entity", () => {
  const path = "internal/handshake/client_session_cache.go";
  const targets = [
    { id: "Put", path, start_line: 82, end_line: 111 },
    { id: "Get", path, start_line: 48, end_line: 80 },
  ];
  const text = {
    start: { line: 83, byte_column: 0, byte_offset: 2200 },
    end: { line: 111, byte_column: 1, byte_offset: 3356 },
  };
  const candidate = {
    range: { text },
    searchable: true,
    recall: {},
    final_rank: null,
  };
  const score = () =>
    scoreGoldStages({
      capture: {
        version: 1,
        limit: 10,
        index_observed: true,
        routes: { fts: {} },
        sizes: { merged: 0, fused: 0, loaded: 0, selected: 0 },
        watched_paths: [path],
        files: { [path]: { candidate } },
      },
      pair: { file_targets: [{ path, id: path }], entity_targets: targets },
      items: [],
      mode: "fts",
    });
  const index = (result) =>
    result.targets
      .filter((t) => t.level === "entity")
      .map((t) => t.coverage.index);
  const valid = score();
  assert.equal(valid.state, "observed", valid.error);
  assert.deepEqual(index(valid), [false, false]);
  delete text.start.line;
  const incomplete = score();
  assert.equal(incomplete.state, "invalid");
  assert.deepEqual(index(incomplete), [null, null]);
  text.start.line = 1;
  text.end.line = "111";
  assert.equal(score().state, "invalid");

  for (const [start_line, end_line] of [
    [undefined, 111],
    [1, undefined],
    [0, 111],
    [1.5, 111],
    [2, 1],
    [1, "111"],
    [1, Infinity],
  ]) {
    const item = { path, range: { kind: "text", start_line, end_line } };
    assert.deepEqual(entityMatch(item, targets, false), {
      hits: [],
      possible: ["Put", "Get"],
    });
  }
});

test("Pilot labels score without claiming review and never produce formal totals", () => {
  const score = summarizePilotEntity(calls(), entry, "beir");
  assert.equal(score.status, "diagnostic");
  assert.equal(score.reason, "diagnostic_only");
  assert.equal(score.formal_eligible, false);
  assert.equal(score.file.n_relevant, 2);
  assert.equal(score.file.recall_at_10, 0.5);
  assert.equal(score.entity.n_relevant, 1);
  assert.equal(score.entity.recall_at_10, 1);
  assert.equal(score.entity.scored_calls.recall_at_10, 5);

  const shouldNotRead = {
    get review() {
      return assert.fail("Pilot scoring must not read a QA review");
    },
    get scoring_eligible() {
      return assert.fail("Pilot scoring must not read formal eligibility");
    },
    get diagnostic_eligible() {
      return assert.fail("Pilot scoring must not read diagnostic eligibility");
    },
  };
  Object.defineProperties(
    shouldNotRead,
    Object.getOwnPropertyDescriptors(labels),
  );
  assert.deepEqual(
    summarizeDiagnosticRetrieval(calls(), shouldNotRead, byteOptions),
    score,
  );
  assert.deepEqual(
    summarizeDiagnosticRetrieval(
      calls(),
      reviewedPair(
        { correctness: "reviewed", completeness: "reviewed" },
        { scoring_eligible: true },
      ),
      byteOptions,
    ),
    score,
  );
  const aggregate = summarizeQaRetrieval([
    { task_id: "pilot", qa_quality_mean: score },
  ]);
  assert.equal(aggregate.formal.eligible_tasks, 0);
  assert.equal(aggregate.formal.entity.recall_at_10, null);
  assert.equal(aggregate.diagnostic.entity.metric_task_counts.recall_at_10, 1);
});

test("Pilot unresolved-only questions remain unscored, not zero", () => {
  const score = summarizePilotEntity(
    [],
    {
      ...entry,
      targets: [],
      unresolved: [
        { source_id: "a", reason: "No supported answer span" },
        ...entry.unresolved,
      ],
    },
    "beir",
  );
  assert.deepEqual(score, {
    status: "unavailable",
    formal_eligible: false,
    reason: "no_verified_entity_evidence",
    file: null,
    entity: null,
  });
  const aggregate = summarizeQaRetrieval([
    { task_id: "unresolved", qa_quality_mean: score },
  ]);
  assert.equal(aggregate.diagnostic.eligible_tasks, 0);
  assert.equal(aggregate.diagnostic.entity.metric_task_counts.recall_at_10, 0);
});

test("diagnostic math preserves five-call unknown and failure handling", () => {
  for (const change of [
    (call) => delete call.items[0].source_bytes,
    (call) => (call.execution_status = "product_error"),
    (call) => (call.status = "harness_invalid"),
  ]) {
    const observations = calls();
    change(observations[0]);
    const diagnostic = summarizePilotEntity(observations, entry, "beir");
    const qa = summarizeRepeatedQaRetrieval(
      observations,
      reviewedPair(diagnosticReview),
      byteOptions,
    );
    assert.deepEqual(diagnostic.file, qa.file);
    assert.deepEqual(diagnostic.entity, qa.entity);
    assert.equal(diagnostic.status, "diagnostic");
    assert.equal(diagnostic.formal_eligible, false);
    assert.equal(diagnostic.entity.recall_at_10, null);
    assert.equal(diagnostic.entity.scored_calls.recall_at_10, 4);
    const aggregate = summarizeQaRetrieval([
      { task_id: "unknown", qa_quality_mean: diagnostic },
    ]);
    assert.equal(
      aggregate.diagnostic.entity.metric_task_counts.recall_at_10,
      0,
    );
  }
  assert.throws(
    () => summarizePilotEntity(calls().slice(1), entry, "beir"),
    /five calls/,
  );
  assert.throws(() => summarizePilotEntity(calls().reverse(), entry, "beir"));
});

test("SWE QA still requires its real correctness and completeness eligibility", () => {
  const diagnostic = summarizeRepeatedQaRetrieval(
    calls(),
    reviewedPair(diagnosticReview),
    byteOptions,
  );
  assert.equal(diagnostic.status, "diagnostic");
  assert.equal(diagnostic.reason, "gold_completeness_not_reviewed");
  for (const correctness of ["disputed", undefined]) {
    const score = summarizeRepeatedQaRetrieval(
      calls(),
      reviewedPair(
        { correctness, completeness: "reviewed" },
        { scoring_eligible: true },
      ),
      byteOptions,
    );
    assert.equal(score.status, "unavailable");
    assert.equal(score.entity, null);
  }
  const formal = summarizeRepeatedQaRetrieval(
    calls(),
    reviewedPair(
      { correctness: "reviewed", completeness: "reviewed" },
      { scoring_eligible: true },
    ),
    byteOptions,
  );
  assert.equal(formal.status, "scored");
  assert.equal(formal.formal_eligible, true);
  assert.deepEqual(formal.entity, diagnostic.entity);
});
