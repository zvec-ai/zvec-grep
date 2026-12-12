import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  buildNative,
  loadReleaseManifest,
  platformByTarget,
} from "../../../rust/scripts/npm-package-core.mjs";

const github = new URL("../../../.github/", import.meta.url);
const warm = await readFile(
  new URL("workflows/retrieval-rust-cache.yml", github),
  "utf8",
);
const action = await readFile(
  new URL("actions/rust-candidate-package/action.yml", github),
  "utf8",
);

function cacheStep(source) {
  const steps = source
    .split(/^\s*- (?:name|uses): /m)
    .filter((step) => step.includes("Swatinem/rust-cache@"));
  assert.equal(steps.length, 1);
  return steps[0]
    .trim()
    .split("\n")
    .slice(1)
    .map((line) => line.trim());
}

test("only main warms dependencies and only retrieval restores on a package miss", () => {
  assert.match(warm, /push:\s+branches: \[main\]\s+paths:/);
  assert.doesNotMatch(warm, /pull_request|workflow_call|inputs\./);
  assert.match(warm, /warm:\s+if: github\.ref == 'refs\/heads\/main'/);
  const restore = cacheStep(action);
  assert.ok(
    restore.includes(
      "if: inputs.cache_namespace == 'retrieval-rust' && steps.rust-package-cache.outputs.cache-hit != 'true'",
    ),
  );
  assert.ok(restore.includes('save-if: "false"'));
  const writer = cacheStep(warm);
  assert.deepEqual(
    restore.filter((line) => !/^(if|save-if):/.test(line)),
    writer.filter((line) => !/^(id|lookup-only):/.test(line)),
  );
  assert.ok(
    writer.includes(
      "shared-key: retrieval-cpu-release-v1-${{ hashFiles('candidate/rust/Cargo.toml') }}",
    ),
  );
  assert.ok(writer.includes("cache-workspace-crates: false"));
  assert.ok(writer.includes("cache-bin: false"));
});

test("a daily cache probe handles runner changes and skips downloads and builds on a hit", () => {
  assert.match(warm, /schedule:\s+- cron: "\d+ \d+ \* \* \*"/);
  const writer = cacheStep(warm);
  assert.ok(writer.includes("id: deps"));
  assert.ok(writer.includes("lookup-only: true"));
  const build = warm
    .split(/^\s*- name: /m)
    .find((step) => step.includes("run: cargo build"));
  assert.match(build, /if: steps\.deps\.outputs\.cache-hit != 'true'/);
});

test("the warm build matches the Linux CPU package command and target", async (t) => {
  const temp = await mkdtemp(join(tmpdir(), "zg-release-cache-"));
  const previousTarget = process.env.CARGO_TARGET_DIR;
  t.after(async () => {
    if (previousTarget === undefined) delete process.env.CARGO_TARGET_DIR;
    else process.env.CARGO_TARGET_DIR = previousTarget;
    await rm(temp, { recursive: true, force: true });
  });
  process.env.CARGO_TARGET_DIR = join(temp, "target");
  const linux = platformByTarget(loadReleaseManifest(), "linux-x64-gnu");
  const build = await buildNative(linux, {
    cpuOnly: true,
    runCommand: (command, args, { env }) => {
      assert.ok(warm.includes("run: " + [command, ...args].join(" ")));
      assert.equal(env.CARGO_TARGET_DIR, join(temp, "target", "cpu"));
    },
  });
  assert.equal(build.profileDir, join(temp, "target", "cpu", "release"));
  assert.match(warm, /CARGO_TARGET_DIR: .*\/candidate\/rust\/target\/cpu$/m);
  assert.ok(
    cacheStep(warm).includes("workspaces: candidate/rust -> target/cpu"),
  );
});
