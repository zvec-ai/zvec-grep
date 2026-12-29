"use strict";

const { createHash } = require("crypto");
const {
  chmodSync, lstatSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync,
} = require("fs");
const { dirname, join } = require("path");

function readJson(path) {
  return JSON.parse(readFileSync(path, "utf8"));
}

function resolvePlatform(root, name, version) {
  try {
    return dirname(require.resolve(`${name}/package.json`, { paths: [root] }));
  } catch (error) {
    if (error.code !== "MODULE_NOT_FOUND") throw error;
    throw new Error(`missing ${name}@${version}, reinstall with --include=optional`);
  }
}

function install(root, platform, arch, glibcVersion) {
  if (platform !== "linux" || !["x64", "arm64"].includes(arch) || !glibcVersion) {
    throw new Error(`requires Linux x64 or arm64 with glibc, detected ${platform}-${arch}`);
  }
  const target = `linux-${arch}-gnu`;
  const name = `@zvec/zvec-grep-lite-${target}`;
  const meta = readJson(join(root, "package.json"));
  if (meta.name !== "@zvec/zvec-grep-lite" || !meta.version ||
      meta.optionalDependencies?.[name] !== meta.version) {
    throw new Error(`expected an exact dependency on ${name}@${meta.version}`);
  }

  const source = resolvePlatform(root, name, meta.version);
  const pkg = readJson(join(source, "package.json"));
  const matches = (values, value) => Array.isArray(values) && values.length === 1 && values[0] === value;
  if (pkg.name !== name || pkg.version !== meta.version || !matches(pkg.os, platform) ||
      !matches(pkg.cpu, arch) || !matches(pkg.libc, "glibc")) {
    throw new Error(`expected ${name}@${meta.version} for ${target}`);
  }

  const checksums = readJson(join(source, "checksums.json"));
  const expected = checksums.files?.["bin/zg"];
  if (checksums.schemaVersion !== 1 || checksums.target !== target ||
      !expected || Object.keys(checksums.files).length !== 1) {
    throw new Error(`invalid checksum manifest for ${name}`);
  }
  const path = join(source, "bin", "zg");
  if (!lstatSync(path).isFile()) throw new Error(`${path} must be a regular file`);
  const binary = readFileSync(path);
  if (!binary.length || binary.length !== expected.bytes ||
      createHash("sha256").update(binary).digest("hex") !== expected.sha256) {
    throw new Error(`checksum mismatch for ${path}`);
  }

  const bin = join(root, "bin");
  const staging = mkdtempSync(join(bin, ".install-"));
  try {
    const staged = join(staging, "zg");
    writeFileSync(staged, binary);
    chmodSync(staged, 0o755);
    renameSync(staged, join(bin, "zg"));
  } finally {
    rmSync(staging, { recursive: true, force: true });
  }
}

module.exports = { install };

if (require.main === module) {
  try {
    install(__dirname, process.platform, process.arch, process.report?.getReport().header.glibcVersionRuntime);
  } catch (error) {
    console.error(`zvec-grep Lite install: ${error.message}`);
    process.exitCode = 1;
  }
}
