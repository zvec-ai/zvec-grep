// SPDX-License-Identifier: Apache-2.0
import assert from "node:assert/strict";
import { lstat, readdir } from "node:fs/promises";
import { join } from "node:path";
import { prepareCorpus } from "../core/corpus.mjs";
import { REMOTE_EMBEDDING_MODEL } from "../core/embedding.mjs";
import { fileHash, objectHash, run, sha256 } from "../core/io.mjs";
import { indexSelectionArguments } from "../engines/zg/run.mjs";

const SHA256 = /^[a-f0-9]{64}$/;
const EMPTY_MODEL_MANIFEST_SHA256 = objectHash([]);
const AACR_MODEL_REPOSITORY = "minishlab--potion-code-16M-v2";
const AACR_MODEL_FILES = [
  ["model.safetensors", "model.safetensors"],
  ["tokenizer.json", "tokenizer/tokenizer.json"],
];

export const aacrCorpusId = (repo) => `${repo.repository}@${repo.commit}`;

// Keep the original repository order when concatenating the two sets of rows.
export const AACR_SHARDS = ["other", "elasticsearch"];

export function selectAacrShard(pilot, shard) {
  assert.equal(pilot.name, "aacr", "--aacr-shard requires --suite aacr");
  assert.ok(AACR_SHARDS.includes(shard), "unknown AACR shard");
  const selected = ({ repository }) =>
    (repository === "elastic/elasticsearch") === (shard === "elasticsearch");
  const lock = {
    ...pilot.lock,
    repositories: pilot.lock.repositories.filter(selected),
    tasks: pilot.lock.tasks.filter(selected),
  };
  assert.ok(lock.repositories.length && lock.tasks.length, "empty AACR shard");
  return { ...pilot, lock };
}

function ignoreMissingFile(error) {
  if (error.code !== "ENOENT") throw error;
}

export async function aacrModelArtifactManifest(cache) {
  let manifest;
  // Model2Vec loads only these files from the selected Hugging Face or
  // ModelScope snapshot. Complete copies must agree because the CLI does not
  // expose the selected revision.
  for (const namespace of ["model2vec", "modelscope/model2vec"]) {
    const repository = join(cache, namespace, AACR_MODEL_REPOSITORY);
    const revisions = await readdir(repository, { withFileTypes: true }).catch(
      ignoreMissingFile,
    );
    for (const revision of revisions ?? []) {
      if (!revision.isDirectory()) continue;
      const entries = await Promise.all(
        AACR_MODEL_FILES.map(async ([path, localPath]) => ({
          path,
          sha256: await fileHash(join(repository, revision.name, localPath)),
        })),
      ).catch(ignoreMissingFile);
      if (!entries) continue;
      const digest = objectHash(entries);
      manifest ??= { sha256: digest, entries };
      assert.equal(
        digest,
        manifest.sha256,
        "AACR local model snapshots disagree",
      );
    }
  }
  assert.ok(manifest, "AACR local model files are missing from the cache");
  return manifest;
}

export function validateAacrLock(lock) {
  assert.equal(lock.suite, "aacr7");
  assert.deepEqual(
    lock.tasks.map((t) => t.id),
    ["Q02", "Q03", "Q04", "Q05", "Q07", "Q09", "E01"],
  );
  assert.equal(lock.repositories.length, 4);
  assert.equal(new Set(lock.repositories.map(aacrCorpusId)).size, 4);
  for (const repo of lock.repositories) {
    assert.match(repo.repository, /^[\w.-]+\/[\w.-]+$/);
    assert.match(repo.commit, /^[a-f0-9]{40}$/);
    assert.match(repo.tree_oid, /^[a-f0-9]{40}$/);
  }
  for (const task of lock.tasks) {
    assert.equal(sha256(task.query), task.query_sha256);
    assert.ok(
      lock.repositories.some(
        (r) => r.repository === task.repository && r.commit === task.revision,
      ),
    );
    assert.equal(
      task.evaluation_role ?? "semantic",
      task.id === "Q09" ? "lookup_control" : "semantic",
    );
  }
  assert.equal(lock.index_selection.content, "code");
  assert.equal(lock.index_selection.max_file_size_bytes, 1000000);
  assert.ok(lock.index_selection.code_extensions.length > 0);
  assert.ok(
    lock.index_selection.code_extensions.every((x) =>
      /^\.[a-z0-9_-]+$/.test(x),
    ),
  );
  assert.ok(!lock.index_selection.code_extensions.includes(".md"));
}

export function validateAacrSourceAudits(audits, lock, model) {
  assert.ok(
    audits && typeof audits === "object" && !Array.isArray(audits),
    "Missing AACR source audits",
  );
  assert.deepEqual(
    Object.keys(audits).sort(),
    lock.repositories.map(aacrCorpusId).sort(),
    "AACR source audits must cover the pinned repositories",
  );
  const remote = model === REMOTE_EMBEDDING_MODEL;
  const validated = {};
  const modelHashes = new Set();
  for (const repo of lock.repositories) {
    const id = aacrCorpusId(repo);
    const { commit, source_sha256, model_sha256, verified } = audits[id] ?? {};
    assert.equal(verified, true, `${id}: unverified AACR source audit`);
    assert.equal(commit, repo.commit, `${id}: wrong AACR source commit`);
    assert.match(
      source_sha256 ?? "",
      SHA256,
      `${id}: invalid AACR source hash`,
    );
    if (remote) {
      // Earlier remote reports could contain the hash of the empty local cache.
      assert.ok(
        model_sha256 === null || model_sha256 === EMPTY_MODEL_MANIFEST_SHA256,
        `${id}: unexpected AACR model hash for remote embedding`,
      );
    } else {
      assert.match(
        model_sha256 ?? "",
        SHA256,
        `${id}: invalid AACR local model hash`,
      );
      assert.notEqual(
        model_sha256,
        EMPTY_MODEL_MANIFEST_SHA256,
        `${id}: empty AACR local model manifest`,
      );
      modelHashes.add(model_sha256);
    }
    validated[id] = {
      commit,
      source_sha256,
      model_sha256: remote ? null : model_sha256,
      verified,
    };
  }
  assert.ok(
    modelHashes.size <= 1,
    "AACR model hash differs across repositories",
  );
  return validated;
}

export async function prepareAacrRepository(pilot, repo, directory) {
  const root = await prepareCorpus(
    { ...repo, url: `https://github.com/${repo.repository}.git` },
    join(directory, "corpus"),
  );
  try {
    await lstat(join(root, ".zvec-grep"));
    assert.fail("AACR requires a fresh index");
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
  }
  assert.equal(
    (await run("git", ["-C", root, "rev-parse", "HEAD^{tree}"])).stdout.trim(),
    repo.tree_oid,
  );
  return {
    id: aacrCorpusId(repo),
    root,
    sourceCommit: repo.commit,
    captureSourceInventory: true,
    tasks: pilot.lock.tasks
      .filter(
        (t) => t.repository === repo.repository && t.revision === repo.commit,
      )
      .map((t) => ({
        ...t,
        targets: pilot.gold.tasks[t.id].files.map(({ path }) => ({ path })),
      })),
    indexArguments: indexSelectionArguments({
      index_selection: pilot.lock.index_selection,
    }),
  };
}
