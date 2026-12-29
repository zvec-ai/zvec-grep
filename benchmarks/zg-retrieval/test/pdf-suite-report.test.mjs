import assert from "node:assert/strict";
import test from "node:test";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { Script } from "node:vm";
import { fileURLToPath } from "node:url";
import { pdfReport } from "./fixtures/pdf-suite.mjs";
import { copyHarnessWithoutPdfSources } from "./fixtures/pdf-source-isolation.mjs";
import { getPdfProfile } from "../pdf/hr/profiles.mjs";
import { sourceDirectory } from "../pdf/hr/select-small.mjs";
import {
  PDF_METRICS,
  summarizePdfRows,
  validatePdfReport,
  markdownPdfReport,
} from "../reports/pdf.mjs";
import { buildCombined, markdownCombined } from "../expansion/combined.mjs";
import { buildTraceData } from "../reports/trace-data.mjs";
import { renderGoldTrace } from "../reports/trace-html.mjs";

test("full PDF contract preserves 318 questions, graded nDCG and distinct RR cutoffs", () => {
  const report = pdfReport(undefined, 11);
  const checked = validatePdfReport(report);
  assert.equal(checked.protocol, "vidore-v3-hr-retrieval-only-v4");
  assert.equal(checked.profile, "full");
  assert.equal(checked.repetitions, 1);
  assert.equal(checked.page_protocol.repetitions, 1);
  assert.equal(checked.rows.length, 954);
  assert.equal(checked.rows.flatMap((row) => row.calls).length, 954);
  assert.equal(checked.scoring_runs.length, 3);
  assert.equal(checked.summary[0].completed, 318);
  assert.equal(checked.summary[0].metrics.page_mrr_at_10, 0);
  assert.ok(
    Math.abs(checked.summary[0].metrics.page_recip_rank - 1 / 11) < 1e-12,
  );
  assert.equal(checked.summary[0].measurements.latency_sample_count, 318);
  assert.equal(checked.summary[0].measurements.output_sample_count, 318);
  assert.equal(checked.summary[0].ranking_repeatable_cases, null);
  assert.match(
    markdownPdfReport(checked),
    /single call cannot assess repeatability/,
  );
  assert.match(markdownPdfReport(checked), /\| hybrid \| 318\/318 \| N\/A \|/);
  assert.match(
    markdownPdfReport(checked),
    /Page MRR@100.*across queries.*Page MRR@10/s,
  );
});

test("small PDF profile scores exactly 50 unchanged queries against the complete corpus", async () => {
  const report = pdfReport(undefined, 1, "small");
  const checked = validatePdfReport(report);
  assert.equal(checked.profile, "small");
  assert.equal(checked.queries.length, 50);
  assert.equal(checked.rows.length, 150);
  assert.equal(checked.rows.flatMap((row) => row.calls).length, 150);
  assert.equal(checked.scoring_runs.length, 3);
  assert.equal(checked.corpus.documents, 14);
  assert.equal(checked.corpus.pages, 1110);
  assert.equal(checked.summary[0].planned, 50);
  assert.equal(checked.summary[0].completed, 50);
  assert.equal(checked.summary[0].measurements.latency_sample_count, 50);
  assert.equal(checked.summary[0].ranking_repeatable_cases, null);
  assert.match(
    markdownPdfReport(checked),
    /small profile.*50 original English queries/,
  );
  assert.match(markdownPdfReport(checked), /\| hybrid \| 50\/50 \| N\/A \|/);
  assert.doesNotMatch(
    markdownPdfReport(checked),
    /318 original English queries|954 total/,
  );
  const combined = await buildCombined({
    pdf: report,
    candidateCommit: report.candidate_commit,
  });
  assert.match(markdownCombined(combined), /PDF · small.*50\/50/);
});

