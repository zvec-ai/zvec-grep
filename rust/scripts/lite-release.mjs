#!/usr/bin/env node

import { createHash } from "node:crypto";
import { chmod, copyFile, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  cargoPackageVersion, loadReleaseManifest, packDirectory, platformByTarget, workspaceDir,
} from "./npm-package-core.mjs";
import {
  collectRelease, promoteRelease, publishRelease, waitForPublishedPackages,
} from "./npm-release-registry.mjs";

export const liteTarballRoot = join(workspaceDir, "dist", "npm", "lite", "tarballs");
const metaSource = join(workspaceDir, "npm", "lite");
const liteVersion = () => cargoPackageVersion("zg-lite");

export function liteManifest() {
  const source = loadReleaseManifest();
  const metaPackage = "@zvec/zvec-grep-lite";
  const platforms = ["linux-x64-gnu", "linux-arm64-gnu"].map((target) => {
    const { os, cpu, libc, binary } = platformByTarget(source, target);
    return { target, package: `${metaPackage}-${target}`, os, cpu, libc, binary };
  });
  return { schemaVersion: 1, metaPackage, nodeEngine: source.nodeEngine, platforms };
}

async function packLite(metadata, binary, tarballRoot, populate) {
  const temporary = await mkdtemp(join(tmpdir(), "zg-lite-"));
  const directory = join(temporary, "package");
  try {
    await mkdir(join(directory, "bin"), { recursive: true });
    const executable = join(directory, "bin", "zg");
    await copyFile(binary, executable);
    await chmod(executable, 0o755);
    await populate(directory, executable);
    const pkg = {
      license: "Apache-2.0",
      repository: "https://github.com/zvec-ai/zvec-grep",
      publishConfig: { access: "public", provenance: true },
      ...metadata,
    };
    await writeFile(join(directory, "package.json"), `${JSON.stringify(pkg, null, 2)}\n`);
    return await packDirectory(directory, resolve(tarballRoot), join(temporary, "cache"));
  } finally {
    await rm(temporary, { recursive: true, force: true });
  }
}

export async function packLitePlatform({ target, binary, version = liteVersion(), tarballRoot = liteTarballRoot }) {
  const entry = platformByTarget(liteManifest(), target);
  return packLite({
    name: entry.package, version,
    description: `Native ${target} binary for @zvec/zvec-grep-lite`,
    os: [entry.os], cpu: [entry.cpu], libc: [entry.libc],
    files: ["bin/zg", "checksums.json", "LICENSE"],
  }, binary, tarballRoot, async (directory, executable) => {
    const bytes = await readFile(executable);
    // ELF64 little-endian, with an e_machine matching the npm CPU.
    const machine = { x64: 62, arm64: 183 }[entry.cpu];
    if (bytes.length < 64 || !bytes.subarray(0, 6).equals(Buffer.from([0x7f, 0x45, 0x4c, 0x46, 2, 1])) ||
        bytes.readUInt16LE(18) !== machine) {
      throw new Error(`expected a ${target} ELF executable`);
    }
    const payload = { bytes: bytes.length, sha256: createHash("sha256").update(bytes).digest("hex") };
    const checksums = { schemaVersion: 1, target, files: { "bin/zg": payload } };
    await writeFile(join(directory, "checksums.json"), `${JSON.stringify(checksums, null, 2)}\n`);
  });
}

export async function packLiteMeta({ version = liteVersion(), tarballRoot = liteTarballRoot } = {}) {
  const { metaPackage, nodeEngine, platforms } = liteManifest();
  return packLite({
    name: metaPackage, version,
    description: "A lightweight edition of zvec-grep.",
    os: ["linux"], cpu: platforms.map((entry) => entry.cpu), libc: ["glibc"],
    bin: { zg: "bin/zg" },
    files: ["bin/zg", "install.cjs", "README.md", "LICENSE"],
    scripts: { postinstall: "node install.cjs" },
    engines: { node: nodeEngine },
    optionalDependencies: Object.fromEntries(platforms.map((entry) => [entry.package, version])),
  }, join(metaSource, "bin", "zg"), tarballRoot, async (directory) => {
    for (const file of ["install.cjs", "README.md"]) {
      await copyFile(join(metaSource, file), join(directory, file));
    }
  });
}

export function collectLiteRelease({ version = liteVersion(), tarballRoot = liteTarballRoot } = {}) {
  return collectRelease({ manifest: liteManifest(), version, tarballRoot, writeInstructions: false });
}

async function main([command, ...args]) {
  if (command === "platform" && args.length === 2) {
    return console.log(await packLitePlatform({ target: args[0], binary: args[1] }));
  }
  if (!args.length) {
    const manifest = liteManifest();
    const options = { manifest, tarballRoot: liteTarballRoot };
    switch (command) {
      case "version": return console.log(liteVersion());
      case "meta": return console.log(await packLiteMeta());
      case "collect": return collectLiteRelease();
      case "publish": return publishRelease(options);
      case "promote": return promoteRelease(options);
      case "wait": {
        const release = JSON.parse(await readFile(join(liteTarballRoot, "release.json"), "utf8"));
        const names = [...manifest.platforms.map((entry) => entry.package), manifest.metaPackage];
        if (release.partial || release.packages.length !== names.length ||
            release.packages.some((pkg, i) => pkg.name !== names[i] || pkg.version !== release.version)) {
          throw new Error("expected a complete Lite release");
        }
        return waitForPublishedPackages(release.packages);
      }
    }
  }
  throw new Error("usage: lite-release.mjs <version|platform TARGET BINARY|meta|collect|publish|wait|promote>");
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main(process.argv.slice(2)).catch((error) => {
    console.error(`lite-release: ${error.message}`);
    process.exitCode = 1;
  });
}
