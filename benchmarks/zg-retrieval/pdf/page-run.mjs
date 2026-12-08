import assert from "node:assert/strict";
import {
  mkdir,
  readFile,
  writeFile,
  appendFile,
  copyFile,
  readdir,
  stat,
} from "node:fs/promises";
import { dirname, join, resolve, basename, relative } from "node:path";
import { pathToFileURL, fileURLToPath } from "node:url";
import { parseArgs, promisify } from "node:util";
import { gzip } from "node:zlib";
import { performance } from "node:perf_hooks";
import {
  run,
  writeJson,
  fileHash,
  objectHash,
  sha256,
  inside,
} from "../core/io.mjs";
import { modelArtifactManifest } from "../core/corpus.mjs";
import { embeddingRuntime } from "../core/embedding.mjs";
import {
  snapshotIndex,
  NativeIndexProductError,
} from "../engines/zg/snapshot.mjs";
import { parseDetail } from "./parse.mjs";
import { writePageReport } from "./page-report-io.mjs";
import {
  PAGE_PROTOCOL,
  validateManifest,
  validateQueries,
  rankPages,
} from "./page-ranking.mjs";

const compress = promisify(gzip);
const MODES = ["hybrid", "fts", "vector"];
const here = dirname(fileURLToPath(import.meta.url));
const suiteRoot = resolve(here, "..");
const positive = (value, label, fallback) => {
  const n = Number(value ?? fallback);
  assert.ok(
    Number.isSafeInteger(n) && n > 0,
    `${label} must be a positive integer`,
  );
  return n;
};

export function pageQueryArguments(
  query,
  mode,
  modelCache,
  entityLimit,
  embedding = { remote: false, indexArguments: [] },
) {
  assert.ok(MODES.includes(mode), "unsupported query mode");
  return [
    `--${mode}`,
    query,
    "--limit",
    String(entityLimit),
    "--preview",
    "detail",
    "--refresh",
    "off",
    "--mode",
    "direct",
    "--color",
    "never",
    "--model-cache",
    modelCache,
    ...(embedding.remote ? ["--allow-remote"] : ["--device", "cpu"]),
  ];
}

export async function candidateIdentity(cli) {
  const files = [];
  const directories = [{ path: dirname(cli), prefix: "" }];
  // Native npm packages put the executable in bin/ and runtime libraries in
  // lib/. Flat standalone packages keep both together. Audit both layouts.
  if (basename(dirname(cli)) === "bin") {
    const lib = resolve(dirname(cli), "../lib");
    try {
      if ((await stat(lib)).isDirectory())
        directories.push({ path: lib, prefix: "lib/" });
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
    }
  }
  for (const directory of directories)
    for (const name of (await readdir(directory.path)).sort()) {
      if (
        name !== basename(cli) &&
        !/\.(?:dylib|dll)$|\.so(?:\.[\d.]+)?$/.test(name)
      )
        continue;
      const p = join(directory.path, name);
      if ((await stat(p)).isFile())
        files.push({
          name: `${directory.prefix}${name}`,
          sha256: await fileHash(p),
        });
    }
  return { cli, files, sha256: objectHash(files) };
}

// These harness modules use static relative ESM imports. Preserve their full
// dependency closure and directory structure so saved evidence is replayable.
async function snapshotHarness(destination) {
  const hashes = {},
    visited = new Set();
  async function visit(path) {
    if (visited.has(path)) return;
    assert.ok(inside(suiteRoot, path), "harness dependency escaped suite");
    visited.add(path);
    const bytes = await readFile(path),
      name = relative(suiteRoot, path).replaceAll("\\", "/");
    hashes[name] = sha256(bytes);
    const target = join(destination, name);
    await mkdir(dirname(target), { recursive: true });
    await writeFile(target, bytes);
    for (const match of bytes
      .toString("utf8")
      .matchAll(/(?:\bfrom\s*|\bimport\s*)["'](\.{1,2}\/[^"']+)["']/g))
      await visit(resolve(dirname(path), match[1]));
  }
  await visit(join(here, "page-run.mjs"));
  return hashes;
}

