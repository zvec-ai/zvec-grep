import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { readJson, fileHash } from "../core/io.mjs";
import { textIndex } from "./score.mjs";

export const REFERENCE_FILES = [
  "reference.lock.json",
  "words.json",
  "gold-text.json",
];
export const HARNESS_FILES = [
  "run.mjs",
  "prepare.mjs",
  "prepare-words.py",
  "prepare-text.py",
  "parse.mjs",
  "parse-source.mjs",
  "score.mjs",
  "text-normalize.mjs",
  "reference.mjs",
  "report.mjs",
  "html-report.mjs",
  "render-html.mjs",
  "rescore.mjs",
];

export async function loadReference(directory, lock) {
  assert.ok(
    directory,
    "--reference must name the verified Gold reference directory",
  );
  const root = resolve(directory);
  const source = await readJson(join(root, "reference.lock.json"));
  const words = await readJson(join(root, "words.json"));
  const text = await readJson(join(root, "gold-text.json"));
  assert.deepEqual(source, lock, "reference Gold content changed");
  assert.equal(
    words.lock_sha256,
    await fileHash(join(root, "reference.lock.json")),
  );
  assert.equal(text.lock_sha256, words.lock_sha256);
  assert.equal(text.words_sha256, await fileHash(join(root, "words.json")));
  if (text.visual_reference)
    assert.equal(
      text.visual_reference.sha256,
      await fileHash(join(root, "visual-reference.json")),
    );
  const files = [
    ...REFERENCE_FILES,
    ...(text.visual_reference ? ["visual-reference.json"] : []),
  ];
  return {
    root,
    index: textIndex(text),
    files,
    hashes: Object.fromEntries(
      await Promise.all(
        files.map(async (name) => [name, await fileHash(join(root, name))]),
      ),
    ),
  };
}

export async function copyReference(reference, output) {
  for (const name of reference.files)
    await writeFile(
      join(output, name),
      await readFile(join(reference.root, name)),
    );
}
