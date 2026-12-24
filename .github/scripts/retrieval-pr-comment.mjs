import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { lstat, readFile } from "node:fs/promises";
import { join } from "node:path";
import {
  COMPARISON_SCHEMA,
  QA_DIAGNOSTICS,
  markdownVersionComparison,
} from "../../benchmarks/zg-retrieval/expansion/compare.mjs";
import { QUALITY_METRICS } from "../../benchmarks/zg-retrieval/reports/ci.mjs";
import {
  PDF_METRICS,
  PDF_MODEL,
  PDF_CORPUS_ID,
  validatePdfIdentity,
  validatePdfReview,
} from "../../benchmarks/zg-retrieval/reports/pdf.mjs";
import { QA_SCORING } from "../../benchmarks/zg-retrieval/core/suite.mjs";
import { sha256 } from "../../benchmarks/zg-retrieval/core/io.mjs";
import { validateIndexCounts } from "../../benchmarks/zg-retrieval/core/index-counts.mjs";
import { validateIndexSettings } from "../../benchmarks/zg-retrieval/core/index-settings.mjs";
import {
  pilotCorpusIds,
  pilotDisputes,
} from "../../benchmarks/zg-retrieval/expansion/datasets.mjs";
import {
  LEGACY_PILOT_QA_SCORING,
  PILOT_FILE_RECALL_METRICS,
  PILOT_NAMES,
  PILOT_QA_SCORING,
  PILOT_SUITES,
} from "../../benchmarks/zg-retrieval/expansion/config.mjs";

// Read only the trusted checkout's frozen corpus definitions, never artifact paths.
const trustedJson = (path) =>
  JSON.parse(readFileSync(new URL(path, import.meta.url), "utf8"));
const pilotLocks = Object.fromEntries(
  Object.entries(PILOT_SUITES).map(([name, { lockFile }]) => [
    name,
    trustedJson(`../../benchmarks/zg-retrieval/expansion/data/${lockFile}`),
  ]),
);
const expectedCorpusIds = {
  pdf: [PDF_CORPUS_ID],
  sweqa: trustedJson("../../benchmarks/zg-retrieval/data/source.lock.json")
    .repositories.map(({ repository, commit }) => `${repository}@${commit}`)
    .sort(),
  ...Object.fromEntries(
    Object.entries(pilotLocks).map(([name, lock]) => [
      name,
      pilotCorpusIds({ name, lock }).sort(),
    ]),
  ),
};

const marker = "<!-- zg-retrieval-pr -->";
const versionMarker = (run) =>
  `<!-- zg-retrieval-run:${run.id}:${run.run_attempt} -->`;
const sameRepo = (left, right) =>
  typeof left === "string" &&
  typeof right === "string" &&
  left.toLowerCase() === right.toLowerCase();
const positiveInteger = (value) => Number.isSafeInteger(value) && value > 0;

function validateRequest(request, run, repository) {
  assert.equal(request.schema_version, 1, "Unsupported PR context schema");
  assert.equal(request.run_id, run.id, "Wrong source run");
  assert.ok(
    positiveInteger(request.run_attempt) &&
      request.run_attempt <= run.run_attempt,
    "Invalid source attempt",
  );
  assert.ok(positiveInteger(request.pr_number), "Invalid PR number");
  for (const side of ["baseline", "candidate"]) {
    assert.match(
      request[side]?.commit ?? "",
      /^[a-f0-9]{40}$/,
      "Invalid commit",
    );
    assert.match(
      request[side]?.repository ?? "",
      /^[\w.-]+\/[\w.-]+$/,
      "Invalid repository",
    );
    assert.ok(
      typeof request[side].ref === "string" && request[side].ref,
      "Missing source ref",
    );
  }
  assert.ok(
    sameRepo(request.baseline.repository, repository),
    "Wrong base repository",
  );
  assert.ok(
    sameRepo(request.candidate.repository, run.head_repository?.full_name),
    "Wrong source repository",
  );
  assert.equal(request.candidate.commit, run.head_sha, "Wrong source commit");
  assert.equal(request.candidate.ref, run.head_branch, "Wrong source branch");
  // When GitHub supplies the original PR association, bind the artifact to it.
  // Some fork runs have an empty pull_requests list; pulls.get below still
  // verifies the PR's current repository, branch and both exact commits.
  if (run.pull_requests?.length) {
    assert.ok(
      run.pull_requests.some(
        (pr) =>
          pr.number === request.pr_number &&
          pr.head.sha === request.candidate.commit &&
          pr.base.sha === request.baseline.commit &&
          pr.head.ref === request.candidate.ref &&
          pr.base.ref === request.baseline.ref,
      ),
      "PR context disagrees with the source run",
    );
  }
}

