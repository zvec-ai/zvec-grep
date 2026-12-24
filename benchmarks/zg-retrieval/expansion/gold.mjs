import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { readFile, realpath } from "node:fs/promises";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { inside, sha256 } from "../core/io.mjs";
import { relativePath } from "../core/response.mjs";
import { summarizeDiagnosticRetrieval } from "../metrics/entities.mjs";
import { PILOT_SUITES_BY_ID, pilotUsesBytes } from "./config.mjs";
import { applyCorrections, labelSources } from "./corrections.mjs";

const goldDirectory = fileURLToPath(new URL("./gold/", import.meta.url));
const hashPattern = /^[a-f0-9]{64}$/;

export function validatePilotGold(gold, lock, lockBytes, revisedSources) {
  const config = PILOT_SUITES_BY_ID[lock.suite];
  assert.equal(
    gold.schema_version,
    config.baseGoldVersion ?? config.goldVersion,
  );
  assert.equal(gold.suite, lock.suite);
  assert.equal(
    gold.source_lock_sha256,
    sha256(lockBytes),
    "Gold source lock changed",
  );
  assert.deepEqual(
    Object.keys(gold.tasks).sort(),
    lock.tasks.map((task) => task.id).sort(),
  );

  for (const task of lock.tasks) {
    const entry = gold.tasks[task.id];
    const originals = revisedSources?.get(task.id) ?? labelSources(task);
    const expectedPaths = [
      ...new Set([...originals.values()].map(({ path }) => path)),
    ];
    assert.deepEqual(
      entry.files.map(({ path }) => path),
      expectedPaths,
    );
    for (const file of entry.files) {
      assert.ok(relativePath(file.path), "Gold requires a relative path");
      assert.match(file.sha256, hashPattern);
      assert.ok(Number.isSafeInteger(file.bytes) && file.bytes > 0);
    }
    const files = new Map(entry.files.map((file) => [file.path, file]));
    const seen = new Set();
    const spans = new Set();
    for (const target of entry.targets) {
      const original = originals.get(target.source_id);
      assert.equal(
        target.path,
        original?.path,
        "Gold target does not match its original label",
      );
      assert.ok(!seen.has(target.source_id), "Duplicate Gold source ID");
      seen.add(target.source_id);
      assert.ok(typeof target.reason === "string" && target.reason.trim());
      const grouped = target.evidence_sets !== undefined;
      if (nameIsScifact(task.id))
        assert.ok(grouped, "SciFact requires its original evidence sets");
      if (grouped) {
        assert.ok(
          gold.schema_version >= 2,
          "Evidence sets require Gold schema 2",
        );
        assert.ok(
          Array.isArray(target.evidence_sets) && target.evidence_sets.length,
          "Empty evidence alternatives",
        );
        for (const field of [
          "start_line",
          "end_line",
          "start_byte",
          "end_byte",
          "sha256",
        ])
          assert.equal(
            target[field],
            undefined,
            "Grouped target also has a flat span",
          );
      }
      const ids = new Set(),
        alternatives = new Set();
      for (const group of grouped
        ? target.evidence_sets
        : [{ spans: [target] }]) {
        if (grouped) {
          assert.ok(
            typeof group.id === "string" &&
              group.id.trim() &&
              !ids.has(group.id),
            "Missing or duplicate evidence set ID",
          );
          ids.add(group.id);
        }
        assert.ok(
          Array.isArray(group.spans) && group.spans.length,
          "Empty evidence set",
        );
        const members = new Set();
        for (const range of group.spans) {
          const { start_line, end_line, start_byte, end_byte } = range;
          assert.ok(
            [start_line, end_line, start_byte, end_byte].every(
              Number.isSafeInteger,
            ),
          );
          assert.ok(start_line > 0 && end_line >= start_line);
          assert.ok(
            start_byte >= 0 &&
              end_byte > start_byte &&
              end_byte <= files.get(target.path).bytes,
          );
          if (original.start_line !== undefined) {
            assert.equal(start_line, original.start_line);
            assert.equal(end_line, original.end_line);
          }
          const span = JSON.stringify([target.path, start_byte, end_byte]);
          assert.ok(
            !members.has(span),
            "Duplicate span within an evidence set",
          );
          members.add(span);
          if (!grouped) {
            assert.ok(!spans.has(span), "Duplicate Gold source span");
            spans.add(span);
          }
          assert.match(range.sha256, hashPattern);
        }
        const alternative = JSON.stringify([...members].sort());
        assert.ok(
          !alternatives.has(alternative),
          "Duplicate evidence alternative",
        );
        alternatives.add(alternative);
        if (nameIsScifact(task.id)) {
          assert.ok(Array.isArray(group.scifact_sentences));
          assert.equal(group.scifact_sentences.length, group.spans.length);
          assert.ok(
            group.scifact_sentences.every(
              (id) => Number.isSafeInteger(id) && id >= 0,
            ),
          );
          assert.equal(
            new Set(group.scifact_sentences).size,
            group.scifact_sentences.length,
          );
        }
      }
    }
    for (const { source_id, reason } of entry.unresolved) {
      assert.ok(
        originals.has(source_id) && !seen.has(source_id),
        "Invalid unresolved Gold label",
      );
      assert.ok(typeof reason === "string" && reason.trim());
      seen.add(source_id);
    }
    assert.equal(
      seen.size,
      originals.size,
      `Unaccounted Gold labels: ${task.id}`,
    );
  }
}

