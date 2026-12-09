import { readPageReport, writePageReport } from "./page-report-io.mjs";
import assert from "node:assert/strict";
import {
  appendFile,
  mkdir,
  readFile,
  realpath,
  rename,
  rm,
  writeFile,
} from "node:fs/promises";
import {
  basename,
  dirname,
  isAbsolute,
  join,
  posix,
  relative,
  resolve,
  win32,
} from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { parseArgs, promisify } from "node:util";
import { gunzip } from "node:zlib";
import {
  fileHash,
  inside,
  objectHash,
  sha256,
  writeJson,
} from "../core/io.mjs";
import { parseDetail } from "./parse.mjs";
import {
  PAGE_PROTOCOL,
  rankPages,
  validateManifest,
  validateQueries,
} from "./page-ranking.mjs";

const decompress = promisify(gunzip);
const here = dirname(fileURLToPath(import.meta.url));
const suiteRoot = resolve(here, "..");
const MODES = ["hybrid", "fts", "vector"];
const LEGACY = {
  id: "pdf-independent-pages-v1",
  ordering:
    "native entity rank, then ascending physical page; first occurrence wins",
  score: "1 / independent page rank",
  missing_pages:
    "never infer intermediate pages or fill with unreturned corpus pages",
};
const keyOf = (call) =>
  JSON.stringify([call.mode, call.query_id, call.repetition]);
const positive = (value, label) =>
  assert.ok(
    Number.isSafeInteger(value) && value > 0,
    `${label} must be a positive integer`,
  );
const hashValue = (value) =>
  assert.match(value, /^[a-f0-9]{64}$/, "SHA-256 required");
const compact = (item) => ({
  rank: item.rank,
  path: item.path,
  pages: item.pages,
  ...(item.matched_pages === undefined
    ? {}
    : { matched_pages: item.matched_pages }),
});
const withoutMatched = (item) => {
  const legacy = { ...item };
  delete legacy.matched_pages;
  return legacy;
};

async function canonicalOutput(path) {
  let ancestor = resolve(path);
  const missing = [];
  for (;;) {
    try {
      return resolve(await realpath(ancestor), ...missing.reverse());
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      missing.push(basename(ancestor));
      const parent = dirname(ancestor);
      if (parent === ancestor) throw error;
      ancestor = parent;
    }
  }
}

function validateResult(result, status) {
  assert.ok(
    result &&
      typeof result.stdout === "string" &&
      typeof result.stderr === "string" &&
      typeof result.timed_out === "boolean" &&
      (result.signal === null || typeof result.signal === "string") &&
      (result.code === null || Number.isInteger(result.code)),
    "complete raw process result required",
  );
  if (status === "success") {
    assert.equal(
      result.code,
      0,
      "successful source call has no successful raw result",
    );
    assert.equal(result.timed_out, false, "successful source call timed out");
    assert.equal(result.signal, null, "successful source call was signalled");
  } else {
    assert.ok(
      (Number.isInteger(result.code) && result.code !== 0) ||
        (result.code === null && (result.timed_out || Boolean(result.signal))),
      "product failure lacks a recorded failed process result",
    );
  }
}

// Raw artifact names are resolved under the moved acquisition directory, never
// under its historical cwd. Check real paths as well to reject symlink escapes.
async function sourcePath(root, name) {
  assert.ok(
    typeof name === "string" &&
      name &&
      !name.includes("\0") &&
      !isAbsolute(name),
    "relative source artifact path required",
  );
  const path = resolve(root, name);
  assert.ok(
    inside(root, path) && path !== root,
    "source artifact escaped acquisition",
  );
  const actual = await realpath(path);
  assert.ok(
    inside(root, actual) && actual !== root,
    "source artifact symlink escaped acquisition",
  );
  return actual;
}

async function snapshotHarness(destination) {
  const hashes = {};
  async function visit(path) {
    assert.ok(inside(suiteRoot, path), "replay dependency escaped suite");
    const name = relative(suiteRoot, path).replaceAll("\\", "/");
    if (Object.hasOwn(hashes, name)) return;
    const bytes = await readFile(path);
    hashes[name] = sha256(bytes);
    await mkdir(dirname(join(destination, name)), { recursive: true });
    await writeFile(join(destination, name), bytes);
    for (const match of bytes
      .toString("utf8")
      .matchAll(/(?:\bfrom\s*|\bimport\s*)["'](\.{1,2}\/[^"']+)["']/g))
      await visit(resolve(dirname(path), match[1]));
  }
  await visit(fileURLToPath(import.meta.url));
  return hashes;
}