function currentRequest(pr, request) {
  return (
    pr.state === "open" &&
    ["baseline", "candidate"].every((side) => {
      const current = side === "baseline" ? pr.base : pr.head;
      return (
        sameRepo(current.repo?.full_name, request[side].repository) &&
        current.sha === request[side].commit &&
        current.ref === request[side].ref
      );
    })
  );
}

function validateDiagnostic(
  group,
  level,
  { title, metrics, optionalMetrics = [] },
  planned = 20,
) {
  if (group === null) return null;
  const eligible = group?.eligible_tasks;
  assert.ok(
    Number.isSafeInteger(eligible) && eligible >= 0 && eligible <= planned,
    `Invalid ${title} diagnostic eligible count`,
  );
  const scores = { metric_task_counts: {} };
  for (const [, metric] of [...metrics, ...optionalMetrics]) {
    const count = group[level]?.metric_task_counts?.[metric];
    const score = group[level]?.[metric];
    // Older comparisons carried only File Recall. Never fill extra QA metrics
    // from the original File table, which uses different Gold and aggregation.
    if (
      optionalMetrics.some(([, name]) => name === metric) &&
      score === undefined &&
      count === undefined
    )
      continue;
    assert.ok(
      Number.isSafeInteger(count) && count >= 0 && count <= eligible,
      `Invalid ${title} diagnostic scored count`,
    );
    assert.ok(
      count === 0
        ? score === null
        : Number.isFinite(score) && score >= 0 && score <= 1,
      `Invalid ${title} diagnostic score`,
    );
    scores[metric] = score;
    scores.metric_task_counts[metric] = count;
  }
  return { eligible_tasks: eligible, [level]: scores };
}

// Publication only. Select the contract by the Gold blob in the pinned
// harness, independently of the comparison artifact. The corpus hashes
// cover the sorted corpus ID arrays from #469 and #494.
const legacyAacrByGoldBlob = new Map([
  [
    "75716e913afe174f2600c2ceb02dc87fba185724",
    {
      id: "aacr7-entity-v2",
      gold: "8418693a3d87ac37c7776de7aca9bfe73668f15aee1721eade3ca1655bf5526b",
      corpora:
        "b349fbf68b382c7f27ae45511ae857117b14b5323f903a322163dd73b5a0e50f",
      scope: { run_queries: 7, semantic_queries: 6 },
      controls: ["Q09"],
    },
  ],
  [
    "fbef94b67713d55aa70e78a82022147481f18fdc",
    {
      id: "aacr-entity-v2",
      gold: "956bfadcb445a7c59bdde3bb65863f38fcb960450d2df6e067f6334585007b6e",
      corpora:
        "7b7de89adf7098bb2dffdac2e05b8a005918d6b17668f5281f2d136556a7f0b0",
      scope: { run_queries: 10, semantic_queries: 8 },
      controls: ["Q09", "Q213"],
    },
  ],
]);

function validateLegacyControls(row, expected) {
  const controls = [
    row.lookup_control,
    ...(row.additional_lookup_controls ?? []),
  ];
  assert.equal(controls.length, expected.length, "Wrong lookup control count");
  const scores = (value) => {
    const { file_recall_at_10, entity_recall_at_10 } = value ?? {};
    const valid = (n) => Number.isFinite(n) && n >= 0 && n <= 1;
    assert.ok(valid(file_recall_at_10), "Invalid control File Recall@10");
    assert.ok(
      entity_recall_at_10 === null || valid(entity_recall_at_10),
      "Invalid control Entity Recall@10",
    );
    return { file_recall_at_10, entity_recall_at_10 };
  };
  return expected.map((task_id, index) => {
    const control = controls[index];
    assert.equal(control?.task_id, task_id, "Wrong lookup control");
    return {
      task_id,
      baseline: scores(control.baseline),
      candidate: scores(control.candidate),
    };
  });
}

