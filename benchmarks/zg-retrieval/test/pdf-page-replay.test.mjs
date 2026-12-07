import test from "node:test";
import assert from "node:assert/strict";
import {
  mkdtemp,
  mkdir,
  readFile,
  readdir,
  rm,
  symlink,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, posix, win32 } from "node:path";
import { gzipSync } from "node:zlib";
import { objectHash, sha256, writeJson } from "../core/io.mjs";
import { parseDetail } from "../pdf/parse.mjs";
import { PAGE_PROTOCOL, rankPages } from "../pdf/page-ranking.mjs";
import { replayPageRun } from "../pdf/page-replay.mjs";

const readJson = async (path) => JSON.parse(await readFile(path, "utf8"));
const legacy = {
  id: "pdf-independent-pages-v1",
  ordering:
    "native entity rank, then ascending physical page; first occurrence wins",
  score: "1 / independent page rank",
  missing_pages:
    "never infer intermediate pages or fill with unreturned corpus pages",
};
const stripMatched = (value) => {
  const legacy = { ...value };
  delete legacy.matched_pages;
  return legacy;
};
const compact = ({ rank, path, pages, matched_pages }) => ({
  rank,
  path,
  pages,
  ...(matched_pages === undefined ? {} : { matched_pages }),
});

async function fixture(
  t,
  {
    schema = 2,
    repetitions = 1,
    modes = ["hybrid"],
    failure = false,
    platform = "linux",
  } = {},
) {
  const base = await mkdtemp(join(tmpdir(), "zg-page-replay-"));
  t.after(() => rm(base, { recursive: true, force: true }));
  const input = join(base, "moved-acquisition"),
    output = join(base, "replay");
  await mkdir(join(input, "evidence"), { recursive: true });
  const manifest = {
    schema_version: 1,
    dataset: { id: "replay-fixture", revision: "frozen" },
    documents: [{ path: "doc.pdf", pages: 3, sha256: "a".repeat(64) }],
    pages: [1, 2, 3].map((page) => ({
      id: `page-${page}`,
      path: "doc.pdf",
      page,
    })),
  };
  const queries = [
    { id: "q1", query: '  original "text" + ?  ' },
    { id: "q2", query: "second question" },
  ];
  const manifestBytes = JSON.stringify(manifest, null, 2) + "\n";
  const queryBytes = JSON.stringify(queries, null, 2) + "\n";
  await writeFile(join(input, "manifest.json"), manifestBytes);
  await writeFile(join(input, "queries.json"), queryBytes);
  // Deliberately absent historical paths: replay must not execute the candidate,
  // open its model cache, or access its old cwd to normalize absolute File paths.
  const paths = platform === "win32" ? win32 : posix;
  const cwd =
    platform === "win32"
      ? "C:\\historical-machine\\no-longer-present\\corpus"
      : "/historical-machine/no-longer-present/corpus";
  const files = [{ name: "nonexistent-zg", sha256: "b".repeat(64) }];
  const protocol = {
    ...(schema === 2 ? legacy : PAGE_PROTOCOL),
    entity_limit: 17,
    page_limit: 2,
    repetitions,
    modes,
    model: "local/bekko-256-int8",
    device: "cpu",
    preview: "detail",
    refresh: "off",
    transport: "direct-cli",
  };
  const source = {
    schema_version: schema,
    kind: "pdf-independent-page-acquisition",
    status: failure ? "completed_with_product_failures" : "success",
    integrity: "verified",
    dataset: manifest.dataset,
    protocol,
    candidate: {
      cli: "/historical-machine/nonexistent-zg",
      files,
      sha256: objectHash(files),
      label: "source-build",
    },
    searchable_root: cwd,
    environment: { platform },
    inputs: {
      manifest_sha256: sha256(manifestBytes),
      queries_sha256: sha256(queryBytes),
    },
    calls: [],
    failures: [],
    runs: [],
    harness: {
      "pdf/parse.mjs": sha256(
        "throw new Error('never execute a saved harness');\n",
      ),
    },
  };
  await mkdir(join(input, "harness-snapshot/pdf"), { recursive: true });
  await writeFile(
    join(input, "harness-snapshot/pdf/parse.mjs"),
    "throw new Error('never execute a saved harness');\n",
  );
  const raws = [];
  for (const mode of modes)
    for (let repetition = 1; repetition <= repetitions; repetition++) {
      const run = {};
      for (const query of queries) {
        const failed = failure && query.id === "q1";
        const call = {
          query_id: query.id,
          mode,
          repetition,
          command: [
            source.candidate.cli,
            `--${mode}`,
            query.query,
            "--limit",
            "17",
            "--preview",
            "detail",
            "--refresh",
            "off",
            "--mode",
            "direct",
            "--color",
            "never",
            "--model-cache",
            "/historical-machine/missing-models",
            "--device",
            "cpu",
          ],
          cwd,
          elapsed_ms: 2,
          execution_status: failed ? "product_failure" : "success",
          ...(failed ? { error: "recorded product failure" } : {}),
        };
        const stdout =
          `Context: ${cwd} workspace index\nCoverage: ranked_sample\nFiles: 1\nFile: ${paths.join(cwd, "doc.pdf")}\n` +
          "  #1 broad entity score=0.9000\n  Pages: 1,2,3\n  Matched: pages:3\n  Status: fresh\n" +
          "  #2 second entity score=0.8000\n  Pages: 2\n  Status: fresh\n";
        const result = {
          code: failed ? 2 : 0,
          timed_out: false,
          signal: null,
          stdout: failed ? "partial output is not a successful result" : stdout,
          stderr: failed ? "product error" : "",
        };
        const raw = { ...call, command: [...call.command], result };
        const rawBytes = gzipSync(JSON.stringify(raw));
        const name = `evidence/query-${source.calls.length + 1}.json.gz`;
        await writeFile(join(input, name), rawBytes);
        const parsed = failed
          ? []
          : parseDetail(stdout, {
              root: cwd,
              documents: manifest.documents,
              limit: 17,
              platform,
            });
        const original = schema === 2 ? parsed.map(stripMatched) : parsed;
        Object.assign(call, {
          evidence: { path: name, sha256: sha256(rawBytes) },
          native_results_sha256: objectHash(original),
          entities: original.map(compact),
          page_run: failed
            ? {}
            : schema === 2
              ? { "page-1": 1, "page-2": 0.5 }
              : rankPages(original.map(compact), manifest, {
                  entityLimit: 17,
                  pageLimit: 2,
                }).run,
        });
        source.calls.push(call);
        raws.push(raw);
        if (failed) source.failures.push(call);
        run[query.id] = call.page_run;
      }
      const name = `runs/${mode}/rep-${repetition}.json`;
      await writeJson(join(input, name), run);
      source.runs.push({
        mode,
        repetition,
        path: name,
        sha256: sha256(await readFile(join(input, name))),
      });
    }
  const save = () => writeJson(join(input, "report.json"), source);
  await save();
  return { base, input, output, source, raws, save, manifestBytes, queryBytes };
}

