import assert from "node:assert/strict";
import { mkdtemp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import test from "node:test";
import { publish, validateComparison } from "./retrieval-pr-comment.mjs";
import { QA_SCORING } from "../../benchmarks/zg-retrieval/core/suite.mjs";
import {
  PDF_METRICS,
  PDF_MODEL,
  pdfComparisonIdentity,
} from "../../benchmarks/zg-retrieval/reports/pdf.mjs";
import { pdfReport } from "../../benchmarks/zg-retrieval/test/fixtures/pdf-suite.mjs";
import { copyHarnessWithoutPdfSources } from "../../benchmarks/zg-retrieval/test/fixtures/pdf-source-isolation.mjs";
import { summarizeIndexCounts } from "../../benchmarks/zg-retrieval/core/index-counts.mjs";
import { summarizeIndexSettings } from "../../benchmarks/zg-retrieval/core/index-settings.mjs";
import { pilotCorpusIds } from "../../benchmarks/zg-retrieval/expansion/datasets.mjs";
import {
  LEGACY_PILOT_QA_SCORING,
  PILOT_FILE_RECALL_METRICS,
  PILOT_QA_SCORING,
  PILOT_SUITES,
} from "../../benchmarks/zg-retrieval/expansion/config.mjs";
import {
  QA_ENTITY_METRICS,
  QA_RECALL_METRICS,
} from "../../benchmarks/zg-retrieval/reports/zg.mjs";

const base = "a".repeat(40),
  head = "b".repeat(40);
const request = {
  schema_version: 1,
  run_id: 123,
  run_attempt: 1,
  pr_number: 7,
  baseline: { repository: "Cuiyus/zvec-grep", commit: base, ref: "main" },
  candidate: {
    repository: "contributor/zvec-grep",
    commit: head,
    ref: "feature",
  },
};
const currentWorkflow = await readFile(
  new URL("../workflows/retrieval-only.yml", import.meta.url),
  "utf8",
);
// The pinned workflow determines whether the comparison must include PDF.
const workflow = `jobs:
  sweqa: {}
  beir: {}
  duretrieval: {}
  quarry:
    name: Quarry / preimage
  results:
    needs: [
      authorize,
      quality-contract,
      package-candidate,
      sweqa,
      beir,
      duretrieval,
      quarry,
    ]
`;
const models = {
  sweqa: "local/potion-code-16m-v2",
  ...Object.fromEntries(
    Object.entries(PILOT_SUITES).map(([name, config]) => [name, config.model]),
  ),
};
const readTrustedJson = async (path) =>
  JSON.parse(await readFile(new URL(path, import.meta.url), "utf8"));
const corpusIds = {
  sweqa: (
    await readTrustedJson("../../benchmarks/zg-retrieval/data/source.lock.json")
  ).repositories.map(({ repository, commit }) => `${repository}@${commit}`),
  ...Object.fromEntries(
    await Promise.all(
      Object.entries(PILOT_SUITES).map(async ([name, config]) => [
        name,
        pilotCorpusIds({
          name,
          lock: await readTrustedJson(
            `../../benchmarks/zg-retrieval/expansion/data/${config.lockFile}`,
          ),
        }),
      ]),
    ),
  ),
};
const countsFor = (suite, entities = 1000, fragments = 2000) =>
  summarizeIndexCounts(
    corpusIds[suite].map((id, index) => ({
      id,
      entities: index === 0 ? entities : 0,
      fragments: index === 0 ? fragments : 0,
    })),
  );

function addPilotQa(payload, name) {
  const { suite, goldVersion } = PILOT_SUITES[name];
  payload.pilot_qa_gold[name] = {
    id: `${suite}-entity-v${goldVersion}`,
    sha256: "a".repeat(64),
  };
  const diagnostic = {
    eligible_tasks: name === "quarry" ? 18 : 1,
    entity: {
      ...Object.fromEntries(QA_ENTITY_METRICS.map(([, key]) => [key, 0.25])),
      metric_task_counts: Object.fromEntries(
        QA_ENTITY_METRICS.map(([, key]) => [key, 1]),
      ),
    },
  };
  for (const row of payload.rows.filter((row) => row.suite === name)) {
    for (const key of PILOT_FILE_RECALL_METRICS)
      row.metrics[key] = { baseline: 0.25, candidate: 0.25, delta: 0 };
    row.entity_diagnostic = {
      baseline: structuredClone(diagnostic),
      candidate: structuredClone(diagnostic),
    };
  }
}

const report = {
  schema_version: 1,
  kind: "retrieval-version-comparison",
  status: "success",
  baseline: { repository: request.baseline.repository, commit: base },
  candidate: { repository: request.candidate.repository, commit: head },
  harness_commit: "c".repeat(40),
  errors: [],
  pilot_qa_gold: {},
  pilot_qa_scoring: { ...PILOT_QA_SCORING },
  rows: Object.entries(models).flatMap(([suite, model]) =>
    ["hybrid", "fts", "vector"].map((mode) => ({
      suite,
      mode,
      model,
      metrics: Object.fromEntries(
        [
          "file_hit_at_1",
          "file_hit_at_5",
          "file_hit_at_10",
          "file_mrr_at_10",
          "ndcg_at_10",
        ].map((metric) => [
          metric,
          { baseline: 0.5, candidate: 0.6, delta: 0.1 },
        ]),
      ),
    })),
  ),
};
for (const name of Object.keys(PILOT_SUITES)) addPilotQa(report, name);

test("publisher requires 18 undisputed Quarry questions on both sides", () => {
  const value = structuredClone(report);
  const pair = value.rows.find((r) => r.suite === "quarry").entity_diagnostic;
  const checked = validateComparison(value, request);
  assert.deepEqual(
    checked.rows.find((r) => r.suite === "quarry").entity_diagnostic,
    pair,
  );
  for (const side of ["baseline", "candidate"]) {
    pair[side].eligible_tasks = 20;
    assert.throws(() => validateComparison(value, request), /18 undisputed/);
    pair[side].eligible_tasks = 18;
  }
});

function fiveSuiteReport(profile = "small") {
  const value = structuredClone(report);
  value.schema_version = 4;
  value.pdf_identity = pdfComparisonIdentity(pdfReport(undefined, 1, profile));
  for (const mode of ["hybrid", "fts", "vector"])
    value.rows.push({
      suite: "pdf",
      mode,
      model: PDF_MODEL,
      metrics: Object.fromEntries(
        PDF_METRICS.map((key) => [
          key,
          { baseline: 0.25, candidate: 0.5, delta: 0.25 },
        ]),
      ),
    });
  return value;
}

// Scoring metadata and Quarry Hybrid row from #540, run 50242374815.
const v2Blob = "5d78048992cf88c13b3ac89fda2c16f37a45d5fb";
const unreviewedConfig = "3863365b426299353de38d0426730e8c57159a9d";
const { quarry, ...v2Metadata } = JSON.parse(
  await readFile(
    new URL(
      "../../benchmarks/zg-retrieval/test/fixtures/qa-scoring-v2.json",
      import.meta.url,
    ),
    "utf8",
  ),
);

test("schema 4 publishing follows the pinned scoring protocol", async (t) => {
  const historical = Object.assign(fiveSuiteReport(), v2Metadata);
  historical.rows = historical.rows.map((row) =>
    row.suite === quarry.suite && row.mode === quarry.mode ? quarry : row,
  );
  const current = fiveSuiteReport();
  current.qa_scoring = { ...QA_SCORING };
  const unreviewed = {
    ...historical,
    qa_scoring: current.qa_scoring,
    pilot_qa_scoring: LEGACY_PILOT_QA_SCORING,
  };
  const checked = validateComparison(historical, request, {
    includesPdf: true,
  });
  assert.equal(checked.rows.length, 15);
  assert.deepEqual(checked.qa_scoring, v2Metadata.qa_scoring);
  assert.deepEqual(checked.pilot_qa_scoring, v2Metadata.pilot_qa_scoring);
  for (const [value, blob, expected, config] of [
    [historical, v2Blob, /Entity scoring v2 requires full byte coverage/],
    [
      unreviewed,
      undefined,
      /Entity scoring v3 requires full line coverage/,
      unreviewedConfig,
    ],
    [current, undefined, /Entity scoring v3 requires full line coverage/],
    [historical, undefined, /Failed \/ incomplete/],
    [current, v2Blob, /Failed \/ incomplete/],
    [current, undefined, /Failed \/ incomplete/, unreviewedConfig],
    [unreviewed, undefined, /Failed \/ incomplete/],
    [
      { ...current, pilot_qa_gold: unreviewed.pilot_qa_gold },
      undefined,
      /Failed \/ incomplete/,
    ],
  ]) {
    const x = await fixture(t);
    x.workflow = currentWorkflow;
    x.suiteBlob = blob;
    x.configBlob = config;
    await x.write("comparison/summary.json", value);
    await publish(x);
    const body = x.messages()[0][1].body;
    assert.match(body, expected);
    if (value === historical && blob === v2Blob)
      assert.doesNotMatch(body, /full line coverage/);
    if (value === unreviewed && config === unreviewedConfig)
      assert.doesNotMatch(body, /disputed queries|exact relative paths/);
  }
  for (const [swe, pilot] of [
    [historical, current],
    [current, historical],
  ])
    assert.throws(
      () =>
        validateComparison(
          { ...swe, pilot_qa_scoring: pilot.pilot_qa_scoring },
          request,
          { includesPdf: true },
        ),
      /Unsupported pilot QA scoring/,
    );
});

const goldBlobs = {
  7: "75716e913afe174f2600c2ceb02dc87fba185724",
  10: "fbef94b67713d55aa70e78a82022147481f18fdc",
};

function legacyReport({ pdf = true, queries = 10 } = {}) {
  const value = pdf ? fiveSuiteReport() : structuredClone(report);
  value.schema_version = pdf ? 3 : 2;
  value.pilot_qa_scoring = structuredClone(v2Metadata.pilot_qa_scoring);
  value.pilot_qa_gold = structuredClone(v2Metadata.pilot_qa_gold);
  value.aacr_scope = {
    run_queries: queries,
    semantic_queries: queries === 7 ? 6 : 8,
  };
  value.pilot_qa_gold.aacr =
    queries === 7
      ? {
          id: "aacr7-entity-v2",
          sha256:
            "8418693a3d87ac37c7776de7aca9bfe73668f15aee1721eade3ca1655bf5526b",
        }
      : {
          id: "aacr-entity-v2",
          sha256:
            "956bfadcb445a7c59bdde3bb65863f38fcb960450d2df6e067f6334585007b6e",
        };
  const control = (task_id) => ({
    task_id,
    baseline: { file_recall_at_10: 1, entity_recall_at_10: 1 },
    candidate: { file_recall_at_10: 0.5, entity_recall_at_10: null },
  });
  for (const row of report.rows.filter((row) => row.suite === "beir"))
    value.rows.push({
      ...structuredClone(row),
      suite: "aacr",
      model: models.sweqa,
      lookup_control: control("Q09"),
      ...(queries === 10
        ? { additional_lookup_controls: [control("Q213")] }
        : {}),
    });
  return value;
}

function legacyWorkflow(pdf) {
  return (pdf ? currentWorkflow : workflow)
    .replace(
      /^ {2}results:/m,
      "  aacr:\n    name: Historical searches\n  results:",
    )
    .replace(/^( +)quarry,$/m, "$1quarry,\n$1aacr,");
}

for (const [pdf, queries] of [
  [false, 7],
  [true, 7],
  [true, 10],
])
  test(`pinned ${queries}-query workflow with PDF=${pdf} publishes all original scores on rerun`, async (t) => {
    const x = await fixture(t);
    x.workflow = legacyWorkflow(pdf);
    x.goldBlob = goldBlobs[queries];
    const value = legacyReport({ pdf, queries });
    const checked = validateComparison(value, request, {
      includesAacr: true,
      aacrGoldBlob: x.goldBlob,
      includesPdf: pdf,
    });
    assert.equal(checked.rows.length, pdf ? 18 : 15);
    await x.write("comparison/summary.json", value);
    await publish(x);
    x.run.run_attempt = x.context.payload.workflow_run.run_attempt = 2;
    await publish(x);
    assert.deepEqual(
      x.messages().map(([action]) => action),
      ["create", "update"],
    );
    for (const [, { body }] of x.messages()) {
      assert.match(body, /✅ Complete/);
      assert.equal((body.match(/^### /gm) ?? []).length, pdf ? 6 : 5);
      assert.match(body, /### AACR traces/);
      assert.ok(
        body.includes(
          `${queries} queries run per mode. The semantic means cover ${value.aacr_scope.semantic_queries} queries`,
        ),
      );
      const section = body.split("### AACR traces")[1].split("\n### ")[0];
      assert.match(section, /Entity scoring v2 requires full byte coverage/);
      for (const mode of ["hybrid", "fts", "vector"]) {
        assert.ok(section.includes(`| ${mode} | File | 50.00% → 60.00%`));
        assert.ok(section.includes(`| ${mode} | Entity | 25.00%`));
        assert.ok(
          section.includes(
            `| Q09 | ${mode} | 100.00% | 50.00% | 100.00% | N/A |`,
          ),
        );
        assert.equal(section.includes(`| Q213 | ${mode} |`), queries === 10);
      }
    }
  });

test("the pinned Gold rejects swapped seven- and ten-query reports", async (t) => {
  for (const [pdf, pinned, reported] of [
    [true, 7, 10],
    [true, 10, 7],
    [false, 7, 10],
  ]) {
    const x = await fixture(t);
    x.workflow = legacyWorkflow(pdf);
    x.goldBlob = goldBlobs[pinned];
    await x.write(
      "comparison/summary.json",
      legacyReport({ pdf, queries: reported }),
    );
    await publish(x);
    const body = x.messages()[0][1].body;
    assert.match(body, /Failed \/ incomplete/);
    assert.doesNotMatch(body, /✅ Complete|### AACR traces/);
  }
});

test("the pinned workflow prevents substituting a new report for an old run or vice versa", async (t) => {
  for (const [yaml, value] of [
    [legacyWorkflow(true), fiveSuiteReport()],
    [currentWorkflow, legacyReport()],
    [legacyWorkflow(true).replace(/^ +aacr,$/m, ""), legacyReport()],
  ]) {
    const x = await fixture(t);
    x.workflow = yaml;
    if (yaml !== currentWorkflow) x.goldBlob = goldBlobs[10];
    await x.write("comparison/summary.json", value);
    await publish(x);
    assert.match(x.messages()[0][1].body, /Failed \/ incomplete/);
  }
});

test("legacy publication validates frozen corpora, both diagnostics and separate controls", () => {
  const version = {
    includesAacr: true,
    includesPdf: true,
    aacrGoldBlob: goldBlobs[10],
  };
  const value = legacyReport();
  const ids = [
    "filamentphp/filament@871ec75815e1f92da141e9aef80f287f7779dfe7",
    "unionlabs/union@d840723278f1d4cecc02ac540385725a1c54ca84",
    "timescale/timescaledb@f84194cb231ad14a2f03b5ead75e99d64826972f",
    "elastic/elasticsearch@e355340162f24705db5e48ea2cf0a867490ae001",
    "gofr-dev/gofr@c1a26ade6db7da96622c9bdca7674ef7094c122f",
    "alibaba/spring-ai-alibaba@3555a95e7b888335d9f72e432eb4f9fb9640e8cd",
    "mpv-player/mpv@0729afe8d7067f0e4d69000309ec6f3e24ac3926",
  ];
  const pairs = () =>
    Object.fromEntries(
      value.rows.map(({ suite }) => [
        suite,
        { baseline: null, candidate: null },
      ]),
    );
  value.index_counts = pairs();
  value.index_settings = pairs();
  value.index_counts.aacr.baseline = summarizeIndexCounts(
    ids.map((id) => ({ id, entities: 1, fragments: 2 })),
  );
  value.index_settings.aacr.candidate = summarizeIndexSettings(
    ids.map((id) => ({ id, model: models.sweqa, input_budget: null })),
  );
  assert.equal(validateComparison(value, request, version).status, "success");
  for (const aacrGoldBlob of [undefined, "0".repeat(40), goldBlobs[7]])
    assert.throws(
      () => validateComparison(value, request, { ...version, aacrGoldBlob }),
      /AACR Gold/,
    );
  for (const mutate of [
    (r) => {
      r.rows.pop();
    },
    (r) => {
      r.pilot_qa_gold.aacr.sha256 = "0".repeat(64);
    },
    (r) => {
      r.aacr_scope.semantic_queries++;
    },
    (r) => {
      r.index_counts.aacr.baseline.corpora[0].id = "other";
    },
    (r) => {
      r.index_settings.aacr.candidate.corpora[0].id = "other";
    },
    (_, row) => {
      row.entity_diagnostic.baseline = null;
    },
    (_, row) => {
      row.entity_diagnostic.candidate.eligible_tasks = 10;
    },
    (_, row) => {
      row.lookup_control.task_id = "other";
    },
    (_, row) => {
      delete row.additional_lookup_controls;
    },
    (_, row) => {
      row.additional_lookup_controls[0].candidate.entity_recall_at_10 = 2;
    },
    (_, row) => {
      delete row.lookup_control.baseline;
    },
  ]) {
    const invalid = structuredClone(value);
    mutate(
      invalid,
      invalid.rows.find((row) => row.suite === "aacr"),
    );
    assert.throws(() => validateComparison(invalid, request, version));
  }
});

test("a successful run with missing trusted PDF sources publishes failure instead of Complete", async (t) => {
  const report = fiveSuiteReport();
  assert.equal(
    validateComparison(report, request, { includesPdf: true }).status,
    "success",
  );
  const directory = await copyHarnessWithoutPdfSources(t);
  await writeFile(
    join(directory, "input.json"),
    JSON.stringify({
      run: { id: 123, run_attempt: 1, conclusion: "success" },
      request,
      report,
      serverUrl: "https://github.com",
      repository: "Cuiyus/zvec-grep",
      comparisonVersion: { includesPdf: true },
    }),
  );
  const child = spawnSync(
    process.execPath,
    [
      "--input-type=module",
      "-e",
      `
    import assert from "node:assert/strict";
    import { readFile } from "node:fs/promises";
    import { commentBody, validateComparison } from "./.github/scripts/retrieval-pr-comment.mjs";
    const input = JSON.parse(await readFile("input.json", "utf8"));
    assert.throws(() => validateComparison(input.report, input.request, input.comparisonVersion), /HR sources are not prepared/);
    const body = commentBody(input);
    assert.ok(body.includes("Failed / incomplete"));
    assert.ok(body.includes("Missing or invalid results are not zero scores"));
    assert.doesNotMatch(body, /✅ Complete/);
  `,
    ],
    {
      cwd: directory,
      encoding: "utf8",
      env: {
        ...process.env,
        ZG_PDF_HR_SOURCE_DIR: join(directory, "missing-sources"),
      },
    },
  );
  assert.equal(child.status, 0, child.stderr);
});

test("current pinned workflow requires all fifteen rows and validates PDF identity and metrics", async (t) => {
  const x = await fixture(t);
  x.workflow = currentWorkflow;
  const value = fiveSuiteReport();
  for (const row of value.rows.filter((item) => item.suite === "pdf"))
    row.review_diagnostic = {
      baseline: {
        version: 1,
        queries: 48,
        excluded: { 201: 0, 206: 0.5 },
        page_recall_at_10: 0.25,
      },
      candidate: {
        version: 1,
        queries: 48,
        excluded: { 201: 1, 206: 0.5 },
        page_recall_at_10: 23.5 / 48,
      },
    };
  const checked = validateComparison(value, request, { includesPdf: true });
  assert.equal(checked.rows.length, 15);
  assert.equal(checked.pdf_identity.protocol, "vidore-v3-hr-retrieval-only-v3");
  assert.equal(checked.pdf_identity.profile, "small");
  assert.equal(checked.pdf_identity.corpus.queries, 50);
  assert.equal(checked.pdf_identity.repetitions, 1);
  assert.deepEqual(Object.keys(checked.rows[12].metrics), PDF_METRICS);
  await x.write("comparison/summary.json", value);
  await publish(x);
  assert.match(x.messages()[0][1].body, /✅ Complete/);
  assert.match(x.messages()[0][1].body, /ViDoRe v3 HR · PDF/);
  assert.match(x.messages()[0][1].body, /Page nDCG@10/);
  assert.match(
    x.messages()[0][1].body,
    /Excluding queries 201 and 206 \(48 queries\)/,
  );
  assert.match(x.messages()[0][1].body, /25\.00% → 48\.96%/);
  assert.match(
    x.messages()[0][1].body,
    /PDF uses one call per question and mode/,
  );
  assert.match(x.messages()[0][1].body, /150 calls; three page-scoring runs/);
  assert.match(x.messages()[0][1].body, /small/);
  assert.match(x.messages()[0][1].body, /Repeat stability is N\/A/);
  for (const mutate of [
    (r) => {
      r.schema_version = 3;
    },
    (r) => {
      delete r.pilot_qa_gold.quarry;
    },
    (r) => {
      r.rows.push(...r.rows.slice(0, 3));
    },
    (r) => {
      r.rows.pop();
    },
    (r) => {
      delete r.pdf_identity;
    },
    (r) => {
      delete r.pdf_identity.profile;
    },
    (r) => {
      r.pdf_identity.profile = "unfrozen";
    },
    (r) => {
      r.pdf_identity.inputs.selection_sha256 = "0".repeat(64);
    },
    (r) => {
      r.pdf_identity.inputs.qrels_sha256 = "0".repeat(64);
    },
    (r) => {
      r.pdf_identity.scoring.scorer_sha256 = "0".repeat(64);
    },
    (r) => {
      r.pdf_identity.scoring.file_scorer_sha256 = "0".repeat(64);
    },
    (r) => {
      delete r.rows[12].review_diagnostic;
    },
    (r) => {
      r.rows[12].review_diagnostic.baseline.queries = 47;
    },
    (r) => {
      r.rows[12].review_diagnostic.baseline.excluded[201] = 0.5;
    },
    (r) => {
      r.rows[12].review_diagnostic.candidate.page_recall_at_10 = 0.5;
    },
    (r) => {
      r.pdf_identity.repetitions = 5;
    },
    (r) => {
      r.pdf_identity.page_protocol.repetitions = 5;
    },
    (r) => {
      r.pdf_identity.protocol = "vidore-v3-hr-retrieval-only-v1";
    },
    (r) => {
      r.pdf_identity.protocol = "vidore-v3-hr-retrieval-only-v2";
    },
    (r) => {
      r.pdf_identity.model_identity = { kind: "provider-alias" };
    },
    (r) => {
      r.rows[12].metrics.page_recip_rank.delta = 0;
    },
    (r) => {
      r.rows[12].metrics.page_recall_at_100.baseline = null;
    },
  ]) {
    const invalid = structuredClone(value);
    mutate(invalid);
    assert.throws(() =>
      validateComparison(invalid, request, { includesPdf: true }),
    );
  }
  assert.throws(
    () =>
      validateComparison(fiveSuiteReport("full"), request, {
        includesPdf: true,
      }),
    /Automatic PR comments require the frozen small PDF profile/,
  );
  await x.write("comparison/summary.json", report);
  await publish(x);
  assert.match(x.messages()[1][1].body, /Failed \/ incomplete/);
});

async function fixture(t) {
  const directory = await mkdtemp(join(tmpdir(), "retrieval-pr-comment-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  const run = {
    id: 123,
    run_attempt: 1,
    workflow_id: 99,
    path: ".github/workflows/retrieval-pr.yml",
    repository: { full_name: "Cuiyus/zvec-grep" },
    head_repository: { full_name: "contributor/zvec-grep" },
    event: "pull_request",
    status: "completed",
    conclusion: "success",
    head_sha: head,
    head_branch: "feature",
    pull_requests: [],
    referenced_workflows: [
      {
        path: `Cuiyus/zvec-grep/.github/workflows/retrieval-only.yml@${report.harness_commit}`,
        sha: report.harness_commit,
      },
    ],
  };
  const pr = {
    state: "open",
    base: {
      sha: base,
      ref: "main",
      repo: { full_name: request.baseline.repository },
    },
    head: {
      sha: head,
      ref: "feature",
      repo: { full_name: request.candidate.repository },
    },
  };
  const context = {
    eventName: "workflow_run",
    repo: { owner: "Cuiyus", repo: "zvec-grep" },
    serverUrl: "https://github.com",
    payload: { workflow_run: { id: 123, run_attempt: 1 } },
  };
  const calls = [],
    comments = [],
    artifacts = [],
    info = [];
  let prReads = 0;
  const x = { context, directory, run, pr, calls, comments, artifacts, info };
  x.workflow = workflow;
  x.github = {
    rest: {
      actions: {
        listWorkflowRunArtifacts() {},
        async getWorkflowRun(input) {
          assert.equal(input.run_id, 123);
          return { data: run };
        },
        async getWorkflow(input) {
          assert.equal(input.workflow_id, "retrieval-pr.yml");
          return { data: { id: 99 } };
        },
      },
      repos: {
        async getContent(input) {
          if (input.path === "benchmarks/zg-retrieval/expansion/config.mjs") {
            assert.equal(input.ref, run.referenced_workflows[0].sha);
            return {
              data: { type: "file", sha: x.configBlob ?? "e".repeat(40) },
            };
          }
          if (input.path === "benchmarks/zg-retrieval/core/suite.mjs") {
            assert.equal(input.ref, run.referenced_workflows[0].sha);
            return {
              data: {
                type: "file",
                sha: x.suiteBlob ?? (x.goldBlob ? v2Blob : "f".repeat(40)),
              },
            };
          }
          if (
            input.path === "benchmarks/zg-retrieval/expansion/gold/aacr.json"
          ) {
            assert.ok(x.goldBlob, "only legacy workflows may read AACR Gold");
            assert.deepEqual(input, {
              ...context.repo,
              ref: run.referenced_workflows[0].sha,
              path: input.path,
            });
            return { data: { type: "file", sha: x.goldBlob } };
          }
          assert.deepEqual(input, {
            ...context.repo,
            ref: run.referenced_workflows[0].sha,
            path: ".github/workflows/retrieval-only.yml",
          });
          return {
            data: {
              type: "file",
              encoding: "base64",
              size: Buffer.byteLength(x.workflow),
              content: Buffer.from(x.workflow).toString("base64"),
            },
          };
        },
      },
      pulls: {
        async get(input) {
          calls.push(["pr", input]);
          prReads++;
          if (prReads === 2) x.beforeWrite?.();
          return { data: pr };
        },
      },
      issues: {
        listComments() {},
        async createComment(input) {
          calls.push(["create", input]);
          comments.push({
            id: 42,
            body: input.body,
            user: { login: "github-actions[bot]" },
          });
        },
        async updateComment(input) {
          calls.push(["update", input]);
          comments.find((c) => c.id === input.comment_id).body = input.body;
        },
      },
    },
    async paginate(method, input) {
      calls.push(["list", input]);
      if (method === x.github.rest.actions.listWorkflowRunArtifacts) {
        assert.equal(input.run_id, run.id);
        assert.equal(input.owner, context.repo.owner);
        assert.equal(input.repo, context.repo.repo);
        if (x.artifactError) throw x.artifactError;
        return artifacts;
      }
      assert.equal(method, x.github.rest.issues.listComments);
      return comments;
    },
  };
  x.core = {
    info(message) {
      info.push(message);
    },
    summary: {
      addRaw() {
        return this;
      },
      async write() {},
    },
  };
  x.write = async (file, value) => {
    const full = join(directory, file);
    await mkdir(join(full, ".."), { recursive: true });
    await writeFile(full, JSON.stringify(value));
  };
  await x.write("context/request.json", request);
  await x.write("comparison/summary.json", report);
  x.messages = () =>
    calls.filter(([name]) => ["create", "update"].includes(name));
  return x;
}

test("a fork PR gets all File/Entity tables, commit links and a source run link", async (t) => {
  const x = await fixture(t);
  await publish(x);
  assert.equal(x.messages().length, 1);
  const [action, input] = x.messages()[0];
  assert.equal(action, "create");
  assert.equal(input.issue_number, 7);
  assert.match(input.body, /✅ Complete/);
  assert.match(input.body, /50\.00% → 60\.00%/);
  assert.equal(
    input.body
      .split("\n")
      .filter((line) =>
        /^\| (fts|vector|hybrid) \| (File|Entity) \|/.test(line),
      ).length,
    Object.keys(models).length * 6,
  );
  assert.deepEqual(
    [...input.body.matchAll(/^### (SWE-QA20|BEIR|DuRetrieval|Quarry)$/gm)].map(
      (match) => match[1],
    ),
    [
      "SWE-QA20",
      ...Object.values(PILOT_SUITES).map((suite) => suite.report.comparison),
    ],
  );
  assert.ok(input.body.includes(`/commit/${base}`));
  assert.ok(input.body.includes(`/commit/${head}`));
  assert.match(input.body, /actions\/runs\/123\/attempts\/1/);
  assert.match(input.body, /Embedding: local\. e2e: skipped/);
  assert.doesNotMatch(input.body, /explicitly request `preview: "full"`/);
});

test("every suite keeps validated scores through reconstruction and rendering", async (t) => {
  const x = await fixture(t);
  const validated = validateComparison(report, request);
  assert.equal(validated.rows.length, Object.keys(models).length * 3);
  await publish(x);
  const body = x.messages()[0][1].body;
  for (const [suite, title] of [
    ["sweqa", "SWE-QA20"],
    ...Object.entries(PILOT_SUITES).map(([name, config]) => [
      name,
      config.report.comparison,
    ]),
  ]) {
    assert.deepEqual(
      validated.rows
        .filter((row) => row.suite === suite)
        .map((row) => row.mode),
      ["hybrid", "fts", "vector"],
      `${suite}: rows dropped during reconstruction`,
    );
    const start = body.indexOf(`### ${title}`);
    const end = body.indexOf("\n### ", start + 1);
    const section = body.slice(start, end === -1 ? undefined : end);
    assert.ok(start !== -1 && section.length, `${suite}: section missing`);
    assert.equal(
      (section.match(/50\.00% → 60\.00%/g) ?? []).length,
      5 * 3,
      `${suite}: scores lost`,
    );
    assert.equal(
      (
        section.match(
          /^\| (fts|vector|hybrid) \| File \| 50\.00% → 60\.00%/gm,
        ) ?? []
      ).length,
      3,
      `${suite}: File scores rendered as N/A`,
    );
  }
  assert.equal(
    x.messages().length,
    1,
    "the same comment is updated, not duplicated",
  );
});

test("malformed rows in any suite are rejected instead of rendered as N/A", () => {
  for (const suite of Object.keys(models))
    for (const mutate of [
      (r) => {
        r.rows.splice(
          r.rows.findIndex((row) => row.suite === suite),
          1,
        );
      },
      (r) => {
        const index = r.rows.findIndex((row) => row.suite === suite);
        r.rows[index] = { ...r.rows[index], mode: r.rows[index + 1].mode };
      },
      (r) => {
        r.rows.find((row) => row.suite === suite).model = "remote/model";
      },
      (r) => {
        r.rows.find((row) => row.suite === suite).metrics.ndcg_at_10.baseline =
          NaN;
      },
    ]) {
      const invalid = structuredClone(report);
      mutate(invalid);
      assert.throws(
        () => validateComparison(invalid, request),
        /coverage|suite\/mode|embedding model|quality metric/,
        `${suite}: malformed row accepted`,
      );
    }
});

test("a valid legacy run publishes a complete four-suite comparison", async (t) => {
  const x = await fixture(t);
  assert.equal(report.rows.length, 12);
  await publish(x);
  const { body } = x.messages()[0][1];
  assert.match(body, /✅ Complete/);
  assert.equal((body.match(/^### /gm) ?? []).length, 4);
  assert.doesNotMatch(body, /Failed \/ incomplete/);
});

test("renaming a job preserves suite coverage and truncated reports still fail", async (t) => {
  const x = await fixture(t);
  x.workflow = workflow.replace("name: Quarry / preimage", "name: Quarry");
  assert.notEqual(x.workflow, workflow);
  await publish(x);
  assert.match(x.messages()[0][1].body, /✅ Complete/);
  const truncated = structuredClone(report);
  truncated.rows.pop();
  await x.write("comparison/summary.json", truncated);
  await publish(x);
  const { body } = x.messages()[1][1];
  assert.match(body, /Failed \/ incomplete/);
  assert.doesNotMatch(body, /✅ Complete|\| (fts|vector|hybrid) \| Entity \|/);
});

test("a declared suite job missing from results dependencies cannot publish a legacy report", async (t) => {
  const x = await fixture(t);
  x.workflow = workflow.replace(/^ *quarry,$/m, "");
  assert.notEqual(x.workflow, workflow);
  await publish(x);
  assert.match(x.messages()[0][1].body, /Failed \/ incomplete/);
});

test("a workflow API failure preserves the last complete comment until publication can retry", async (t) => {
  const x = await fixture(t);
  const repos = x.github.rest.repos;
  const getContent = repos.getContent;
  const unavailable = Object.assign(new Error("Service unavailable"), {
    status: 503,
  });
  await publish(x);
  const original = x.comments[0].body;
  assert.match(original, /✅ Complete/);
  repos.getContent = async () => {
    throw unavailable;
  };
  await assert.rejects(publish(x), (error) => error === unavailable);
  assert.deepEqual(
    x.messages().map(([action]) => action),
    ["create"],
  );
  assert.equal(x.comments[0].body, original);
  repos.getContent = getContent;
  await publish(x);
  assert.deepEqual(
    x.messages().map(([action]) => action),
    ["create", "update"],
  );
  assert.match(x.comments[0].body, /✅ Complete/);
});

test("the publisher rejects an artifact that claims a different benchmark harness", async (t) => {
  const x = await fixture(t);
  await x.write("comparison/summary.json", {
    ...report,
    harness_commit: "d".repeat(40),
  });
  await publish(x);
  assert.match(x.messages()[0][1].body, /Failed \/ incomplete/);
});

test("the publisher labels validated full preview without relabeling historical results", async (t) => {
  const x = await fixture(t);
  const full = { ...report, preview: "full" };
  assert.equal(validateComparison(full, request).preview, "full");
  await x.write("comparison/summary.json", full);
  await publish(x);
  assert.match(x.messages()[0][1].body, /explicitly request `preview: "full"`/);
  assert.equal(validateComparison(report, request).preview, undefined);
  for (const preview of ["short", "mcp-default", "<script>", null])
    assert.throws(
      () => validateComparison({ ...report, preview }, request),
      /Unsupported comparison preview/,
    );
});

const traceArtifact = {
  id: 456,
  name: "retrieval-trace.html",
  expired: false,
  workflow_run: { id: 123, head_sha: head },
};

test("the publisher links the triggering run's HTML artifact using only GitHub metadata", async (t) => {
  const x = await fixture(t);
  // Older runs uploaded a ZIP under this name; never select it as direct HTML.
  x.artifacts.push({
    ...traceArtifact,
    id: 455,
    name: "retrieval-stage-trace",
  });
  x.artifacts.push({
    ...traceArtifact,
    archive_download_url: "https://untrusted.example/trace.html",
  });
  await x.write("comparison/summary.json", {
    ...report,
    trace_url: "https://untrusted.example/report.html",
    traceArtifactId: "[untrusted](https://untrusted.example)",
    baseline_gold_stages: "untrusted baseline <script>",
    candidate_gold_stages: { warning: "untrusted candidate <script>" },
  });
  await publish(x);
  const { body } = x.messages()[0][1];
  assert.match(
    body,
    /\[Download stage trace \(HTML\)\]\(https:\/\/github\.com\/Cuiyus\/zvec-grep\/actions\/runs\/123\/artifacts\/456\)/,
  );
  assert.doesNotMatch(
    body,
    /untrusted|<script>|Gold coverage by stage|Stage capture incomplete/,
  );
  assert.doesNotMatch(body, /\/artifacts\/455/);
});

test("missing, expired, unrelated or invalid trace artifacts never produce a download link", async (t) => {
  for (const artifact of [
    null,
    { ...traceArtifact, expired: true },
    { ...traceArtifact, name: "retrieval-comparison" },
    { ...traceArtifact, name: "retrieval-stage-trace" },
    { ...traceArtifact, id: "456" },
    { ...traceArtifact, id: 0 },
    { ...traceArtifact, id: 1.5 },
    { ...traceArtifact, id: Number.MAX_SAFE_INTEGER + 1 },
    { ...traceArtifact, workflow_run: { id: 122, head_sha: head } },
    { ...traceArtifact, workflow_run: { id: 123, head_sha: base } },
    { ...traceArtifact, workflow_run: undefined },
  ]) {
    const x = await fixture(t);
    if (artifact) x.artifacts.push(artifact);
    await publish(x);
    const { body } = x.messages()[0][1];
    assert.match(body, /✅ Complete/);
    assert.doesNotMatch(body, /Download stage trace|\/artifacts\/456/);
  }
});

test("an unavailable artifact listing preserves the validated quality comment", async (t) => {
  const x = await fixture(t);
  x.artifactError = new Error("artifact API unavailable");
  await publish(x);
  assert.match(x.messages()[0][1].body, /✅ Complete/);
  assert.doesNotMatch(x.messages()[0][1].body, /Download stage trace/);
  assert.ok(
    x.info.some((message) => message.includes("omitting its download link")),
  );
});

test("the publisher validates corpus totals and renders each suite once", async (t) => {
  const x = await fixture(t);
  const counts = countsFor("beir");
  const payload = {
    ...structuredClone(report),
    index_counts: Object.fromEntries(
      Object.keys(models).map((suite) => [
        suite,
        {
          baseline: countsFor(suite),
          candidate: countsFor(suite),
        },
      ]),
    ),
  };
  payload.index_counts.sweqa.candidate = countsFor("sweqa", 1001, null);
  payload.index_counts.quarry = { baseline: null, candidate: null };
  payload.index_counts.beir.baseline.markdown = "@everyone forged counts";
  payload.index_counts.beir.baseline.corpora[0].url = "https://evil.invalid";
  const validated = validateComparison(payload, request);
  assert.deepEqual(validated.index_counts.beir.baseline, counts);
  assert.notEqual(
    validated.index_counts.beir.baseline,
    payload.index_counts.beir.baseline,
  );
  assert.notEqual(
    validated.index_counts.beir.baseline.corpora[0],
    payload.index_counts.beir.baseline.corpora[0],
  );
  assert.equal(validateComparison(report, request).index_counts, undefined);
  await x.write("comparison/summary.json", payload);
  await publish(x);
  const body = x.messages()[0][1].body;
  assert.equal(
    (body.match(/^Indexed corpus:/gm) ?? []).length,
    Object.keys(models).length,
  );
  assert.match(body, /1,000 → 1,001 Entities · 2,000 → N\/A Fragments/);
  assert.match(body, /N\/A Entities · N\/A Fragments/);
  assert.doesNotMatch(body, /everyone|forged|evil/);

  for (const change of [
    (counts) => {
      counts.entities = -1;
    },
    (counts) => {
      counts.fragments = "2000";
    },
    (counts) => {
      counts.entities = Number.MAX_SAFE_INTEGER + 1;
    },
    (counts) => {
      counts.entities = 1001;
    },
    (counts) => {
      counts.corpora[0].fragments = null;
    },
    (counts) => {
      counts.corpora.push({ ...counts.corpora[0] });
    },
    (counts) => {
      counts.corpora[0].id = "x".repeat(1025);
    },
  ]) {
    const invalid = structuredClone(payload);
    change(invalid.index_counts.beir.baseline);
    assert.throws(() => validateComparison(invalid, request));
  }
  for (const index_counts of [null, [], { sweqa: payload.index_counts.sweqa }])
    assert.throws(() =>
      validateComparison({ ...payload, index_counts }, request),
    );
});

test("the publisher requires every frozen corpus ID while retaining unknown counts", () => {
  const payload = {
    ...structuredClone(report),
    index_counts: Object.fromEntries(
      Object.keys(models).map((suite) => [
        suite,
        { baseline: countsFor(suite), candidate: countsFor(suite) },
      ]),
    ),
  };
  assert.deepEqual(
    Object.values(corpusIds).map((ids) => ids.length),
    [11, 6, 1, 20],
  );
  for (const suite of Object.keys(models)) {
    for (const side of ["baseline", "candidate"]) {
      for (const mutate of [
        (corpora) => corpora.slice(1),
        (corpora) => [
          { ...corpora[0], id: `${corpora[0].id}-wrong` },
          ...corpora.slice(1),
        ],
        (corpora) => [
          ...corpora,
          { id: "unexpected-corpus", entities: 1, fragments: 2 },
        ],
      ]) {
        const invalid = structuredClone(payload);
        invalid.index_counts[suite][side] = summarizeIndexCounts(
          mutate(invalid.index_counts[suite][side].corpora),
        );
        assert.throws(
          () => validateComparison(invalid, request),
          /indexed corpus coverage differs/,
        );
      }
      const unknown = structuredClone(payload);
      unknown.index_counts[suite][side] = countsFor(suite, null, null);
      unknown.index_counts[suite][side].corpora.reverse();
      const checked = validateComparison(unknown, request).index_counts[suite][
        side
      ];
      assert.equal(checked.entities, null);
      assert.equal(checked.fragments, null);
      assert.equal(checked.corpora.length, corpusIds[suite].length);
    }
  }
});

test("the publisher validates and displays collected model budgets for all suites", async (t) => {
  const budget = {
    max_input_tokens: 1024,
    unit: "utf16_code_units",
    rounding: "floor",
    overlap_percent: 15,
    normal: { chars_per_100_tokens: 185, max_length: 1894, overlap: 284 },
    dense: { chars_per_100_tokens: 100, max_length: 1024, overlap: 153 },
  };
  const settingsFor = (suite, input_budget) =>
    summarizeIndexSettings(
      corpusIds[suite].map((id) => ({
        id,
        model: models[suite],
        input_budget,
      })),
    );
  const payload = {
    ...structuredClone(report),
    index_settings: Object.fromEntries(
      Object.keys(models).map((suite) => [
        suite,
        {
          baseline: settingsFor(suite, null),
          candidate: settingsFor(suite, budget),
        },
      ]),
    ),
  };
  payload.index_settings.beir.candidate.markdown = "@everyone forged settings";
  payload.index_settings.beir.candidate.corpora[0].url = "https://evil.invalid";
  const validated = validateComparison(payload, request);
  assert.deepEqual(
    validated.index_settings.beir.candidate,
    settingsFor("beir", budget),
  );
  assert.equal(validateComparison(report, request).index_settings, undefined);
  const x = await fixture(t);
  await x.write("comparison/summary.json", payload);
  await publish(x);
  const body = x.messages()[0][1].body;
  assert.equal(
    (body.match(/^Embedding:.*ZG input limit:/gm) ?? []).length,
    Object.keys(models).length,
  );
  assert.equal(
    (body.match(/^\| Mode \| Level \|/gm) ?? []).length,
    Object.keys(models).length,
  );
  assert.match(body, /ZG input limit: \*\*N\/A → 1,024 tokens\*\*/);
  assert.match(body, /normal \*\*N\/A → 1,894 \/ 284\*\*/);
  assert.doesNotMatch(body, /everyone|forged|evil/);
  for (const change of [
    (entry) => {
      entry.input_budget.max_input_tokens = -1;
    },
    (entry) => {
      entry.input_budget.unit = "tokens";
    },
    (entry) => {
      entry.input_budget.rounding = "<script>";
    },
    (entry) => {
      entry.input_budget.normal.overlap = 9999;
    },
    (entry) => {
      entry.model = "local/wrong";
    },
    (entry) => {
      entry.corpora.pop();
    },
    (entry) => {
      entry.corpora[0].id = "wrong";
    },
  ]) {
    const invalid = structuredClone(payload);
    change(invalid.index_settings.beir.candidate);
    assert.throws(() => validateComparison(invalid, request));
  }
  for (const index_settings of [
    null,
    [],
    { sweqa: payload.index_settings.sweqa },
  ])
    assert.throws(() =>
      validateComparison({ ...payload, index_settings }, request),
    );
  const absent = structuredClone(payload);
  absent.index_settings.beir = { baseline: null, candidate: null };
  assert.deepEqual(validateComparison(absent, request).index_settings.beir, {
    baseline: null,
    candidate: null,
  });
  for (const suite of Object.keys(models)) {
    const legacy = structuredClone(payload);
    const corpora = corpusIds[suite].map((id) => ({
      id,
      model: null,
      input_budget: null,
    }));
    legacy.index_settings[suite].baseline = summarizeIndexSettings(corpora);
    assert.equal(
      validateComparison(legacy, request).index_settings[suite].baseline.model,
      null,
    );
    corpora[0].model = models[suite];
    legacy.index_settings[suite].baseline = summarizeIndexSettings(corpora);
    assert.doesNotThrow(() => validateComparison(legacy, request));
    corpora[0].model = "local/wrong";
    legacy.index_settings[suite].baseline = summarizeIndexSettings(corpora);
    assert.throws(
      () => validateComparison(legacy, request),
      /Unexpected indexed model/,
    );
  }
});

test("later results and failed-job reruns update one bot comment", async (t) => {
  const x = await fixture(t);
  await publish(x);
  x.run.run_attempt = x.context.payload.workflow_run.run_attempt = 2;
  // The successful context job is retained from attempt 1 on failed-job reruns.
  await publish(x);
  assert.deepEqual(
    x.messages().map(([action]) => action),
    ["create", "update"],
  );
  assert.match(x.messages()[1][1].body, /zg-retrieval-run:123:2/);
});

test("the publisher renders diagnostic scores while preserving validated counts", async (t) => {
  const x = await fixture(t);
  const withDiagnostics = structuredClone(report);
  withDiagnostics.qa_scoring = { ...QA_SCORING };
  const group = (level, metrics, score, count) => ({
    eligible_tasks: 17,
    [level]: {
      ...Object.fromEntries(metrics.map(([, metric]) => [metric, score])),
      metric_task_counts: Object.fromEntries(
        metrics.map(([, metric]) => [metric, count]),
      ),
    },
  });
  withDiagnostics.rows[0].entity_diagnostic = {
    baseline: group("entity", QA_ENTITY_METRICS, 0.5, 13),
    candidate: group("entity", QA_ENTITY_METRICS, 0.5, 14),
  };
  withDiagnostics.rows[0].file_diagnostic = {
    baseline: group("file", QA_RECALL_METRICS, 0.6, 17),
    candidate: group("file", QA_RECALL_METRICS, 0.7, 17),
  };
  await x.write("comparison/summary.json", withDiagnostics);
  await publish(x);
  const body = x.messages()[0][1].body;
  assert.deepEqual(
    validateComparison(withDiagnostics, request).qa_scoring,
    QA_SCORING,
  );
  for (const oldRules of [
    undefined,
    { entity_match: "identity" },
    { version: 1, entity_match: "contains" },
  ]) {
    const old = structuredClone(withDiagnostics);
    if (oldRules) old.qa_scoring = oldRules;
    else delete old.qa_scoring;
    assert.throws(
      () => validateComparison(old, request),
      /Unsupported QA scoring/,
    );
  }
  assert.match(body, /Diagnostic QA results/);
  assert.doesNotMatch(body, /(?:%|N\/A) \([^)]*\/[^)]*\)/);
  const diagnostic = validateComparison(withDiagnostics, request).rows[0]
    .entity_diagnostic;
  assert.equal(diagnostic.baseline.entity.metric_task_counts.recall_at_10, 13);
  assert.equal(diagnostic.candidate.entity.metric_task_counts.recall_at_10, 14);
  assert.match(
    body,
    /\| hybrid \| File \| N\/A \| N\/A \| N\/A \| 60\.00% → 70\.00%/,
  );
  assert.match(body, /\| hybrid \| Entity \| 50\.00% \|/);
  assert.match(
    body,
    /Hit@1 \| Hit@5 \| Hit@10 \| Recall@1 \| Recall@5 \| Recall@10 \| MRR@10 \| nDCG@10/,
  );

  for (const level of ["file", "entity"]) {
    const invalid = structuredClone(withDiagnostics);
    invalid.rows[0][`${level}_diagnostic`].candidate[
      level
    ].metric_task_counts.recall_at_10 = 18;
    assert.throws(
      () => validateComparison(invalid, request),
      /Invalid .* diagnostic scored count/,
    );
  }
});

test("extra QA File metrics are validated without substituting original File scores", () => {
  const value = structuredClone(report);
  value.qa_scoring = { ...QA_SCORING };
  const group = {
    eligible_tasks: 17,
    file: {
      ...Object.fromEntries(
        QA_RECALL_METRICS.map(([, metric]) => [metric, 0.25]),
      ),
      metric_task_counts: Object.fromEntries(
        QA_RECALL_METRICS.map(([, metric]) => [metric, 17]),
      ),
    },
  };
  value.rows[0].file_diagnostic = {
    baseline: structuredClone(group),
    candidate: structuredClone(group),
  };
  assert.equal(
    validateComparison(value, request).rows[0].file_diagnostic.baseline.file
      .hit_at_1,
    undefined,
  );
  for (const side of ["baseline", "candidate"]) {
    const file = value.rows[0].file_diagnostic[side].file;
    for (const [, metric] of QA_ENTITY_METRICS.filter(
      ([, name]) => !name.startsWith("recall_"),
    )) {
      file[metric] = 0;
      file.metric_task_counts[metric] = 17;
    }
  }
  const validated = validateComparison(value, request);
  assert.equal(validated.rows[0].file_diagnostic.baseline.file.hit_at_1, 0);
  assert.equal(validated.rows[0].metrics.file_hit_at_1.baseline, 0.5);
  for (const mutate of [
    (file) => {
      file.hit_at_1 = 2;
    },
    (file) => {
      file.metric_task_counts.hit_at_1 = 18;
    },
    (file) => {
      delete file.metric_task_counts.hit_at_1;
    },
  ]) {
    const invalid = structuredClone(value);
    mutate(invalid.rows[0].file_diagnostic.baseline.file);
    assert.throws(
      () => validateComparison(invalid, request),
      /Invalid File retrieval diagnostic/,
    );
  }
});

test("user-copied and @zg-bench comment markers are never edited", async (t) => {
  const x = await fixture(t);
  x.comments.push(
    { id: 1, user: { login: "contributor" }, body: "<!-- zg-retrieval-pr -->" },
    {
      id: 2,
      user: { login: "github-actions[bot]" },
      body: "<!-- zg-bench:run:123 -->",
    },
  );
  await publish(x);
  assert.equal(x.messages()[0][0], "create");
});

test("missing, malformed or invalid comparison artifacts publish incomplete without scores", async (t) => {
  for (const value of [null, {}, { ...report, status: "failed" }]) {
    const x = await fixture(t);
    await x.write("comparison/summary.json", value);
    await publish(x);
    assert.match(x.messages()[0][1].body, /Failed \/ incomplete/);
    assert.match(x.messages()[0][1].body, /not zero scores/);
    assert.doesNotMatch(x.messages()[0][1].body, /0\.5000|\| Suite \|/);
  }
  const x = await fixture(t);
  await rm(join(x.directory, "comparison"), { recursive: true });
  await publish(x);
  assert.match(x.messages()[0][1].body, /Failed \/ incomplete/);
});

test("a valid comparison report above 128 KiB can publish within the 256 KiB limit", async (t) => {
  const x = await fixture(t);
  // JSON whitespace exercises the byte limit without pretending to be run evidence.
  const contents = JSON.stringify(report).padEnd(128 * 1024 + 1, " ");
  assert.ok(Buffer.byteLength(contents) > 128 * 1024);
  assert.ok(Buffer.byteLength(contents) < 256 * 1024);
  await writeFile(join(x.directory, "comparison/summary.json"), contents);
  await publish(x);
  const { body } = x.messages()[0][1];
  assert.match(body, /✅ Complete/);
});

test("oversized report data is withheld instead of being loaded into a PR comment", async (t) => {
  const x = await fixture(t);
  await writeFile(
    join(x.directory, "comparison/summary.json"),
    JSON.stringify(report).padEnd(256 * 1024 + 1, " "),
  );
  await publish(x);
  assert.match(x.messages()[0][1].body, /Failed \/ incomplete/);
});

test("a failed source run cannot promote an earlier successful artifact", async (t) => {
  const x = await fixture(t);
  x.run.conclusion = "failure";
  await publish(x);
  assert.match(x.messages()[0][1].body, /conclusion: \*\*failure\*\*/);
  assert.doesNotMatch(x.messages()[0][1].body, /✅ Complete|\| Suite \|/);
});

test("cancelled runs, unfinished runs and superseded attempts do not comment", async (t) => {
  for (const change of [
    { conclusion: "cancelled" },
    { status: "in_progress" },
    { run_attempt: 2 },
  ]) {
    const x = await fixture(t);
    Object.assign(x.run, change);
    await publish(x);
    assert.equal(x.messages().length, 0);
  }
});

test("closed PRs, newer base/head, a different branch or repository are skipped", async (t) => {
  for (const change of [
    (pr) => {
      pr.state = "closed";
    },
    (pr) => {
      pr.head.sha = "d".repeat(40);
    },
    (pr) => {
      pr.base.sha = "d".repeat(40);
    },
    (pr) => {
      pr.head.ref = "another-branch";
    },
    (pr) => {
      pr.head.repo.full_name = "another/repository";
    },
    (pr) => {
      pr.base.repo.full_name = "another/repository";
    },
  ]) {
    const x = await fixture(t);
    change(x.pr);
    await publish(x);
    assert.equal(x.messages().length, 0);
  }
});

test("a push during publication prevents overwriting the current result", async (t) => {
  const x = await fixture(t);
  x.beforeWrite = () => {
    x.pr.head.sha = "d".repeat(40);
  };
  await publish(x);
  assert.equal(x.messages().length, 0);
});

test("older run IDs or attempts cannot overwrite a newer bot comment", async (t) => {
  for (const version of ["124:1", "123:2"]) {
    const x = await fixture(t);
    x.comments.push({
      id: 42,
      user: { login: "github-actions[bot]" },
      body: `<!-- zg-retrieval-pr -->\n<!-- zg-retrieval-run:${version} -->`,
    });
    await publish(x);
    assert.equal(x.messages().length, 0);
  }
});

test("wrong workflow/event/repository and invalid PR context never get write operations", async (t) => {
  for (const change of [
    (x) => {
      x.context.eventName = "pull_request";
    },
    (x) => {
      x.run.event = "workflow_dispatch";
    },
    (x) => {
      x.run.workflow_id = 100;
    },
    (x) => {
      x.run.path = ".github/workflows/spoof.yml";
    },
    (x) => {
      x.run.repository.full_name = "another/repo";
    },
  ]) {
    const x = await fixture(t);
    change(x);
    await assert.rejects(publish(x));
    assert.equal(x.messages().length, 0);
  }
  for (const change of [
    { run_id: 124 },
    { run_attempt: 2 },
    { pr_number: "7" },
    { candidate: { ...request.candidate, commit: "d".repeat(40) } },
    { candidate: { ...request.candidate, repository: "another/repo" } },
    { candidate: { ...request.candidate, ref: "another" } },
    { baseline: { ...request.baseline, repository: "another/repo" } },
  ]) {
    const x = await fixture(t);
    await x.write("context/request.json", { ...request, ...change });
    await assert.rejects(publish(x));
    assert.equal(x.messages().length, 0);
  }
});

test("source run PR associations must agree with the context artifact", async (t) => {
  const x = await fixture(t);
  x.run.pull_requests = [{ number: 8, head: x.pr.head, base: x.pr.base }];
  await assert.rejects(publish(x), /disagrees/);
  x.run.pull_requests[0].number = 7;
  await publish(x);
  assert.equal(x.messages().length, 1);
});

test("missing context cannot choose a target PR", async (t) => {
  const x = await fixture(t);
  await rm(join(x.directory, "context"), { recursive: true });
  await assert.rejects(publish(x), /Missing PR context/);
  assert.equal(x.messages().length, 0);
});

test("the renderer rejects wrong identities, coverage, models, nonfinite metrics and false deltas", () => {
  for (const mutate of [
    (r) => {
      r.candidate.commit = "d".repeat(40);
    },
    (r) => {
      r.baseline.repository = "another/repo";
    },
    (r) => {
      r.rows.pop();
    },
    (r) => {
      r.rows[0] = structuredClone(r.rows[1]);
    },
    (r) => {
      r.rows[0].model = "remote/model";
    },
    (r) => {
      r.rows[0].metrics.ndcg_at_10.baseline = NaN;
    },
    (r) => {
      r.rows[0].metrics.ndcg_at_10.candidate = 1.1;
    },
    (r) => {
      r.rows[0].metrics.ndcg_at_10.delta = 0;
    },
    (r) => {
      r.errors = ["@someone malicious content"];
    },
  ]) {
    const invalid = structuredClone(report);
    mutate(invalid);
    assert.throws(() => validateComparison(invalid, request));
  }
});

test("artifact Markdown, URLs and arbitrary fields never appear in a result comment", async (t) => {
  const x = await fixture(t);
  await x.write("comparison/summary.json", {
    ...report,
    run_url: "https://evil.invalid",
    server_url: "https://evil.invalid",
    markdown: "@everyone forged result",
  });
  await writeFile(
    join(x.directory, "comparison/summary.md"),
    "@everyone forged result",
  );
  await publish(x);
  assert.doesNotMatch(x.messages()[0][1].body, /evil|everyone|forged/);
});

test("publisher checks out trusted code and only reads artifacts from the triggering run", async () => {
  const workflow = await readFile(
    new URL("../workflows/retrieval-pr-comment.yml", import.meta.url),
    "utf8",
  );
  assert.match(workflow, /workflows: \[Retrieval-only PR\]/);
  assert.match(workflow, /types: \[completed\]/);
  assert.match(
    workflow,
    /if: github\.event\.workflow_run\.event == 'pull_request'/,
  );
  assert.match(workflow, /actions: read/);
  assert.match(workflow, /issues: write/);
  assert.match(workflow, /pull-requests: write/);
  assert.equal(
    (
      workflow.match(/run-id: \$\{\{ github\.event\.workflow_run\.id \}\}/g) ??
      []
    ).length,
    2,
  );
  assert.doesNotMatch(
    workflow,
    /ref:|head_sha|head_repository.*\/|secrets\.|npm |cache@|pull_request_target/,
  );
  assert.match(workflow, /cancel-in-progress: false/);
});

test("the read-only context job records the original fork PR event's exact versions", async (t) => {
  const x = await fixture(t);
  const workflow = await readFile(
    new URL("../workflows/retrieval-pr.yml", import.meta.url),
    "utf8",
  );
  const job = workflow
    .split("  comment-context:\n")[1]
    .split("\n  retrieval:\n")[0];
  assert.match(job, /if: github\.event_name == 'pull_request'/);
  assert.match(job, /name: retrieval-pr-context/);
  assert.doesNotMatch(job, /: write|secrets\.|checkout/);
  const script = /<<'JS'\n([\s\S]*?)\n {10}JS/
    .exec(job)[1]
    .replace(/^ {10}/gm, "");
  const event = join(x.directory, "event.json");
  await writeFile(
    event,
    JSON.stringify({ pull_request: { number: 7, ...x.pr } }),
  );
  const result = spawnSync(process.execPath, ["--input-type=module"], {
    input: script,
    encoding: "utf8",
    env: {
      ...process.env,
      GITHUB_EVENT_PATH: event,
      RUNNER_TEMP: x.directory,
      GITHUB_RUN_ID: "123",
      GITHUB_RUN_ATTEMPT: "1",
    },
  });
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(
    JSON.parse(
      await readFile(
        join(x.directory, "retrieval-pr-context/request.json"),
        "utf8",
      ),
    ),
    request,
  );
});

test("trusted publisher validates and retains pilot QA comparison data", () => {
  const payload = structuredClone(report);
  const diagnostic = payload.rows.find((row) => row.suite === "quarry")
    .entity_diagnostic.candidate;
  const validated = validateComparison(payload, request);
  assert.deepEqual(validated.pilot_qa_gold, payload.pilot_qa_gold);
  assert.equal(
    validated.pilot_qa_scoring.quarry.file_match,
    "exact_relative_path",
  );
  const legacy = structuredClone(payload);
  delete legacy.pilot_qa_scoring.quarry.file_match;
  assert.throws(
    () => validateComparison(legacy, request),
    /Unsupported pilot QA scoring rules/,
  );
  assert.deepEqual(
    validated.rows.find((row) => row.suite === "quarry").entity_diagnostic
      .candidate,
    diagnostic,
  );
  payload.rows.find(
    (row) => row.suite === "duretrieval",
  ).entity_diagnostic.candidate.eligible_tasks = 11;
  assert.throws(
    () => validateComparison(payload, request),
    /Invalid Entity retrieval diagnostic eligible count/,
  );
});