function legacyPilotNotes(result) {
  if (!result.aacr_scope) return "";
  const { run_queries, semantic_queries } = result.aacr_scope;
  const lines = [
    `${run_queries} queries run per mode. The semantic means cover ${semantic_queries} queries. Exact-lookup scores are reported separately.`,
    "",
    "#### Exact-lookup controls",
    "",
    "| Query | Mode | Baseline File Recall@10 | Candidate File Recall@10 | Baseline Entity Recall@10 | Candidate Entity Recall@10 |",
    "| --- | --- | ---: | ---: | ---: | ---: |",
  ];
  const percent = (n) => (n === null ? "N/A" : `${(n * 100).toFixed(2)}%`);
  for (const row of result.rows.filter((row) => row.suite === "aacr"))
    for (const { task_id, baseline, candidate } of row.controls) {
      const cells = [
        baseline.file_recall_at_10,
        candidate.file_recall_at_10,
        baseline.entity_recall_at_10,
        candidate.entity_recall_at_10,
      ];
      lines.push(
        `| ${task_id} | ${row.mode} | ${cells.map(percent).join(" | ")} |`,
      );
    }
  return lines.join("\n");
}

function comparisonSuites({ includesAacr, includesPdf }) {
  return [
    "sweqa",
    ...PILOT_NAMES,
    ...(includesAacr ? ["aacr"] : []),
    ...(includesPdf ? ["pdf"] : []),
  ];
}

// Identify the scoring rules from pinned files without loading harness code.
// #546 switched code to line coverage before the reviewed pilot labels landed.
const V2_SUITE_BLOB = "5d78048992cf88c13b3ac89fda2c16f37a45d5fb";
const UNREVIEWED_PILOT_CONFIG = "3863365b426299353de38d0426730e8c57159a9d";
const V2_QA_SCORING = { version: 2, entity_match: "contains" };
const V2_PILOT_QA_SCORING = {
  ...V2_QA_SCORING,
  range: "source_bytes",
  evidence_sets: "any_complete_set",
};

