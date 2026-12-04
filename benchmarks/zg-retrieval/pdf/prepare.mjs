import assert from "node:assert/strict";
import { copyFile, mkdir, readFile, stat, writeFile } from "node:fs/promises";
import { join, basename } from "node:path";
import { fileHash, objectHash } from "../core/io.mjs";
import { validateBox, pageKey } from "./score.mjs";

export function validateLock(lock) {
  assert.equal(lock.schema_version, 1);
  assert.equal(lock.documents.length, 8);
  assert.equal(
    lock.documents.reduce((n, d) => n + d.pages, 0),
    314,
  );
  assert.equal(lock.tasks.length, 20);
  const docs = new Map(lock.documents.map((d) => [d.path, d]));
  assert.equal(docs.size, lock.documents.length);
  assert.equal(new Set(lock.tasks.map((q) => q.id)).size, lock.tasks.length);
  for (const d of lock.documents) {
    assert.equal(basename(d.path), d.path);
    assert.match(d.path, /\.pdf$/);
    assert.match(d.sha256, /^[a-f0-9]{64}$/);
    assert.ok(
      d.download_url.startsWith(
        `https://huggingface.co/datasets/${lock.dataset}/resolve/${lock.revision}/pdfs/`,
      ),
    );
  }
  for (const task of lock.tasks) {
    assert.equal(task.query, task.original_query.query);
    assert.equal(task.original_query.language, "english");
    assert.deepEqual(task.original_query.content_type, ["Text"]);
    assert.ok(task.targets.length);
    assert.equal(
      new Set(task.targets.map((t) => pageKey(t.path, t.page))).size,
      task.targets.length,
    );
    for (const t of task.targets) {
      assert.equal(docs.get(t.path)?.role, "query_pool");
      assert.ok(
        Number.isInteger(t.page) &&
          t.page >= 1 &&
          t.page <= docs.get(t.path).pages,
      );
      assert.deepEqual(t.original_qrel.content_type, ["Text"]);
      assert.ok(t.original_qrel.score > 0 && t.alternatives.length);
      assert.equal(t.original_qrel.query_id, task.original_query.query_id);
      assert.equal(t.original_qrel.corpus_id, t.corpus_id);
      const byAnnotator = new Map();
      for (const b of t.original_qrel.bounding_boxes) {
        if (!byAnnotator.has(b.annotator)) byAnnotator.set(b.annotator, []);
        byAnnotator
          .get(b.annotator)
          .push([
            b.x1 / t.image_size[0],
            b.y1 / t.image_size[1],
            b.x2 / t.image_size[0],
            b.y2 / t.image_size[1],
          ]);
      }
      assert.equal(byAnnotator.size, t.alternatives.length);
      for (const a of t.alternatives) {
        assert.deepEqual(a.boxes, byAnnotator.get(a.annotator));
        assert.ok(a.boxes.length);
        a.boxes.forEach(validateBox);
      }
    }
  }
}

export async function corpusInventory(root, documents) {
  const entries = [];
  for (const doc of documents) {
    const path = join(root, doc.path);
    assert.equal(
      (await stat(path)).size,
      doc.bytes,
      `PDF size changed: ${doc.path}`,
    );
    assert.equal(
      await fileHash(path),
      doc.sha256,
      `PDF hash changed: ${doc.path}`,
    );
    entries.push({ path: doc.path, sha256: doc.sha256, bytes: doc.bytes });
  }
  return { sha256: objectHash(entries), entries };
}

export async function prepareCorpus(lock, root, cache) {
  validateLock(lock);
  await mkdir(root, { recursive: true });
  await mkdir(cache, { recursive: true });
  for (const doc of lock.documents) {
    const cached = join(cache, doc.path);
    try {
      await stat(cached);
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
      console.log(`Downloading ${doc.path}`);
      const response = await fetch(doc.download_url, {
        signal: AbortSignal.timeout(180_000),
      });
      assert.ok(response.ok, `PDF download failed: ${response.status}`);
      await writeFile(cached, Buffer.from(await response.arrayBuffer()), {
        flag: "wx",
      });
    }
    assert.equal(
      await fileHash(cached),
      doc.sha256,
      `cached PDF differs from lock: ${cached}`,
    );
    assert.equal((await readFile(cached)).subarray(0, 5).toString(), "%PDF-");
    await copyFile(cached, join(root, doc.path));
  }
  return corpusInventory(root, lock.documents);
}
