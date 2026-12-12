import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { readFile, readdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const repository = new URL("../../../", import.meta.url);
const workflow = await readFile(
  new URL(".github/workflows/retrieval-only.yml", repository),
  "utf8",
);
const prWorkflow = await readFile(
  new URL(".github/workflows/retrieval-pr.yml", repository),
  "utf8",
);
const publisherWorkflow = await readFile(
  new URL(".github/workflows/retrieval-pr-comment.yml", repository),
  "utf8",
);
const action = await readFile(
  new URL(".github/actions/retrieval-authorize/action.yml", repository),
  "utf8",
);
const comparisonWorkflow = await readFile(
  new URL(".github/workflows/retrieval-comparison.yml", repository),
  "utf8",
);
const contractWorkflow = await readFile(
  new URL(".github/workflows/retrieval-contract.yml", repository),
  "utf8",
);
const packageWorkflow = await readFile(
  new URL(".github/workflows/retrieval-package.yml", repository),
  "utf8",
);
const rustAction = await readFile(
  new URL(".github/actions/rust-candidate-package/action.yml", repository),
  "utf8",
);
const pdfSourcesAction = await readFile(
  new URL(".github/actions/retrieval-pdf-sources/action.yml", repository),
  "utf8",
);
const ciWorkflow = await readFile(
  new URL(".github/workflows/ci.yml", repository),
  "utf8",
);
const offlineWorkflow = await readFile(
  new URL(".github/workflows/swe-qa-offline.yml", repository),
  "utf8",
);

// These bounded layout readers check our checked-in workflow contract. They are
// not YAML parsers; actionlint validates the complete workflow/action syntax.
function block(source, key, indent) {
  const lines = source.split("\n");
  const start = lines.findIndex(
    (line) => line === `${" ".repeat(indent)}${key}:`,
  );
  assert.notEqual(start, -1, `missing ${key} block`);
  const result = [];
  for (const line of lines.slice(start + 1)) {
    if (line.trim() && line.search(/\S/) <= indent) break;
    result.push(line);
  }
  return result.join("\n");
}

const jobs = Object.fromEntries(
  [...block(workflow, "jobs", 0).matchAll(/^ {2}([\w-]+):$/gm)].map((match) => [
    match[1],
    block(workflow, match[1], 2),
  ]),
);
const contractJob = block(contractWorkflow, "quality-contract", 2);
const packageJob = block(packageWorkflow, "package-candidate", 2);
function steps(job) {
  const starts = [...job.matchAll(/^ {6}- \S.*$/gm)];
  return starts.map((match, index) =>
    job.slice(match.index, starts[index + 1]?.index ?? job.length),
  );
}

test("Retrieval-only retains its reusable and manual candidate/embedding inputs", async () => {
  assert.deepEqual(
    [...block(workflow, "on", 0).matchAll(/^ {2}([\w-]+):$/gm)].map(
      (match) => match[1],
    ),
    ["workflow_call", "workflow_dispatch"],
  );
  const dispatch = block(workflow, "workflow_dispatch", 2);
  assert.match(dispatch, /^ {4}inputs:$/m);
  assert.match(dispatch, /^ {6}candidate_ref:$/m);
  assert.match(dispatch, /^ {8}default: main$/m);
  assert.match(dispatch, /^ {6}embedding:$/m);
  assert.match(dispatch, /^ {8}default: local$/m);
  assert.match(dispatch, /^ {8}type: choice$/m);
  assert.match(dispatch, /^ {10}- local$/m);
  assert.match(dispatch, /^ {10}- remote$/m);
  const goldStages = block(dispatch, "gold_stages", 6);
  assert.match(goldStages, /^ {8}type: boolean$/m);
  assert.match(goldStages, /^ {8}default: false$/m);
  const reusableGoldStages = block(
    block(workflow, "workflow_call", 2),
    "gold_stages",
    6,
  );
  assert.match(reusableGoldStages, /^ {8}type: boolean$/m);
  const profile = block(dispatch, "pdf_profile", 6);
  assert.match(profile, /^ {8}type: choice$/m);
  assert.match(profile, /^ {8}default: small$/m);
  assert.deepEqual(
    [...profile.matchAll(/^ {10}- (\w+)$/gm)].map((m) => m[1]),
    ["small", "full"],
  );
  const reusableProfile = block(
    block(workflow, "workflow_call", 2),
    "pdf_profile",
    6,
  );
  assert.match(reusableProfile, /^ {8}type: string$/m);
  assert.match(reusableProfile, /^ {8}default: small$/m);
  assert.equal((dispatch.match(/^ {6}[a-z_]+:$/gm) ?? []).length, 4);
  const files = await readdir(new URL(".github/workflows/", repository));
  assert.deepEqual(
    files.filter((file) => /^retrieval.*\.ya?ml$/.test(file)).sort(),
    [
      "retrieval-comparison.yml",
      "retrieval-contract.yml",
      "retrieval-only.yml",
      "retrieval-package.yml",
      "retrieval-pr-comment.yml",
      "retrieval-pr.yml",
      "retrieval-rust-cache.yml",
    ],
  );
  assert.deepEqual(Object.keys(jobs), [
    "preflight",
    "quality-contract",
    "package-candidate",
    "authorize",
    "sweqa",
    "beir",
    "duretrieval",
    "quarry",
    "aacr-shard",
    "aacr",
    "pdf",
    "results",
  ]);
  assert.doesNotMatch(workflow, /setup-node|node-version|NODE_VERSION/);
});

test("PR updates run Retrieval-only at the fork head SHA with local embedding and no forwarded secrets", () => {
  assert.deepEqual(
    [...block(prWorkflow, "on", 0).matchAll(/^ {2}([\w-]+):$/gm)].map(
      (match) => match[1],
    ),
    ["pull_request", "workflow_dispatch"],
  );
  assert.match(
    block(prWorkflow, "pull_request", 2),
    /types: \[opened, synchronize, reopened\]/,
  );
  assert.match(prWorkflow, /^permissions: \{\}$/m);
  const job = block(prWorkflow, "retrieval", 2);
  assert.equal(
    [...block(prWorkflow, "jobs", 0).matchAll(/^ {2}([\w-]+):$/gm)].length,
    2,
  );
  assert.match(job, /uses: \.\/\.github\/workflows\/retrieval-comparison\.yml/);
  assert.equal(block(prWorkflow, "permissions", 4).trim(), "contents: read");
  assert.match(
    job,
    /candidate_ref: \$\{\{ inputs\.candidate_sha \|\| github\.event\.pull_request\.head\.sha \}\}/,
  );
  assert.match(
    job,
    /candidate_repository: \$\{\{ inputs\.candidate_repository \|\| github\.event\.pull_request\.head\.repo\.full_name \}\}/,
  );
  assert.match(
    job,
    /baseline_ref: \$\{\{ inputs\.baseline_sha \|\| github\.event\.pull_request\.base\.sha \}\}/,
  );
  assert.match(
    job,
    /baseline_repository: \$\{\{ inputs\.baseline_repository \|\| github\.event\.pull_request\.base\.repo\.full_name \}\}/,
  );
  assert.match(
    job,
    /pdf_profile: \$\{\{ github\.event_name == 'workflow_dispatch' && inputs\.pdf_profile \|\| 'small' \}\}/,
  );
  const profile = block(
    block(prWorkflow, "workflow_dispatch", 2),
    "pdf_profile",
    6,
  );
  assert.match(profile, /^ {8}default: small$/m);
  assert.match(profile, /^ {8}type: choice$/m);
  assert.deepEqual(
    [...profile.matchAll(/^ {10}- (\w+)$/gm)].map((m) => m[1]),
    ["small", "full"],
  );
  assert.doesNotMatch(
    prWorkflow,
    /secrets:|secrets\.|inherit|: write|swe-qa-bench\.yml/,
  );
  assert.match(
    block(workflow, "env", 0),
    /RETRIEVAL_EMBEDDING: \$\{\{ inputs\.embedding \}\}/,
  );
});

test("automatic PR concurrency cancels older commits without cancelling manual benchmark runs", () => {
  const concurrency = block(prWorkflow, "concurrency", 0);
  assert.match(
    concurrency,
    /group: retrieval-pr-\$\{\{ github\.event\.pull_request\.number \|\| github\.run_id \}\}/,
  );
  assert.match(concurrency, /cancel-in-progress: true/);
  assert.match(concurrency, /inputs\.pdf_profile \|\| 'small'/);
  assert.doesNotMatch(concurrency, /head\.sha/);
  assert.match(block(workflow, "concurrency", 0), /group: retrieval-only-/);
  assert.match(block(workflow, "concurrency", 0), /inputs\.pdf_profile/);
});

test("version comparison keeps artifact namespaces separate and uses local models without secrets", () => {
  for (const [job, prefix] of [
    ["baseline", "retrieval-base"],
    ["candidate", "retrieval-head"],
  ]) {
    const source = block(comparisonWorkflow, job, 2);
    assert.match(source, /uses: \.\/\.github\/workflows\/retrieval-only\.yml/);
    assert.match(source, /embedding: local/);
    assert.ok(source.includes(`artifact_prefix: ${prefix}`));
    assert.match(source, /^ {6}gold_stages: true$/m);
    assert.match(source, /^ {6}pdf_profile: \$\{\{ inputs\.pdf_profile \}\}$/m);
  }
  const profile = block(
    block(comparisonWorkflow, "workflow_call", 2),
    "pdf_profile",
    6,
  );
  assert.match(profile, /^ {8}default: small$/m);
  assert.match(profile, /^ {8}type: string$/m);
  assert.doesNotMatch(
    comparisonWorkflow,
    /secrets:|secrets\.|: write|swe-qa-bench/,
  );
  const compare = block(comparisonWorkflow, "compare", 2);
  assert.match(
    compare,
    /needs: \[quality-contract, build-base, build-head, baseline, candidate\]/,
  );
  assert.match(compare, /if: always\(\) && !cancelled\(\)/);
  assert.match(compare, /name: retrieval-base-results/);
  assert.match(compare, /name: retrieval-head-results/);
  assert.match(compare, /name: retrieval-comparison/);
  const uploads = steps(compare).filter((entry) =>
    entry.includes("uses: actions/upload-artifact@"),
  );
  const summary = uploads.find((entry) =>
    /name: retrieval-comparison\n/.test(entry),
  );
  assert.match(summary, /retrieval-comparison\/summary\.json/);
  assert.match(summary, /retrieval-comparison\/summary\.md/);
  assert.doesNotMatch(
    summary,
    /retrieval-trace\.html|path:.*retrieval-comparison\/$/m,
  );
  const trace = uploads.find((entry) =>
    /name: retrieval-trace\.html\n/.test(entry),
  );
  assert.match(trace, /if: always\(\)/);
  assert.match(trace, /path:.*retrieval-comparison\/retrieval-trace\.html/);
  assert.match(trace, /^\s+archive: false$/m);
  assert.match(trace, /retention-days: 14/);
  assert.match(trace, /if-no-files-found: warn/);
  assert.match(workflow, /retrieval-results\/reports\//);
});

test("one shared contract runs alongside both builds and each side waits for its own package", () => {
  const checks = block(comparisonWorkflow, "quality-contract", 2);
  assert.match(
    checks,
    /uses: \.\/\.github\/workflows\/retrieval-contract\.yml/,
  );
  assert.doesNotMatch(checks, /needs:/);
  for (const [side, label] of [
    ["baseline", "base"],
    ["candidate", "head"],
  ]) {
    const build = block(comparisonWorkflow, "build-" + label, 2);
    assert.match(
      build,
      /uses: \.\/\.github\/workflows\/retrieval-package\.yml/,
    );
    assert.doesNotMatch(build, /needs:/);
    assert.ok(build.includes("inputs." + side + "_ref"));
    assert.ok(build.includes("inputs." + side + "_repository"));
    assert.ok(build.includes("artifact_prefix: retrieval-" + label));
    const run = block(comparisonWorkflow, side, 2);
    assert.ok(run.includes("needs: [quality-contract, build-" + label + "]"));
    assert.match(run, /if: .* !cancelled\(\)/);
    assert.match(run, /contract_result: .*needs\.quality-contract\.result/);
    assert.ok(run.includes("needs.build-" + label + ".result"));
    assert.ok(
      run.includes("needs.build-" + label + ".outputs.candidate-commit"),
    );
    assert.match(
      run,
      /validated_harness: .*needs\.quality-contract\.outputs\.harness-commit/,
    );
  }
  for (const job of [jobs["package-candidate"], jobs["quality-contract"]]) {
    assert.match(job, /needs: preflight/);
    assert.doesNotMatch(job, /\bif:/);
  }
  assert.match(
    jobs.preflight,
    /!inputs\.contract_result && !inputs\.package_result && !inputs\.validated_harness && !inputs\.prepared_commit/,
  );
  assert.match(
    jobs.authorize,
    /needs: \[preflight, quality-contract, package-candidate\]/,
  );
  assert.match(
    jobs.authorize,
    /!cancelled\(\).*needs\.preflight\.result == 'success'.*needs\.preflight\.result == 'skipped'/,
  );
  assert.doesNotMatch(
    block(workflow, "workflow_dispatch", 2),
    /prepared_commit|validated_harness|contract_result|package_result/,
  );
  for (const template of [contractWorkflow, packageWorkflow]) {
    assert.match(
      template,
      /RETRIEVAL_EMBEDDING: \$\{\{ inputs\.embedding \}\}/,
    );
    assert.match(block(template, "embedding", 6), /default: local/);
    assert.doesNotMatch(template, /secrets\.|: write/);
  }
});

test("failed preparation keeps diagnostics but cannot launch suites", (t) => {
  const bind = steps(jobs.authorize).find((entry) =>
    entry.includes("id: bind"),
  );
  assert.match(
    bind,
    /inputs\.contract_result \|\| needs\.quality-contract\.result/,
  );
  assert.match(
    bind,
    /inputs\.package_result \|\| needs\.package-candidate\.result/,
  );
  assert.match(
    jobs.authorize,
    /preparation-error: .*steps\.bind\.outputs\.error/,
  );
  assert.match(
    jobs.results,
    /always\(\) && needs\.authorize\.result == 'success'/,
  );
  for (const suite of [
    "sweqa",
    "beir",
    "duretrieval",
    "quarry",
    "aacr-shard",
    "pdf",
  ])
    assert.match(
      jobs[suite],
      /if: .*needs\.authorize\.outputs\.candidate-commit/,
    );

  const temp = mkdtempSync(join(tmpdir(), "retrieval-bind-"));
  t.after(() => rmSync(temp, { recursive: true, force: true }));
  const harness = spawnSync("git", ["rev-parse", "HEAD"], {
    encoding: "utf8",
  }).stdout.trim();
  assert.match(harness, /^[a-f0-9]{40}$/);
  const candidate = "a".repeat(40);
  let index = 0;
  const run = (overrides) => {
    const output = join(temp, String(index++));
    const result = spawnSync(
      "bash",
      ["--noprofile", "--norc", "-e", "-c", bind.split("run: |\n")[1]],
      {
        encoding: "utf8",
        env: {
          PATH: process.env.PATH,
          GITHUB_OUTPUT: output,
          CONTRACT_RESULT: "success",
          PACKAGE_RESULT: "success",
          VALIDATED_HARNESS: harness,
          PREPARED_COMMIT: candidate,
          EXPECTED_COMMIT: candidate,
          ...overrides,
        },
      },
    );
    assert.equal(result.status, 0, result.stderr);
    return Object.fromEntries(
      readFileSync(output, "utf8")
        .trim()
        .split("\n")
        .map((line) => line.split("=")),
    );
  };
  assert.deepEqual(run({}), { harness, candidate });
  assert.deepEqual(run({ EXPECTED_COMMIT: "" }), { harness, candidate });
  for (const [changes, reason] of [
    [
      { CONTRACT_RESULT: "failure", VALIDATED_HARNESS: "" },
      /quality-contract: failure/,
    ],
    [{ PACKAGE_RESULT: "failure" }, /package-candidate: failure/],
    [
      { PACKAGE_RESULT: "skipped", PREPARED_COMMIT: "" },
      /package-candidate: skipped/,
    ],
    [{ VALIDATED_HARNESS: "b".repeat(40) }, /harness/],
    [{ PREPARED_COMMIT: "b".repeat(40) }, /package/],
    [{ PREPARED_COMMIT: "", EXPECTED_COMMIT: "" }, /package/],
  ]) {
    const result = run(changes);
    assert.equal(result.harness, harness);
    assert.equal(result.candidate, undefined);
    assert.match(result.error, reason);
  }
});

test("local embedding is the default and remote Qwen credentials stay scoped to execution", () => {
  const check = steps(jobs.preflight).find((step) =>
    step.includes("Check remote embedding configuration"),
  );
  const verify = (key, endpoint) =>
    spawnSync(
      "bash",
      ["--noprofile", "--norc", "-e", "-c", check.split("run: |\n")[1]],
      {
        env: { ZVEC_GREP_API_KEY: key, ZVEC_GREP_ENDPOINT: endpoint },
      },
    ).status;
  assert.equal(verify("", "https://example.com"), 1);
  assert.equal(verify("test", ""), 1);
  assert.equal(verify("test", "https://example.com"), 0);
  assert.match(jobs.preflight, /if: inputs\.embedding == 'remote'/);
  assert.match(jobs.preflight, /secrets\.QWEN_EMBEDDING_API_KEY/);
  assert.match(jobs.preflight, /vars\.QWEN_EMBEDDING_ENDPOINT/);
  for (const suite of [
    "sweqa",
    "beir",
    "duretrieval",
    "quarry",
    "aacr-shard",
    "pdf",
  ]) {
    assert.match(
      jobs[suite],
      /RETRIEVAL_EMBEDDING: \$\{\{ inputs\.embedding \}\}/,
    );
    assert.match(
      jobs[suite],
      /if: inputs\.embedding == 'local'[\s\S]*uses: actions\/cache@/,
      `${suite}: local model cache`,
    );
    const run = steps(jobs[suite]).find((entry) =>
      /node benchmarks\/zg-retrieval\/(?:(?:expansion\/)?run|pdf\/ci-run)\.mjs/.test(
        entry,
      ),
    );
    assert.ok(run, suite);
    assert.match(run, /secrets\.QWEN_EMBEDDING_API_KEY/);
    assert.match(run, /vars\.QWEN_EMBEDDING_ENDPOINT/);
  }
  assert.match(
    jobs.results,
    /RETRIEVAL_EMBEDDING: \$\{\{ inputs\.embedding \}\}/,
  );
  const overrides = steps(contractJob).filter((entry) =>
    entry.includes("RETRIEVAL_EMBEDDING"),
  );
  assert.equal(overrides.length, 1);
  assert.match(overrides[0], /RETRIEVAL_EMBEDDING: local\s+run: node --test/);
});

test("the six suites run in independent jobs using one candidate package", async () => {
  const protocol = JSON.parse(
    await readFile(
      new URL("benchmarks/zg-retrieval/configs/protocol.json", repository),
      "utf8",
    ),
  );
  assert.deepEqual(protocol.modes, ["hybrid", "fts", "vector"]);
  assert.equal(protocol.preview, "full");
  assert.equal(protocol.request.preview, "full");
  const lock = JSON.parse(
    await readFile(
      new URL("benchmarks/zg-retrieval/data/source.lock.json", repository),
      "utf8",
    ),
  );
  assert.equal(lock.repositories.length, 11);
  assert.equal(
    new Set(lock.repositories.map((repo) => repo.repository)).size,
    11,
  );
  assert.equal(Object.keys(jobs).length, 12);
  for (const [name, job] of Object.entries(jobs))
    if (name !== "aacr-shard") assert.doesNotMatch(job, /strategy:|fromJSON\(/);
  const runner = steps(jobs.sweqa).find((entry) =>
    entry.includes("node benchmarks/zg-retrieval/run.mjs"),
  );
  assert.ok(runner);
  assert.doesNotMatch(
    runner,
    /--(?:modes|preview)\b|RETRIEVAL_MODES|inputs\.(?!gold_stages\b)/,
  );
  for (const suite of [
    "sweqa",
    "beir",
    "duretrieval",
    "quarry",
    "aacr-shard",
    "pdf",
  ]) {
    assert.match(jobs[suite], /inputs\.gold_stages && '--gold-stages'/);
    assert.match(
      jobs[suite === "aacr-shard" ? "aacr" : suite],
      /gold-stages\.json/,
    );
  }
  assert.doesNotMatch(runner, /--repository\b/);
  assert.match(contractJob, /uses: actions\/setup-python@/);
  assert.match(jobs.sweqa, /needs: authorize/);
  assert.match(jobs.sweqa, /ci-report\.mjs/);
  assert.match(jobs.sweqa, /name:.*-zg-report/);
  assert.match(jobs.sweqa, /\$GITHUB_STEP_SUMMARY/);
  for (const suite of ["beir", "duretrieval", "quarry"]) {
    assert.match(jobs[suite], /needs: authorize/);
    assert.match(jobs[suite], new RegExp(`--suite ${suite}`));
    assert.match(jobs[suite], new RegExp(`name:.*-${suite}-report`));
    assert.match(jobs[suite], /\$GITHUB_STEP_SUMMARY/);
  }
  assert.match(
    contractJob,
    /node --test benchmarks\/zg-retrieval\/test\/\*\.test\.mjs/,
  );
  assert.match(jobs.duretrieval, /pyarrow|requirements-duretrieval\.txt/);
  assert.match(jobs.beir, /requirements-beir\.txt/);
  assert.doesNotMatch(jobs.quarry, /pip install|python -m venv|SDK parity/);
});

test("AACR shards keep isolated evidence and feed one complete report even on failures", () => {
  const shard = jobs["aacr-shard"];
  assert.match(shard, /needs: authorize/);
  assert.match(shard, /fail-fast: false/);
  assert.match(shard, /shard: \[elasticsearch, other\]/);
  assert.match(
    shard,
    /--suite aacr\s+\\\s+--aacr-shard "\$\{\{ matrix\.shard \}\}"/,
  );
  assert.match(shard, /-aacr-shard-\$\{\{ matrix\.shard \}\}/);
  assert.match(shard, /\/aacr\/merge\//);
  assert.match(shard, /!.*\/aacr\/evidence\/\*\*\/runtime-home\/\*\*/);
  const merge = jobs.aacr;
  assert.match(merge, /needs: \[authorize, aacr-shard\]/);
  assert.match(merge, /!cancelled\(\).*needs\.aacr-shard\.result != 'skipped'/);
  for (const name of ["elasticsearch", "other"]) {
    assert.ok(merge.includes("-aacr-shard-" + name));
    assert.ok(merge.includes("/aacr-input/" + name));
  }
  assert.match(merge, /merge-aacr\.mjs/);
  assert.match(merge, /inputs\.gold_stages && '--gold-stages'/);
  assert.match(merge, /test "\$\{\{ needs\.aacr-shard\.result \}\}" = success/);
  assert.match(merge, /-aacr-report/);
  assert.match(merge, /-aacr-evidence/);
  assert.doesNotMatch(merge, /secrets\.|continue-on-error/);
});

test("PDF prepares frozen inputs and runs the same package without exposing credentials to preparation", () => {
  const entries = steps(jobs.pdf);
  assert.match(jobs.pdf, /needs: authorize/);
  const setup = entries.find((entry) =>
    entry.includes("actions/setup-python@"),
  );
  assert.match(setup, /python-version: "3\.12"/);
  assert.match(setup, /pdf\/hr\/requirements\.txt/);
  assert.match(setup, /pdf\/page-score-requirements\.txt/);
  const install = entries.find((entry) =>
    entry.includes("python -m pip install"),
  );
  assert.match(
    install,
    /--requirement benchmarks\/zg-retrieval\/pdf\/hr\/requirements\.txt/,
  );
  assert.match(
    install,
    /--requirement benchmarks\/zg-retrieval\/pdf\/page-score-requirements\.txt/,
  );
  const prepare = entries.find((entry) => entry.includes("pdf/hr/prepare.py"));
  const runner = entries.find((entry) => entry.includes("pdf/ci-run.mjs"));
  assert.ok(entries.indexOf(prepare) < entries.indexOf(runner));
  assert.match(prepare, /--output "\$RUNNER_TEMP\/pdf-input"/);
  assert.match(prepare, /--cache "\$RUNNER_TEMP\/pdf-hr-cache"/);
  assert.match(prepare, /tee "\$RUNNER_TEMP\/pdf-prepare\.log"/);
  assert.doesNotMatch(prepare, /--profile|inputs\.pdf_profile/);
  assert.doesNotMatch(
    prepare,
    /secrets\.|ZVEC_GREP_API_KEY|ZVEC_GREP_ENDPOINT/,
  );
  assert.match(runner, /--package "\$RUNNER_TEMP\/package\/candidate\.tgz"/);
  assert.match(runner, /--input "\$RUNNER_TEMP\/pdf-input"/);
  assert.match(
    runner,
    /RETRIEVAL_PDF_PROFILE: \$\{\{ inputs\.pdf_profile \}\}/,
  );
  assert.match(runner, /--profile "\$RETRIEVAL_PDF_PROFILE"/);
  assert.match(runner, /--output "\$RUNNER_TEMP\/pdf"/);
  assert.match(runner, /--model-cache "\$RUNNER_TEMP\/pdf-model-cache"/);
  assert.match(
    runner,
    /--candidate-commit "\$\{\{ needs\.authorize\.outputs\.candidate-commit \}\}"/,
  );
  assert.doesNotMatch(
    runner,
    /--(?:modes|repetitions|entity-limit|page-limit|query|qrels)\b/,
  );
  // Local runs receive empty values even when a manual caller can access secrets.
  assert.match(
    runner,
    /inputs\.embedding == 'remote' && secrets\.QWEN_EMBEDDING_API_KEY \|\| ''/,
  );
  assert.match(
    runner,
    /inputs\.embedding == 'remote' && vars\.QWEN_EMBEDDING_ENDPOINT \|\| ''/,
  );
  assert.equal(entries.filter((entry) => /secrets\./.test(entry)).length, 1);
  const sourceCache = entries.find((entry) =>
    entry.includes("path: ${{ runner.temp }}/pdf-hr-cache"),
  );
  assert.match(
    sourceCache,
    /hashFiles\('benchmarks\/zg-retrieval\/pdf\/hr\/source\.lock\.json'\)/,
  );
  assert.doesNotMatch(sourceCache, /pdf-input|runtime-home|model-cache/);
  assert.match(
    contractJob,
    /unittest discover -s benchmarks\/zg-retrieval\/pdf\/hr -p 'test_\*\.py'/,
  );
  assert.match(
    contractJob,
    /unittest discover -s benchmarks\/zg-retrieval\/test -p 'test_pdf\*\.py'/,
  );
});

test("trusted PDF records are hydrated before tests and reports without executing artifact code", () => {
  assert.match(pdfSourcesAction, /using: composite/);
  assert.match(pdfSourcesAction, /uses: actions\/setup-python@v6/);
  assert.match(pdfSourcesAction, /python-version: "3\.12"/);
  assert.match(
    pdfSourcesAction,
    /pip install --requirement benchmarks\/zg-retrieval\/pdf\/hr\/requirements\.txt/,
  );
  assert.match(
    pdfSourcesAction,
    /python benchmarks\/zg-retrieval\/pdf\/hr\/prepare\.py/,
  );
  assert.match(pdfSourcesAction, /--sources-only/);
  assert.match(
    pdfSourcesAction,
    /--cache "\$RUNNER_TEMP\/pdf-hr-source-cache"/,
  );
  assert.match(
    pdfSourcesAction,
    /path: \$\{\{ runner\.temp \}\}\/pdf-hr-source-cache/,
  );
  assert.match(
    pdfSourcesAction,
    /key: retrieval-pdf-hr-sources-v1-\$\{\{ hashFiles\('benchmarks\/zg-retrieval\/pdf\/hr\/source\.lock\.json'\) \}\}/,
  );
  assert.doesNotMatch(
    pdfSourcesAction,
    /inputs:|secrets\.|github\.event|download-artifact|continue-on-error|\.tgz|page-run|ci-run|--output|\.generated\/\*|restore-keys/,
  );

  const quality = steps(contractJob);
  const hydrate = quality.findIndex((entry) =>
    entry.includes("--sources-only"),
  );
  const install = quality.findIndex((entry) =>
    entry.includes("python -m pip install"),
  );
  const tests = quality.findIndex((entry) => entry.includes("node --test"));
  assert.ok(install >= 0 && hydrate > install && tests > hydrate);
  assert.match(
    quality[hydrate],
    /--cache "\$RUNNER_TEMP\/pdf-hr-source-cache"/,
  );
  assert.doesNotMatch(quality[hydrate], /continue-on-error|secrets\./);
  assert.equal(
    quality.filter((entry) => entry.includes("actions/setup-python@")).length,
    1,
  );
  assert.doesNotMatch(
    jobs.pdf,
    /--sources-only|actions\/retrieval-pdf-sources/,
  );

  for (const [job, consumer] of [
    [jobs.results, "expansion/combined.mjs"],
    [block(comparisonWorkflow, "compare", 2), "expansion/compare.mjs"],
    [
      block(publisherWorkflow, "comment", 2),
      ".github/scripts/retrieval-pr-comment.mjs",
    ],
  ]) {
    const entries = steps(job);
    const prepare = entries.findIndex((entry) =>
      entry.includes("uses: ./.github/actions/retrieval-pdf-sources"),
    );
    const invoke = entries.findIndex((entry) => entry.includes(consumer));
    const download = entries.findIndex((entry) =>
      entry.includes("actions/download-artifact@"),
    );
    assert.ok(
      prepare > 0 && invoke > prepare && download > prepare,
      `trusted hydration must precede ${consumer}`,
    );
    assert.doesNotMatch(
      entries[prepare],
      /continue-on-error|with:|github\.event|secrets\./,
    );
  }
  const resultHydration = steps(jobs.results).find((entry) =>
    entry.includes("uses: ./.github/actions/retrieval-pdf-sources"),
  );
  assert.match(
    resultHydration,
    /if:.*always\(\).*steps\.access\.outcome == 'success'/,
  );
  // workflow_run checks out only the default-branch harness; downloaded PR
  // artifacts never supply Python code, source URLs, requirements or cache keys.
  const publisher = steps(block(publisherWorkflow, "comment", 2));
  assert.match(publisher[0], /uses: actions\/checkout@/);
  assert.doesNotMatch(publisher[0], /\bref:|\brepository:/);
  assert.equal(
    publisher.filter((entry) => entry.includes("actions/checkout@")).length,
    1,
  );
  for (const job of [
    block(ciWorkflow, "quality", 2),
    block(offlineWorkflow, "test", 2),
  ]) {
    const entries = steps(job);
    const hydrate = entries.findIndex((entry) =>
      entry.includes("uses: ./.github/actions/retrieval-pdf-sources"),
    );
    const tests = entries.findIndex((entry) =>
      entry.includes(".github/scripts/retrieval-pr-comment.test.mjs"),
    );
    assert.ok(
      hydrate > 0 && tests > hydrate,
      "publisher tests require trusted PDF records",
    );
    assert.doesNotMatch(entries[hydrate], /continue-on-error|with:|secrets\./);
  }
});

test("source hydration failures retain comparison and publication diagnostics without making the job pass", () => {
  for (const [job, consumer, names] of [
    [
      block(comparisonWorkflow, "compare", 2),
      "expansion/compare.mjs",
      ["retrieval-base-results", "retrieval-head-results"],
    ],
    [
      block(publisherWorkflow, "comment", 2),
      ".github/scripts/retrieval-pr-comment.mjs",
      ["retrieval-pr-context", "retrieval-comparison"],
    ],
  ]) {
    const entries = steps(job);
    const hydrate = entries.find((entry) =>
      entry.includes("uses: ./.github/actions/retrieval-pdf-sources"),
    );
    assert.doesNotMatch(hydrate, /continue-on-error/);
    const downloads = entries.filter((entry) =>
      entry.includes("actions/download-artifact@"),
    );
    assert.equal(downloads.length, names.length);
    for (const [index, entry] of downloads.entries()) {
      assert.ok(entry.includes(`name: ${names[index]}`));
      assert.match(entry, /if: always\(\) && !cancelled\(\)/);
      assert.match(entry, /continue-on-error: true/);
    }
    const invoke = entries.find((entry) => entry.includes(consumer));
    assert.match(invoke, /if: always\(\) && !cancelled\(\)/);
    assert.doesNotMatch(invoke, /continue-on-error|\|\| true/);
  }
  assert.doesNotMatch(pdfSourcesAction, /continue-on-error|\|\| true/);
  const results = steps(jobs.results);
  const hydrate = results.find((entry) =>
    entry.includes("uses: ./.github/actions/retrieval-pdf-sources"),
  );
  assert.doesNotMatch(hydrate, /continue-on-error/);
  for (const entry of results.filter(
    (entry) =>
      entry.includes("actions/download-artifact@") ||
      entry.includes("expansion/combined.mjs"),
  )) {
    assert.match(entry, /if:.*always\(\).*steps\.access\.outcome == 'success'/);
  }
  const compare = steps(block(comparisonWorkflow, "compare", 2));
  for (const entry of compare.filter(
    (entry) =>
      entry.includes("$GITHUB_STEP_SUMMARY") ||
      entry.includes("actions/upload-artifact@"),
  )) {
    assert.match(entry, /if: always\(\)/);
  }
});

test("PDF failure artifacts retain evidence while excluding installed packages, indexed PDFs and runtime homes", () => {
  const entries = steps(jobs.pdf);
  const report = entries.find((entry) => /name:.*-pdf-report\n/.test(entry));
  const evidence = entries.find((entry) =>
    /name:.*-pdf-evidence\n/.test(entry),
  );
  for (const entry of [report, evidence]) {
    assert.match(entry, /if:.*always\(\).*steps\.access\.outcome == 'success'/);
    assert.match(entry, /retention-days: 14/);
    assert.match(entry, /if-no-files-found: warn/);
  }
  assert.match(report, /pdf\/report\.json/);
  assert.match(report, /pdf\/report\.md/);
  assert.match(report, /pdf\/gold-stages\.json/);
  assert.match(evidence, /^\s+\$\{\{ runner\.temp \}\}\/pdf\/$/m);
  assert.match(evidence, /pdf-prepare\.log/);
  assert.match(evidence, /!\$\{\{ runner\.temp \}\}\/pdf\/consumer\/\*\*/);
  assert.match(
    evidence,
    /!\$\{\{ runner\.temp \}\}\/pdf\/acquisition\/corpus\/\*\*/,
  );
  assert.match(
    evidence,
    /!\$\{\{ runner\.temp \}\}\/pdf\/\*\*\/runtime-home\/\*\*/,
  );
  assert.doesNotMatch(evidence, /pdf-hr-cache|pdf-model-cache/);
  const publisher = entries.find((entry) =>
    entry.includes("$GITHUB_STEP_SUMMARY"),
  );
  assert.match(publisher, /missing results are not zero scores/);
});

test("the six-suite comparison reaches the existing trusted PR publisher without executing candidate evidence", () => {
  assert.match(publisherWorkflow, /workflows: \[Retrieval-only PR\]/);
  assert.match(publisherWorkflow, /^permissions: \{\}$/m);
  const job = block(publisherWorkflow, "comment", 2);
  const entries = steps(job);
  assert.match(entries[0], /uses: actions\/checkout@/);
  assert.doesNotMatch(entries[0], /\bref:|\brepository:/);
  const downloads = entries.filter((entry) =>
    entry.includes("actions/download-artifact@"),
  );
  assert.equal(downloads.length, 2);
  assert.match(downloads[0], /name: retrieval-pr-context/);
  assert.match(downloads[1], /name: retrieval-comparison/);
  assert.doesNotMatch(
    job,
    /pdf\/ci-run|pdf\/page-run|pdf\/hr\/prepare|secrets\.|candidate\.tgz|-pdf-evidence/,
  );
  assert.match(job, /\.github\/scripts\/retrieval-pr-comment\.mjs/);
  assert.match(
    jobs.results,
    /--pdf "\$RUNNER_TEMP\/results-input\/pdf\/report\.json"/,
  );
});

test("the selected workflow ref is frozen once for every downstream job", () => {
  const authorizeCheckout = steps(jobs.authorize)[0];
  assert.doesNotMatch(authorizeCheckout, /^ {10}ref:/m);
  assert.match(
    jobs.authorize,
    /harness-commit: \$\{\{ steps\.bind\.outputs\.harness \}\}/,
  );
  for (const job of [contractJob, packageJob])
    assert.match(job, /ref: \$\{\{ github\.sha \}\}/);
  for (const name of [
    "sweqa",
    "beir",
    "duretrieval",
    "quarry",
    "aacr-shard",
    "aacr",
    "pdf",
    "results",
  ])
    assert.match(
      jobs[name],
      /ref: \$\{\{ needs\.authorize\.outputs\.harness-commit \}\}/,
      name,
    );
});

test("the selected source is built from rust/ and exact-commit package caching bypasses recompilation", () => {
  const job = packageJob;
  assert.match(job, /uses: \.\/\.github\/actions\/rust-candidate-package/);
  assert.match(
    jobs["package-candidate"],
    /candidate_repository: \$\{\{ inputs\.candidate_repository \|\| \(inputs\.candidate_ref == 'main' && 'zvec-ai\/zvec-grep' \|\| github\.repository\) \}\}/,
  );
  assert.match(job, /candidate_ref: \$\{\{ inputs\.candidate_ref \}\}/);
  assert.match(job, /cache_namespace: retrieval-rust/);
  assert.match(
    job,
    /candidate-commit: \$\{\{ steps\.rust-candidate\.outputs\.commit \}\}/,
  );
  assert.match(
    rustAction,
    /repository: \$\{\{ inputs\.candidate_repository \}\}/,
  );
  assert.match(rustAction, /ref: \$\{\{ inputs\.candidate_ref \}\}/);
  assert.match(rustAction, /path: candidate/);
  assert.match(rustAction, /working-directory: candidate\/rust/);
  // Only the commit-bound package can be saved by PR jobs.
  assert.match(
    rustAction,
    /Swatinem\/rust-cache@[a-f0-9]{40}[\s\S]*save-if: "false"/,
  );
  assert.match(
    rustAction,
    /\$\{\{ inputs\.cache_namespace \}\}-package-v1-\$\{\{ runner\.os \}\}-\$\{\{ runner\.arch \}\}-\$\{\{ steps\.source\.outputs\.commit \}\}/,
  );
  assert.match(
    rustAction,
    /if: steps\.rust-package-cache\.outputs\.cache-hit != 'true'/,
  );
  assert.match(rustAction, /npm run pack:local/);
  assert.match(rustAction, /--source \.\./);
  assert.doesNotMatch(
    job,
    /node-version[^\n]*\$\{\{|NODE_VERSION|node.*cache.*key/i,
  );
  for (const suite of [
    "sweqa",
    "beir",
    "duretrieval",
    "quarry",
    "aacr-shard",
    "pdf",
  ]) {
    assert.match(jobs[suite], /Verify the candidate package identity/);
    assert.match(
      jobs[suite],
      /--commit "\$\{\{ needs\.authorize\.outputs\.candidate-commit \}\}"/,
    );
  }
});

test("every independently rerunnable job checks benchmark access before doing work", () => {
  assert.equal(Object.keys(jobs).length, 12);
  assert.ok(jobs.results && jobs.sweqa && jobs.authorize);
  for (const [name, job] of Object.entries({
    ...jobs,
    "quality-contract": contractJob,
    "package-candidate": packageJob,
  })) {
    const entries = steps(job);
    assert.match(entries[0], /uses: actions\/checkout@/, `${name}: checkout`);
    assert.match(
      entries[1],
      /uses: \.\/\.github\/actions\/retrieval-authorize/,
      `${name}: authorization must precede setup, installation and execution`,
    );
    assert.match(entries[1], /^ {8}id: access$/m, `${name}: access step ID`);
    assert.doesNotMatch(entries[1], /continue-on-error|\bif:/);
    assert.equal(
      entries.filter((entry) =>
        entry.includes("uses: ./.github/actions/retrieval-authorize"),
      ).length,
      1,
      `${name}: exactly one authorization gate`,
    );
    for (const entry of entries.filter((entry) =>
      /if:.*always\(\)/.test(entry),
    ))
      assert.match(
        entry,
        /if:.*steps\.access\.outcome == 'success'/,
        `${name}: always() must not bypass denied permission`,
      );
  }
  assert.match(action, /DISPATCH_ACTOR: \$\{\{ github\.actor \}\}/);
  assert.match(action, /RERUN_ACTOR: \$\{\{ github\.triggering_actor \}\}/);
});

test("one final page combines all suite reports after successful or failed jobs", () => {
  assert.match(jobs.results, /^ {4}if:.*always\(\)/m);
  const dependencies = /needs:\s*\[([\s\S]*?)\]/.exec(jobs.results);
  assert.ok(dependencies);
  assert.deepEqual(
    dependencies[1]
      .split(",")
      .map((name) => name.trim())
      .filter(Boolean),
    ["authorize", "sweqa", "beir", "duretrieval", "quarry", "aacr", "pdf"],
  );
  const finalSteps = steps(jobs.results);
  const downloads = finalSteps.filter((entry) =>
    entry.includes("uses: actions/download-artifact@"),
  );
  assert.equal(downloads.length, 6);
  assert.match(downloads[0], /name:.*-zg-report/);
  assert.match(downloads[0], /continue-on-error: true/);
  assert.match(downloads[1], /name:.*-beir-report/);
  assert.match(downloads[2], /name:.*-duretrieval-report/);
  assert.match(downloads[3], /name:.*-quarry-report/);
  assert.match(downloads[4], /name:.*-aacr-report/);
  assert.match(downloads[5], /name:.*-pdf-report/);
  for (const download of downloads) {
    assert.match(download, /continue-on-error: true/);
    assert.match(download, /needs\.authorize\.outputs\.candidate-commit != ''/);
    assert.match(
      download,
      /if:.*always\(\).*steps\.access\.outcome == 'success'/,
    );
  }
  const builder = finalSteps.find((entry) =>
    entry.includes("expansion/combined.mjs"),
  );
  assert.ok(builder);
  assert.match(builder, /if:.*always\(\)/);
  assert.match(builder, /RETRIEVAL_JOB_RESULTS: \$\{\{ toJSON\(needs\) \}\}/);
  assert.deepEqual(
    [...builder.matchAll(/^\s+--([\w-]+)/gm)].map((match) => match[1]),
    ["zg", "beir", "duretrieval", "quarry", "aacr", "pdf", "output"],
  );
  assert.doesNotMatch(builder, /comparison|baseline|preview|modes/);
  const overviewArtifact = finalSteps.find(
    (entry) =>
      entry.includes("-results") &&
      entry.includes("uses: actions/upload-artifact@"),
  );
  assert.ok(overviewArtifact);
  assert.match(overviewArtifact, /retrieval-results\/summary\.md/);
  assert.match(overviewArtifact, /retrieval-results\/summary\.json/);
  assert.doesNotMatch(overviewArtifact, /comparison/);
  const publishers = Object.entries(jobs).flatMap(([name, job]) =>
    steps(job)
      .filter((entry) => entry.includes("$GITHUB_STEP_SUMMARY"))
      .map((entry) => ({ name, entry })),
  );
  assert.equal(publishers.length, 7);
  assert.deepEqual(
    publishers.map((entry) => entry.name),
    ["sweqa", "beir", "duretrieval", "quarry", "aacr", "pdf", "results"],
  );
  for (const publisher of publishers)
    assert.match(publisher.entry, /if:.*always\(\)/);
  assert.match(publishers[0].entry, /summary\.md/);
  assert.match(publishers[6].entry, /summary\.md/);
  assert.match(publishers[6].entry, /missing results are not zero scores/);
});

const scriptStart = action.indexOf("        script: |\n");
assert.notEqual(scriptStart, -1);
const script = action
  .slice(scriptStart + "        script: |\n".length)
  .split("\n")
  .filter((line) => line.trim())
  .map((line) => {
    assert.ok(
      line.startsWith("          "),
      "unexpected authorization script indentation",
    );
    return line.slice(10);
  })
  .join("\n");
const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
const authorize = new AsyncFunction(
  "github",
  "core",
  "context",
  "process",
  script,
);
const maintain = { permission: "write", role_name: "maintain" };
const admin = { permission: "admin", role_name: "admin" };

function attempt({
  eventName = "workflow_dispatch",
  dispatch = "maintainer",
  rerun = dispatch,
  roles = { maintainer: maintain },
  apiError,
  payload = {},
  embedding = "local",
} = {}) {
  const calls = [],
    messages = [],
    summaryCalls = [];
  const summary = {
    addHeading(value) {
      summaryCalls.push(["heading", value]);
      return this;
    },
    addRaw(value) {
      summaryCalls.push(["raw", value]);
      return this;
    },
    async write() {
      summaryCalls.push(["write"]);
    },
  };
  const github = {
    rest: {
      repos: {
        async getCollaboratorPermissionLevel(input) {
          calls.push(input);
          assert.deepEqual(
            { owner: input.owner, repo: input.repo },
            { owner: "owner", repo: "repo" },
          );
          if (apiError) throw apiError;
          return {
            data: roles[input.username] ?? {
              permission: "none",
              role_name: "none",
            },
          };
        },
      },
    },
  };
  return {
    calls,
    messages,
    summaryCalls,
    run: () =>
      authorize(
        github,
        { info: (message) => messages.push(message), summary },
        { eventName, payload, repo: { owner: "owner", repo: "repo" } },
        {
          env: {
            DISPATCH_ACTOR: dispatch,
            RERUN_ACTOR: rerun,
            RETRIEVAL_EMBEDDING: embedding,
          },
        },
      ),
  };
}

function assertDeniedSummary(result) {
  assert.equal(
    result.summaryCalls.filter(([type]) => type === "write").length,
    1,
  );
  assert.deepEqual(result.summaryCalls[0], [
    "heading",
    "Retrieval-only: access denied",
  ]);
  assert.match(
    result.summaryCalls.find(([type]) => type === "raw")[1],
    /No results were produced by this job/,
  );
}

test("the embedded authorization script permits maintain and admin and de-duplicates the same actor", async () => {
  for (const role of [maintain, admin]) {
    const result = attempt({ roles: { maintainer: role } });
    await result.run();
    assert.equal(result.calls.length, 1);
    assert.equal(result.messages.length, 1);
    assert.deepEqual(result.summaryCalls, []);
  }
  const result = attempt({
    rerun: "administrator",
    roles: { maintainer: maintain, administrator: admin },
  });
  await result.run();
  assert.deepEqual(
    result.calls.map((call) => call.username),
    ["maintainer", "administrator"],
  );
});

for (const role of ["write", "triage", "read", "none"]) {
  test(`the embedded authorization script denies ${role} access and writes a denial summary`, async () => {
    const result = attempt({
      roles: {
        maintainer: {
          permission: role === "triage" ? "read" : role,
          role_name: role,
        },
      },
    });
    await assert.rejects(
      result.run(),
      /requires the maintain or admin repository role/,
    );
    assertDeniedSummary(result);
  });
}

test("a successful original maintainer cannot authorize a write-only actor's partial re-run", async () => {
  const result = attempt({
    rerun: "writer",
    roles: {
      maintainer: maintain,
      writer: { permission: "write", role_name: "write" },
    },
  });
  await assert.rejects(
    result.run(),
    /writer requires the maintain or admin repository role/,
  );
  assert.deepEqual(
    result.calls.map((call) => call.username),
    ["maintainer", "writer"],
  );
  assertDeniedSummary(result);
});

test("missing actors, nonmanual events and permission API failures are denied rather than allowed", async () => {
  for (const options of [{ dispatch: "" }, { rerun: "" }]) {
    const result = attempt(options);
    await assert.rejects(result.run(), /Missing workflow actor/);
    assertDeniedSummary(result);
  }
  for (const eventName of ["push", "workflow_run", "pull_request_target"]) {
    const result = attempt({ eventName });
    await assert.rejects(
      result.run(),
      /pull_request, workflow_dispatch or a PR comment caller/,
    );
    assert.equal(result.calls.length, 0);
    assertDeniedSummary(result);
  }
  const apiError = new Error("permission API unavailable");
  const result = attempt({ apiError });
  await assert.rejects(result.run(), (error) => error === apiError);
  assertDeniedSummary(result);
});

test("automatic local PR runs and partial reruns do not require collaborator permissions", async () => {
  for (const action of ["opened", "synchronize", "reopened"]) {
    const result = attempt({
      eventName: "pull_request",
      dispatch: "contributor",
      rerun: "writer",
      apiError: new Error("fork token cannot read collaborator permissions"),
      payload: { action, pull_request: { head: { sha: "a".repeat(40) } } },
    });
    await result.run();
    assert.equal(result.calls.length, 0);
    assert.match(
      result.messages[0],
      /automatic PR retrieval with local embedding/,
    );
    assert.deepEqual(result.summaryCalls, []);
  }
});

test("PR authorization rejects remote or missing embedding and unsupported PR events", async () => {
  for (const embedding of ["remote", "", undefined]) {
    const result = attempt({
      eventName: "pull_request",
      embedding: embedding ?? "",
      payload: { action: "opened", pull_request: {} },
    });
    await assert.rejects(result.run(), /requires local embedding/);
    assert.equal(result.calls.length, 0);
    assertDeniedSummary(result);
  }
  for (const payload of [
    {},
    { action: "opened" },
    { action: "edited", pull_request: {} },
    { action: "closed", pull_request: {} },
  ]) {
    const result = attempt({ eventName: "pull_request", payload });
    await assert.rejects(result.run(), /Unsupported pull_request event/);
    assert.equal(result.calls.length, 0);
    assertDeniedSummary(result);
  }
});

test("reusable retrieval accepts created PR comments with maintainer permission", async () => {
  const result = attempt({
    eventName: "issue_comment",
    payload: { action: "created", issue: { pull_request: {} } },
  });
  await result.run();
  assert.equal(result.calls.length, 1);
  for (const payload of [
    { action: "created", issue: {} },
    { action: "edited", issue: { pull_request: {} } },
  ]) {
    const denied = attempt({ eventName: "issue_comment", payload });
    await assert.rejects(denied.run(), /PR comment caller/);
    assert.equal(denied.calls.length, 0);
  }
});
