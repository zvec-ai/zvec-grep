import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import test from "node:test";
import {
  collectLiteRelease,
  liteManifest,
  packLiteMeta,
  packLitePlatform,
} from "./lite-release.mjs";
import { promoteRelease, publishRelease } from "./npm-release-registry.mjs";
import { loadReleaseManifest } from "./npm-package-core.mjs";
import { previousLiteVersion } from "./lite-smoke.mjs";

const name = "@zvec/zvec-grep-lite";
const version = "0.0.1";
const targets = ["linux-x64-gnu", "linux-arm64-gnu"];
const packages = [...targets.map((target) => `${name}-${target}`), name];
const extract = (archive, file) =>
  execFileSync("tar", ["-xOf", archive, `package/${file}`], { encoding: "utf8" });

function elfHeader(machine) {
  const header = Buffer.alloc(64);
  header.write("\x7fELF\x02\x01");
  header.writeUInt16LE(machine, 18);
  return header;
}

test("Lite builds and verifies both Linux packages with the Full release images", async () => {
  const workflow = await readFile(new URL("../../.github/workflows/rust-lite-publish.yml", import.meta.url), "utf8");
  for (const target of targets) assert.ok(workflow.includes(`target: ${target}`));
  assert.match(workflow, /source rust\/scripts\/linux-release-images\.sh "\$TARGET"/);
  assert.match(workflow, /build_linux_release_image "\$rust_version"/);
  assert.match(workflow, /check-glibc\.py "\$binary" --max 2\.28/);
  assert.match(workflow, /"\$RUNTIME_IMAGE" bash -euo pipefail/);
  assert.match(workflow, /needs\.registry-smoke\.result == 'success'/);
});

test("the first Lite release skips rollback only after the candidate is visible", () => {
  assert.throws(() => previousLiteVersion({ versions: {} }, version), /missing published/);
  assert.equal(previousLiteVersion({ versions: { [version]: {} } }, version), undefined);
});

test("upgrade and rollback use latest, or the most recent other version on retry", () => {
  const metadata = {
    versions: { "0.0.1": {}, "0.0.3": {}, "0.0.2": {} },
    time: { "0.0.1": "2026-01-01", "0.0.2": "2026-01-02", "0.0.3": "2026-01-03" },
    "dist-tags": { latest: "0.0.1" },
  };
  assert.equal(previousLiteVersion(metadata, "0.0.3"), "0.0.1");
  metadata["dist-tags"].latest = "0.0.3";
  assert.equal(previousLiteVersion(metadata, "0.0.3"), "0.0.2");
  metadata["dist-tags"].latest = "0.0.4";
  assert.throws(() => previousLiteVersion(metadata, "0.0.3"), /invalid Lite rollback/);
});

test("Lite uses only the two Linux targets and leaves the Full manifest intact", () => {
  const full = loadReleaseManifest();
  const manifest = liteManifest();
  assert.equal(manifest.metaPackage, name);
  assert.deepEqual(manifest.platforms.map((p) => p.target), targets);
  for (const p of manifest.platforms) {
    assert.equal(p.package, `${name}-${p.target}`);
    assert.equal(p.os, "linux");
    assert.equal(p.libc, "glibc");
    assert.equal(p.components, undefined);
    assert.equal(p.defaultVariant, undefined);
  }
  assert.equal(full.metaPackage, "@zvec/zvec-grep");
  assert.ok(full.platforms.find((p) => p.target === targets[0]).components.length);
});

test("pack and validate three tarballs, then publish and promote the meta package last", async (t) => {
  const tarballRoot = await mkdtemp(join(tmpdir(), "zg-lite-pack-"));
  t.after(() => rm(tarballRoot, { recursive: true, force: true }));
  const binary = join(tarballRoot, "zg");
  const options = { tarballRoot, version };
  const meta = await packLiteMeta(options);
  const metadata = JSON.parse(extract(meta, "package.json"));
  assert.equal(metadata.name, name);
  assert.equal(metadata.version, version);
  assert.deepEqual(metadata.bin, { zg: "bin/zg" });
  assert.deepEqual(metadata.optionalDependencies, {
    [packages[0]]: version,
    [packages[1]]: version,
  });
  const files = execFileSync("tar", ["-tf", meta], { encoding: "utf8" }).trim().split("\n");
  assert.deepEqual(files.sort(), ["LICENSE", "README.md", "bin/zg", "install.cjs", "package.json"]
    .map((file) => `package/${file}`));
  await assert.rejects(collectLiteRelease(options), /tarballs/);
  for (const wrong of ["not an ELF", elfHeader(183)]) {
    await writeFile(binary, wrong);
    await assert.rejects(packLitePlatform({ ...options, target: targets[0], binary }), /linux-x64-gnu ELF/);
  }
  for (const [target, machine] of [[targets[0], 62], [targets[1], 183]]) {
    const header = elfHeader(machine);
    await writeFile(binary, header);
    const archive = await packLitePlatform({ ...options, target, binary });
    assert.deepEqual(execFileSync("tar", ["-xOf", archive, "package/bin/zg"]), header);
    assert.equal(JSON.parse(extract(archive, "checksums.json")).target, target);
  }
  const release = await collectLiteRelease(options);
  assert.deepEqual(release.packages.map((entry) => entry.name), packages);
  const commands = [];
  const dryRun = {
    manifest: liteManifest(),
    tarballRoot,
    runNpm: (command, args) => commands.push(args),
    registryFetch: async () => ({ status: 404 }),
  };
  await publishRelease(dryRun);
  assert.deepEqual(commands.map(([command, archive]) => [command, basename(archive)]),
    release.packages.map((entry) => ["publish", entry.file]));
  assert.ok(commands.every((args) => args.includes("rust-canary") && args.includes("public")));
  commands.length = 0;
  await promoteRelease({
    ...dryRun,
    registryFetch: async (url) => {
      const entry = release.packages.find((p) => url.endsWith(`/${encodeURIComponent(p.name)}/${version}`));
      return { ok: true, json: async () => ({ dist: { integrity: entry.integrity } }) };
    },
  });
  assert.deepEqual(commands, packages.map((pkg) => ["dist-tag", "add", `${pkg}@${version}`, "latest"]));
});