test("PDF profiles reject renamed populations, substituted queries and incomplete Gold", () => {
  const original = pdfReport(undefined, 1, "small");
  const full = getPdfProfile("full");
  const outside = full.queries.find(
    (q) => !original.queries.some(({ id }) => id === q.id),
  );
  for (const mutate of [
    (r) => {
      delete r.profile;
    },
    (r) => {
      r.profile = "full";
    },
    (r) => {
      r.profile = "other";
    },
    (r) => {
      r.inputs.selection_sha256 = null;
    },
    (r) => {
      r.inputs.qrels_sha256 = full.inputs.qrels_sha256;
    },
    (r) => {
      r.queries[0] = { ...outside };
    },
    (r) => {
      r.rows[0].task_id = outside.id;
      r.rows[0].query = outside.query;
    },
    (r) => {
      r.rows[0].calls[0].gold.pop();
    },
    (r) => {
      r.rows.pop();
      r.summary = summarizePdfRows(r.rows, "small");
    },
    (r) => {
      r.summary = summarizePdfRows(r.rows, "full");
    },
  ]) {
    const changed = structuredClone(original);
    mutate(changed);
    assert.throws(() => validatePdfReport(changed));
  }
  const mislabeledFull = pdfReport();
  mislabeledFull.profile = "small";
  assert.throws(() => validatePdfReport(mislabeledFull));
});

test("PDF aggregation weights single observations equally and cannot assess repeatability", () => {
  const rows = pdfReport().rows.slice(0, 2);
  rows[0].calls[0].metrics.page_recall_at_10 = 0;
  rows[0].calls[0].ordered_page_ids = ["other"];
  const value = summarizePdfRows(rows)[0];
  assert.equal(
    value.metrics.page_recall_at_10,
    rows[1].calls[0].metrics.page_recall_at_10 / 2,
  );
  assert.equal(value.ranking_repeatable_cases, null);
  assert.equal(value.measurements.latency_sample_count, 2);
  assert.equal(value.measurements.output_sample_count, 2);
  const missing = structuredClone(rows);
  missing[0].calls.pop();
  assert.equal(summarizePdfRows(missing)[0].completed, 1);
  assert.equal(summarizePdfRows([])[0].metrics.page_recall_at_10, null);
});

test("PDF validation rejects changed Gold, queries, metrics, inputs and selective calls", () => {
  const original = pdfReport();
  for (const mutate of [
    (r) => r.rows.pop(),
    (r) => r.rows[0].calls.pop(),
    (r) => (r.rows[0].calls[0].repetition = 5),
    (r) => (r.rows[0].query += " changed"),
    (r) => (r.queries[0].query += " changed"),
    (r) => (r.rows[0].calls[0].gold[0].grade = 0),
    (r) => r.rows[0].calls[0].gold.pop(),
    (r) => (r.rows[0].calls[0].metrics.page_ndcg_at_10 = 0),
    (r) => (r.rows[0].calls[0].metrics.page_recip_rank = null),
    (r) =>
      r.rows[0].calls[0].ordered_page_ids.push(
        r.rows[0].calls[0].ordered_page_ids[0],
      ),
    (r) => (r.rows[0].calls[0].evidence.sha256 = "bad"),
    (r) => (r.inputs.qrels_sha256 = "0".repeat(64)),
    (r) => (r.page_protocol.page_limit = 10),
    (r) => (r.summary[0].metrics.file_mrr_at_10 = 0),
    (r) => (r.summary[0].ranking_repeatable_cases = 318),
  ]) {
    const changed = structuredClone(original);
    mutate(changed);
    assert.throws(() => validatePdfReport(changed));
  }
});

