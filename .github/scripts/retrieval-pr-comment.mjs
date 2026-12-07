import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { lstat, readFile } from "node:fs/promises";
import { join } from "node:path";
import {
  QA_DIAGNOSTICS,
  markdownVersionComparison,
  validateQ09Scores,
} from "../../benchmarks/zg-retrieval/expansion/compare.mjs";
import { QUALITY_METRICS } from "../../benchmarks/zg-retrieval/reports/ci.mjs";
import { QA_SCORING } from "../../benchmarks/zg-retrieval/core/suite.mjs";
import {
  SOURCE_LOCK_MAP,
  sourceLockPath,
} from "../../benchmarks/zg-retrieval/core/source-locks.mjs";
import { validateIndexCounts } from "../../benchmarks/zg-retrieval/core/index-counts.mjs";
import { validateIndexSettings } from "../../benchmarks/zg-retrieval/core/index-settings.mjs";
import { pilotCorpusIds } from "../../benchmarks/zg-retrieval/expansion/datasets.mjs";
import {
  PILOT_FILE_RECALL_METRICS,
  PILOT_NAMES,
  PILOT_QA_SCORING,
  PILOT_SUITES,
} from "../../benchmarks/zg-retrieval/expansion/config.mjs";

const legacyPilots = ["beir", "duretrieval", "quarry"];
const retrievalRoot = "benchmarks/zg-retrieval/";
// Older harnesses predate the shared source lock mapping.
const legacySourceLockMap = {
  schema_version: 1,
  locks: {
    sweqa: "data/source.lock.json",
    beir: "expansion/data/beir20.json",
    duretrieval: "expansion/data/duretrieval10.json",
    quarry: "expansion/data/quarry20.json",
    aacr: "expansion/data/aacr.json",
  },
};

const marker = "<!-- zg-retrieval-pr -->";
const versionMarker = (run) =>
  `<!-- zg-retrieval-run:${run.id}:${run.run_attempt} -->`;
const sameRepo = (left, right) =>
  typeof left === "string" &&
  typeof right === "string" &&
  left.toLowerCase() === right.toLowerCase();
const positiveInteger = (value) => Number.isSafeInteger(value) && value > 0;

function repositoryCorpusIds(repositories, name) {
  assert.ok(
    Array.isArray(repositories) && repositories.length > 0,
    `Missing ${name} source repositories`,
  );
  return repositories.map((repo) => {
    assert.match(
      repo?.repository ?? "",
      /^[\w.-]+\/[\w.-]+$/,
      `Invalid ${name} repository`,
    );
    assert.match(
      repo?.commit ?? "",
      /^[a-f0-9]{40}$/,
      `Invalid ${name} source commit`,
    );
    return `${repo.repository}@${repo.commit}`;
  });
}

function taskIds(tasks, idField, name) {
  assert.ok(
    Array.isArray(tasks) && tasks.length > 0,
    `Missing ${name} queries`,
  );
  const ids = new Set();
  for (const task of tasks) {
    const id = task?.[idField];
    assert.ok(
      typeof id === "string" && id && !ids.has(id),
      `Invalid ${name} query ID`,
    );
    ids.add(id);
  }
  return ids;
}

export function validateComparisonLock(name, lock) {
  assert.ok(
    name === "sweqa" || Object.hasOwn(PILOT_SUITES, name),
    "Unknown benchmark suite",
  );
  assert.equal(lock?.schema_version, 1, `Unsupported ${name} source lock`);
  const { suite, repositories, tasks } = lock;
  if (name !== "sweqa") {
    const validSuite =
      name === "aacr"
        ? ["aacr7", "aacr"].includes(suite)
        : typeof suite === "string" && new RegExp(`^${name}\\d*$`).test(suite);
    assert.ok(validSuite, `Unsupported ${name} suite ID`);
  }

  let count;
  if (name === "beir") {
    assert.ok(
      Array.isArray(lock.datasets) && lock.datasets.length > 0,
      "Missing BEIR datasets",
    );
    count = 0;
    for (const dataset of lock.datasets) {
      assert.match(
        dataset?.id ?? "",
        /^[a-z0-9][a-z0-9-]*$/,
        "Invalid BEIR dataset ID",
      );
      count += taskIds(dataset.tasks, "id", "BEIR").size;
    }
  } else {
    count = taskIds(tasks, name === "sweqa" ? "task_id" : "id", name).size;
  }

  const corpusIds =
    name === "aacr" || name === "sweqa"
      ? repositoryCorpusIds(repositories, name)
      : pilotCorpusIds({ name, lock });
  const uniqueCorpora = new Set(corpusIds);
  assert.equal(
    uniqueCorpora.size,
    corpusIds.length,
    `Duplicate ${name} corpus`,
  );

  if (name === "aacr" || name === "sweqa") {
    const revisionField = name === "aacr" ? "revision" : "repository_commit";
    for (const task of tasks)
      assert.ok(
        uniqueCorpora.has(`${task.repository}@${task[revisionField]}`),
        `${name} query refers to an unknown corpus`,
      );
  }

  const contract = { corpusIds: corpusIds.sort(), queryCount: count };
  if (name === "sweqa") return contract;
  contract.goldId = `${suite}-entity-v${PILOT_SUITES[name].goldVersion}`;
  if (name !== "aacr") return contract;

  assert.ok(
    count > 1 && tasks.some(({ id }) => id === "Q09"),
    "Missing AACR queries or Q09 lookup control",
  );
  for (const task of tasks)
    assert.equal(
      task.evaluation_role ?? "semantic",
      task.id === "Q09" ? "lookup_control" : "semantic",
      "Invalid AACR query role",
    );
  contract.scope = { run_queries: count, semantic_queries: count - 1 };
  return contract;
}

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
  planned,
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

