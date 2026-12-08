import test from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { readPageReport, writePageReport } from "../pdf/page-report-io.mjs";

async function fixture(t) {
  const directory = await mkdtemp(join(tmpdir(), "zg-pdf-report-io-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  return join(directory, "report.json");
}

test("page report preserves complete calls, Unicode, metadata and failures in ordinary JSON", async (t) => {
  const path = await fixture(t);
  const report = {
    schema_version: 3,
    kind: "pdf-independent-page-replay",
    status: "completed_with_product_failures",
    source_acquisition: {
      path: "../source/report.json",
      sha256: "a".repeat(64),
    },
    calls: [
      {
        query_id: "中文/emoji-📄",
        repetition: 1,
        execution_status: "success",
        entities: [
          { rank: 1, path: "政策.pdf", pages: [2, 7], matched_pages: [7] },
        ],
        pages: [{ id: "page-7", supporting_entities: [1, 3] }],
        diagnostics: { entity_count: 2 },
        source: 'first line\nsecond line\r\n"quoted" and \\backslash',
        evidence: { path: "raw/query.json.gz", sha256: "b".repeat(64) },
      },
      {
        query_id: "2",
        repetition: 5,
        execution_status: "product_failure",
        error: "timeout",
        entities: [],
        pages: [],
      },
    ],
    failures: [{ query_id: "2", error: "timeout" }],
    runs: [{ mode: "hybrid", repetition: 1, path: "runs/hybrid.json" }],
    optional: undefined,
  };
  await writePageReport(path, report);
  const expected = JSON.parse(JSON.stringify(report));
  assert.deepEqual(await readPageReport(path), expected);
  assert.deepEqual(JSON.parse(await readFile(path, "utf8")), {
    report_storage: "call-lines-v1",
    ...expected,
  });
});

test("page report supports empty and absent calls", async (t) => {
  const path = await fixture(t);
  for (const report of [
    { calls: [] },
    { status: "failed", error: "index failed" },
  ]) {
    await writePageReport(path, report);
    assert.deepEqual(await readPageReport(path), { ...report, calls: [] });
    assert.deepEqual(JSON.parse(await readFile(path, "utf8")).calls, []);
  }
});

test("page reader accepts legacy ordinary JSON reports unchanged", async (t) => {
  const path = await fixture(t);
  const report = {
    schema_version: 2,
    calls: [{ rank: 1 }],
    integrity: "verified",
  };
  for (const text of [
    JSON.stringify(report),
    JSON.stringify(report, null, 2) + "\n",
  ]) {
    await writeFile(path, text);
    assert.deepEqual(await readPageReport(path), report);
  }
});

test("page report round trips many calls whose text crosses stream chunk boundaries", async (t) => {
  const path = await fixture(t);
  const report = {
    calls: Array.from({ length: 48 }, (_, index) => ({
      query_id: String(index),
      repetition: (index % 5) + 1,
      source: `${index}:` + "原始证据📄\n".repeat(8192),
      evidence: { path: `raw/${index}.json.gz`, sha256: "c".repeat(64) },
    })),
  };
  await writePageReport(path, report);
  assert.deepEqual(await readPageReport(path), report);
});

test("page report retains special property names without changing its prototype", async (t) => {
  const path = await fixture(t);
  const report = JSON.parse(
    '{"__proto__":{"polluted":true},"constructor":"metadata","calls":[]}',
  );
  await writePageReport(path, report);
  const actual = await readPageReport(path);
  assert.deepEqual(actual, report);
  assert.equal(Object.getPrototypeOf(actual), Object.prototype);
  assert.equal(Object.hasOwn(actual, "__proto__"), true);
  assert.equal(actual.polluted, undefined);
});

test("page reader rejects truncated and malformed call-line reports", async (t) => {
  const path = await fixture(t);
  const prefix = '{\n"report_storage":"call-lines-v1",\n';
  const malformed = {
    truncated_metadata: prefix,
    truncated_call: prefix + '"calls":[\n{"query_id":',
    missing_closing_object: prefix + '"calls":[\n]\n',
    duplicate_metadata:
      prefix + '"status":"success",\n"status":"failed",\n"calls":[\n]\n}\n',
    reserved_marker: prefix + '"report_storage":"other",\n"calls":[\n]\n}\n',
    missing_metadata_comma: prefix + '"status":"success"\n"calls":[\n]\n}\n',
    missing_call_comma: prefix + '"calls":[\n{}\n{}\n]\n}\n',
    first_call_comma: prefix + '"calls":[\n,{}\n]\n}\n',
    trailing_content: prefix + '"calls":[\n]\n}\n{}\n',
  };
  for (const [name, text] of Object.entries(malformed)) {
    await writeFile(path, text);
    await assert.rejects(
      readPageReport(path),
      { name: /AssertionError|SyntaxError/ },
      name,
    );
  }
});