test("PDF validation refuses legacy five-repeat reports and incomplete scoring runs", () => {
  const original = pdfReport();
  for (const mutate of [
    (r) => (r.protocol = "vidore-v3-hr-retrieval-only-v1"),
    (r) => (r.protocol = "vidore-v3-hr-retrieval-only-v2"),
    (r) => (r.protocol = "vidore-v3-hr-retrieval-only-v3"),
    (r) => (r.scoring.file_scorer_sha256 = "0".repeat(64)),
    (r) => (r.repetitions = 5),
    (r) => (r.page_protocol.repetitions = 5),
    (r) => {
      r.rows[0].calls = Array.from({ length: 5 }, (_, index) => ({
        ...r.rows[0].calls[0],
        repetition: index + 1,
      }));
    },
    (r) => r.scoring_runs.pop(),
    (r) => (r.scoring_runs[1].mode = r.scoring_runs[0].mode),
    (r) => (r.scoring_runs[0].repetition = 5),
  ]) {
    const changed = structuredClone(original);
    mutate(changed);
    assert.throws(() => validatePdfReport(changed));
  }
});

test("PDF File MRR is recomputed from distinct files and trusted file Gold", () => {
  const original = pdfReport(undefined, 3, "small");
  assert.equal(
    validatePdfReport(original).rows[0].calls[0].metrics.file_mrr_at_10,
    1 / 3,
  );
  for (const mutate of [
    (call) => {
      call.file_first_hit_rank = null;
      call.metrics.file_mrr_at_10 = 0;
    },
    (call) => {
      call.file_first_hit_rank = 2;
      call.metrics.file_mrr_at_10 = 1 / 2;
    },
    (call) => {
      delete call.native_top10;
    },
    (call) => {
      delete call.file_ranking;
    },
    (call) => {
      call.file_ranking[1].path = call.file_ranking[0].path;
    },
    (call) => {
      call.file_ranking[1].native_rank = 1;
    },
    (call) => {
      call.file_ranking[2].native_rank = 11;
    },
    (call) => {
      call.native_top10[1].rank = 1;
    },
    (call) => {
      call.native_top10[0].path = "unknown.pdf";
    },
    (call) => {
      call.native_top10[2].path = call.native_top10[0].path;
      call.file_first_hit_rank = null;
      call.metrics.file_mrr_at_10 = 0;
    },
  ]) {
    const changed = structuredClone(original);
    mutate(changed.rows[0].calls[0]);
    changed.summary = summarizePdfRows(changed.rows, "small");
    assert.throws(() => validatePdfReport(changed), /PDF/);
  }

  // A different page from the same Gold file earns file credit before any Gold page.
  const earlierFile = structuredClone(original);
  const call = earlierFile.rows[0].calls[0];
  call.native_top10[0].path = call.gold[0].path;
  call.file_ranking = [
    { path: call.gold[0].path, native_rank: 1 },
    call.file_ranking[1],
  ];
  const otherPage = [...getPdfProfile("full").gold.values()]
    .flat()
    .find(
      (g) =>
        g.path === call.gold[0].path && !call.gold.some((t) => t.id === g.id),
    );
  call.ordered_page_ids[0] = otherPage.id;
  call.file_first_hit_rank = 1;
  call.metrics.file_mrr_at_10 = 1;
  earlierFile.summary = summarizePdfRows(earlierFile.rows, "small");
  assert.equal(
    validatePdfReport(earlierFile).rows[0].calls[0].metrics.file_mrr_at_10,
    1,
  );
  assert.equal(call.gold[0].native_entity_rank, 3);
});