export function validateComparison(
  report,
  request,
  {
    harnessCommit,
    includesPdf = false,
    includesAacr = false,
    aacrGoldBlob,
    pilotConfigBlob,
    scoringVersion = report.qa_scoring?.version ??
      report.pilot_qa_scoring?.version,
  } = {},
) {
  const schemas = includesPdf
    ? [includesAacr ? 3 : COMPARISON_SCHEMA]
    : includesAacr
      ? [1, 2]
      : [1];
  assert.ok(
    schemas.includes(report.schema_version),
    "Unsupported comparison schema for the pinned benchmark workflow",
  );
  const hasControls = includesAacr && report.schema_version >= 2;
  let legacy;
  if (includesAacr) {
    const gold = report.pilot_qa_gold?.aacr;
    legacy = legacyAacrByGoldBlob.get(aacrGoldBlob);
    assert.ok(
      legacy && gold?.id === legacy.id && gold.sha256 === legacy.gold,
      "AACR Gold differs from the pinned benchmark harness",
    );
  }
  if (hasControls) assert.deepEqual(report.aacr_scope, legacy.scope);
  else assert.ok(!Object.hasOwn(report, "aacr_scope"), "Unexpected AACR scope");
  const pdfIdentity = includesPdf
    ? validatePdfIdentity(report.pdf_identity ?? {})
    : null;
  if (includesPdf) {
    assert.equal(
      pdfIdentity.profile,
      "small",
      "Automatic PR comments require the frozen small PDF profile",
    );
    assert.equal(
      pdfIdentity.model,
      PDF_MODEL,
      "Unexpected PDF embedding model",
    );
    assert.equal(
      pdfIdentity.model_identity?.kind,
      "local-artifacts",
      "PDF comparison requires verified local model artifacts",
    );
    assert.match(
      pdfIdentity.model_identity.sha256 ?? "",
      /^[a-f0-9]{64}$/,
      "Missing PDF model identity",
    );
  } else
    assert.equal(
      report.pdf_identity,
      undefined,
      "Unexpected PDF identity in legacy comparison",
    );
  if (report.preview !== undefined)
    assert.equal(report.preview, "full", "Unsupported comparison preview");
  assert.equal(
    report.kind,
    "retrieval-version-comparison",
    "Wrong report kind",
  );
  assert.equal(report.status, "success", "Incomplete version comparison");
  assert.match(
    report.harness_commit ?? "",
    /^[a-f0-9]{40}$/,
    "Missing harness identity",
  );
  if (harnessCommit !== undefined)
    assert.equal(
      report.harness_commit,
      harnessCommit,
      "Wrong benchmark harness",
    );
  assert.deepEqual(report.errors, [], "Comparison contains errors");
  for (const side of ["baseline", "candidate"]) {
    assert.ok(
      sameRepo(report[side]?.repository, request[side].repository),
      "Wrong report repository",
    );
    assert.equal(
      report[side]?.commit,
      request[side].commit,
      "Wrong report commit",
    );
  }
  const suites = comparisonSuites({ includesAacr, includesPdf });
  assert.ok(
    Array.isArray(report.rows) && report.rows.length === suites.length * 3,
    "Incomplete suite/mode coverage",
  );
  const qaScoring = scoringVersion === 2 ? V2_QA_SCORING : QA_SCORING;
  const pilotScoring =
    scoringVersion === 2
      ? V2_PILOT_QA_SCORING
      : pilotConfigBlob === UNREVIEWED_PILOT_CONFIG
        ? LEGACY_PILOT_QA_SCORING
        : PILOT_QA_SCORING;
  const hasQa =
    Object.hasOwn(report, "qa_scoring") ||
    report.rows.some(
      (row) =>
        row?.suite === "sweqa" &&
        (row.file_diagnostic || row.entity_diagnostic),
    );
  if (hasQa)
    assert.deepEqual(
      report.qa_scoring,
      qaScoring,
      "Unsupported QA scoring rules; rescore both versions",
    );
  const goldIdentities = report.pilot_qa_gold ?? {};
  if (includesPdf)
    for (const name of PILOT_NAMES)
      assert.ok(
        Object.hasOwn(goldIdentities, name),
        "Missing pilot Gold identity",
      );
  if (
    report.pilot_qa_gold !== undefined ||
    report.pilot_qa_scoring !== undefined
  ) {
    assert.deepEqual(
      report.pilot_qa_scoring,
      pilotScoring,
      "Unsupported pilot QA scoring rules",
    );
    assert.ok(
      Object.keys(goldIdentities).length,
      "Missing pilot Gold identity",
    );
  }
  const pilotQaGold = {};
  for (const [name, gold] of Object.entries(goldIdentities)) {
    if (!(includesAacr && name === "aacr")) {
      assert.ok(PILOT_NAMES.includes(name), "Unknown pilot Gold identity");
      const { suite, goldVersion, baseGoldVersion } = PILOT_SUITES[name];
      const version =
        pilotScoring === PILOT_QA_SCORING
          ? goldVersion
          : (baseGoldVersion ?? goldVersion);
      assert.equal(gold?.id, `${suite}-entity-v${version}`);
    }
    assert.match(
      gold?.sha256 ?? "",
      /^[a-f0-9]{64}$/,
      "Invalid pilot Gold checksum",
    );
    pilotQaGold[name] = { id: gold.id, sha256: gold.sha256 };
  }
  const rows = [];
  const checkCorpora = (suite, side, value) => {
    const ids = value.corpora.map(({ id }) => id).sort();
    const message = `${suite}/${side}: indexed corpus coverage differs from the frozen suite`;
    if (suite === "aacr")
      assert.equal(sha256(JSON.stringify(ids)), legacy.corpora, message);
    else assert.deepEqual(ids, expectedCorpusIds[suite], message);
  };
  const modelFor = (suite) =>
    suite === "sweqa" || suite === "aacr"
      ? "local/potion-code-16m-v2"
      : suite === "pdf"
        ? PDF_MODEL
        : PILOT_SUITES[suite].model;
  const indexCounts = {};
  if (report.index_counts !== undefined) {
    assert.ok(
      report.index_counts &&
        typeof report.index_counts === "object" &&
        !Array.isArray(report.index_counts),
      "Invalid indexed corpus counts",
    );
    for (const suite of suites) {
      const pair = report.index_counts[suite];
      assert.ok(
        pair && typeof pair === "object" && !Array.isArray(pair),
        "Missing indexed corpus comparison",
      );
      indexCounts[suite] = {};
      for (const side of ["baseline", "candidate"]) {
        const counts =
          pair[side] === null ? null : validateIndexCounts(pair[side]);
        if (counts) checkCorpora(suite, side, counts);
        indexCounts[suite][side] = counts;
      }
    }
  }
  const indexSettings = {};
  if (report.index_settings !== undefined) {
    assert.ok(
      report.index_settings &&
        typeof report.index_settings === "object" &&
        !Array.isArray(report.index_settings),
      "Invalid index settings",
    );
    for (const suite of suites) {
      const pair = report.index_settings[suite];
      assert.ok(
        pair && typeof pair === "object" && !Array.isArray(pair),
        "Missing index settings comparison",
      );
      indexSettings[suite] = {};
      for (const side of ["baseline", "candidate"]) {
        const settings =
          pair[side] === null ? null : validateIndexSettings(pair[side]);
        if (settings) {
          checkCorpora(suite, side, settings);
          const model = modelFor(suite);
          for (const corpus of settings.corpora)
            if (corpus.model !== null)
              assert.equal(corpus.model, model, "Unexpected indexed model");
        }
        indexSettings[suite][side] = settings;
      }
    }
  }
  for (const suite of suites) {
    const disputes = pilotDisputes(suite, pilotQaGold[suite]?.id);
    for (const mode of ["hybrid", "fts", "vector"]) {
      const matches = report.rows.filter(
        (row) => row?.suite === suite && row.mode === mode,
      );
      assert.equal(matches.length, 1, "Missing or duplicated suite/mode");
      const row = matches[0];
      const model = modelFor(suite);
      assert.equal(row.model, model, "Unexpected embedding model");
      const metrics = {};
      const hasPilotQa = Object.hasOwn(pilotQaGold, suite);
      for (const metric of suite === "pdf"
        ? PDF_METRICS
        : [
            ...QUALITY_METRICS,
            ...(hasPilotQa ? PILOT_FILE_RECALL_METRICS : []),
          ]) {
        const cell = row.metrics?.[metric];
        assert.ok(
          [cell?.baseline, cell?.candidate].every(
            (value) => Number.isFinite(value) && value >= 0 && value <= 1,
          ),
          "Invalid quality metric",
        );
        const delta = cell.candidate - cell.baseline;
        assert.ok(
          Number.isFinite(cell.delta) && Math.abs(delta - cell.delta) < 1e-9,
          "Incorrect comparison delta",
        );
        metrics[metric] = {
          baseline: cell.baseline,
          candidate: cell.candidate,
          delta,
        };
      }
      const validated = { suite, mode, model, metrics };
      if (suite === "pdf" && row.review_diagnostic !== undefined)
        validated.review_diagnostic = Object.fromEntries(
          ["baseline", "candidate"].map((side) => [
            side,
            validatePdfReview(
              row.review_diagnostic?.[side],
              pdfIdentity.profile,
              metrics.page_recall_at_10[side],
            ),
          ]),
        );
      if (hasControls && suite === "aacr")
        validated.controls = validateLegacyControls(row, legacy.controls);
      else
        assert.ok(
          !Object.hasOwn(row, "lookup_control") &&
            !Object.hasOwn(row, "additional_lookup_controls"),
          "Unexpected lookup controls",
        );
      if (suite === "sweqa")
        for (const [level, config] of Object.entries(QA_DIAGNOSTICS)) {
          const field = `${level}_diagnostic`;
          if (row[field] === undefined) continue;
          validated[field] = {
            baseline: validateDiagnostic(row[field]?.baseline, level, config),
            candidate: validateDiagnostic(row[field]?.candidate, level, config),
          };
        }
      if (hasPilotQa) {
        const diagnostic = row.entity_diagnostic;
        const planned =
          suite === "aacr"
            ? legacy.scope.semantic_queries
            : PILOT_SUITES[suite].taskCount;
        assert.ok(diagnostic, "Missing pilot Entity diagnostic");
        if (disputes?.excluded.length)
          for (const side of ["baseline", "candidate"])
            assert.equal(
              diagnostic[side]?.eligible_tasks,
              disputes.eligible,
              `Reviewed ${PILOT_SUITES[suite].report.comparison} scores require ${disputes.eligible} undisputed questions`,
            );
        if (suite === "aacr")
          assert.ok(
            diagnostic.baseline && diagnostic.candidate,
            "Missing AACR Entity diagnostic",
          );
        validated.entity_diagnostic = {
          baseline: validateDiagnostic(
            diagnostic.baseline,
            "entity",
            QA_DIAGNOSTICS.entity,
            planned,
          ),
          candidate: validateDiagnostic(
            diagnostic.candidate,
            "entity",
            QA_DIAGNOSTICS.entity,
            planned,
          ),
        };
      }
      rows.push(validated);
    }
  }
  if (includesPdf)
    assert.ok(
      [0, 3].includes(rows.filter((row) => row.review_diagnostic).length),
      "Incomplete PDF review diagnostics",
    );
  // Whitelist data passed to the trusted renderer; artifact Markdown and URLs
  // are never published, interpreted as code, or used to choose the target PR.
  return {
    schema_version: report.schema_version,
    ...(hasControls ? { aacr_scope: { ...legacy.scope } } : {}),
    ...(report.preview === "full" ? { preview: "full" } : {}),
    ...(hasQa ? { qa_scoring: { ...qaScoring } } : {}),
    ...(Object.keys(pilotQaGold).length
      ? {
          pilot_qa_gold: pilotQaGold,
          pilot_qa_scoring: { ...pilotScoring },
        }
      : {}),
    kind: report.kind,
    status: "success",
    baseline: {
      repository: request.baseline.repository,
      commit: request.baseline.commit,
    },
    candidate: {
      repository: request.candidate.repository,
      commit: request.candidate.commit,
    },
    harness_commit: report.harness_commit,
    ...(includesPdf ? { pdf_identity: pdfIdentity } : {}),
    ...(report.index_counts === undefined ? {} : { index_counts: indexCounts }),
    ...(report.index_settings === undefined
      ? {}
      : { index_settings: indexSettings }),
    rows,
    errors: [],
  };
}

