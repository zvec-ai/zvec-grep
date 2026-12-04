// Presentation only: render the saved report without scoring or calling ZG.
import assert from "node:assert/strict";
import { writeFile, readFile, stat } from "node:fs/promises";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import { readJson, fileHash, inside } from "../core/io.mjs";
import { validateLock } from "./prepare.mjs";
import { html } from "./html-report.mjs";

const { values } = parseArgs({ options: { run: { type: "string" } } });
assert.ok(values.run, "--run is required");
const root = resolve(values.run);
const [report, lock] = await Promise.all([
  readJson(join(root, "report.json")),
  readJson(join(root, "source.lock.json")),
]);
validateLock(lock);
assert.equal(
  report.lock_sha256,
  await fileHash(join(root, "source.lock.json")),
);
const output = join(root, "report.html");
const review = {};
if (
  await stat(join(root, "audit.json")).then(
    () => true,
    (error) => {
      if (error.code === "ENOENT") return false;
      throw error;
    },
  )
) {
  review.audit = await readJson(join(root, "audit.json"));
  review.reference = await readJson(join(root, "gold-text.json"));
  review.images = new Map();
  for (const entry of review.audit.cases) {
    const file = resolve(root, entry.image);
    assert.ok(inside(root, file));
    assert.equal(await fileHash(file), entry.image_sha256);
    review.images.set(entry.image, await readFile(file));
  }
}
await writeFile(output, html(report, lock, review));
console.log(output);