function validateProtocol(source) {
  assert.ok(
    [2, 3].includes(source.schema_version),
    "source acquisition schema must be 2 or 3",
  );
  assert.equal(
    source.kind,
    "pdf-independent-page-acquisition",
    "source must be an acquisition, not another replay",
  );
  assert.equal(
    source.integrity,
    "verified",
    "source acquisition integrity is not verified",
  );
  assert.ok(
    ["success", "completed_with_product_failures"].includes(source.status),
    "source acquisition is incomplete or failed",
  );
  const protocol = source.protocol;
  assert.ok(
    protocol && typeof protocol.model === "string" && protocol.model,
    "source retrieval model required",
  );
  const expected = source.schema_version === 2 ? LEGACY : PAGE_PROTOCOL;
  for (const [name, value] of Object.entries(expected)) {
    if (!["entity_limit", "page_limit"].includes(name))
      assert.deepEqual(
        protocol[name],
        value,
        `unsupported source protocol: ${name}`,
      );
  }
  for (const name of ["entity_limit", "page_limit", "repetitions"])
    positive(protocol[name], name);
  assert.ok(
    Array.isArray(protocol.modes) &&
      protocol.modes.length &&
      new Set(protocol.modes).size === protocol.modes.length &&
      protocol.modes.every((mode) => MODES.includes(mode)),
    "invalid source modes",
  );
  assert.equal(protocol.preview, "detail");
  assert.equal(protocol.refresh, "off");
  assert.equal(protocol.transport, "direct-cli");
  assert.ok(
    ["cpu", "remote"].includes(protocol.device),
    "unsupported source device",
  );
  assert.ok(
    typeof source.searchable_root === "string" &&
      ((source.environment?.platform ?? process.platform) === "win32"
        ? win32
        : posix
      ).isAbsolute(source.searchable_root),
    "historical acquisition cwd required",
  );
  assert.ok(
    typeof source.candidate?.cli === "string" && source.candidate.cli,
    "source candidate identity required",
  );
  hashValue(source.candidate.sha256);
  assert.equal(
    objectHash(source.candidate.files),
    source.candidate.sha256,
    "source candidate identity is inconsistent",
  );
}

function validateCommand(call, source, query) {
  const command = call.command;
  assert.ok(
    Array.isArray(command) &&
      command.every((value) => typeof value === "string"),
    "source command must be a string array",
  );
  assert.equal(
    command[0],
    source.candidate.cli,
    "source command candidate differs",
  );
  assert.deepEqual(
    command.slice(1, 14),
    [
      `--${call.mode}`,
      query.query,
      "--limit",
      String(source.protocol.entity_limit),
      "--preview",
      "detail",
      "--refresh",
      "off",
      "--mode",
      "direct",
      "--color",
      "never",
      "--model-cache",
    ],
    "source command differs from query or acquisition protocol",
  );
  assert.ok(command[14], "source model-cache argument required");
  assert.deepEqual(
    command.slice(15),
    source.protocol.device === "remote"
      ? ["--allow-remote"]
      : ["--device", "cpu"],
  );
  assert.equal(
    call.cwd,
    source.searchable_root,
    "source call cwd differs from acquisition",
  );
  assert.ok(
    Number.isFinite(call.elapsed_ms) && call.elapsed_ms >= 0,
    "source elapsed time required",
  );
}