async function updateRaw(f, index, change) {
  change(f.raws[index]);
  const bytes = gzipSync(JSON.stringify(f.raws[index]));
  await writeFile(join(f.input, f.source.calls[index].evidence.path), bytes);
  f.source.calls[index].evidence.sha256 = sha256(bytes);
  await f.save();
}

async function noCompletedRuns(output) {
  await assert.rejects(readdir(join(output, "runs")), { code: "ENOENT" });
  const report = await readJson(join(output, "report.json"));
  assert.equal(report.status, "harness_failure");
  assert.equal(report.integrity, "failed");
  assert.equal(report.runs, undefined);
}

test("schema2 replay reparses Matched from moved raw evidence and separates acquisition from replay identity", async (t) => {
  const f = await fixture(t, { modes: ["hybrid", "fts"], repetitions: 2 });
  const originalReport = await readFile(join(f.input, "report.json"));
  const report = await replayPageRun({ run: f.input, output: f.output });
  assert.equal(report.schema_version, 3);
  assert.equal(report.kind, "pdf-independent-page-replay");
  assert.equal(report.protocol.id, "pdf-matched-pages-v2");
  assert.equal(
    report.source_acquisition.protocol.id,
    "pdf-independent-pages-v1",
  );
  assert.deepEqual(report.source_acquisition.candidate, f.source.candidate);
  assert.equal(report.source_acquisition.report_sha256, sha256(originalReport));
  assert.equal(report.candidate, undefined);
  assert.equal(report.replay.new_retrieval, false);
  assert.equal(report.replay.raw_calls_verified, 8);
  assert.equal(report.status, "success");
  assert.equal(report.integrity, "verified");
  assert.equal(report.calls.length, 8);
  assert.equal(report.runs.length, 4);
  assert.ok(report.stability.every((item) => item.stable === true));
  for (const call of report.calls) {
    assert.equal(call.source_cwd, f.source.searchable_root);
    assert.equal(
      call.source_command[2],
      f.source.calls[call.source_call_index].command[2],
    );
    assert.equal(
      call.source_native_results_sha256,
      f.source.calls[call.source_call_index].native_results_sha256,
    );
    assert.notEqual(
      call.native_results_sha256,
      call.source_native_results_sha256,
    );
    assert.deepEqual(call.entities[0].matched_pages, [3]);
    assert.deepEqual(call.page_run, { "page-3": 1, "page-2": 0.5 });
    assert.equal(call.pages[0].source, "matched");
    assert.equal(call.pages[1].source, "entity_fallback");
  }
  for (const entry of report.runs)
    assert.deepEqual(await readJson(join(f.output, entry.path)), {
      q1: { "page-3": 1, "page-2": 0.5 },
      q2: { "page-3": 1, "page-2": 0.5 },
    });
  assert.equal(
    await readFile(join(f.output, "manifest.json"), "utf8"),
    f.manifestBytes,
  );
  assert.equal(
    await readFile(join(f.output, "queries.json"), "utf8"),
    f.queryBytes,
  );
  assert.deepEqual(
    await readFile(join(f.input, "report.json")),
    originalReport,
  );
  assert.equal(
    (await readFile(join(f.output, "calls.jsonl"), "utf8")).trim().split("\n")
      .length,
    8,
  );
  for (const [name, hash] of Object.entries(report.replay.harness))
    assert.equal(
      sha256(await readFile(join(f.output, "harness-snapshot", name))),
      hash,
    );
  assert.match(report.replay.harness["pdf/box.mjs"], /^[a-f0-9]{64}$/);
  assert.equal(report.replay.harness["pdf/score.mjs"], undefined);
  assert.equal(report.replay.harness["pdf/text-normalize.mjs"], undefined);
});