/** Acquisition deliberately has no qrels argument; scoring is a separate step. */
export async function executePageRun(
  options,
  {
    invoke = run,
    snapshot = snapshotIndex,
    modelManifest = modelArtifactManifest,
    onProgress = (value) => console.log(JSON.stringify(value)),
    environment = process.env,
  } = {},
) {
  for (const key of [
    "cli",
    "corpus",
    "manifest",
    "queries",
    "output",
    "model-cache",
  ])
    assert.ok(
      typeof options[key] === "string" && options[key],
      `--${key} required`,
    );
  assert.ok(
    !("qrels" in options),
    "qrels are accepted only by the separate scorer",
  );
  const manifestBytes = await readFile(resolve(options.manifest));
  const queryBytes = await readFile(resolve(options.queries));
  const manifest = validateManifest(JSON.parse(manifestBytes));
  const queries = validateQueries(JSON.parse(queryBytes));
  const documentPaths = new Map(
    manifest.documents.map((d) => [d.path, d.path]),
  );
  const modes = (options.modes ?? MODES.join(",")).split(",");
  assert.ok(
    modes.length &&
      new Set(modes).size === modes.length &&
      modes.every((m) => MODES.includes(m)),
    "invalid or duplicate modes",
  );
  const model = options.embedding ?? "local/bekko-256-int8";
  assert.ok(
    typeof model === "string" && /^(local|qwen)\//.test(model),
    "this runner supports local and Qwen models only",
  );
  const embedding = embeddingRuntime(model, environment);
  const endpoint = embedding.remote
    ? environment.ZVEC_GREP_ENDPOINT.trim()
    : null;
  if (endpoint) {
    const url = new URL(endpoint);
    assert.ok(
      !url.username && !url.password && !url.search && !url.hash,
      "remote endpoint must not contain credentials, query parameters or a fragment",
    );
  }
  const protocol = {
    ...PAGE_PROTOCOL,
    entity_limit: positive(
      options["entity-limit"],
      "entity-limit",
      PAGE_PROTOCOL.entity_limit,
    ),
    page_limit: positive(
      options["page-limit"],
      "page-limit",
      PAGE_PROTOCOL.page_limit,
    ),
    repetitions: positive(options.repetitions, "repetitions", 1),
    modes,
    model,
    device: embedding.remote ? "remote" : "cpu",
    ...(embedding.remote
      ? { endpoint, local_preprocessing_device: "cpu" }
      : {}),
    preview: "detail",
    refresh: "off",
    transport: "direct-cli",
    query_timeout_ms: 120000,
    indexing_timeout_ms: 1800000,
  };
  const output = resolve(options.output),
    source = resolve(options.corpus);
  const cli = resolve(options.cli),
    modelCache = resolve(options["model-cache"]);
  // Verify inputs before creating any index or executing the supplied candidate.
  for (const d of manifest.documents)
    assert.equal(
      await fileHash(join(source, d.path)),
      d.sha256,
      `PDF hash mismatch: ${d.path}`,
    );
  const candidate = await candidateIdentity(cli);
  await mkdir(dirname(output), { recursive: true });
  await mkdir(output); // Existing runs are never overwritten.
  const root = join(output, "corpus"),
    evidence = join(output, "evidence"),
    runtimeHome = join(output, "runtime-home");
  await mkdir(root);
  await mkdir(evidence);
  await mkdir(runtimeHome);
  await mkdir(modelCache, { recursive: true });
  await writeFile(join(output, "manifest.json"), manifestBytes);
  await writeFile(join(output, "queries.json"), queryBytes);
  const report = {
    schema_version: 3,
    kind: "pdf-independent-page-acquisition",
    entity_metadata:
      "rank/path/pages and optional matched_pages in report; full metadata in raw evidence and native_results_sha256",
    dataset: manifest.dataset,
    protocol,
    status: "running",
    integrity: "pending",
    started_at: new Date().toISOString(),
    candidate: { ...candidate, label: options["candidate-label"] ?? null },
    inputs: {
      manifest_sha256: sha256(manifestBytes),
      queries_sha256: sha256(queryBytes),
    },
    environment: {
      node: process.version,
      platform: process.platform,
      arch: process.arch,
    },
    searchable_root: root,
    calls: [],
    failures: [],
    stability: [],
    harness: {},
    ...(embedding.remote
      ? {
          remote_embedding: {
            endpoint,
            model_identity:
              "provider alias; remote model weights are not verified",
            model_cache_scope: "local preprocessing artifacts only",
          },
        }
      : {}),
  };
  const env = { ...environment };
  for (const key of Object.keys(env))
    if (/^(ZVEC_GREP_|ZG_)/.test(key)) delete env[key];
  Object.assign(env, {
    ZVEC_GREP_HOME: runtimeHome,
    ZVEC_GREP_MODE: "direct",
    ZVEC_GREP_EMBEDDING: protocol.model,
    ZVEC_GREP_MODEL_CACHE: modelCache,
    ZVEC_GREP_DEVICE: "cpu",
    NO_COLOR: "1",
    FORCE_COLOR: "0",
    ...(embedding.remote
      ? {
          ZVEC_GREP_API_KEY: environment.ZVEC_GREP_API_KEY,
          ZVEC_GREP_ENDPOINT: endpoint,
        }
      : {}),
  });
  const auditIndex = async (name) => {
    try {
      const value = await snapshot({
        cli,
        root,
        output: join(evidence, name),
        env,
      });
      if (value.files !== manifest.documents.length)
        throw new NativeIndexProductError("incomplete index");
      assert.equal(
        value.index_settings.model,
        protocol.model,
        "index model differs",
      );
      return value;
    } catch (error) {
      if (error instanceof NativeIndexProductError || error.result)
        report.status = "index_failure";
      throw error;
    }
  };
  try {
    const maxBytes = [];
    for (const d of manifest.documents) {
      const target = join(root, d.path);
      await mkdir(dirname(target), { recursive: true });
      await copyFile(join(source, d.path), target);
      assert.equal(
        await fileHash(target),
        d.sha256,
        "corpus changed while copying",
      );
      maxBytes.push((await stat(target)).size);
    }
    report.harness = await snapshotHarness(join(output, "harness-snapshot"));
    await writeJson(join(runtimeHome, "config.json"), {
      version: 1,
      defaults: { embedding: protocol.model, modelCacheDir: modelCache },
      models: {
        [protocol.model]: embedding.remote ? { endpoint } : { device: "cpu" },
      },
    });
    report.candidate.version = (
      await invoke(cli, ["--version"], { env, cwd: root })
    ).stdout.trim();
    report.model_cache_before = await modelManifest(modelCache);
    const indexArgs = [
      "--index",
      root,
      "--mode",
      "direct",
      "--embedding",
      protocol.model,
      "--model-cache",
      modelCache,
      ...(embedding.remote ? embedding.indexArguments : ["--device", "cpu"]),
      "--max-filesize",
      String(Math.max(...maxBytes)),
      "--iglob",
      "*.pdf",
      "--debug",
    ];
    onProgress({
      phase: "index",
      files: manifest.documents.length,
      pages: manifest.pages.length,
    });
    const indexStarted = performance.now();
    try {
      const result = await invoke(cli, indexArgs, {
        cwd: root,
        env,
        timeout: protocol.indexing_timeout_ms,
      });
      await writeJson(join(evidence, "index.json"), {
        command: [cli, ...indexArgs],
        result,
      });
    } catch (error) {
      await writeJson(join(evidence, "index.json"), {
        command: [cli, ...indexArgs],
        result: error.result ?? null,
        error: String(error),
      });
      if (error.result) report.status = "index_failure";
      throw error;
    } finally {
      report.index_seconds = (performance.now() - indexStarted) / 1000;
    }
    report.index_before = await auditIndex("status-before");
    report.models = await modelManifest(modelCache);
    report.model_downloads_during_index =
      report.models.sha256 !== report.model_cache_before.sha256;
    const runs = new Map(
      modes.map((mode) => [
        mode,
        Array.from({ length: protocol.repetitions }, () => new Map()),
      ]),
    );
    for (const mode of modes)
      for (const query of queries) {
        const group = [];
        for (
          let repetition = 1;
          repetition <= protocol.repetitions;
          repetition++
        ) {
          const args = pageQueryArguments(
            query.query,
            mode,
            modelCache,
            protocol.entity_limit,
            embedding,
          );
          const call = {
            query_id: query.id,
            mode,
            repetition,
            command: [cli, ...args],
            cwd: root,
          };
          const started = performance.now();
          let result, startupError;
          try {
            result = await invoke(cli, args, {
              cwd: root,
              env,
              timeout: protocol.query_timeout_ms,
            });
            assert.equal(result.code, 0, "candidate returned nonzero exit");
            call.execution_status = "success";
          } catch (error) {
            result = error.result ?? result ?? null;
            call.execution_status = result
              ? "product_failure"
              : "harness_failure";
            call.error = String(error);
            if (!result) startupError = error;
          }
          call.elapsed_ms = performance.now() - started;
          call.output_bytes = result
            ? Buffer.byteLength(result.stdout ?? "", "utf8")
            : null;
          const evidenceName = `query-${String(report.calls.length + 1).padStart(6, "0")}.json.gz`;
          await writeFile(
            join(evidence, evidenceName),
            await compress(JSON.stringify({ ...call, result })),
          );
          call.evidence = {
            path: `evidence/${evidenceName}`,
            sha256: await fileHash(join(evidence, evidenceName)),
          };
          try {
            if (startupError) throw startupError;
            const nativeEntities =
              call.execution_status === "success"
                ? parseDetail(result.stdout, {
                    root,
                    documents: manifest.documents,
                    limit: protocol.entity_limit,
                  })
                : [];
            call.native_results_sha256 = objectHash(nativeEntities);
            // Geometry and summaries are already preserved in raw evidence.
            // Keep only ranking inputs here, using canonical manifest paths so
            // sliced strings cannot retain the entire CLI Source response.
            call.entities = nativeEntities.map(
              ({ rank, path, pages, matched_pages }) => ({
                rank,
                path: documentPaths.get(path),
                pages,
                ...(matched_pages === undefined ? {} : { matched_pages }),
              }),
            );
            const adapted = rankPages(call.entities, manifest, {
              entityLimit: protocol.entity_limit,
              pageLimit: protocol.page_limit,
            });
            Object.assign(call, {
              pages: adapted.pages,
              page_run: adapted.run,
              diagnostics: adapted.diagnostics,
            });
          } catch (error) {
            call.execution_status = "harness_failure";
            call.error = String(error);
            report.calls.push(call);
            report.failures.push(call);
            await appendFile(
              join(output, "calls.jsonl"),
              JSON.stringify(call) + "\n",
            );
            throw error; // Invalid output must not become a zero-scored retrieval miss.
          }
          report.calls.push(call);
          group.push(call);
          if (call.execution_status !== "success") report.failures.push(call);
          runs.get(mode)[repetition - 1].set(query.id, call.page_run);
          await appendFile(
            join(output, "calls.jsonl"),
            JSON.stringify(call) + "\n",
          );
        }
        const hashes = group.map((c) =>
          objectHash({
            native_results_sha256: c.native_results_sha256,
            pages: c.pages,
            execution_status: c.execution_status,
          }),
        );
        report.stability.push({
          mode,
          query_id: query.id,
          repetitions: group.length,
          stable:
            group.length < 2
              ? null
              : group.every((c) => c.execution_status === "success") &&
                new Set(hashes).size === 1,
        });
        onProgress({
          phase: "query",
          mode,
          query_id: query.id,
          completed_calls: report.calls.length,
          planned_calls: modes.length * queries.length * protocol.repetitions,
        });
      }
    report.index_after = await auditIndex("status-after");
    assert.equal(
      report.index_after.logical_content_sha256,
      report.index_before.logical_content_sha256,
      "index changed during evaluation",
    );
    assert.equal(
      (await modelManifest(modelCache)).sha256,
      report.models.sha256,
      "model changed during evaluation",
    );
    assert.deepEqual(
      await candidateIdentity(cli),
      candidate,
      "candidate runtime changed during evaluation",
    );
    for (const d of manifest.documents)
      assert.equal(
        await fileHash(join(root, d.path)),
        d.sha256,
        "PDF changed during evaluation",
      );
    for (const [name, hash] of Object.entries(report.harness))
      assert.equal(
        await fileHash(join(suiteRoot, name)),
        hash,
        "harness changed during evaluation",
      );
    report.runs = [];
    for (const [mode, repetitions] of runs)
      for (const [i, runMap] of repetitions.entries()) {
        const name = `runs/${mode}/rep-${i + 1}.json`;
        await writeJson(join(output, name), Object.fromEntries(runMap));
        report.runs.push({
          mode,
          repetition: i + 1,
          path: name,
          sha256: await fileHash(join(output, name)),
        });
      }
    report.status = report.failures.length
      ? "completed_with_product_failures"
      : "success";
    report.integrity = "verified";
    report.finished_at = new Date().toISOString();
  } catch (error) {
    if (report.status === "running") report.status = "harness_failure";
    report.error = String(error);
    throw error;
  } finally {
    await writePageReport(join(output, "report.json"), report);
  }
  return report;
}

