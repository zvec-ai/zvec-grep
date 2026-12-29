"use strict";

const assert = require("node:assert/strict");
const { createHash } = require("node:crypto");
const {
  chmodSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync,
} = require("node:fs");
const { tmpdir } = require("node:os");
const { join } = require("node:path");
const test = require("node:test");
const { install } = require("./install.cjs");

function fixture(t, arch = "x64", nested = false) {
  const root = mkdtempSync(join(tmpdir(), "zg-lite-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const name = "@zvec/zvec-grep-lite";
  const version = "0.0.1";
  const target = `linux-${arch}-gnu`;
  const platformName = `${name}-${target}`;
  const metaRoot = join(root, "node_modules", name);
  const platformRoot = join(nested ? metaRoot : root, "node_modules", platformName);
  const source = join(platformRoot, "bin", "zg");
  const destination = join(metaRoot, "bin", "zg");
  const binary = Buffer.from(`native zg\0${arch}`);
  const meta = { name, version, optionalDependencies: { [platformName]: version } };
  const pkg = { name: platformName, version, os: ["linux"], cpu: [arch], libc: ["glibc"] };
  const checksums = {
    schemaVersion: 1,
    target,
    files: { "bin/zg": { bytes: binary.length, sha256: createHash("sha256").update(binary).digest("hex") } },
  };
  mkdirSync(join(metaRoot, "bin"), { recursive: true });
  mkdirSync(join(platformRoot, "bin"), { recursive: true });
  writeFileSync(destination, "previous");
  writeFileSync(source, binary);
  function save() {
    writeFileSync(join(metaRoot, "package.json"), JSON.stringify(meta));
    writeFileSync(join(platformRoot, "package.json"), JSON.stringify(pkg));
    writeFileSync(join(platformRoot, "checksums.json"), JSON.stringify(checksums));
  }
  save();
  return {
    platformRoot, destination, source, binary, pkg, meta, checksums, save,
    run: () => install(metaRoot, "linux", arch, "2.36"),
  };
}

for (const [arch, nested] of [["x64", false], ["arm64", true]]) {
  test(`installs and rebuilds a ${nested ? "nested" : "hoisted"} ${arch} executable`, (t) => {
    const { source, destination, binary, run } = fixture(t, arch, nested);
    chmodSync(source, 0o644);
    run();
    run();
    assert.deepEqual(readFileSync(destination), binary);
    if (process.platform !== "win32") {
      assert.equal(statSync(destination).mode & 0o777, 0o755);
      assert.equal(statSync(source).mode & 0o777, 0o644);
    }
  });
}

test("rejects unsupported hosts before resolving a package", () => {
  for (const host of [["darwin", "arm64", "2.36"], ["linux", "ia32", "2.36"], ["linux", "x64", undefined]]) {
    assert.throws(() => install(__dirname, ...host), /requires Linux x64 or arm64 with glibc/);
  }
});

test("reports the missing optional package and its pinned version", (t) => {
  const { platformRoot, run } = fixture(t);
  rmSync(platformRoot, { recursive: true });
  assert.throws(run, /missing @zvec\/zvec-grep-lite-linux-x64-gnu@0\.0\.1.*--include=optional/);
});

for (const [reason, change, error] of [
  ["a loose dependency", ({ meta, pkg }) => { meta.optionalDependencies[pkg.name] = "^0.0.1"; }, /exact dependency/],
  ["a different version", ({ pkg }) => { pkg.version = "0.0.2"; }, /expected @zvec/],
  ["a different architecture", ({ pkg }) => { pkg.cpu = ["arm64"]; }, /expected @zvec/],
  ["a different libc", ({ pkg }) => { pkg.libc = ["musl"]; }, /expected @zvec/],
  ["a different target", ({ checksums }) => { checksums.target = "linux-arm64-gnu"; }, /invalid checksum/],
  ["an extra payload", ({ checksums }) => { checksums.files["bin/other"] = {}; }, /invalid checksum/],
  ["a size mismatch", ({ checksums }) => { checksums.files["bin/zg"].bytes++; }, /checksum mismatch/],
  ["corrupt bytes", ({ source, binary }) => writeFileSync(source, Buffer.alloc(binary.length)), /checksum mismatch/],
]) {
  test(`rejects ${reason} without replacing the installed command`, (t) => {
    const files = fixture(t);
    change(files);
    files.save();
    assert.throws(files.run, error);
    assert.equal(readFileSync(files.destination, "utf8"), "previous");
  });
}

test("cleans up staging if the destination cannot be replaced", (t) => {
  const { destination, run } = fixture(t);
  rmSync(destination);
  mkdirSync(destination);
  assert.throws(run);
  assert.deepEqual(readdirSync(join(destination, "..")), ["zg"]);
});