test("file rank 2 can fall beyond both native Top 10 and page Top 100", async () => {
  const report = pdfReport(undefined, 1, "small");
  const call = report.rows[0].calls[0];
  const target = call.gold[0];
  const pages = JSON.parse(
    await readFile(join(sourceDirectory(), "manifest.frozen.json")),
  ).pages;
  const file = pages.find(
    (p) => !call.gold.some((g) => g.path === p.path) && p.page >= 100,
  );
  call.native_top10 = Array.from({ length: 10 }, (_, i) => ({
    rank: i + 1,
    path: file.path,
  }));
  call.file_ranking = [
    { path: file.path, native_rank: 1 },
    { path: target.path, native_rank: 101 },
  ];
  call.file_first_hit_rank = 2;
  call.ordered_page_ids = pages
    .filter((p) => p.path === file.path)
    .slice(0, 100)
    .map((p) => p.id);
  Object.assign(target, {
    native_entity_rank: 101,
    selected_entity_rank: 101,
    page_rank: null,
  });
  for (const key of PDF_METRICS) call.metrics[key] = 0;
  call.metrics.file_mrr_at_10 = 0.5;
  report.summary = summarizePdfRows(report.rows, "small");
  validatePdfReport(report);
  call.file_ranking.pop();
  assert.throws(() => validatePdfReport(report), /PDF/);
});

test("PDF deep file ranks remain diagnostic and cannot contradict Top 10 or retrieved Gold", () => {
  const original = pdfReport(undefined, 11, "small");
  assert.equal(
    validatePdfReport(original).rows[0].calls[0].metrics.file_mrr_at_10,
    0,
  );
  for (const mutate of [
    (call) => {
      call.file_first_hit_rank = null;
    },
    (call) => {
      call.file_first_hit_rank = 12;
    },
    (call) => {
      call.file_ranking.pop();
    },
    (call) => {
      call.file_ranking[10].native_rank = 12;
    },
    (call) => {
      call.native_top10.pop();
    },
    (call) => {
      call.native_top10.push({ rank: 11, path: call.gold[0].path });
    },
  ]) {
    const changed = structuredClone(original);
    mutate(changed.rows[0].calls[0]);
    assert.throws(() => validatePdfReport(changed), /PDF/);
  }
});

test("known product failures retain zero scores; invalid evidence is N/A and cannot be success", () => {
  const report = pdfReport(undefined, null);
  const call = report.rows[0].calls[0];
  call.status = "product_error";
  call.error = "native command exited 1";
  report.status = "failed";
  report.failures = [call.error];
  report.summary = summarizePdfRows(report.rows);
  assert.equal(validatePdfReport(report).summary[0].completed, 318);
  assert.equal(report.summary[0].measurements.latency_sample_count, 317);
  assert.equal(report.summary[0].measurements.output_sample_count, 317);
  report.status = "success";
  assert.throws(() => validatePdfReport(report));
  report.status = "failed";
  call.status = "harness_invalid";
  call.metrics = null;
  report.summary = summarizePdfRows(report.rows);
  assert.equal(validatePdfReport(report).summary[0].completed, 317);
  call.metrics = Object.fromEntries(PDF_METRICS.map((key) => [key, 0]));
  assert.throws(() => validatePdfReport(report), /cannot earn quality/);
});

test("five-suite combined summary requires PDF artifact and job independently", async () => {
  const report = pdfReport();
  const missing = await buildCombined({
    candidateCommit: report.candidate_commit,
  });
  assert.equal(missing.schema_version, 2);
  assert.equal(missing.pdf.status, "unavailable");
  assert.equal(missing.status, "failed");
  assert.match(markdownCombined(missing), /Scores: N\/A/);
  const value = await buildCombined({
    pdf: report,
    candidateCommit: report.candidate_commit,
    jobResults: { pdf: { result: "failure" } },
  });
  assert.equal(value.pdf.status, "success");
  assert.ok(value.errors.includes("pdf job: failure"));
  assert.match(markdownCombined(value), /Page nDCG@10/);
});