export function validateComparison(
  report,
  request,
  { harnessCommit, suiteContracts, hasLockMap },
) {
  const aacr = suiteContracts.aacr;
  const includesAacr = aacr !== undefined;
  assert.ok(
    [1, 2].includes(report.schema_version),
    "Unsupported comparison schema",
  );
  const hasControl = report.schema_version === 2;
  if (hasControl) {
    assert.ok(includesAacr, "Comparison schema 2 requires AACR");
    assert.deepEqual(
      report.aacr_scope,
      aacr.scope,
      "Invalid AACR query counts",
    );
  } else {
    assert.ok(
      !Object.hasOwn(report, "aacr_scope"),
      "aacr_scope requires comparison schema 2",
    );
  }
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
  const pilots = includesAacr ? PILOT_NAMES : legacyPilots;
  const suites = ["sweqa", ...pilots];
  assert.ok(
    Array.isArray(report.rows) && report.rows.length === suites.length * 3,
    "Incomplete suite/mode coverage",
  );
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
      QA_SCORING,
      "Unsupported QA scoring rules; rescore both versions",
    );
  const goldIdentities = report.pilot_qa_gold ?? {};
  if (includesAacr)
    assert.ok(
      Object.hasOwn(goldIdentities, "aacr"),
      "Missing AACR Gold identity",
    );
  if (
    report.pilot_qa_gold !== undefined ||
    report.pilot_qa_scoring !== undefined
  ) {
    assert.deepEqual(
      report.pilot_qa_scoring,
      PILOT_QA_SCORING,
      "Unsupported pilot QA scoring rules",
    );
    assert.ok(
      Object.keys(goldIdentities).length,
      "Missing pilot Gold identity",
    );
  }
  const pilotQaGold = {};
  for (const [name, gold] of Object.entries(goldIdentities)) {
    assert.ok(pilots.includes(name), "Unknown pilot Gold identity");
    assert.equal(gold?.id, suiteContracts[name].goldId);
    assert.match(
      gold?.sha256 ?? "",
      /^[a-f0-9]{64}$/,
      "Invalid pilot Gold checksum",
    );
    pilotQaGold[name] = { id: gold.id, sha256: gold.sha256 };
  }
  const rows = [];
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
        if (counts)
          assert.deepEqual(
            counts.corpora.map(({ id }) => id).sort(),
            suiteContracts[suite].corpusIds,
            `${suite}/${side}: indexed corpus coverage differs from the frozen suite`,
          );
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
          assert.deepEqual(
            settings.corpora.map(({ id }) => id).sort(),
            suiteContracts[suite].corpusIds,
            `${suite}/${side}: index settings coverage differs from the frozen suite`,
          );
          const model =
            suite === "sweqa"
              ? "local/potion-code-16m-v2"
              : PILOT_SUITES[suite].model;
          for (const corpus of settings.corpora)
            if (corpus.model !== null)
              assert.equal(corpus.model, model, "Unexpected indexed model");
        }
        indexSettings[suite][side] = settings;
      }
    }
  }
  for (const suite of suites) {
    if (hasControl || hasLockMap)
      for (const side of ["baseline", "candidate"])
        assert.ok(
          indexCounts[suite]?.[side] || indexSettings[suite]?.[side],
          `${suite}/${side}: missing indexed corpus evidence`,
        );
    for (const mode of ["hybrid", "fts", "vector"]) {
      const matches = report.rows.filter(
        (row) => row?.suite === suite && row.mode === mode,
      );
      assert.equal(matches.length, 1, "Missing or duplicated suite/mode");
      const row = matches[0];
      const model =
        suite === "sweqa"
          ? "local/potion-code-16m-v2"
          : PILOT_SUITES[suite].model;
      assert.equal(row.model, model, "Unexpected embedding model");
      const metrics = {};
      const hasPilotQa = Object.hasOwn(pilotQaGold, suite);
      for (const metric of [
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
      if (hasControl && suite === "aacr") {
        assert.equal(
          row.lookup_control?.task_id,
          "Q09",
          "Missing Q09 lookup control",
        );
        validated.lookup_control = {
          task_id: "Q09",
          baseline: validateQ09Scores(row.lookup_control.baseline),
          candidate: validateQ09Scores(row.lookup_control.candidate),
        };
      } else {
        assert.ok(
          !Object.hasOwn(row, "lookup_control"),
          "lookup_control requires a schema 2 AACR row",
        );
      }
      if (suite === "sweqa")
        for (const [level, config] of Object.entries(QA_DIAGNOSTICS)) {
          const field = `${level}_diagnostic`;
          if (row[field] === undefined) continue;
          const planned = suiteContracts.sweqa.queryCount;
          validated[field] = {
            baseline: validateDiagnostic(
              row[field]?.baseline,
              level,
              config,
              planned,
            ),
            candidate: validateDiagnostic(
              row[field]?.candidate,
              level,
              config,
              planned,
            ),
          };
        }
      if (hasPilotQa) {
        const diagnostic = row.entity_diagnostic;
        const planned =
          suite === "aacr"
            ? aacr.scope.semantic_queries
            : suiteContracts[suite].queryCount;
        assert.ok(diagnostic, "Missing pilot Entity diagnostic");
        if (suite === "aacr")
          assert.ok(
            diagnostic.baseline != null && diagnostic.candidate != null,
            `Missing AACR ${mode} Entity diagnostic for baseline or candidate`,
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
  // Whitelist data passed to the trusted renderer; artifact Markdown and URLs
  // are never published, interpreted as code, or used to choose the target PR.
  return {
    schema_version: report.schema_version,
    ...(hasControl ? { aacr_scope: { ...report.aacr_scope } } : {}),
    ...(report.preview === "full" ? { preview: "full" } : {}),
    ...(hasQa ? { qa_scoring: { ...QA_SCORING } } : {}),
    ...(Object.keys(pilotQaGold).length
      ? {
          pilot_qa_gold: pilotQaGold,
          pilot_qa_scoring: { ...PILOT_QA_SCORING },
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

async function readHarnessFile(github, repo, ref, path) {
  const { data: file } = await github.rest.repos.getContent({
    ...repo,
    ref,
    path,
  });
  assert.ok(
    file.type === "file" &&
      file.encoding === "base64" &&
      file.size <= 256 * 1024 &&
      typeof file.content === "string",
    `Invalid benchmark harness file: ${path}`,
  );
  return Buffer.from(file.content, "base64");
}

async function pinnedLockReader(github, repo, ref) {
  const git = github.rest.git;
  const { data: commit } = await git.getCommit({ ...repo, commit_sha: ref });
  const trees = new Map();
  function getTree(sha) {
    if (!trees.has(sha)) {
      trees.set(
        sha,
        git.getTree({ ...repo, tree_sha: sha }).then(({ data }) => {
          assert.ok(!data.truncated, "Truncated benchmark harness tree");
          return data.tree;
        }),
      );
    }
    return trees.get(sha);
  }
  // Contents API reads can follow symlinks. Resolve Git tree entries before reading blobs.
  return async (path) => {
    const parts = path.split("/");
    const file = parts.pop();
    let treeSha = commit.tree.sha;
    for (const part of parts) {
      const entry = (await getTree(treeSha)).find(({ path }) => path === part);
      if (!entry) return undefined;
      assert.equal(
        entry.mode,
        "040000",
        `Invalid harness directory for ${path}`,
      );
      treeSha = entry.sha;
    }
    const entry = (await getTree(treeSha)).find(({ path }) => path === file);
    if (!entry) return undefined;
    assert.ok(
      (entry.mode === "100644" || entry.mode === "100755") &&
        entry.size <= 256 * 1024,
      `Invalid benchmark harness file: ${path}`,
    );
    const { data: blob } = await git.getBlob({ ...repo, file_sha: entry.sha });
    assert.ok(
      blob.encoding === "base64" && typeof blob.content === "string",
      `Invalid benchmark harness blob: ${path}`,
    );
    return Buffer.from(blob.content, "base64");
  };
}

function parseHarnessJson(bytes, label) {
  try {
    return JSON.parse(bytes);
  } catch (error) {
    if (error instanceof SyntaxError) assert.fail(`Invalid ${label} JSON`);
    throw error;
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
  const workflow = await readHarnessFile(github, repo, harnessCommit, path);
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
        input: workflow,
        stdio: "pipe",
        timeout: 5000,
      },
    ),
  );
  const includesAacr = jobs.includes("aacr");
  const expected = ["sweqa", ...(includesAacr ? PILOT_NAMES : legacyPilots)];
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
  const readLock = await pinnedLockReader(github, repo, harnessCommit);
  const mapBytes = await readLock(retrievalRoot + SOURCE_LOCK_MAP);
  const lockMap =
    mapBytes === undefined
      ? legacySourceLockMap
      : parseHarnessJson(mapBytes, "suite lock mapping");
  const lockPaths = expected.map((name) => [
    name,
    retrievalRoot + sourceLockPath(lockMap, name),
  ]);
  const suiteContracts = Object.fromEntries(
    await Promise.all(
      lockPaths.map(async ([name, path]) => {
        const bytes = await readLock(path);
        assert.ok(bytes, `Missing ${name} source lock at the harness commit`);
        const lock = parseHarnessJson(bytes, `${name} source lock`);
        return [name, validateComparisonLock(name, lock)];
      }),
    ),
  );
  return { harnessCommit, suiteContracts, hasLockMap: mapBytes !== undefined };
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
          `The source workflow does not match a supported benchmark contract: ${error.message.split("\n")[0]}`,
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
