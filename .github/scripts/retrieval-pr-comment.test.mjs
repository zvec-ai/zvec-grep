import assert from "node:assert/strict";
import {
  cp,
  mkdtemp,
  mkdir,
  readFile,
  realpath,
  rename,
  rm,
  symlink,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { spawnSync } from "node:child_process";
import test from "node:test";
import {
  publish,
  validateComparisonLock,
  validateComparison as validatePublishedComparison,
} from "./retrieval-pr-comment.mjs";
import { QA_SCORING } from "../../benchmarks/zg-retrieval/core/suite.mjs";
import {
  MAX_SOURCE_LOCK_BYTES,
  SOURCE_LOCK_MAP,
  sourceLockPath,
} from "../../benchmarks/zg-retrieval/core/source-locks.mjs";
import { summarizeIndexCounts } from "../../benchmarks/zg-retrieval/core/index-counts.mjs";
import { summarizeIndexSettings } from "../../benchmarks/zg-retrieval/core/index-settings.mjs";
import { pilotCorpusIds } from "../../benchmarks/zg-retrieval/expansion/datasets.mjs";
import {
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
const workflow = await readFile(
  new URL("../workflows/retrieval-only.yml", import.meta.url),
  "utf8",
);
const models = {
  sweqa: "local/potion-code-16m-v2",
  ...Object.fromEntries(
    Object.entries(PILOT_SUITES).map(([name, config]) => [name, config.model]),
  ),
};
const aacrScope = {
  run_queries: PILOT_SUITES.aacr.taskCount,
  semantic_queries: PILOT_SUITES.aacr.taskCount - 1,
};
const readTrustedJson = async (path) =>
  JSON.parse(await readFile(new URL(path, import.meta.url), "utf8"));
const workflowPath = ".github/workflows/retrieval-only.yml";
const retrievalRoot = "benchmarks/zg-retrieval/";
const mapPath = retrievalRoot + SOURCE_LOCK_MAP;
const sourceLockMap = await readTrustedJson(`../../${mapPath}`);
const sourceLockPaths = Object.fromEntries(
  Object.keys(models).map((name) => [
    name,
    retrievalRoot + sourceLockPath(sourceLockMap, name),
  ]),
);
const sourceLocks = Object.fromEntries(
  await Promise.all(
    Object.entries(sourceLockPaths).map(async ([name, path]) => [
      name,
      await readTrustedJson(`../../${path}`),
    ]),
  ),
);
const comparisonContracts = (locks) =>
  Object.fromEntries(
    Object.entries(locks).map(([name, lock]) => [
      name,
      validateComparisonLock(name, lock),
    ]),
  );
const suiteContracts = comparisonContracts(sourceLocks);
const aacrLock = sourceLocks.aacr;
const validateComparison = (value, context) =>
  validatePublishedComparison(value, context, { suiteContracts });
const corpusIds = {
  sweqa: sourceLocks.sweqa.repositories.map(
    ({ repository, commit }) => `${repository}@${commit}`,
  ),
  ...Object.fromEntries(
    Object.keys(PILOT_SUITES).map((name) => [
      name,
      pilotCorpusIds({ name, lock: sourceLocks[name] }),
    ]),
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

function entityDiagnostic(eligibleTasks) {
  return {
    eligible_tasks: eligibleTasks,
    entity: {
      ...Object.fromEntries(QA_ENTITY_METRICS.map(([, key]) => [key, 0.25])),
      metric_task_counts: Object.fromEntries(
        QA_ENTITY_METRICS.map(([, key]) => [key, eligibleTasks]),
      ),
    },
  };
}

function addPilotQa(payload, name, eligibleTasks = 1) {
  const { suite, goldVersion } = PILOT_SUITES[name];
  payload.pilot_qa_gold[name] = {
    id: `${suite}-entity-v${goldVersion}`,
    sha256: "a".repeat(64),
  };
  for (const row of payload.rows.filter((row) => row.suite === name)) {
    for (const key of PILOT_FILE_RECALL_METRICS)
      row.metrics[key] = { baseline: 0.25, candidate: 0.25, delta: 0 };
    row.entity_diagnostic = {
      baseline: entityDiagnostic(eligibleTasks),
      candidate: entityDiagnostic(eligibleTasks),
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
addPilotQa(report, "aacr", aacrScope.semantic_queries);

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
  x.harnessFiles = new Map();
  x.harnessLinks = new Set();
  x.sourceLocks = { ...sourceLocks };
  function harnessFiles() {
    const files = new Map();
    for (const [name, lock] of Object.entries(x.sourceLocks))
      files.set(sourceLockPaths[name], JSON.stringify(lock));
    if (x.lockMap !== undefined) files.set(mapPath, JSON.stringify(x.lockMap));
    for (const [path, content] of x.harnessFiles) files.set(path, content);
    return files;
  }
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
        async getContent({ path, ...source }) {
          calls.push(["harness-file", path]);
          assert.deepEqual(source, {
            ...context.repo,
            ref: run.referenced_workflows[0].sha,
          });
          assert.equal(path, workflowPath);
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
      git: {
        async getCommit({ commit_sha, ...repo }) {
          assert.deepEqual(repo, context.repo);
          assert.equal(commit_sha, run.referenced_workflows[0].sha);
          return { data: { tree: { sha: "" } } };
        },
        async getTree({ tree_sha: prefix, ...repo }) {
          assert.deepEqual(repo, context.repo);
          const entries = new Map();
          for (const [file, content] of harnessFiles()) {
            if (!file.startsWith(prefix)) continue;
            const [path, child] = file.slice(prefix.length).split("/");
            if (child) {
              const sha = prefix + path + "/";
              entries.set(path, {
                path,
                sha,
                mode: x.harnessLinks.has(sha) ? "120000" : "040000",
              });
            } else {
              entries.set(path, {
                path,
                sha: file,
                mode: x.harnessLinks.has(file) ? "120000" : "100644",
                size: Buffer.byteLength(content),
              });
            }
          }
          return { data: { tree: [...entries.values()], truncated: false } };
        },
        async getBlob({ file_sha: path, ...repo }) {
          assert.deepEqual(repo, context.repo);
          calls.push(["harness-file", path]);
          const content = Buffer.from(harnessFiles().get(path));
          return {
            data: { encoding: "base64", content: content.toString("base64") },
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
    [
      ...input.body.matchAll(
        /^### (SWE-QA20|BEIR|DuRetrieval|Quarry|AACR traces)$/gm,
      ),
    ].map((match) => match[1]),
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

test("a five-suite report without AACR Gold publishes as incomplete", async (t) => {
  const x = await fixture(t);
  const invalid = structuredClone(report);
  addPilotQa(invalid, "quarry");
  assert.equal(validateComparison(invalid, request).status, "success");
  delete invalid.pilot_qa_gold.aacr;
  assert.throws(
    () => validateComparison(invalid, request),
    /Missing AACR Gold identity/,
  );
  await x.write("comparison/summary.json", invalid);
  await publish(x);
  const { body } = x.messages()[0][1];
  assert.match(body, /Failed \/ incomplete/);
  assert.doesNotMatch(body, /✅ Complete|\| (fts|vector|hybrid) \| Entity \|/);
});

function fourSuiteReport() {
  const result = structuredClone(report);
  result.rows = result.rows.filter(({ suite }) => suite !== "aacr");
  delete result.pilot_qa_gold.aacr;
  for (const name of ["beir", "duretrieval", "quarry"])
    addPilotQa(result, name);
  return result;
}

test("a valid legacy run publishes a complete four-suite comparison", async (t) => {
  const x = await fixture(t);
  x.workflow = `jobs:
  sweqa: {}
  beir: {}
  duretrieval: {}
  quarry: {}
  results:
    needs: [authorize, quality-contract, package-candidate, sweqa, beir, duretrieval, quarry]
`;
  const legacy = fourSuiteReport();
  assert.equal(legacy.rows.length, 12);
  await x.write("comparison/summary.json", legacy);
  await publish(x);
  const { body } = x.messages()[0][1];
  assert.match(body, /✅ Complete/);
  assert.equal((body.match(/^### /gm) ?? []).length, 4);
  assert.doesNotMatch(body, /### AACR|Failed \/ incomplete/);
  const paths = x.calls
    .filter(([type]) => type === "harness-file")
    .map(([, path]) => path);
  assert.deepEqual(
    paths.sort(),
    [
      workflowPath,
      sourceLockPaths.sweqa,
      sourceLockPaths.beir,
      sourceLockPaths.duretrieval,
      sourceLockPaths.quarry,
    ].sort(),
  );
});

test("the runner and publisher follow a renamed BEIR lock while its old file remains", async (t) => {
  const x = await fixture(t);
  const harness = join(x.directory, "harness");
  await cp(new URL(`../../${retrievalRoot}`, import.meta.url), harness, {
    recursive: true,
  });
  const oldPath = sourceLockMap.locks.beir;
  const newPath = "expansion/data/beir-renamed.json";
  x.lockMap = {
    ...sourceLockMap,
    locks: { ...sourceLockMap.locks, beir: newPath },
  };
  const current = await readFile(join(harness, oldPath), "utf8");
  const old = JSON.parse(current);
  old.datasets[0].tasks.pop();
  await writeFile(join(harness, newPath), current);
  await writeFile(join(harness, oldPath), JSON.stringify(old));
  await writeFile(join(harness, SOURCE_LOCK_MAP), JSON.stringify(x.lockMap));
  const { loadPilot } = await import(
    pathToFileURL(join(harness, "expansion/datasets.mjs"))
  );
  const pilot = await loadPilot("beir");
  assert.equal(pilot.lockPath, await realpath(join(harness, newPath)));
  assert.equal(pilot.lock.tasks.length, 20);

  x.sourceLocks.beir = old;
  x.harnessFiles.set(retrievalRoot + newPath, current);
  const comparison = structuredClone(report);
  addPilotQa(comparison, "beir", 20);
  addIndexEvidence(comparison, corpusIds);
  await x.write("comparison/summary.json", comparison);
  await publish(x);
  assert.match(x.comments[0].body, /✅ Complete/);
  const paths = x.calls
    .filter(([type]) => type === "harness-file")
    .map(([, path]) => path);
  assert.ok(paths.includes(retrievalRoot + newPath));
  assert.ok(!paths.includes(retrievalRoot + oldPath));
});

test("the runner and publisher reject symlinks to valid suite data", async (t) => {
  const beirLock = sourceLockMap.locks.beir;
  for (const path of [SOURCE_LOCK_MAP, beirLock, "data/"]) {
    await t.test(path, async (t) => {
      const x = await fixture(t);
      const harness = join(x.directory, "harness");
      await cp(new URL(`../../${retrievalRoot}`, import.meta.url), harness, {
        recursive: true,
      });
      const link = resolve(harness, path);
      const target = join(harness, "linked-target");
      const directory = path.endsWith("/");
      await rename(link, target);
      await symlink(target, link, directory ? "dir" : "file");
      const { loadPilot } = await import(
        pathToFileURL(join(harness, "expansion/datasets.mjs"))
      );
      await assert.rejects(
        loadPilot("beir"),
        directory ? /Invalid suite data directory/ : /Expected a regular file/,
      );

      // The publisher also rejects legacy locks reached without a mapping.
      if (path !== beirLock) x.lockMap = sourceLockMap;
      x.harnessLinks.add(retrievalRoot + path);
      const comparison = structuredClone(report);
      addIndexEvidence(comparison, corpusIds);
      await x.write("comparison/summary.json", comparison);
      await publish(x);
      assert.match(x.comments[0].body, /Failed \/ incomplete/);
      const message = directory
        ? `Invalid harness directory for ${mapPath}`
        : `Invalid benchmark harness file: ${retrievalRoot + path}`;
      assert.ok(x.info.some((info) => info.includes(message)));
      assert.ok(
        !x.calls.some(
          ([type, name]) =>
            type === "harness-file" && name.startsWith(retrievalRoot + path),
        ),
      );
    });
  }
});

test("the runner and publisher enforce the same size limit for suite source files", async (t) => {
  for (const path of [SOURCE_LOCK_MAP, sourceLockMap.locks.beir]) {
    await t.test(path, async (t) => {
      const x = await fixture(t);
      x.lockMap = sourceLockMap;
      const harness = join(x.directory, "harness");
      await cp(new URL(`../../${retrievalRoot}`, import.meta.url), harness, {
        recursive: true,
      });
      const { loadSourceLockPath } = await import(
        pathToFileURL(join(harness, "core/source-locks.mjs"))
      );
      const file = join(harness, path);
      const contents = await readFile(file, "utf8");
      const atLimit =
        contents +
        " ".repeat(MAX_SOURCE_LOCK_BYTES - Buffer.byteLength(contents));
      const pinnedPath = retrievalRoot + path;
      await x.write("comparison/summary.json", schema2Report());
      await writeFile(file, atLimit);
      x.harnessFiles.set(pinnedPath, atLimit);
      assert.equal(
        await loadSourceLockPath("beir"),
        await realpath(join(harness, sourceLockMap.locks.beir)),
      );
      await publish(x);
      assert.match(x.comments[0].body, /✅ Complete/);

      const overLimit = atLimit + " ";
      await writeFile(file, overLimit);
      x.harnessFiles.set(pinnedPath, overLimit);
      await assert.rejects(
        loadSourceLockPath("beir"),
        /Suite source file exceeds/,
      );
      const readsBefore = x.calls.length;
      await publish(x);
      assert.match(x.comments[0].body, /Failed \/ incomplete/);
      assert.ok(
        x.info.some((message) => message.includes(`bytes: ${pinnedPath}`)),
      );
      assert.ok(
        !x.calls
          .slice(readsBefore)
          .some(
            ([type, path]) => type === "harness-file" && path === pinnedPath,
          ),
      );
    });
  }
});

test("a pinned mapping cannot select a file outside its suite data directory", async (t) => {
  const x = await fixture(t);
  x.lockMap = {
    ...sourceLockMap,
    locks: { ...sourceLockMap.locks, beir: "expansion/data/../outside.json" },
  };
  await publish(x);
  assert.match(x.comments[0].body, /Failed \/ incomplete/);
  assert.ok(
    x.info.some((message) => message.includes("Invalid beir source lock path")),
  );
  assert.deepEqual(
    x.calls.filter(([type]) => type === "harness-file"),
    [
      ["harness-file", workflowPath],
      ["harness-file", mapPath],
    ],
  );
});

function addIndexEvidence(payload, idsBySuite) {
  payload.index_counts = Object.fromEntries(
    Object.entries(idsBySuite).map(([suite, ids]) => {
      const counts = summarizeIndexCounts(
        ids.map((id) => ({ id, entities: 1, fragments: 1 })),
      );
      return [suite, { baseline: counts, candidate: counts }];
    }),
  );
  payload.index_settings = Object.fromEntries(
    Object.entries(idsBySuite).map(([suite, ids]) => {
      const settings = summarizeIndexSettings(
        ids.map((id) => ({ id, model: models[suite], input_budget: null })),
      );
      return [suite, { baseline: settings, candidate: settings }];
    }),
  );
}

test("AACR publication uses the pinned harness counts and corpora across revisions", async (t) => {
  const x = await fixture(t);
  x.lockMap = sourceLockMap;
  const expanded = structuredClone(aacrLock);
  expanded.suite = "aacr";
  const repository = "example/review";
  const commit = "d".repeat(40);
  expanded.repositories.push({ repository, commit });
  expanded.tasks.push({
    id: "fixture-new-query",
    repository,
    revision: commit,
  });
  x.sourceLocks.aacr = expanded;

  const updated = schema2Report({
    ...corpusIds,
    aacr: [...corpusIds.aacr, `${repository}@${commit}`],
  });
  updated.aacr_scope = {
    run_queries: aacrScope.run_queries + 1,
    semantic_queries: aacrScope.semantic_queries + 1,
  };
  addPilotQa(updated, "aacr", updated.aacr_scope.semantic_queries);
  updated.pilot_qa_gold.aacr.id = "aacr-entity-v2";
  await x.write("comparison/summary.json", updated);
  await publish(x);
  assert.match(x.comments[0].body, /✅ Complete/);
  assert.ok(
    x.comments[0].body.includes(
      `${updated.aacr_scope.run_queries} queries run per mode. The semantic means cover ${updated.aacr_scope.semantic_queries} queries`,
    ),
  );

  for (const field of ["index_counts", "index_settings"]) {
    const invalid = structuredClone(updated);
    const corpus = invalid[field].aacr.candidate.corpora.find(
      ({ id }) => id === `${repository}@${commit}`,
    );
    corpus.id = `${repository}@${"e".repeat(40)}`;
    await x.write("comparison/summary.json", invalid);
    await publish(x);
    assert.match(x.comments[0].body, /Failed \/ incomplete/);
  }

  x.sourceLocks.aacr = aacrLock;
  await x.write("comparison/summary.json", updated);
  await publish(x);
  assert.match(x.comments[0].body, /Failed \/ incomplete/);
});

test("SWE-QA20 and the other pilots use the counts and corpora of the pinned harness", async (t) => {
  const x = await fixture(t);
  x.lockMap = sourceLockMap;
  const locks = structuredClone(sourceLocks);
  const repository = "example/another-review";
  const commit = "d".repeat(40);
  locks.sweqa.repositories.push({ repository, commit });
  locks.sweqa.tasks.push({
    task_id: "new-sweqa-case",
    repository,
    repository_commit: commit,
  });
  locks.beir.suite = "beir21";
  locks.beir.datasets
    .find(({ id }) => id === "arguana")
    .tasks.push({ id: "new-arguana-case" });
  locks.duretrieval.tasks.push({ id: "new-duretrieval-case" });
  locks.quarry.tasks.push({ id: "new-quarry-case" });
  x.sourceLocks = locks;

  const updated = structuredClone(report);
  updated.qa_scoring = { ...QA_SCORING };
  const counts = { sweqa: 21, beir: 21, duretrieval: 11, quarry: 21 };
  for (const row of updated.rows.filter(({ suite }) => suite === "sweqa"))
    row.entity_diagnostic = {
      baseline: entityDiagnostic(counts.sweqa),
      candidate: entityDiagnostic(counts.sweqa),
    };
  for (const name of ["beir", "duretrieval", "quarry"])
    addPilotQa(updated, name, counts[name]);
  updated.pilot_qa_gold.beir.id = "beir21-entity-v2";
  addIndexEvidence(updated, {
    ...corpusIds,
    sweqa: [...corpusIds.sweqa, `${repository}@${commit}`],
    beir: [...corpusIds.beir, "arguana-4"],
    quarry: [...corpusIds.quarry, "task-21"],
  });
  await x.write("comparison/summary.json", updated);
  await publish(x);
  assert.match(x.comments[0].body, /✅ Complete/);

  const expandedContracts = comparisonContracts(locks);
  for (const name of Object.keys(counts)) {
    const invalidCount = structuredClone(updated);
    const row = invalidCount.rows.find(({ suite }) => suite === name);
    row.entity_diagnostic.candidate.eligible_tasks++;
    assert.throws(
      () =>
        validatePublishedComparison(invalidCount, request, {
          suiteContracts: expandedContracts,
        }),
      /diagnostic eligible count/,
    );

    const invalidCorpus = structuredClone(updated);
    invalidCorpus.index_counts[name].candidate.corpora[0].id =
      "unexpected-corpus";
    assert.throws(
      () =>
        validatePublishedComparison(invalidCorpus, request, {
          suiteContracts: expandedContracts,
        }),
      /indexed corpus coverage differs/,
    );
  }
});

test("a missing pinned suite lock leaves the comparison incomplete", async (t) => {
  for (const name of ["aacr", "quarry"]) {
    const x = await fixture(t);
    delete x.sourceLocks[name];
    await publish(x);
    assert.match(x.comments[0].body, /Failed \/ incomplete/);
    assert.ok(
      x.info.some((message) => message.includes(`Missing ${name} source lock`)),
    );
  }
});

test("renaming the AACR job accepts all fifteen rows and still rejects a truncated comparison", async (t) => {
  const x = await fixture(t);
  x.workflow = workflow.replace(
    "name: AACR / search traces",
    "name: Code review searches",
  );
  assert.notEqual(x.workflow, workflow);
  await publish(x);
  assert.match(x.messages()[0][1].body, /✅ Complete/);
  const truncated = fourSuiteReport();
  assert.equal(truncated.rows.length, 12);
  await x.write("comparison/summary.json", truncated);
  await publish(x);
  const { body } = x.messages()[1][1];
  assert.match(body, /Failed \/ incomplete/);
  assert.doesNotMatch(body, /✅ Complete|\| (fts|vector|hybrid) \| Entity \|/);
});

test("a declared AACR job missing from results dependencies cannot publish a legacy report", async (t) => {
  const x = await fixture(t);
  x.workflow = workflow.replace(/^ *aacr,$/m, "");
  assert.notEqual(x.workflow, workflow);
  await x.write("comparison/summary.json", fourSuiteReport());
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

test("a Git tree API failure does not count as an absent suite lock mapping", async (t) => {
  const x = await fixture(t);
  await publish(x);
  const original = x.comments[0].body;
  assert.match(original, /✅ Complete/);
  const missing = Object.assign(new Error("Tree unavailable"), { status: 404 });
  x.github.rest.git.getTree = async () => {
    throw missing;
  };
  await assert.rejects(publish(x), (error) => error === missing);
  assert.equal(x.messages().length, 1);
  assert.equal(x.comments[0].body, original);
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

test("AACR requires both Entity diagnostic sides in every mode", () => {
  for (const mode of ["hybrid", "fts", "vector"])
    for (const side of ["baseline", "candidate"]) {
      const invalid = structuredClone(report);
      const row = invalid.rows.find(
        (item) => item.suite === "aacr" && item.mode === mode,
      );
      const error = new RegExp(`Missing AACR ${mode} Entity diagnostic`);
      row.entity_diagnostic[side] = null;
      assert.throws(() => validateComparison(invalid, request), error);
      delete row.entity_diagnostic[side];
      assert.throws(() => validateComparison(invalid, request), error);
    }
  const valid = structuredClone(report);
  const { baseline } = valid.rows.find(
    (row) => row.suite === "aacr",
  ).entity_diagnostic;
  baseline.entity.recall_at_10 = null;
  baseline.entity.metric_task_counts.recall_at_10 = 0;
  assert.doesNotThrow(() => validateComparison(valid, request));
});

test("AACR Entity diagnostics exclude the lookup control on either side", () => {
  for (const side of ["baseline", "candidate"]) {
    const invalid = structuredClone(report);
    const group = invalid.rows.find((row) => row.suite === "aacr")
      .entity_diagnostic[side];
    group.entity.metric_task_counts.recall_at_10 = aacrScope.run_queries;
    assert.throws(() => validateComparison(invalid, request), /scored count/);
    group.eligible_tasks = aacrScope.run_queries;
    assert.throws(() => validateComparison(invalid, request), /eligible count/);
  }
});

test("schema 1 rejects schema 2 fields even when only one is present", async (t) => {
  const x = await fixture(t);
  const invalid = structuredClone(report);
  const row = invalid.rows.find((row) => row.suite === "aacr");
  row.lookup_control = {
    task_id: "Q09",
    baseline: { file_recall_at_10: 1, entity_recall_at_10: 1 },
    candidate: { file_recall_at_10: 0, entity_recall_at_10: 0 },
  };
  invalid.aacr_scope = { ...aacrScope };
  await x.write("comparison/summary.json", invalid);
  await publish(x);
  assert.match(x.comments[0].body, /Failed \/ incomplete/);
  delete invalid.aacr_scope;
  assert.throws(() => validateComparison(invalid, request), /lookup_control/);
  delete row.lookup_control;
  invalid.aacr_scope = null;
  assert.throws(() => validateComparison(invalid, request), /aacr_scope/);
});

test("schema 2 publishes separate Q09 scores and requires both sides in every mode", async (t) => {
  const x = await fixture(t);
  const updated = structuredClone(report);
  updated.schema_version = 2;
  updated.aacr_scope = { ...aacrScope };
  const controls = updated.rows.filter((row) => row.suite === "aacr");
  for (const row of controls)
    row.lookup_control = {
      task_id: "Q09",
      baseline: { file_recall_at_10: 1, entity_recall_at_10: 1 },
      candidate: { file_recall_at_10: 0, entity_recall_at_10: null },
    };
  addIndexEvidence(updated, corpusIds);
  await x.write("comparison/summary.json", updated);
  await publish(x);
  const { body } = x.messages()[0][1];
  assert.match(body, /✅ Complete/);
  assert.ok(
    body.includes(
      `${aacrScope.run_queries} queries run per mode. The semantic means cover ${aacrScope.semantic_queries} queries`,
    ),
  );
  for (const row of controls) {
    assert.ok(
      body.includes(`| ${row.mode} | 100.00% | 0.00% | 100.00% | N/A |`),
    );
    for (const side of ["baseline", "candidate"]) {
      const scores = row.lookup_control[side];
      delete row.lookup_control[side];
      assert.throws(() => validateComparison(updated, request));
      row.lookup_control[side] = scores;
    }
  }
  updated.aacr_scope.semantic_queries = aacrScope.run_queries;
  assert.throws(
    () => validateComparison(updated, request),
    /Invalid AACR query counts/,
  );
  updated.aacr_scope.semantic_queries = aacrScope.semantic_queries;
  controls[0].lookup_control.candidate.entity_recall_at_10 = 1.1;
  assert.throws(
    () => validateComparison(updated, request),
    /Invalid Q09 Entity/,
  );
});

function schema2Report(idsBySuite = corpusIds) {
  const updated = structuredClone(report);
  updated.schema_version = 2;
  updated.aacr_scope = { ...aacrScope };
  const scores = { file_recall_at_10: 1, entity_recall_at_10: 1 };
  for (const row of updated.rows.filter(({ suite }) => suite === "aacr"))
    row.lookup_control = {
      task_id: "Q09",
      baseline: scores,
      candidate: scores,
    };
  addIndexEvidence(updated, idsBySuite);
  return updated;
}

test("schema 2 needs corpus evidence from counts or settings for each suite and side", async (t) => {
  for (const field of ["index_counts", "index_settings"]) {
    const single = schema2Report();
    delete single[field];
    assert.equal(validateComparison(single, request).status, "success");
  }
  const missing = schema2Report();
  delete missing.index_counts;
  delete missing.index_settings;
  assert.throws(
    () => validateComparison(missing, request),
    /missing indexed corpus evidence/,
  );
  const partial = schema2Report();
  partial.index_counts.aacr.candidate = null;
  assert.equal(validateComparison(partial, request).status, "success");
  partial.index_settings.aacr.candidate = null;
  assert.throws(
    () => validateComparison(partial, request),
    /aacr\/candidate: missing indexed corpus evidence/,
  );
  const x = await fixture(t);
  await x.write("comparison/summary.json", partial);
  await publish(x);
  assert.match(x.comments[0].body, /Failed \/ incomplete/);
});

test("a mapped harness still requires corpus evidence with a schema 1 report", async (t) => {
  const x = await fixture(t);
  x.lockMap = sourceLockMap;
  await publish(x);
  assert.match(x.comments[0].body, /Failed \/ incomplete/);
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
    [11, 6, 1, 20, 4],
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
  for (const name of Object.keys(PILOT_SUITES))
    if (name !== "aacr") addPilotQa(payload, name);
  const diagnostic = payload.rows.find((row) => row.suite === "quarry")
    .entity_diagnostic.candidate;
  const validated = validateComparison(payload, request);
  assert.deepEqual(validated.pilot_qa_gold, payload.pilot_qa_gold);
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