async function loadSource(input) {
  const reportPath = await sourcePath(input, "report.json");
  const reportHash = await fileHash(reportPath);
  const source = await readPageReport(reportPath);
  validateProtocol(source);
  const manifestBytes = await readFile(
    await sourcePath(input, "manifest.json"),
  );
  const queryBytes = await readFile(await sourcePath(input, "queries.json"));
  assert.equal(
    sha256(manifestBytes),
    source.inputs.manifest_sha256,
    "source manifest bytes changed",
  );
  assert.equal(
    sha256(queryBytes),
    source.inputs.queries_sha256,
    "source query bytes changed",
  );
  const manifest = validateManifest(JSON.parse(manifestBytes));
  const queries = validateQueries(JSON.parse(queryBytes));
  assert.deepEqual(
    manifest.dataset,
    source.dataset,
    "source dataset identity differs",
  );
  const queryById = new Map(queries.map((query) => [query.id, query]));
  assert.ok(
    Array.isArray(source.calls) && Array.isArray(source.failures),
    "source calls/failures required",
  );
  assert.equal(
    source.calls.length,
    queries.length * source.protocol.modes.length * source.protocol.repetitions,
    "incomplete source query population",
  );
  const seen = new Set(),
    failed = new Set();
  for (const call of source.calls) {
    assert.ok(
      queryById.has(call.query_id) && source.protocol.modes.includes(call.mode),
      "unexpected source query or mode",
    );
    positive(call.repetition, "source repetition");
    assert.ok(
      call.repetition <= source.protocol.repetitions,
      "unexpected source repetition",
    );
    const key = keyOf(call);
    assert.ok(!seen.has(key), "duplicate source query/mode/repetition");
    seen.add(key);
    assert.ok(
      ["success", "product_failure"].includes(call.execution_status),
      "source contains a harness failure",
    );
    if (call.execution_status === "product_failure") failed.add(key);
    validateCommand(call, source, queryById.get(call.query_id));
    hashValue(call.evidence?.sha256);
    hashValue(call.native_results_sha256);
  }
  assert.equal(
    source.failures.length,
    failed.size,
    "source failure count differs",
  );
  assert.deepEqual(
    new Set(source.failures.map(keyOf)),
    failed,
    "source failure records differ",
  );
  assert.equal(
    source.status,
    failed.size ? "completed_with_product_failures" : "success",
    "source status contradicts its calls",
  );
  assert.ok(
    source.harness && Object.keys(source.harness).length,
    "source harness identity required",
  );
  for (const [name, hash] of Object.entries(source.harness)) {
    hashValue(hash);
    assert.equal(
      await fileHash(await sourcePath(input, `harness-snapshot/${name}`)),
      hash,
      "saved acquisition harness changed",
    );
  }
  assert.ok(Array.isArray(source.runs));
  assert.equal(
    source.runs.length,
    source.protocol.modes.length * source.protocol.repetitions,
    "incomplete source run exports",
  );
  const runKeys = new Set();
  for (const entry of source.runs) {
    assert.ok(source.protocol.modes.includes(entry.mode));
    positive(entry.repetition, "source run repetition");
    assert.ok(entry.repetition <= source.protocol.repetitions);
    const key = JSON.stringify([entry.mode, entry.repetition]);
    assert.ok(!runKeys.has(key), "duplicate source run export");
    runKeys.add(key);
    const bytes = await readFile(await sourcePath(input, entry.path));
    assert.equal(sha256(bytes), entry.sha256, "source run bytes changed");
    const run = JSON.parse(bytes);
    assert.deepEqual(
      Object.keys(run).sort(),
      [...queryById.keys()].sort(),
      "source run population differs",
    );
    for (const call of source.calls.filter(
      (call) =>
        call.mode === entry.mode && call.repetition === entry.repetition,
    ))
      assert.deepEqual(
        run[call.query_id],
        call.page_run,
        "source run differs from its call record",
      );
  }
  return { source, reportHash, manifestBytes, queryBytes, manifest, queries };
}

