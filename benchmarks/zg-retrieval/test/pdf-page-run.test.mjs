import test from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import {
  mkdtemp,
  mkdir,
  writeFile,
  readFile,
  readdir,
  rm,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { gunzipSync } from "node:zlib";
import { NativeIndexProductError } from "../engines/zg/snapshot.mjs";
import { executePageRun } from "../pdf/page-run.mjs";
import { parseDetail } from "../pdf/parse.mjs";
import { objectHash } from "../core/io.mjs";

const json = async (path) => JSON.parse(await readFile(path, "utf8"));
const success = (stdout = "") => ({
  stdout,
  stderr: "",
  code: 0,
  signal: null,
  timed_out: false,
});
const detail = (
  root,
  pageLists = [
    [3, 1],
    [1, 2],
  ],
) =>
  `Context: ${root} workspace index\nCoverage: ranked_sample\nFiles: 1\n\nFile: report.pdf\n` +
  pageLists
    .map(
      (pages, index) =>
        `\n  #${index + 1} heading score=0.9000\n  Pages: ${pages.join(",")}\n  Status: fresh\n  Kind: text/native\n`,
    )
    .join("");

async function fixture(
  t,
  queryList = [
    { id: "question-1", query: '  Original GDP "2025" + workers?  ' },
  ],
) {
  const base = await mkdtemp(join(tmpdir(), "zg-pdf-pages-"));
  t.after(() => rm(base, { recursive: true, force: true }));
  const corpus = join(base, "source-corpus"),
    modelCache = join(base, "models"),
    output = join(base, "output"),
    cli = join(base, "fake-zg"),
    manifest = join(base, "manifest.json"),
    queries = join(base, "queries.json");
  await mkdir(corpus);
  await mkdir(modelCache);
  const pdf = Buffer.from(
    "%PDF-1.4\n% opaque fixture bytes; native CLI is injected\n",
  );
  await writeFile(join(corpus, "report.pdf"), pdf);
  await writeFile(
    join(corpus, "answers.json"),
    '{"answer":"DO NOT INDEX THIS GOLD"}\n',
  );
  await writeFile(cli, "#!/bin/sh\nexit 99\n", { mode: 0o755 });
  await writeFile(
    manifest,
    JSON.stringify({
      schema_version: 1,
      dataset: { id: "synthetic-runner-fixture", revision: "fixed-fixture-v1" },
      documents: [
        {
          path: "report.pdf",
          pages: 3,
          sha256: createHash("sha256").update(pdf).digest("hex"),
        },
      ],
      pages: [1, 2, 3].map((page) => ({
        id: `page-${page}`,
        path: "report.pdf",
        page,
      })),
    }),
  );
  await writeFile(queries, JSON.stringify(queryList));
  return {
    base,
    corpus,
    output,
    cli,
    manifest,
    queries,
    modelCache,
    pdf,
    queryList,
    options: {
      cli,
      corpus,
      manifest,
      queries,
      output,
      "model-cache": modelCache,
      modes: "hybrid",
    },
  };
}

function dependencies(f, respond = ({ cwd }) => detail(cwd)) {
  const invocations = [],
    snapshots = [];
  let queryCalls = 0;
  return {
    invocations,
    snapshots,
    injected: {
      invoke: async (command, args, options) => {
        invocations.push({
          command,
          args: [...args],
          cwd: options?.cwd,
          env: options?.env,
        });
        if (args.includes("--version")) return success("0.3.1\n");
        if (args.includes("--index")) {
          assert.equal(options.cwd, join(f.output, "corpus"));
          assert.deepEqual(await readdir(options.cwd), ["report.pdf"]);
          assert.deepEqual(
            await readFile(join(options.cwd, "report.pdf")),
            f.pdf,
          );
          return success("Index ready\n");
        }
        assert.ok(
          ["--hybrid", "--fts", "--vector"].includes(args[0]),
          `unexpected invocation: ${args[0]}`,
        );
        queryCalls += 1;
        const stdout = await respond({ command, args, ...options, queryCalls });
        return success(stdout);
      },
      snapshot: async (options) => {
        snapshots.push(options);
        return {
          files: 1,
          entities: 2,
          fragments: 2,
          index_settings: {
            model: f.options.embedding ?? "local/bekko-256-int8",
          },
          logical_content_sha256: "fixed",
        };
      },
      modelManifest: async () => ({ files: [], sha256: "b".repeat(64) }),
      onProgress: () => {},
    },
  };
}

test("runner isolates searchable PDFs, forwards original queries, and exports independent page runs", async (t) => {
  const f = await fixture(t),
    dep = dependencies(f);
  const report = await executePageRun(
    {
      ...f.options,
      modes: "hybrid,fts",
      repetitions: "2",
      "entity-limit": "17",
      "page-limit": "2",
    },
    dep.injected,
  );
  const calls = dep.invocations.filter((x) =>
    ["--hybrid", "--fts"].includes(x.args[0]),
  );
  assert.equal(calls.length, 4);
  for (const call of calls) {
    assert.equal(call.command, f.cli);
    assert.equal(call.args[1], f.queryList[0].query);
    assert.equal(call.args[call.args.indexOf("--limit") + 1], "17");
    assert.equal(call.args[call.args.indexOf("--refresh") + 1], "off");
    assert.equal(call.args[call.args.indexOf("--preview") + 1], "detail");
    assert.equal(call.cwd, join(f.output, "corpus"));
    assert.ok(
      !call.args.some(
        (x) => x.includes("answers.json") || x.includes("DO NOT INDEX"),
      ),
    );
  }
  for (const mode of ["hybrid", "fts"])
    for (const repetition of [1, 2]) {
      assert.deepEqual(
        await json(join(f.output, "runs", mode, `rep-${repetition}.json`)),
        {
          "question-1": { "page-1": 1, "page-3": 0.5 },
        },
      );
    }
  assert.deepEqual(await readdir(join(f.output, "corpus")), ["report.pdf"]);
  assert.equal(report.status, "success");
  assert.equal(report.integrity, "verified");
  assert.equal(report.calls.length, 4);
  assert.ok(
    report.calls.every(
      (c) => c.execution_status === "success" && c.pages.length === 2,
    ),
  );
  assert.deepEqual(report.failures, []);
  assert.deepEqual(report.stability, [
    { mode: "hybrid", query_id: "question-1", stable: true, repetitions: 2 },
    { mode: "fts", query_id: "question-1", stable: true, repetitions: 2 },
  ]);
  assert.ok(
    dep.snapshots.length >= 2,
    "index identity must be checked before and after retrieval",
  );
  const savedHarness = await import(
    pathToFileURL(join(f.output, "harness-snapshot/pdf/page-run.mjs"))
  );
  assert.equal(typeof savedHarness.executePageRun, "function");
  for (const dependency of ["core/index-settings.mjs", "pdf/box.mjs"]) {
    assert.match(report.harness[dependency], /^[a-f0-9]{64}$/);
    const savedBytes = await readFile(
      join(f.output, "harness-snapshot", dependency),
    );
    assert.equal(
      createHash("sha256").update(savedBytes).digest("hex"),
      report.harness[dependency],
    );
  }
  assert.equal(report.harness["pdf/score.mjs"], undefined);
  assert.equal(report.harness["pdf/text-normalize.mjs"], undefined);
});

test("runner retains Matched metadata and same-page provenance in compact reports", async (t) => {
  const f = await fixture(t);
  const dep = dependencies(f, ({ cwd }) =>
    detail(cwd, [[1, 2, 3], [2]]).replace(
      "  Pages: 1,2,3\n",
      "  Pages: 1,2,3\n  Matched: pages:2\n",
    ),
  );
  const report = await executePageRun(f.options, dep.injected);
  assert.equal(report.protocol.id, "pdf-matched-pages-v2");
  assert.equal(report.stability[0].stable, null);
  assert.deepEqual(report.calls[0].entities, [
    { rank: 1, path: "report.pdf", pages: [1, 2, 3], matched_pages: [2] },
    { rank: 2, path: "report.pdf", pages: [2] },
  ]);
  assert.deepEqual(report.calls[0].page_run, { "page-2": 1 });
  assert.deepEqual(report.calls[0].pages[0].supporting_entities, [
    { entity_rank: 1, source: "matched" },
    { entity_rank: 2, source: "entity_fallback" },
  ]);
  assert.equal(report.calls[0].diagnostics.excluded_context_page_references, 2);
});

test("remote Qwen keeps credentials out of artifacts and uses one endpoint for indexing and every query mode", async (t) => {
  const f = await fixture(t);
  f.options.embedding = "qwen/text-embedding-v4";
  f.options.modes = "hybrid,fts,vector";
  const dep = dependencies(f);
  const endpoint = "https://example.test/compatible-mode/v1/embeddings";
  const secret = "fixture-remote-credential-do-not-persist";
  const report = await executePageRun(f.options, {
    ...dep.injected,
    environment: {
      ZVEC_GREP_API_KEY: secret,
      ZVEC_GREP_ENDPOINT: endpoint,
      ZVEC_GREP_EMBEDDING: "local/unrelated-model",
    },
  });
  const remoteCalls = dep.invocations.filter((x) =>
    ["--index", "--hybrid", "--fts", "--vector"].includes(x.args[0]),
  );
  assert.equal(remoteCalls.length, 4);
  for (const call of remoteCalls) {
    if (call.args[0] === "--index")
      assert.equal(call.args[call.args.indexOf("--endpoint") + 1], endpoint);
    else assert.ok(!call.args.includes("--endpoint"));
    assert.ok(call.args.includes("--allow-remote"));
    assert.ok(!call.args.includes("--device"));
    assert.ok(!call.args.includes("--api-key"));
    assert.equal(call.env.ZVEC_GREP_API_KEY, secret);
    assert.equal(call.env.ZVEC_GREP_ENDPOINT, endpoint);
    assert.equal(call.env.ZVEC_GREP_EMBEDDING, f.options.embedding);
    assert.equal(call.env.ZVEC_GREP_DEVICE, "cpu");
  }
  assert.equal(report.status, "success");
  assert.equal(report.protocol.device, "remote");
  assert.equal(report.protocol.endpoint, endpoint);
  assert.equal(report.protocol.local_preprocessing_device, "cpu");
  const config = await json(join(f.output, "runtime-home/config.json"));
  assert.deepEqual(config.models[f.options.embedding], { endpoint });
  assert.ok(!JSON.stringify(config).includes(secret));
  assert.ok(!JSON.stringify(report).includes(secret));
  for (const call of report.calls) {
    const raw = gunzipSync(await readFile(join(f.output, call.evidence.path)));
    assert.ok(!raw.toString("utf8").includes(secret));
    assert.deepEqual(call.page_run, {
      "page-1": 1,
      "page-3": 0.5,
      "page-2": 1 / 3,
    });
  }
});

test("remote configuration is validated before any output or candidate invocation", async (t) => {
  for (const [environment, message] of [
    [{}, /ZVEC_GREP_API_KEY/],
    [{ ZVEC_GREP_API_KEY: "fixture" }, /ZVEC_GREP_ENDPOINT/],
    [
      {
        ZVEC_GREP_API_KEY: "fixture",
        ZVEC_GREP_ENDPOINT: "http://example.test/embeddings",
      },
      /HTTPS/,
    ],
    [
      {
        ZVEC_GREP_API_KEY: "fixture",
        ZVEC_GREP_ENDPOINT: "https://example.test/embeddings?api_key=fixture",
      },
      /must not contain/,
    ],
  ]) {
    const f = await fixture(t),
      dep = dependencies(f);
    await assert.rejects(
      () =>
        executePageRun(
          { ...f.options, embedding: "qwen/text-embedding-v4" },
          { ...dep.injected, environment },
        ),
      message,
    );
    assert.equal(dep.invocations.length, 0);
    await assert.rejects(readdir(f.output), { code: "ENOENT" });
  }
});

test("runner records changed repeated rankings without selecting a favorable repetition", async (t) => {
  const f = await fixture(t);
  const dep = dependencies(f, ({ cwd, queryCalls }) =>
    detail(cwd, queryCalls === 1 ? [[1]] : [[2]]),
  );
  const report = await executePageRun(
    { ...f.options, repetitions: "2" },
    dep.injected,
  );
  assert.deepEqual(await json(join(f.output, "runs/hybrid/rep-1.json")), {
    "question-1": { "page-1": 1 },
  });
  assert.deepEqual(await json(join(f.output, "runs/hybrid/rep-2.json")), {
    "question-1": { "page-2": 1 },
  });
  assert.deepEqual(report.stability, [
    { mode: "hybrid", query_id: "question-1", stable: false, repetitions: 2 },
  ]);
  assert.equal(report.status, "success");
  assert.equal(report.integrity, "verified");
});

test("compact reports preserve full metadata in evidence and detect geometry-only repeat changes", async (t) => {
  const f = await fixture(t);
  const dep = dependencies(f, ({ cwd, queryCalls }) =>
    detail(cwd, [[1]]).replace(
      "  Kind: text/native\n",
      `  Kind: text/native\n  Boxes: [x0, y0, x1, y1]; top-left; normalized 0..1\n    page: 1  block: 0  box: [0.1, 0.1, ${queryCalls === 1 ? "0.2" : "0.3"}, 0.4]\n`,
    ),
  );
  const report = await executePageRun(
    { ...f.options, repetitions: "2" },
    dep.injected,
  );
  assert.equal(report.schema_version, 3);
  assert.equal(report.stability[0].stable, false);
  assert.deepEqual(report.calls[0].entities, [
    { rank: 1, path: "report.pdf", pages: [1] },
  ]);
  assert.deepEqual(report.calls[0].entities, report.calls[1].entities);
  assert.deepEqual(report.calls[0].page_run, report.calls[1].page_run);
  assert.notEqual(
    report.calls[0].native_results_sha256,
    report.calls[1].native_results_sha256,
  );
  for (const call of report.calls) {
    const raw = JSON.parse(
      gunzipSync(await readFile(join(f.output, call.evidence.path))),
    );
    const parsed = parseDetail(raw.result.stdout, {
      root: join(f.output, "corpus"),
      documents: [{ path: "report.pdf", pages: 3 }],
      limit: 1000,
    });
    assert.equal(parsed[0].boxes.length, 1);
    assert.equal(call.native_results_sha256, objectHash(parsed));
  }
});

test("product query failure emits an empty run, retains failure evidence, and continues other queries", async (t) => {
  const f = await fixture(t, [
    { id: "fails", query: "trigger product error" },
    { id: "works", query: "still retrieve this question" },
  ]);
  const dep = dependencies(f, ({ cwd, args }) => {
    if (args[1] === "trigger product error")
      throw Object.assign(new Error("fixture CLI failed"), {
        result: {
          stdout: "",
          stderr: "fixture storage error",
          code: 2,
          signal: null,
          timed_out: false,
        },
      });
    return detail(cwd, [[2]]);
  });
  const report = await executePageRun(f.options, dep.injected);
  assert.deepEqual(await json(join(f.output, "runs/hybrid/rep-1.json")), {
    fails: {},
    works: { "page-2": 1 },
  });
  assert.equal(report.status, "completed_with_product_failures");
  assert.equal(report.integrity, "verified");
  assert.equal(report.calls.length, 2);
  assert.ok(report.stability.every((item) => item.stable === null));
  assert.equal(
    report.calls.find((c) => c.query_id === "fails").execution_status,
    "product_failure",
  );
  assert.equal(
    report.calls.find((c) => c.query_id === "works").execution_status,
    "success",
  );
  assert.equal(report.failures.length, 1);
  assert.match(
    JSON.stringify(report.failures),
    /fixture CLI failed|fixture storage error/,
  );
});

test("malformed successful CLI output is a harness failure, never an ordinary zero-score miss", async (t) => {
  const f = await fixture(t),
    dep = dependencies(f, () => "not the public detail protocol\n");
  await assert.rejects(
    () => executePageRun(f.options, dep.injected),
    /unexplained empty/i,
  );
  const report = await json(join(f.output, "report.json"));
  assert.equal(report.status, "harness_failure");
  assert.notEqual(report.integrity, "verified");
  assert.ok(report.calls.some((c) => c.execution_status === "harness_failure"));
  assert.equal(report.failures.length, 1);
});

test("query process startup failure is a harness failure and produces no scoreable run", async (t) => {
  const f = await fixture(t);
  const startupError = Object.assign(new Error("spawn fixture EAGAIN"), {
    code: "EAGAIN",
  });
  const dep = dependencies(f, () => {
    throw startupError;
  });
  await assert.rejects(
    () => executePageRun(f.options, dep.injected),
    (error) => error === startupError,
  );
  const report = await json(join(f.output, "report.json"));
  assert.equal(report.status, "harness_failure");
  assert.notEqual(report.integrity, "verified");
  assert.equal(report.calls.length, 1);
  assert.equal(report.calls[0].execution_status, "harness_failure");
  assert.equal(report.calls[0].page_run, undefined);
  assert.equal(report.failures.length, 1);
  assert.match(report.failures[0].error, /EAGAIN/);
  await assert.rejects(readdir(join(f.output, "runs")), { code: "ENOENT" });
});

test("returned nonzero query exit is a product failure and preserves raw stderr in gzip evidence", async (t) => {
  const f = await fixture(t),
    dep = dependencies(f);
  const invoke = dep.injected.invoke;
  const failedResult = {
    stdout: "partial stdout must remain evidence\n",
    stderr: "fixture storage error\n  raw detail: 数据损坏\n",
    code: 2,
    signal: null,
    timed_out: false,
  };
  dep.injected.invoke = (command, args, options) =>
    args[0] === "--hybrid"
      ? Promise.resolve(failedResult)
      : invoke(command, args, options);
  const report = await executePageRun(f.options, dep.injected);
  assert.equal(report.status, "completed_with_product_failures");
  assert.equal(report.integrity, "verified");
  assert.equal(report.calls.length, 1);
  assert.equal(report.calls[0].execution_status, "product_failure");
  assert.equal(report.failures.length, 1);
  assert.deepEqual(await json(join(f.output, "runs/hybrid/rep-1.json")), {
    "question-1": {},
  });
  const evidenceBytes = await readFile(
    join(f.output, report.calls[0].evidence.path),
  );
  const evidence = JSON.parse(gunzipSync(evidenceBytes).toString("utf8"));
  assert.equal(evidence.execution_status, "product_failure");
  assert.deepEqual(evidence.result, failedResult);
});

test("native index product errors prevent scoreable runs before and after retrieval", async (t) => {
  for (const phase of ["before", "after"])
    await t.test(phase, async (t) => {
      const f = await fixture(t),
        dep = dependencies(f);
      const snapshot = dep.injected.snapshot;
      let snapshotCalls = 0;
      dep.injected.snapshot = (options) => {
        snapshotCalls += 1;
        if (snapshotCalls === (phase === "before" ? 1 : 2)) {
          throw new NativeIndexProductError("fixture partial extraction");
        }
        return snapshot(options);
      };
      await assert.rejects(
        () => executePageRun(f.options, dep.injected),
        NativeIndexProductError,
      );
      const report = await json(join(f.output, "report.json"));
      assert.equal(report.status, "index_failure");
      assert.notEqual(report.integrity, "verified");
      assert.equal(report.calls.length, phase === "before" ? 0 : 1);
      assert.match(report.error, /fixture partial extraction/);
      await assert.rejects(readdir(join(f.output, "runs")), { code: "ENOENT" });
    });
});

test("an existing output directory is rejected without changing its evidence or invoking the CLI", async (t) => {
  const f = await fixture(t),
    dep = dependencies(f);
  await mkdir(f.output);
  const sentinel = join(f.output, "existing-evidence.json");
  await writeFile(sentinel, '{"preserve":true}\n');
  await assert.rejects(
    () => executePageRun(f.options, dep.injected),
    /EEXIST|exist|output/i,
  );
  assert.equal(await readFile(sentinel, "utf8"), '{"preserve":true}\n');
  assert.equal(dep.invocations.length, 0);
});