const nameIsScifact = (id) => id.startsWith("scifact/");

export function loadPilotGold(name, lock, lockBytes, reviewedGoldId) {
  const bytes = readFileSync(join(goldDirectory, `${name}.json`));
  const gold = JSON.parse(bytes);
  validatePilotGold(gold, lock, lockBytes);
  const base = {
    identity: {
      id: `${lock.suite}-entity-v${gold.schema_version}`,
      sha256: sha256(bytes),
    },
    tasks: gold.tasks,
  };
  const config = PILOT_SUITES_BY_ID[lock.suite];
  if (!config.baseGoldVersion) return base;
  // Each patch pins the previous version. Report IDs can select a historical
  // revision, but only the trusted suite config determines which files to load.
  let current = base;
  for (
    let version = config.baseGoldVersion + 1;
    version <= config.goldVersion;
    version++
  ) {
    const patchBytes = readFileSync(
      join(goldDirectory, `corrections-${name}-v${version}.json`),
    );
    const { tasks, revisedSources } = applyCorrections(
      current,
      lock,
      JSON.parse(patchBytes),
      version,
    );
    validatePilotGold({ ...gold, tasks }, lock, lockBytes, revisedSources);
    current = {
      identity: {
        id: `${lock.suite}-entity-v${version}`,
        sha256: sha256(patchBytes),
      },
      tasks,
      revisedSources,
    };
    if (current.identity.id === reviewedGoldId) break;
  }
  return {
    identity: current.identity,
    tasks: current.tasks,
    originalIdentity: base.identity,
    originalTasks: base.tasks,
  };
}

/** Verify all labeled source files and evidence bytes before indexing. */
export async function verifyPilotGoldSources(gold, group) {
  const files = new Map();
  const root = await realpath(group.root);
  for (const task of group.tasks) {
    const entry = gold.tasks[task.id];
    const original = gold.originalTasks?.[task.id];
    const previous = original && original !== entry ? original : null;
    for (const file of [...entry.files, ...(previous?.files ?? [])]) {
      if (!files.has(file.path)) {
        const path = await realpath(resolve(root, file.path));
        assert.ok(
          inside(root, path),
          `Gold path escapes the corpus: ${file.path}`,
        );
        const bytes = await readFile(path);
        assert.equal(
          bytes.length,
          file.bytes,
          `Changed Gold file size: ${file.path}`,
        );
        assert.equal(
          sha256(bytes),
          file.sha256,
          `Changed Gold file: ${file.path}`,
        );
        const source = new TextDecoder("utf-8", {
          fatal: true,
          ignoreBOM: true,
        }).decode(bytes);
        let offset = 0;
        const lines = source.split("\n").map((raw) => {
          const line = { text: raw.replace(/\r$/, ""), offset };
          offset += Buffer.byteLength(raw) + 1;
          return line;
        });
        files.set(file.path, { bytes, lines });
      } else {
        assert.equal(sha256(files.get(file.path).bytes), file.sha256);
        assert.equal(files.get(file.path).bytes.length, file.bytes);
      }
    }
    for (const target of [...entry.targets, ...(previous?.targets ?? [])]) {
      const { bytes, lines } = files.get(target.path);
      const ranges = target.evidence_sets?.flatMap((group) => group.spans) ?? [
        target,
      ];
      for (const range of ranges) {
        const { start_byte, end_byte, start_line, end_line } = range;
        assert.ok(start_line <= lines.length && end_line <= lines.length);
        assert.ok(
          lines[start_line - 1].offset <= start_byte &&
            start_byte < (lines[start_line]?.offset ?? bytes.length) &&
            lines[end_line - 1].offset < end_byte &&
            end_byte <= (lines[end_line]?.offset ?? bytes.length),
          `Gold byte and line positions disagree: ${target.source_id}`,
        );
        assert.equal(
          sha256(bytes.subarray(start_byte, end_byte)),
          range.sha256,
          `Changed Gold span: ${target.source_id}`,
        );
      }
    }
  }
  return files;
}

export function pilotQaTargets(entry) {
  return {
    file_targets: entry.files.map((file) => ({ ...file, id: file.path })),
    entity_targets: entry.targets.map((target) => ({
      ...target,
      id: target.source_id,
    })),
  };
}

/** ZG strips a UTF-8 BOM before indexing; pilot Gold counts its on-disk bytes. */
export function indexedSourceOffsets(files) {
  const bom = Buffer.from([0xef, 0xbb, 0xbf]);
  return Object.fromEntries(
    [...files]
      .filter(([, { bytes }]) => bytes.subarray(0, bom.length).equals(bom))
      .map(([path]) => [path, bom.length]),
  );
}

export function summarizePilotEntity(calls, entry, name) {
  return summarizeDiagnosticRetrieval(calls, pilotQaTargets(entry), {
    entityByteRanges: pilotUsesBytes(name),
  });
}
