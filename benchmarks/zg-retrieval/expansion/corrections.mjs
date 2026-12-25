import assert from "node:assert/strict";

// Only this projection changes. The upstream query, qrels and preimage units
// stay intact for source verification and the original-score comparison.
export function labelSources(task) {
  return new Map(
    task.qrels
      ? task.qrels.map(({ document_id }) => [
          document_id,
          { path: `docs/${document_id}.md` },
        ])
      : task.positive_units.map((unit) => [unit.unit_key, unit]),
  );
}

export function applyCorrections(base, lock, patch, version) {
  assert.equal(patch.suite, lock.suite, "Wrong corrections suite");
  assert.equal(patch.version, version, "Wrong corrections version");
  assert.equal(
    patch.base_gold_sha256,
    base.identity.sha256,
    "Corrections require the pinned base Gold",
  );
  assert.ok(Object.keys(patch.tasks).length, "Empty corrections");
  const tasks = { ...base.tasks };
  const revisedSources = new Map(base.revisedSources);
  for (const [id, change] of Object.entries(patch.tasks)) {
    const task = lock.tasks.find((row) => row.id === id);
    assert.ok(task, `Unknown correction task: ${id}`);
    const sources = new Map(revisedSources.get(id) ?? labelSources(task));
    revisedSources.set(id, sources);
    const entry = structuredClone(base.tasks[id]);
    tasks[id] = entry;
    const {
      dispute,
      reject,
      unresolve,
      add_files = [],
      add_targets = [],
      ...unknown
    } = change;
    assert.deepEqual(Object.keys(unknown), [], "Unknown Gold correction");
    if (dispute !== undefined) {
      assert.ok(typeof dispute === "string" && dispute.trim());
      assert.equal(Object.keys(change).length, 1, "Disputes must retain Gold");
      entry.dispute = dispute;
      continue;
    }
    assert.ok(reject || unresolve || add_targets.length, "Empty correction");
    if (reject || unresolve) {
      const { source_id, reason } = reject ?? unresolve;
      assert.ok(typeof reason === "string" && reason.trim());
      if (reject)
        assert.ok(task.positive_units && !unresolve, "Cannot reject a qrel");
      const ids = reject?.source_ids ?? [source_id];
      assert.ok(Array.isArray(ids) && ids.length, "Empty correction targets");
      for (const targetId of ids) {
        const index = entry.targets.findIndex((t) => t.source_id === targetId);
        assert.ok(index >= 0, `Missing correction target: ${targetId}`);
        entry.targets.splice(index, 1);
        if (reject) sources.delete(targetId);
        else {
          // Keep the upstream File judgment even without a verified answer.
          entry.unresolved.push({ source_id: targetId, reason });
        }
      }
    }
    for (const target of add_targets) {
      const { source_id, path } = target;
      assert.ok(!sources.has(source_id), "Duplicate correction target");
      if (task.qrels) {
        assert.match(source_id, /^[0-9a-f]{32}$/);
        assert.equal(path, `docs/${source_id}.md`, "Wrong passage path");
      } else {
        assert.ok(typeof target.symbol === "string" && target.symbol.trim());
        assert.equal(
          source_id,
          `review:${task.revision}:${path}:${target.symbol}:${target.start_line}-${target.end_line}`,
          "Wrong preimage correction",
        );
      }
      sources.set(source_id, { path });
    }
    if (reject) {
      const paths = new Set([...sources.values()].map((s) => s.path));
      entry.files = entry.files.filter((f) => paths.has(f.path));
    }
    entry.files.push(...add_files);
    entry.targets.push(...add_targets);
    assert.ok(entry.files.length, "A correction cannot drop all File targets");
  }
  return { tasks, revisedSources };
}
