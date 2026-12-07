import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { readJson } from "./io.mjs";

export const SOURCE_LOCK_MAP = "data/suite-locks.json";

export function sourceLockPath(map, suite) {
  assert.equal(map?.schema_version, 1, "Unsupported suite lock mapping");
  const path = Object.hasOwn(map.locks ?? {}, suite) && map.locks[suite];
  const directory = suite === "sweqa" ? "data/" : "expansion/data/";
  assert.ok(
    typeof path === "string" &&
      path.startsWith(directory) &&
      /^[a-zA-Z0-9][a-zA-Z0-9._-]*\.json$/.test(path.slice(directory.length)),
    `Invalid ${suite} source lock path`,
  );
  return path;
}

export async function loadSourceLockPath(suite) {
  const map = await readJson(new URL(`../${SOURCE_LOCK_MAP}`, import.meta.url));
  return fileURLToPath(
    new URL(`../${sourceLockPath(map, suite)}`, import.meta.url),
  );
}