/** Reparse verified public evidence; no native process, index or model is used. */
export async function replayPageRun(options, { onProgress = () => {} } = {}) {
  for (const key of ["run", "output"])
    assert.ok(
      typeof options[key] === "string" && options[key],
      `--${key} required`,
    );
  assert.deepEqual(
    Object.keys(options).sort(),
    ["output", "run"],
    "replay accepts only source and output paths; no qrels or retrieval options",
  );
  const input = await realpath(resolve(options.run)),
    output = await canonicalOutput(options.output);
  assert.ok(
    !inside(input, output),
    "replay output must be outside the source acquisition",
  );
  const { source, reportHash, manifestBytes, queryBytes, manifest, queries } =
    await loadSource(input);
  const documentPaths = new Map(
    manifest.documents.map((document) => [document.path, document.path]),
  );
  await mkdir(dirname(output), { recursive: true });
  await mkdir(output); // Never overwrite an acquisition or a previous replay.
  const protocol = {
    ...source.protocol,
    ...PAGE_PROTOCOL,
    entity_limit: source.protocol.entity_limit,
    page_limit: source.protocol.page_limit,
  };
  const report = {
    schema_version: 3,
    kind: "pdf-independent-page-replay",
    dataset: manifest.dataset,
    protocol,
    inputs: { ...source.inputs },
    status: "running",
    integrity: "pending",
    calls: [],
    failures: [],
    stability: [],
    evidence_root: relative(output, input).replaceAll("\\", "/"),
    source_acquisition: {
      path: relative(output, input).replaceAll("\\", "/"),
      report_sha256: reportHash,
      schema_version: source.schema_version,
      kind: source.kind,
      status: source.status,
      integrity: source.integrity,
      candidate: source.candidate,
      protocol: source.protocol,
      inputs: source.inputs,
      harness: source.harness,
      environment: source.environment,
      started_at: source.started_at,
      finished_at: source.finished_at,
      index_before: source.index_before,
      index_after: source.index_after,
      models: source.models,
      remote_embedding: source.remote_embedding,
    },
    replay: {
      new_retrieval: false,
      started_at: new Date().toISOString(),
      environment: {
        node: process.version,
        platform: process.platform,
        arch: process.arch,
      },
      harness: {},
    },
  };
  const pendingRuns = join(output, "pending-runs");
  let current;
  try {
    await writeFile(join(output, "manifest.json"), manifestBytes);
    await writeFile(join(output, "queries.json"), queryBytes);
    report.replay.harness = await snapshotHarness(
      join(output, "harness-snapshot"),
    );
    const runs = new Map(
      source.protocol.modes.map((mode) => [
        mode,
        Array.from({ length: source.protocol.repetitions }, () => new Map()),
      ]),
    );
    for (const [index, call] of source.calls.entries()) {
      current = {
        query_id: call.query_id,
        mode: call.mode,
        repetition: call.repetition,
        execution_status: call.execution_status,
        source_call_index: index,
        source_call_sha256: objectHash(call),
        source_command: call.command,
        source_cwd: call.cwd,
        source_elapsed_ms: call.elapsed_ms,
        source_native_results_sha256: call.native_results_sha256,
        evidence: { ...call.evidence },
        ...(call.error === undefined ? {} : { source_error: call.error }),
      };
      const bytes = await readFile(await sourcePath(input, call.evidence.path));
      assert.equal(
        sha256(bytes),
        call.evidence.sha256,
        "raw evidence hash mismatch",
      );
      const raw = JSON.parse(await decompress(bytes));
      for (const name of [
        "query_id",
        "mode",
        "repetition",
        "command",
        "cwd",
        "elapsed_ms",
        "execution_status",
        "error",
      ])
        assert.deepEqual(
          raw[name],
          call[name],
          `raw/source call mismatch: ${name}`,
        );
      validateResult(raw.result, call.execution_status);
      let parsed = [];
      if (call.execution_status === "success") {
        parsed = parseDetail(raw.result.stdout, {
          root: raw.cwd,
          documents: manifest.documents,
          limit: protocol.entity_limit,
          platform: source.environment?.platform ?? process.platform,
        });
      }
      const sourceParsed =
        source.schema_version === 2 ? parsed.map(withoutMatched) : parsed;
      assert.equal(
        objectHash(sourceParsed),
        call.native_results_sha256,
        "source parsed metadata hash differs from raw evidence",
      );
      assert.deepEqual(
        sourceParsed.map(compact),
        call.entities,
        "source native entity metadata differs from raw evidence",
      );
      current.native_results_sha256 = objectHash(parsed);
      // Parser path slices can retain an entire multi-MB stdout string. Reuse
      // the manifest's small canonical path strings in the retained report.
      current.entities = parsed.map((item) => ({
        ...compact(item),
        path: documentPaths.get(item.path),
      }));
      const adapted = rankPages(current.entities, manifest, {
        entityLimit: protocol.entity_limit,
        pageLimit: protocol.page_limit,
      });
      Object.assign(current, {
        pages: adapted.pages,
        page_run: adapted.run,
        diagnostics: adapted.diagnostics,
      });
      report.calls.push(current);
      if (current.execution_status === "product_failure")
        report.failures.push(current);
      runs.get(call.mode)[call.repetition - 1].set(call.query_id, adapted.run);
      await appendFile(
        join(output, "calls.jsonl"),
        JSON.stringify(current) + "\n",
      );
      current = null;
      onProgress({
        phase: "replay",
        completed_calls: report.calls.length,
        planned_calls: source.calls.length,
      });
    }
    for (const mode of protocol.modes)
      for (const query of queries) {
        const group = report.calls.filter(
          (call) => call.mode === mode && call.query_id === query.id,
        );
        report.stability.push({
          mode,
          query_id: query.id,
          repetitions: group.length,
          stable:
            group.length < 2
              ? null
              : group.every((call) => call.execution_status === "success") &&
                new Set(
                  group.map((call) =>
                    objectHash({
                      native_results_sha256: call.native_results_sha256,
                      pages: call.pages,
                    }),
                  ),
                ).size === 1,
        });
      }
    assert.equal(
      await fileHash(await sourcePath(input, "report.json")),
      reportHash,
      "source report changed during replay",
    );
    assert.equal(
      await fileHash(await sourcePath(input, "manifest.json")),
      sha256(manifestBytes),
      "source manifest changed during replay",
    );
    assert.equal(
      await fileHash(await sourcePath(input, "queries.json")),
      sha256(queryBytes),
      "source queries changed during replay",
    );
    for (const [name, hash] of Object.entries(report.replay.harness))
      assert.equal(
        await fileHash(join(suiteRoot, name)),
        hash,
        "replay harness changed while running",
      );
    const exports = [];
    for (const [mode, repetitions] of runs)
      for (const [index, run] of repetitions.entries()) {
        const name = `${mode}/rep-${index + 1}.json`;
        await writeJson(join(pendingRuns, name), Object.fromEntries(run));
        exports.push({
          mode,
          repetition: index + 1,
          path: `runs/${name}`,
          sha256: await fileHash(join(pendingRuns, name)),
        });
      }
    await rename(pendingRuns, join(output, "runs"));
    report.runs = exports;
    report.status = report.failures.length
      ? "completed_with_product_failures"
      : "success";
    report.integrity = "verified";
    report.replay.raw_calls_verified = report.calls.length;
    report.replay.finished_at = new Date().toISOString();
    await writePageReport(join(output, "report.json"), report);
    return report;
  } catch (error) {
    await rm(pendingRuns, { recursive: true, force: true });
    await rm(join(output, "runs"), { recursive: true, force: true });
    delete report.runs;
    if (current) {
      current.execution_status = "harness_failure";
      current.error = String(error);
      report.calls.push(current);
      report.failures.push(current);
      await appendFile(
        join(output, "calls.jsonl"),
        JSON.stringify(current) + "\n",
      );
    }
    report.status = "harness_failure";
    report.integrity = "failed";
    report.error = String(error);
    report.replay.finished_at = new Date().toISOString();
    await writePageReport(join(output, "report.json"), report);
    throw error;
  }
}

export const HELP = `Replay saved PDF acquisitions with the current page adapter, without retrieval.
Required: --run SOURCE_ACQUISITION_DIR --output NEW_DIR
Accepts verified schema 2/3 acquisitions, preserves all query/mode/repetition calls,
and writes standard page runs for the separate page-score.py command. No qrels are read.`;

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(resolve(process.argv[1])).href
) {
  const { values } = parseArgs({
    options: {
      run: { type: "string" },
      output: { type: "string" },
      help: { type: "boolean" },
    },
  });
  if (values.help) console.log(HELP);
  else
    replayPageRun(values)
      .then((report) => {
        console.log(
          JSON.stringify({
            output: resolve(values.output),
            status: report.status,
            calls: report.calls.length,
            failures: report.failures.length,
            new_retrieval: false,
          }),
        );
        if (report.status !== "success") process.exitCode = 1;
      })
      .catch((error) => {
        console.error(error);
        process.exitCode = 1;
      });
}
