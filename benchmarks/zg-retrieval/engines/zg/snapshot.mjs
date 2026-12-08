// Passive audit through the native candidate's public status command.
import assert from "node:assert/strict";
import { mkdir, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { isAbsolute, join, resolve } from "node:path";
import { stripVTControlCharacters } from "node:util";
import { fileHash, objectHash, run, writeJson } from "../../core/lib.mjs";
import {
  summarizeIndexSettings,
  validateInputBudget,
} from "../../core/index-settings.mjs";

function required(pattern, text, label) {
  const match = pattern.exec(text);
  assert.ok(match, `native status omitted ${label}`);
  return match;
}

export class NativeIndexProductError extends Error {}

function requireSearchable(condition, message) {
  if (!condition) throw new NativeIndexProductError(message);
}

async function writeStatusEvidence(output, result) {
  await writeFile(join(output, "status.txt"), result.stdout);
  await writeFile(join(output, "status.stderr.txt"), result.stderr);
  await writeJson(join(output, "status-exit.json"), {
    code: result.code,
    signal: result.signal,
    timed_out: result.timed_out,
  });
}

function parseLegacyStatus(stdout) {
  const state = required(
    /^Workspace index: (ready|missing)$/m,
    stdout,
    "state",
  )[1];
  const root = required(/^Root: (.+)$/m, stdout, "root")[1];
  const indexPath = required(/^Index path: (.+)$/m, stdout, "index path")[1];
  const embedding = required(/^Embedding: (\S+)$/m, stdout, "embedding")[1];
  const files = required(
    /^Files: scanned=(\d+) indexed=(\d+) pending=(\d+) failed=(\d+)$/m,
    stdout,
    "file counts",
  );
  const entities = required(/^Entities: (\d+)$/m, stdout, "entity count")[1];
  const bytes = required(
    /^Indexed source size: (\d+) bytes$/m,
    stdout,
    "indexed source size",
  )[1];
  return {
    state,
    root,
    index_path: indexPath,
    embedding,
    files_scanned: Number(files[1]),
    files_indexed: Number(files[2]),
    files_pending: Number(files[3]),
    files_failed: Number(files[4]),
    entities_indexed: Number(entities),
    indexed_source_bytes: Number(bytes),
  };
}

function groupedCount(value, label) {
  assert.match(value, /^(?:\d+|[1-9]\d{0,2}(?:,\d{3})+)$/, `invalid ${label}`);
  const count = Number(value.replaceAll(",", ""));
  assert.ok(Number.isSafeInteger(count) && count >= 0, `invalid ${label}`);
  return count;
}

function expandHome(path, home) {
  if (path === "~") return home;
  if (path.startsWith("~/") || path.startsWith("~\\"))
    return join(home, path.slice(2));
  return path;
}

function parseGroupedStatus(stdout, home) {
  const heading = required(
    /^(✓ Workspace index is ready|! Workspace index needs an update|✗ Workspace index failed|○ Workspace indexing is disabled|○ Workspace index is not created|\? Workspace index is not configured|\? Workspace index status is unknown|! Workspace index requires a rebuild)\n {2}(.+)$/m,
    stdout,
    "state",
  );
  requireSearchable(
    heading[1] === "✓ Workspace index is ready",
    "native index is not ready",
  );
  const root = expandHome(heading[2], home);
  assert.ok(isAbsolute(root), "native status root is not absolute");
  const storage = required(/^ {2}Storage +(.+)$/m, stdout, "index path")[1];
  const embedding = required(/^ {2}Embedding +(\S+)$/m, stdout, "embedding")[1];
  const coverage = required(
    /^ {2}Coverage +\S+ +(\d+)% +([\d,]+) \/ ([\d,]+) files$/m,
    stdout,
    "file counts",
  );
  const completed = groupedCount(coverage[2], "completed files");
  const scanned = groupedCount(coverage[3], "scanned files");
  const queue = required(
    /^ {2}Queue +([\d,]+) pending · ([\d,]+) failed$/m,
    stdout,
    "queue counts",
  );
  // Coverage counts unchanged files, not stored/indexed files. They coincide
  // only for a fully ready scan: no pending, failed, added, modified or deleted
  // files (InfoResult::index_status and get_workspace_index_status).
  requireSearchable(
    completed === scanned && (scanned === 0 || coverage[1] === "100"),
    "native index coverage is incomplete",
  );
  if (/^ {2}Changes /m.test(stdout)) {
    const changes = required(
      /^ {2}Changes +([\d,]+) added · ([\d,]+) modified · ([\d,]+) deleted$/m,
      stdout,
      "change counts",
    );
    requireSearchable(
      changes
        .slice(1)
        .every((value) => groupedCount(value, "changed files") === 0),
      "native index still has changed files",
    );
  }
  return {
    state: "ready",
    root,
    index_path: resolve(root, expandHome(storage, home)),
    embedding,
    files_scanned: scanned,
    files_indexed: completed,
    files_pending: groupedCount(queue[1], "pending files"),
    files_failed: groupedCount(queue[2], "failed files"),
    entities_indexed: groupedCount(
      required(/^ {2}Entities +([\d,]+)$/m, stdout, "entity count")[1],
      "entity count",
    ),
    indexed_source_bytes: groupedCount(
      required(
        /^ {2}Source size +([\d,]+) bytes$/m,
        stdout,
        "indexed source size",
      )[1],
      "indexed source size",
    ),
  };
}

function parseStatusDiagnostics(stderr) {
  const diagnostics = stripVTControlCharacters(stderr)
    .replaceAll("\r\n", "\n")
    .split("\n")
    .filter((line) => line.startsWith("Status diagnostics: "))
    .map((line) => line.slice("Status diagnostics: ".length))
    // Historical candidates only reported indexed=true/false here.
    .filter((line) => !/^indexed=(true|false)$/.test(line));
  if (diagnostics.length === 0) return null;
  assert.equal(diagnostics.length, 1, "ambiguous native status diagnostics");
  const { state, info } = JSON.parse(diagnostics[0]);
  assert.ok(
    [
      "ready",
      "stale",
      "failed",
      "unknown",
      "uninitialized",
      "disabled",
      "missing",
      "rebuild_required",
    ].includes(state),
    "native diagnostics omitted a valid state",
  );
  requireSearchable(state === "ready", "native index is not ready");
  assert.equal(
    info?.indexed,
    true,
    "ready native diagnostics must have an index",
  );
  assert.equal(
    info.index_policy,
    "enabled",
    "ready native index must be enabled",
  );
  assert.equal(
    info.compatibility?.status,
    "compatible",
    "ready native index must be compatible",
  );
  assert.ok(
    typeof info.root === "string" && isAbsolute(info.root),
    "native status root is not absolute",
  );
  assert.ok(
    typeof info.index_path === "string" && isAbsolute(info.index_path),
    "native status index path is not absolute",
  );
  const embedding = info.workspace_index?.embedding;
  assert.ok(
    typeof embedding?.provider === "string" &&
      embedding.provider.length > 0 &&
      typeof embedding?.model === "string" &&
      embedding.model.length > 0,
    "native diagnostics omitted embedding",
  );
  const stats = info.status;
  if (stats?.fragments_indexed != null)
    assert.ok(
      Number.isSafeInteger(stats.fragments_indexed) &&
        stats.fragments_indexed >= 0,
      "invalid fragments_indexed",
    );
  for (const name of [
    "files_scanned",
    "files_indexed",
    "files_pending",
    "files_failed",
    "files_added",
    "files_modified",
    "files_deleted",
    "files_unchanged",
    "entities_indexed",
    "indexed_size_bytes",
  ]) {
    assert.ok(
      Number.isSafeInteger(stats?.[name]) && stats[name] >= 0,
      `invalid ${name}`,
    );
  }
  requireSearchable(
    stats.files_added === 0 &&
      stats.files_modified === 0 &&
      stats.files_deleted === 0,
    "native index still has changed files",
  );
  requireSearchable(
    stats.files_unchanged === stats.files_scanned,
    "native index coverage is incomplete",
  );
  return {
    state,
    root: info.root,
    index_path: info.index_path,
    embedding: `${embedding.provider}/${embedding.model}`,
    input_budget: validateInputBudget(
      embedding.input_budget_v2 ?? embedding.input_budget ?? null,
    ),
    files_scanned: stats.files_scanned,
    files_indexed: stats.files_indexed,
    files_pending: stats.files_pending,
    files_failed: stats.files_failed,
    entities_indexed: stats.entities_indexed,
    ...(stats.fragments_indexed != null
      ? { fragments_indexed: stats.fragments_indexed }
      : {}),
    indexed_source_bytes: stats.indexed_size_bytes,
  };
}

export function parseNativeStatus(
  stdout,
  { home = homedir(), stderr = "" } = {},
) {
  const text = stripVTControlCharacters(stdout).replaceAll("\r\n", "\n");
  const status =
    parseStatusDiagnostics(stderr) ??
    (/^Workspace index: /m.test(text)
      ? parseLegacyStatus(text)
      : parseGroupedStatus(text, home));
  status.input_budget ??= null;
  summarizeIndexSettings([
    {
      id: status.root,
      model: status.embedding,
      input_budget: status.input_budget,
    },
  ]);
  for (const [name, value] of Object.entries(status))
    if (typeof value === "number")
      assert.ok(Number.isSafeInteger(value) && value >= 0, `invalid ${name}`);
  requireSearchable(status.state === "ready", "native index is not ready");
  requireSearchable(
    status.files_pending === 0,
    "native index still has pending files",
  );
  requireSearchable(
    status.files_failed === 0,
    "native index contains failed files",
  );
  requireSearchable(
    status.files_indexed > 0,
    "native index contains no indexed files",
  );
  requireSearchable(
    status.entities_indexed > 0,
    "native index contains no entities",
  );
  return status;
}

export async function snapshotIndex({
  cli,
  root,
  output,
  env,
  runStatus = run,
}) {
  await mkdir(output, { recursive: true });
  let result;
  try {
    result = await runStatus(
      cli,
      ["--status", root, "--mode", "direct", "--check-ready", "--debug"],
      { env, cwd: root },
    );
  } catch (error) {
    if (error.result) await writeStatusEvidence(output, error.result);
    throw error;
  }
  await writeStatusEvidence(output, result);
  const status = parseNativeStatus(result.stdout, {
    home: env?.HOME,
    stderr: result.stderr,
  });
  assert.equal(
    status.root,
    root,
    "native status resolved a different workspace root",
  );
  const identity = {
    embedding: status.embedding,
    input_budget: status.input_budget,
    files_scanned: status.files_scanned,
    files_indexed: status.files_indexed,
    files_pending: status.files_pending,
    files_failed: status.files_failed,
    entities_indexed: status.entities_indexed,
    ...(status.fragments_indexed != null
      ? { fragments_indexed: status.fragments_indexed }
      : {}),
    indexed_source_bytes: status.indexed_source_bytes,
  };
  await writeJson(join(output, "status.json"), status);
  const summary = {
    schema_version: 3,
    kind: "rust-public-status",
    logical_content_sha256: objectHash(identity),
    files: status.files_indexed,
    entities: status.entities_indexed,
    fragments: status.fragments_indexed ?? null,
    index_settings: {
      model: status.embedding,
      input_budget: status.input_budget,
    },
    failed_files: [],
    identity_excludes: [
      "index storage layout",
      "index path",
      "locks and process state",
      "filesystem timestamps",
    ],
    stages: {
      corpus_scan: "available_as_public_aggregate_counts",
      persisted_chunks_and_vectors: "not_exposed_by_public_rust_interface",
      actual_embedding_inputs: "not_available",
      preselection_candidates: "not_available",
      fusion_and_selection: "not_available",
      final_visible_output: "available_in_raw_responses",
    },
  };
  summary.artifacts = Object.fromEntries(
    await Promise.all(
      ["status.txt", "status.stderr.txt", "status.json"].map(async (path) => [
        path,
        await fileHash(join(output, path)),
      ]),
    ),
  );
  await writeJson(join(output, "summary.json"), summary);
  return summary;
}