test("schema3 full metadata hashes are verified and recorded product failures stay empty", async (t) => {
  const f = await fixture(t, { schema: 3, failure: true });
  const report = await replayPageRun({ run: f.input, output: f.output });
  assert.equal(report.status, "completed_with_product_failures");
  assert.equal(report.integrity, "verified");
  assert.equal(report.failures.length, 1);
  assert.ok(report.stability.every((item) => item.stable === null));
  assert.equal(report.calls[0].execution_status, "product_failure");
  assert.deepEqual(report.calls[0].entities, []);
  assert.equal(
    report.calls[1].native_results_sha256,
    report.calls[1].source_native_results_sha256,
  );
  assert.deepEqual(await readJson(join(f.output, "runs/hybrid/rep-1.json")), {
    q1: {},
    q2: { "page-3": 1, "page-2": 0.5 },
  });
});

test("replay interprets Windows evidence paths using the acquisition platform", async (t) => {
  const f = await fixture(t, { schema: 3, platform: "win32" });
  const report = await replayPageRun({ run: f.input, output: f.output });
  assert.equal(report.status, "success");
  for (const call of report.calls) {
    assert.equal(call.source_cwd, f.source.searchable_root);
    assert.equal(call.native_results_sha256, call.source_native_results_sha256);
    assert.deepEqual(
      call.entities.map((item) => item.path),
      ["doc.pdf", "doc.pdf"],
    );
    assert.deepEqual(call.page_run, { "page-3": 1, "page-2": 0.5 });
  }
  assert.ok(report.stability.every((item) => item.stable === null));
});

test("incomplete populations, changed input bytes, and modified saved commands are rejected", async (t) => {
  const changes = [
    async (f) => {
      f.source.calls.pop();
      await f.save();
    },
    async (f) => {
      f.source.calls[1] = f.source.calls[0];
      await f.save();
    },
    async (f) => {
      await writeFile(join(f.input, "queries.json"), f.queryBytes + " ");
    },
    async (f) => {
      f.source.calls[0].command[2] = "rewritten query";
      await f.save();
    },
    async (f) => {
      f.source.calls[0].command[4] = "999";
      await f.save();
    },
    async (f) => {
      f.source.status = "harness_failure";
      await f.save();
    },
    async (f) => {
      f.source.protocol.id = "unknown-protocol";
      await f.save();
    },
    async (f) => {
      await writeFile(
        join(f.input, "harness-snapshot/pdf/parse.mjs"),
        "changed",
      );
    },
  ];
  for (const [index, change] of changes.entries())
    await t.test(String(index), async (t) => {
      const f = await fixture(t);
      await change(f);
      await assert.rejects(replayPageRun({ run: f.input, output: f.output }));
      await assert.rejects(readdir(join(f.output, "runs")), { code: "ENOENT" });
    });
});

