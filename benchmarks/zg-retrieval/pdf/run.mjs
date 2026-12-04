import assert from "node:assert/strict";
import { mkdir, readFile, readdir, writeFile, stat } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { parseArgs } from "node:util";
import { cpus, platform, arch, totalmem } from "node:os";
import { performance } from "node:perf_hooks";
import { fileHash, objectHash, readJson, run, writeJson } from "../core/io.mjs";
import { modelArtifactManifest } from "../core/corpus.mjs";
import { packageCandidate } from "../engines/zg/run.mjs";
import { snapshotIndex } from "../engines/zg/snapshot.mjs";
import { prepareCorpus, corpusInventory, validateLock } from "./prepare.mjs";
import { parseDetailWithSources } from "./parse-source.mjs";
import { score, CONTRACT, SCORING } from "./score.mjs";
import { loadReference, copyReference, HARNESS_FILES } from "./reference.mjs";
import { summarize } from "./report.mjs";
import { html } from "./html-report.mjs";

const here = dirname(fileURLToPath(import.meta.url));
export const PROTOCOL = Object.freeze({
  id: CONTRACT,
  scoring: SCORING,
  modes: ["hybrid", "fts", "vector"],
  model: "local/bekko-256-int8",
  device: "cpu",
  limit: 10,
  repetitions: 5,
  preview: "detail",
  refresh: "off",
  transport: "direct-cli",
  indexing_timeout_ms: 1_800_000,
  query_timeout_ms: 120_000,
});

export function protocolFor(embedding = PROTOCOL.model) {
  assert.ok(
    typeof embedding === "string" && embedding.trim(),
    "empty embedding model",
  );
  return { ...PROTOCOL, model: embedding };
}

export function queryArguments(query, mode, cache) {
  assert.ok(PROTOCOL.modes.includes(mode));
  return [
    `--${mode}`,
    query,
    "--limit",
    "10",
    "--preview",
    "detail",
    "--refresh",
    "off",
    "--mode",
    "direct",
    "--color",
    "never",
    "--model-cache",
    cache,
    "--device",
    "cpu",
  ];
}

async function runtimeIdentity(cli) {
  const files = [];
  for (const name of (await readdir(dirname(cli))).sort()) {
    const path = join(dirname(cli), name);
    if (path !== cli && !/\.(?:dylib|dll)$|\.so(?:\.[\d.]+)?$/.test(name))
      continue;
    if ((await stat(path)).isFile())
      files.push({ name, sha256: await fileHash(path) });
  }
  return { files, sha256: objectHash(files) };
}

async function persist(output, report, lock) {
  report.summary = summarize(report, lock);
  await writeJson(join(output, "report.json"), report);
  await writeFile(join(output, "report.html"), html(report, lock));
}

