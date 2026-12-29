import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { liteManifest, liteTarballRoot } from "./lite-release.mjs";
import { installedCliInvocation } from "./npm-installed-cli.mjs";
import { run, selectPlatform } from "./npm-package-core.mjs";

const registry = "https://registry.npmjs.org";
const versionPattern = /^\d+\.\d+\.\d+(?:-[\w.-]+)?$/;

export function previousLiteVersion(metadata, version) {
  // Called after publication. A missing candidate is never a first release.
  const versions = metadata.versions ?? {};
  if (!Object.hasOwn(versions, version)) throw new Error(`missing published Lite ${version}`);
  const others = Object.keys(versions).filter((v) => v !== version);
  if (!others.length) return undefined;
  const latest = metadata["dist-tags"]?.latest;
  const previous = latest && latest !== version ? latest : others.sort((a, b) =>
    (metadata.time?.[b] ?? "").localeCompare(metadata.time?.[a] ?? ""))[0];
  if (!others.includes(previous) || !versionPattern.test(previous)) {
    throw new Error("invalid Lite rollback version");
  }
  return previous;
}

export function probeLite(prefix, version) {
  function check(args, expectedStatus) {
    const invocation = installedCliInvocation(prefix, args);
    const result = spawnSync(invocation.command, invocation.args, {
      cwd: prefix,
      env: { PATH: "", HOME: prefix, NO_COLOR: "1" },
      encoding: "utf8", input: "zg-lite\n", timeout: 30_000,
    });
    if (result.error) throw result.error;
    assert.equal(result.status, expectedStatus, `zg ${args.join(" ")} exited with ${result.signal ?? result.status}: ${result.stderr}`);
    return result.stdout;
  }
  assert.equal(check(["--version"], 0).trim(), version);
  assert.equal(check(["--rg", "--no-config", "-Po", "(?<=zg-)lite", "-"], 0), "lite\n");
  check(["--rg", "--no-config", "absent", "-"], 1);
  check(["--rg", "--no-config", "(", "-"], 2);
}

async function smoke(mode, target, version) {
  if (!["artifacts", "registry"].includes(mode) || !versionPattern.test(version)) {
    throw new Error("usage: lite-smoke.mjs <artifacts|registry> <target> <version>");
  }
  const manifest = liteManifest();
  const entry = selectPlatform(manifest, process.platform, process.arch, process.report.getReport().header);
  assert.equal(entry.target, target);
  const { metaPackage } = manifest;
  const root = await mkdtemp(join(tmpdir(), "zg-lite-smoke-"));
  function install(prefix, expectedVersion) {
    const file = (name) => join(liteTarballRoot, `${name.slice(1).replace("/", "-")}-${expectedVersion}.tgz`);
    const packages = mode === "artifacts"
      ? ["--offline", `--allow-scripts=${file(metaPackage)}`, file(entry.package), file(metaPackage)]
      : [`--registry=${registry}`, `--allow-scripts=${metaPackage}`, `${metaPackage}@${expectedVersion}`];
    run("npm", ["install", "--global", "--prefix", prefix, "--no-audit", "--no-fund",
      "--foreground-scripts", "--ignore-scripts=false", ...packages], {
      cwd: root, timeout: 300_000,
      env: {
        PATH: process.env.PATH, HOME: root, npm_config_cache: join(root, "cache"),
        npm_config_userconfig: join(root, "user.npmrc"), npm_config_globalconfig: join(root, "global.npmrc"),
        npm_config_update_notifier: "false",
      },
    });
    probeLite(prefix, expectedVersion);
    console.log(`Lite ${mode} smoke passed: ${target} ${expectedVersion}`);
  }
  try {
    install(join(root, "fresh"), version);
    if (mode === "registry") {
      const response = await fetch(`${registry}/${metaPackage.replace("/", "%2f")}`, {
        headers: { accept: "application/json" }, signal: AbortSignal.timeout(30_000),
      });
      if (!response.ok) throw new Error(`Lite registry returned ${response.status}`);
      const previous = previousLiteVersion(await response.json(), version);
      if (previous) {
        for (const v of [previous, version, previous]) install(join(root, "update"), v);
      }
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await smoke(...process.argv.slice(2));
}