export function commentBody({
  run,
  request,
  report,
  serverUrl,
  repository,
  traceArtifactId,
  comparisonVersion,
}) {
  const runUrl = `${serverUrl}/${repository}/actions/runs/${run.id}/attempts/${run.run_attempt}`;
  let result;
  if (run.conclusion === "success" && comparisonVersion) {
    try {
      result = validateComparison(report, request, comparisonVersion);
    } catch {
      /* Missing or invalid artifacts remain incomplete. */
    }
  }
  const body = [marker, versionMarker(run), "## ZG Retrieval Benchmark", ""];
  if (result) {
    body.push(
      markdownVersionComparison(
        { ...result, server_url: serverUrl, run_url: runUrl },
        {
          legacyPilots: comparisonVersion.includesAacr
            ? [["aacr", "AACR traces", legacyPilotNotes(result)]]
            : [],
          traceUrl: positiveInteger(traceArtifactId)
            ? `${serverUrl}/${repository}/actions/runs/${run.id}/artifacts/${traceArtifactId}`
            : undefined,
        },
      ),
    );
  } else {
    const version = (side) => {
      const { repository: repo, commit } = request[side];
      return `[${repo}@${commit}](${serverUrl}/${repo}/commit/${commit})`;
    };
    body.push(
      "### ❌ Failed / incomplete",
      "",
      `Base: ${version("baseline")}`,
      "",
      `Head: ${version("candidate")}`,
      "",
      `Source workflow conclusion: **${["success", "failure", "timed_out", "action_required", "startup_failure", "stale", "neutral", "skipped"].includes(run.conclusion) ? run.conclusion : "incomplete"}**.`,
      "",
      "No complete validated comparison is available. Missing or invalid results are not zero scores.",
      "",
      `[View run and artifacts](${runUrl})`,
    );
  }
  body.push(
    "",
    "Embedding: local. e2e: skipped. This comment is updated by automatic PR Retrieval runs.",
  );
  return body.join("\n");
}