for (const profile of ["full", "small"])
  test(`shared HTML displays ${profile} PDF scores and Gold projection without inventing internal stages`, async () => {
    const report = pdfReport(undefined, 1, profile);
    const data = await buildTraceData({
      baseline: { reports: { pdf: report } },
      candidate: { reports: { pdf: report } },
    });
    const pdf = data.suites.find((suite) => suite.id === "pdf");
    assert.equal(data.suites.length, 5);
    assert.equal(pdf.baseline.tasks.length, report.queries.length);
    assert.equal(pdf.baseline.profile, profile);
    assert.equal(pdf.baseline.repetitions, 1);
    assert.equal(pdf.baseline.tasks[0].variants.hybrid.length, 1);
    assert.equal(pdf.baseline.tasks[0].variants.hybrid[0].gold[0].page_rank, 1);
    assert.equal(pdf.baseline.tasks[0].variants.hybrid[0].routes, undefined);
    const html = await renderGoldTrace(data);
    assert.match(html, /Internal FTS\/Vector\/RRF stages were not captured/);
    const scripts = [
      ...html.matchAll(/<script(?:\s[^>]*)?>([\s\S]*?)<\/script>/g),
    ].map((m) => m[1]);
    const elements = new Map();
    const element = (id) => {
      if (!elements.has(id))
        elements.set(id, {
          textContent: "",
          innerHTML: "",
          listeners: {},
          attributes: {},
          hidden: false,
          addEventListener(event, handler) {
            this.listeners[event] = handler;
          },
          setAttribute(key, value) {
            this.attributes[key] = value;
          },
          closest() {
            return element(`${id}-parent`);
          },
        });
      return elements.get(id);
    };
    element("trace-data").textContent = JSON.stringify(data);
    new Script(scripts.at(-1)).runInNewContext({
      URL,
      document: { getElementById: element, querySelectorAll: () => [] },
    });
    element("suite-tabs").listeners.click({
      target: { closest: () => ({ dataset: { suite: "pdf" } }) },
    });
    assert.equal(element("level-tabs").hidden, true);
    assert.match(element("overview-title").textContent, /Page retrieval/);
    assert.match(
      element("count-note").textContent,
      new RegExp(`${profile} profile · ${report.queries.length} queries`),
    );
    assert.match(element("aggregate-table").innerHTML, /Page MRR@100/);
    assert.match(element("question").innerHTML, /Page RR@100/);
    assert.doesNotMatch(element("question").innerHTML, /<th>[^<]*MRR@/);
    assert.match(element("question").innerHTML, /Original query/);
    assert.match(element("question").innerHTML, /<td>100\.00%<\/td>/);
    assert.doesNotMatch(element("question").innerHTML, /<td>N\/A<\/td>/);
    assert.match(element("question").innerHTML, /Repetition 1/);
    assert.doesNotMatch(element("question").innerHTML, /Repetition [2-9]/);
    assert.match(element("call-detail").innerHTML, /Full entity pool/);
    assert.match(
      element("call-detail").innerHTML,
      /First relevant file rank 1/,
    );
    element("question").listeners.change({
      target: { id: "repetition", value: "1" },
    });
    assert.match(element("call-detail").innerHTML, /SHA-256/);
    element("question").listeners.click({
      target: {
        closest: (selector) =>
          selector === "[data-side]" ? { dataset: { side: "baseline" } } : null,
      },
    });
    assert.match(element("question").innerHTML, /Baseline call/);
    const invalid = structuredClone(report);
    invalid.rows[0].calls[0].gold[0].grade = 0;
    const bad = (
      await buildTraceData({ candidate: { reports: { pdf: invalid } } })
    ).suites.find((suite) => suite.id === "pdf");
    assert.match(bad.candidate.error, /PDF Gold/);
    assert.deepEqual(bad.candidate.tasks[0].variants, {});
  });

