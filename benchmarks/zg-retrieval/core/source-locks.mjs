import assert from "node:assert/strict";
import { lstat } from "node:fs/promises";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { readJson } from "./io.mjs";

export const SOURCE_LOCK_MAP = "data/suite-locks.json";
export const MAX_SOURCE_LOCK_BYTES = 256 * 1024;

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

async function regularSourceFile(path) {
  const parts = path.split("/");
  const file = parts.pop();
  let directory = fileURLToPath(new URL("../", import.meta.url));
  for (const part of parts) {
    directory = join(directory, part);
    assert.ok(
      (await lstat(directory)).isDirectory(),
      `Invalid suite data directory for ${path}`,
    );
  }
  const filePath = join(directory, file);
  const info = await lstat(filePath);
  assert.ok(info.isFile(), `Expected a regular file: ${path}`);
  assert.ok(
    info.size <= MAX_SOURCE_LOCK_BYTES,
    `Suite source file exceeds ${MAX_SOURCE_LOCK_BYTES} bytes: ${path}`,
  );
  return filePath;
}

export async function loadSourceLockPath(suite) {
  const map = await readJson(await regularSourceFile(SOURCE_LOCK_MAP));
  return regularSourceFile(sourceLockPath(map, suite));
}