test("raw/source mismatches and malformed success evidence never publish partial runs", async (t) => {
  const changes = [
    async (f) => {
      await writeFile(
        join(f.input, f.source.calls[1].evidence.path),
        "changed raw bytes",
      );
    },
    async (f) =>
      updateRaw(f, 1, (raw) => {
        raw.command[2] = "different query";
      }),
    async (f) =>
      updateRaw(f, 1, (raw) => {
        raw.result.stdout = "not detail output";
      }),
    async (f) =>
      updateRaw(f, 1, (raw) => {
        raw.result.stdout = raw.result.stdout.replace(
          "second entity",
          "changed metadata",
        );
      }),
    async (f) =>
      updateRaw(f, 1, (raw) => {
        raw.result.code = 1;
      }),
  ];
  for (const [index, change] of changes.entries())
    await t.test(String(index), async (t) => {
      const f = await fixture(t);
      await change(f);
      await assert.rejects(replayPageRun({ run: f.input, output: f.output }));
      await noCompletedRuns(f.output);
    });
});

test("source artifact traversal and symlink escapes are rejected", async (t) => {
  for (const kind of ["traversal", "symlink"])
    await t.test(kind, async (t) => {
      const f = await fixture(t);
      const outside = join(f.base, "outside.json.gz");
      await writeFile(
        outside,
        await readFile(join(f.input, f.source.calls[0].evidence.path)),
      );
      if (kind === "traversal")
        f.source.calls[0].evidence.path = "../outside.json.gz";
      else {
        await symlink(outside, join(f.input, "evidence/link.json.gz"));
        f.source.calls[0].evidence.path = "evidence/link.json.gz";
      }
      await f.save();
      await assert.rejects(
        replayPageRun({ run: f.input, output: f.output }),
        /escaped/,
      );
      await noCompletedRuns(f.output);
    });
});

test("existing outputs and source-contained output paths cannot overwrite evidence", async (t) => {
  const f = await fixture(t);
  await mkdir(f.output);
  await writeFile(join(f.output, "sentinel"), "keep");
  await assert.rejects(
    replayPageRun({ run: f.input, output: f.output }),
    /EEXIST|exist/,
  );
  assert.equal(await readFile(join(f.output, "sentinel"), "utf8"), "keep");
  await assert.rejects(
    replayPageRun({ run: f.input, output: join(f.input, "replay") }),
    /outside/,
  );
  await symlink(f.input, join(f.base, "input-alias"));
  await assert.rejects(
    replayPageRun({
      run: f.input,
      output: join(f.base, "input-alias/nested/replay"),
    }),
    /outside/,
  );
  await assert.rejects(
    replayPageRun({
      run: f.input,
      output: join(f.base, "other"),
      qrels: "hidden.json",
    }),
    /only source and output/,
  );
});

test("unknown process outcomes cannot become product misses, while recorded timeouts remain failures", async (t) => {
  for (const result of [
    {},
    { stdout: "", stderr: "", code: null, signal: null, timed_out: false },
  ]) {
    await t.test(JSON.stringify(result), async (t) => {
      const f = await fixture(t, { failure: true });
      await updateRaw(f, 0, (raw) => {
        raw.result = result;
      });
      await assert.rejects(
        replayPageRun({ run: f.input, output: f.output }),
        /process result/,
      );
      await noCompletedRuns(f.output);
    });
  }
  const f = await fixture(t, { failure: true });
  await updateRaw(f, 0, (raw) => {
    raw.result = {
      stdout: "",
      stderr: "timeout",
      code: null,
      signal: "SIGKILL",
      timed_out: true,
    };
  });
  const report = await replayPageRun({ run: f.input, output: f.output });
  assert.equal(report.status, "completed_with_product_failures");
  assert.deepEqual(report.calls[0].page_run, {});
});