export async function execute(values) {
  const protocol = protocolFor(values.embedding);
  assert.ok(
    Boolean(values.cli) !== Boolean(values.package),
    "provide either --cli or --package",
  );
  assert.ok(values.output, "--output must name a NEW run directory");
  const lockPath = join(here, "source.lock.json"),
    lock = await readJson(lockPath);
  validateLock(lock);
  const reference = await loadReference(values.reference, lock);
  const output = resolve(values.output);
  await mkdir(dirname(output), { recursive: true });
  await mkdir(output); // Never overwrite an earlier run or its index.
  const root = join(output, "corpus"),
    modelCache = resolve(values["model-cache"] ?? join(output, "models"));
  const evidence = join(output, "evidence");
  await mkdir(evidence);
  await mkdir(modelCache, { recursive: true });
  await writeFile(join(output, "source.lock.json"), await readFile(lockPath));
  await copyReference(reference, output);
  const report = {
    schema_version: 4,
    suite: lock.suite,
    protocol,
    status: "running",
    integrity: "pending",
    started_at: new Date().toISOString(),
    lock_sha256: await fileHash(lockPath),
    reference: reference.hashes,
    host: {
      platform: platform(),
      arch: arch(),
      cpu: cpus()[0]?.model,
      logical_cpus: cpus().length,
      memory_bytes: totalmem(),
      node: process.version,
    },
    harness: {},
    calls: [],
    failures: [],
  };
  await mkdir(join(output, "harness-snapshot"));
  for (const name of HARNESS_FILES) {
    report.harness[name] = await fileHash(join(here, name));
    await writeFile(
      join(output, "harness-snapshot", name),
      await readFile(join(here, name)),
    );
  }
  let candidate, env;
  try {
    report.corpus = await prepareCorpus(
      lock,
      root,
      resolve(values["pdf-cache"] ?? join(output, "downloads")),
    );
    candidate = values.package
      ? await packageCandidate(values.package, output)
      : {
          cli: resolve(values.cli),
          identity: {
            source: "local native binary; source commit not inferred",
          },
        };
    report.candidate = {
      ...candidate.identity,
      cli: candidate.cli,
      runtime: await runtimeIdentity(candidate.cli),
      label: values["candidate-label"] ?? null,
    };
    const runtimeHome = join(output, "runtime-home");
    await mkdir(runtimeHome);
    await writeJson(join(runtimeHome, "config.json"), {
      version: 1,
      defaults: { embedding: protocol.model, modelCacheDir: modelCache },
      models: { [protocol.model]: { device: "cpu" } },
    });
    env = {
      ...process.env,
      ZVEC_GREP_HOME: runtimeHome,
      ZVEC_GREP_MODE: "direct",
      ZVEC_GREP_EMBEDDING: protocol.model,
      ZVEC_GREP_MODEL_CACHE: modelCache,
      ZVEC_GREP_DEVICE: "cpu",
      NO_COLOR: "1",
      FORCE_COLOR: "0",
    };
    report.candidate.version = (
      await run(candidate.cli, ["--version"], { env, cwd: root })
    ).stdout.trim();
    report.model_cache_before = await modelArtifactManifest(modelCache);
    const indexArgs = [
      "--index",
      root,
      "--mode",
      "direct",
      "--embedding",
      protocol.model,
      "--model-cache",
      modelCache,
      "--device",
      "cpu",
      "--max-filesize",
      String(Math.max(...lock.documents.map((d) => d.bytes))),
      "--iglob",
      "*.pdf",
      "--debug",
    ];
    console.log("Indexing 8 PDFs / 314 pages...");
    const start = performance.now();
    try {
      const result = await run(candidate.cli, indexArgs, {
        cwd: root,
        env,
        timeout: PROTOCOL.indexing_timeout_ms,
      });
      await writeJson(join(evidence, "index.json"), {
        command: [candidate.cli, ...indexArgs],
        ...result,
      });
    } catch (error) {
      await writeJson(join(evidence, "index.json"), {
        command: [candidate.cli, ...indexArgs],
        ...(error.result ?? {}),
        error: error.message,
      });
      throw error;
    } finally {
      report.index_seconds = (performance.now() - start) / 1000;
    }
    report.index_before = await snapshotIndex({
      cli: candidate.cli,
      root,
      output: join(evidence, "status-before"),
      env,
    });
    assert.equal(
      report.index_before.files,
      lock.documents.length,
      "incomplete PDF index",
    );
    assert.equal(report.index_before.index_settings.model, protocol.model);
    report.models = await modelArtifactManifest(modelCache);
    report.model_downloads_during_index =
      report.models.sha256 !== report.model_cache_before.sha256;
    console.log(
      `Index complete: ${report.index_seconds.toFixed(2)} s; running 300 queries...`,
    );
    for (const mode of PROTOCOL.modes)
      for (const task of lock.tasks) {
        for (
          let repetition = 1;
          repetition <= PROTOCOL.repetitions;
          repetition++
        ) {
          const args = queryArguments(task.query, mode, modelCache);
          const call = {
            task_id: task.id,
            mode,
            repetition,
            command: [candidate.cli, ...args],
            cwd: root,
          };
          const time = performance.now();
          let result;
          try {
            result = await run(candidate.cli, args, {
              cwd: root,
              env,
              timeout: PROTOCOL.query_timeout_ms,
            });
            call.elapsed_ms = performance.now() - time;
            call.execution_status = "success";
          } catch (error) {
            call.elapsed_ms = performance.now() - time;
            result = error.result ?? { error: error.message };
            call.execution_status = "product_error";
            call.error = error.message;
            call.items = [];
            call.score = score([], task.targets, reference.index.get(task.id));
          }
          const rawPath = join(
            evidence,
            `${mode}-${task.id}-${repetition}.json`,
          );
          await writeJson(rawPath, { ...call, result });
          call.evidence = {
            path: `evidence/${mode}-${task.id}-${repetition}.json`,
            sha256: await fileHash(rawPath),
          };
          if (call.execution_status === "success") {
            try {
              call.items = parseDetailWithSources(result.stdout, {
                root,
                documents: lock.documents,
              });
              call.score = score(
                call.items,
                task.targets,
                reference.index.get(task.id),
              );
            } catch (error) {
              call.execution_status = "harness_invalid";
              call.error = error.message;
            }
          }
          if (call.error)
            report.failures.push({
              task_id: task.id,
              mode,
              repetition,
              reason: call.error,
            });
          report.calls.push(call);
        }
        console.log(
          `${mode} ${task.id}: ${report.calls.at(-1).execution_status}`,
        );
        await persist(output, report, lock);
      }
    report.index_after = await snapshotIndex({
      cli: candidate.cli,
      root,
      output: join(evidence, "status-after"),
      env,
    });
    assert.equal(
      report.index_after.logical_content_sha256,
      report.index_before.logical_content_sha256,
      "index changed during retrieval",
    );
    assert.equal(
      (await corpusInventory(root, lock.documents)).sha256,
      report.corpus.sha256,
    );
    assert.equal(
      (await modelArtifactManifest(modelCache)).sha256,
      report.models.sha256,
      "models changed during retrieval",
    );
    assert.equal(
      (await runtimeIdentity(candidate.cli)).sha256,
      report.candidate.runtime.sha256,
      "candidate changed during retrieval",
    );
    report.integrity = "verified";
    report.status = report.failures.length ? "incomplete" : "success";
  } catch (error) {
    report.status = "incomplete";
    report.integrity = "failed";
    report.failures.push({ reason: error.message });
    console.error(error.message);
  }
  report.finished_at = new Date().toISOString();
  await persist(output, report, lock);
  console.log(join(output, "report.html"));
  return report;
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(resolve(process.argv[1])).href
) {
  const { values } = parseArgs({
    options: Object.fromEntries(
      [
        "cli",
        "package",
        "output",
        "model-cache",
        "pdf-cache",
        "candidate-label",
        "embedding",
        "reference",
      ].map((key) => [key, { type: "string" }]),
    ),
  });
  const result = await execute(values);
  if (result.status !== "success") process.exitCode = 1;
}