async function readJson(path) {
  try {
    const info = await lstat(path);
    if (!info.isFile() || info.size > 256 * 1024) return null;
    return JSON.parse(await readFile(path, "utf8"));
  } catch {
    return null;
  }
}

async function readComparisonVersion(github, repo, run) {
  const path = ".github/workflows/retrieval-only.yml";
  const workflowPrefix = `${repo.owner}/${repo.repo}/${path}@`.toLowerCase();
  const commits = new Set(
    (run.referenced_workflows ?? [])
      .filter(({ path }) => path?.toLowerCase().startsWith(workflowPrefix))
      .map(({ sha }) => sha),
  );
  const [harnessCommit] = commits;
  assert.equal(commits.size, 1, "Ambiguous benchmark harness");
  assert.match(
    harnessCommit ?? "",
    /^[a-f0-9]{40}$/,
    "Missing benchmark harness",
  );
  const { data: file } = await github.rest.repos.getContent({
    ...repo,
    ref: harnessCommit,
    path,
  });
  assert.ok(
    file.type === "file" &&
      file.encoding === "base64" &&
      file.size <= 256 * 1024,
    "Invalid benchmark workflow file",
  );
  // The pinned workflow is data. Read its job IDs and results dependencies
  // with the runner's standard YAML parser, without loading any harness code.
  const [jobs, needs] = JSON.parse(
    execFileSync(
      "ruby",
      [
        "-ryaml",
        "-rjson",
        "-e",
        'jobs = YAML.safe_load(STDIN.read).fetch("jobs"); puts JSON.generate([jobs.keys, jobs.fetch("results").fetch("needs")])',
      ],
      {
        input: Buffer.from(file.content, "base64"),
        stdio: "pipe",
        timeout: 5000,
      },
    ),
  );
  const includesPdf = jobs.includes("pdf");
  const includesAacr = jobs.includes("aacr");
  const expected = comparisonSuites({ includesAacr, includesPdf });
  assert.ok(
    expected.every((suite) => jobs.includes(suite)),
    "Missing suite job",
  );
  const setupJobs = ["authorize", "quality-contract", "package-candidate"];
  assert.deepEqual(
    needs.filter((job) => !setupJobs.includes(job)).sort(),
    expected.sort(),
    "Unsupported benchmark suite dependencies",
  );
  async function pinnedBlob(path) {
    const { data } = await github.rest.repos.getContent({
      ...repo,
      ref: harnessCommit,
      path: `benchmarks/zg-retrieval/${path}`,
    });
    assert.equal(data.type, "file", "Invalid benchmark file");
    assert.match(data.sha ?? "", /^[a-f0-9]{40}$/, "Missing blob identity");
    return data.sha;
  }
  const v2 = (await pinnedBlob("core/suite.mjs")) === V2_SUITE_BLOB;
  const version = {
    harnessCommit,
    includesPdf,
    includesAacr,
    scoringVersion: v2 ? 2 : QA_SCORING.version,
  };
  if (!v2) version.pilotConfigBlob = await pinnedBlob("expansion/config.mjs");
  if (includesAacr)
    version.aacrGoldBlob = await pinnedBlob("expansion/gold/aacr.json");
  return version;
}