export const HELP = `Acquire native PDF results and export independent page rankings.
Required: --cli PATH --corpus DIR --manifest JSON --queries JSON --output NEW_DIR --model-cache DIR
Options: --embedding local/bekko-256-int8 --modes hybrid,fts,vector --repetitions 1
         --entity-limit 1000 --page-limit 100 --candidate-label TEXT
Qwen models require ZVEC_GREP_API_KEY and an explicit HTTPS ZVEC_GREP_ENDPOINT.
Remote indexing/search authorize only each CLI command; credentials are passed through the environment.
Only manifest PDFs are copied into a fresh search root. Qrels are supplied later to page-score.py.
No dataset is selected or downloaded by this command.`;

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(resolve(process.argv[1])).href
) {
  const { values } = parseArgs({
    options: Object.fromEntries([
      ...[
        "cli",
        "corpus",
        "manifest",
        "queries",
        "output",
        "model-cache",
        "embedding",
        "modes",
        "repetitions",
        "entity-limit",
        "page-limit",
        "candidate-label",
      ].map((k) => [k, { type: "string" }]),
      ["help", { type: "boolean" }],
    ]),
  });
  if (values.help) console.log(HELP);
  else
    executePageRun(values)
      .then((r) => {
        console.log(
          JSON.stringify({
            output: resolve(values.output),
            status: r.status,
            calls: r.calls.length,
            failures: r.failures.length,
          }),
        );
        if (r.status !== "success") process.exitCode = 1;
      })
      .catch((error) => {
        console.error(error);
        process.exitCode = 1;
      });
}