test("PDF trace rejects mixed profiles and keeps a missing side unknown on the selected population", async () => {
  const full = pdfReport();
  const small = pdfReport(undefined, 1, "small");
  const mixed = (
    await buildTraceData({
      baseline: { reports: { pdf: full } },
      candidate: { reports: { pdf: small } },
    })
  ).suites.find((suite) => suite.id === "pdf");
  for (const side of [mixed.baseline, mixed.candidate]) {
    assert.equal(side.summary, null);
    assert.deepEqual(side.tasks, []);
    assert.match(side.error, /profiles or input identities differ/);
  }
  const missing = (
    await buildTraceData({
      candidate: { reports: { pdf: small } },
    })
  ).suites.find((suite) => suite.id === "pdf");
  assert.equal(missing.baseline.summary, null);
  assert.equal(missing.baseline.profile, "small");
  assert.equal(missing.baseline.tasks.length, 50);
  assert.ok(
    missing.baseline.tasks.every(
      (task) => Object.keys(task.variants).length === 0,
    ),
  );
  assert.match(missing.baseline.error, /unknown/);
  assert.equal(missing.candidate.summary[0].completed, 50);
});

test("public combined entry point writes failed N/A artifacts and exits nonzero for missing suites", async (t) => {
  const dir = await mkdtemp(join(tmpdir(), "pdf-ci-report-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const script = fileURLToPath(new URL("../ci-report.mjs", import.meta.url));
  const args = [
    script,
    ...["zg", "beir", "duretrieval", "quarry", "pdf"].flatMap((suite) => [
      `--${suite}`,
      join(dir, `${suite}.json`),
    ]),
    "--output",
    join(dir, "out"),
  ];
  const child = spawnSync(process.execPath, args, { encoding: "utf8" });
  assert.equal(child.status, 1, child.stderr);
  const summary = JSON.parse(
    await readFile(join(dir, "out/summary.json"), "utf8"),
  );
  assert.equal(summary.pdf.status, "unavailable");
  assert.match(
    await readFile(join(dir, "out/summary.md"), "utf8"),
    /Scores: N\/A/,
  );
});

test("missing generated sources keep report imports available and reject saved successful PDF evidence", async (t) => {
  const dir = await copyHarnessWithoutPdfSources(t);
  const report = pdfReport(undefined, 1, "small");
  await writeFile(join(dir, "pdf.json"), JSON.stringify(report));
  const child = spawnSync(
    process.execPath,
    [
      "--input-type=module",
      "-e",
      `
    import assert from "node:assert/strict";
    import { readFile, writeFile } from "node:fs/promises";
    await import("./.github/scripts/retrieval-pr-comment.mjs");
    await import("./benchmarks/zg-retrieval/expansion/compare.mjs");
    const { buildCombined, markdownCombined } = await import("./benchmarks/zg-retrieval/expansion/combined.mjs");
    const { buildTraceData } = await import("./benchmarks/zg-retrieval/reports/trace-data.mjs");
    const { renderGoldTrace } = await import("./benchmarks/zg-retrieval/reports/trace-html.mjs");
    const { getPdfProfile } = await import("./benchmarks/zg-retrieval/pdf/hr/profiles.mjs");
    assert.throws(() => getPdfProfile("small"), /HR sources are not prepared/);
    const report = JSON.parse(await readFile("pdf.json", "utf8"));
    const result = await buildCombined({pdf: report, candidateCommit: report.candidate_commit});
    assert.equal(result.status, "failed");
    assert.equal(result.pdf.status, "invalid");
    assert.equal(result.pdf.report, null);
    assert.match(result.pdf.error, /HR sources are not prepared/);
    const markdown = markdownCombined(result);
    assert.ok(markdown.includes("Failed / incomplete"));
    assert.ok(markdown.includes("Scores: N/A"));
    assert.doesNotMatch(markdown, /✅ Complete/);
    const trace = await buildTraceData({baseline: {reports: {pdf: report}}, candidate: {reports: {pdf: report}}});
    const pdf = trace.suites.find(suite => suite.id === "pdf");
    for (const side of [pdf.baseline, pdf.candidate]) {
      assert.equal(side.summary, null);
      assert.deepEqual(side.tasks, []);
      assert.match(side.error, /HR sources are not prepared/);
    }
    await writeFile("trace.html", await renderGoldTrace(trace));
  `,
    ],
    {
      cwd: dir,
      encoding: "utf8",
      env: {
        ...process.env,
        ZG_PDF_HR_SOURCE_DIR: join(dir, "missing-sources"),
      },
    },
  );
  assert.equal(child.status, 0, child.stderr);
  assert.match(
    await readFile(join(dir, "trace.html"), "utf8"),
    /HR sources are not prepared/,
  );

  const cli = spawnSync(
    process.execPath,
    [
      join(dir, "benchmarks/zg-retrieval/ci-report.mjs"),
      ...["zg", "beir", "duretrieval", "quarry", "pdf"].flatMap((suite) => [
        `--${suite}`,
        join(dir, `${suite}.json`),
      ]),
      "--output",
      join(dir, "out"),
    ],
    {
      cwd: dir,
      encoding: "utf8",
      env: {
        ...process.env,
        ZG_PDF_HR_SOURCE_DIR: join(dir, "missing-sources"),
      },
    },
  );
  assert.equal(cli.status, 1, cli.stderr);
  const summary = JSON.parse(
    await readFile(join(dir, "out/summary.json"), "utf8"),
  );
  assert.equal(summary.status, "failed");
  assert.equal(summary.pdf.status, "invalid");
  assert.match(summary.pdf.error, /HR sources are not prepared/);
  assert.match(
    await readFile(join(dir, "out/summary.md"), "utf8"),
    /Scores: N\/A/,
  );
});

test("comparison CLI without generated sources writes failed JSON, Markdown and HTML for saved run inputs", async (t) => {
  const dir = await copyHarnessWithoutPdfSources(t);
  for (const side of ["baseline", "candidate"]) {
    const input = join(dir, side);
    await mkdir(join(input, "reports"), { recursive: true });
    await writeFile(
      join(input, "summary.json"),
      JSON.stringify({
        schema_version: 2,
        status: "success",
        candidate: { commit: "a".repeat(40) },
      }),
    );
    await writeFile(
      join(input, "reports/pdf.json"),
      JSON.stringify(pdfReport(undefined, 1, "small")),
    );
    for (const suite of ["zg", "beir", "duretrieval", "quarry"])
      await writeFile(
        join(input, `reports/${suite}.json`),
        JSON.stringify(
          suite === "zg"
            ? { repositories: [{ candidate_commit: "a".repeat(40) }] }
            : {},
        ),
      );
  }
  const child = spawnSync(
    process.execPath,
    [
      join(dir, "benchmarks/zg-retrieval/compare.mjs"),
      "--baseline",
      join(dir, "baseline"),
      "--candidate",
      join(dir, "candidate"),
      "--output",
      join(dir, "out"),
    ],
    {
      cwd: dir,
      encoding: "utf8",
      env: {
        ...process.env,
        ZG_PDF_HR_SOURCE_DIR: join(dir, "missing-sources"),
        RETRIEVAL_BASELINE_REPOSITORY: "upstream/zg",
        RETRIEVAL_CANDIDATE_REPOSITORY: "upstream/zg",
        RETRIEVAL_BASELINE_COMMIT: "a".repeat(40),
        RETRIEVAL_CANDIDATE_COMMIT: "a".repeat(40),
        RETRIEVAL_COMPARISON_JOBS: "{}",
      },
    },
  );
  assert.equal(child.status, 1, child.stderr);
  const summary = JSON.parse(
    await readFile(join(dir, "out/summary.json"), "utf8"),
  );
  assert.equal(summary.status, "failed");
  assert.deepEqual(summary.rows, []);
  const markdown = await readFile(join(dir, "out/summary.md"), "utf8");
  assert.match(markdown, /Failed \/ incomplete/);
  assert.doesNotMatch(markdown, /✅ Complete/);
  assert.match(
    await readFile(join(dir, "out/retrieval-trace.html"), "utf8"),
    /Missing or invalid evidence is shown as N\/A/,
  );
});