export async function publish({ github, context, core, directory }) {
  assert.equal(
    context.eventName,
    "workflow_run",
    "Only workflow_run can publish automatic results",
  );
  const source = context.payload.workflow_run;
  assert.ok(positiveInteger(source?.id), "Invalid workflow run ID");
  const { data: run } = await github.rest.actions.getWorkflowRun({
    ...context.repo,
    run_id: source.id,
  });
  const { data: workflow } = await github.rest.actions.getWorkflow({
    ...context.repo,
    workflow_id: "retrieval-pr.yml",
  });
  const repository = `${context.repo.owner}/${context.repo.repo}`;
  assert.equal(run.id, source.id, "Wrong workflow run");
  assert.equal(run.workflow_id, workflow.id, "Wrong source workflow");
  assert.equal(
    run.path,
    ".github/workflows/retrieval-pr.yml",
    "Wrong workflow path",
  );
  assert.ok(
    sameRepo(run.repository?.full_name, repository),
    "Wrong run repository",
  );
  assert.equal(
    run.event,
    "pull_request",
    "Only automatic PR runs publish comments",
  );
  assert.ok(positiveInteger(run.run_attempt), "Invalid workflow attempt");
  if (
    run.status !== "completed" ||
    run.conclusion === "cancelled" ||
    run.run_attempt !== source.run_attempt
  ) {
    core.info("Skipping cancelled, superseded or unfinished run.");
    return;
  }
  const request = await readJson(join(directory, "context/request.json"));
  assert.ok(request, "Missing PR context artifact; no PR comment was changed");
  validateRequest(request, run, repository);
  const getPr = async () =>
    (
      await github.rest.pulls.get({
        ...context.repo,
        pull_number: request.pr_number,
      })
    ).data;
  if (!currentRequest(await getPr(), request)) {
    core.info("Skipping results for a closed PR or outdated base/head.");
    return;
  }
  const comments = await github.paginate(github.rest.issues.listComments, {
    ...context.repo,
    issue_number: request.pr_number,
    per_page: 100,
  });
  const previous = comments.find(
    (comment) =>
      comment.user?.login === "github-actions[bot]" &&
      comment.body?.startsWith(marker),
  );
  const version = /<!-- zg-retrieval-run:(\d+):(\d+) -->/.exec(
    previous?.body ?? "",
  );
  if (
    version &&
    (Number(version[1]) > run.id ||
      (Number(version[1]) === run.id && Number(version[2]) > run.run_attempt))
  ) {
    core.info("A newer run already published this PR's results.");
    return;
  }
  const report = await readJson(join(directory, "comparison/summary.json"));
  let traceArtifactId, comparisonVersion;
  if (run.conclusion === "success") {
    if (report) {
      try {
        comparisonVersion = await readComparisonVersion(
          github,
          context.repo,
          run,
        );
      } catch (error) {
        // Only a verified contract mismatch should turn the comment incomplete.
        if (!(error instanceof assert.AssertionError)) throw error;
        core.info(
          "The source workflow does not match a supported benchmark contract.",
        );
      }
    }
    try {
      const artifacts = await github.paginate(
        github.rest.actions.listWorkflowRunArtifacts,
        { ...context.repo, run_id: run.id, per_page: 100 },
      );
      // Build the URL from GitHub metadata, never artifact-provided Markdown or URLs.
      traceArtifactId = artifacts.find(
        (artifact) =>
          artifact.name === "retrieval-trace.html" &&
          artifact.expired === false &&
          positiveInteger(artifact.id) &&
          artifact.workflow_run?.id === run.id &&
          artifact.workflow_run?.head_sha === run.head_sha,
      )?.id;
    } catch {
      core.info(
        "Stage trace artifact unavailable; omitting its download link.",
      );
    }
  }
  const body = commentBody({
    run,
    request,
    report,
    serverUrl: context.serverUrl,
    repository,
    traceArtifactId,
    comparisonVersion,
  });
  // Recheck after reading artifacts/comments so a push during publication
  // cannot knowingly replace the current PR's result with an older version.
  if (!currentRequest(await getPr(), request)) {
    core.info("PR changed before publication; leaving its comment unchanged.");
    return;
  }
  if (previous)
    await github.rest.issues.updateComment({
      ...context.repo,
      comment_id: previous.id,
      body,
    });
  else
    await github.rest.issues.createComment({
      ...context.repo,
      issue_number: request.pr_number,
      body,
    });
  await core.summary.addRaw(body).write();
}
