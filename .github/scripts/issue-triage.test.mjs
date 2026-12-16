import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { triage } from "./issue-triage.mjs";

const NEEDS = "status: needs-triage";
const WAITING = "status: waiting-for-author";
const ACCEPTED = "status: accepted";
const BLOCKED = "status: blocked";
const PENDING = "status: pending-release";

function fixture(...names) {
  const labels = new Set(names);
  const writes = [];
  const snapshot = () => [...labels].map((name) => ({ name }));
  const issue = {
    number: 42,
    state: "open",
    user: { login: "author" },
    labels: snapshot(),
  };
  const live = { state: "open" };
  const issues = {
    async get() {
      return { data: { ...live, labels: snapshot() } };
    },
    async addLabels({ labels: added }) {
      for (const name of added) labels.add(name);
      writes.push(...added);
    },
    async removeLabel({ name }) {
      labels.delete(name);
      writes.push(name);
    },
  };
  const run = (action, extra) =>
    triage(issues, { payload: { issue, action, ...extra } });
  return { run, issue, live, labels, writes, issues };
}

test("only untriaged community reports need a fallback label", async () => {
  const report = fixture("bug");
  await report.run("opened");
  await report.run("opened");
  assert.deepEqual(report.writes, [NEEDS]);
  assert.deepEqual(report.labels, new Set(["bug", NEEDS]));

  for (const role of ["OWNER", "MEMBER", "COLLABORATOR"]) {
    const maintainer = fixture();
    maintainer.issue.author_association = role;
    await maintainer.run("opened");
    assert.deepEqual(maintainer.writes, []);
  }
  for (const label of [NEEDS, ACCEPTED, PENDING]) {
    const labeled = fixture(label);
    await labeled.run("opened");
    assert.deepEqual(labeled.writes, []);
  }
});

test("each triage status supersedes the other three but preserves release and topic labels", async () => {
  const statuses = [NEEDS, WAITING, ACCEPTED, BLOCKED];
  for (const name of statuses) {
    const f = fixture(...statuses, "stale", PENDING, "bug");
    await f.run("labeled", { label: { name } });
    assert.deepEqual(f.labels, new Set([name, PENDING, "bug"]));
  }
  const f = fixture(WAITING, PENDING);
  await f.run("labeled", { label: { name: PENDING } });
  assert.deepEqual(f.writes, []);
});

test("reopening clears old triage and reminder labels", async () => {
  const f = fixture(BLOCKED, WAITING, "stale", PENDING);
  await f.run("reopened");
  assert.deepEqual(f.labels, new Set([NEEDS, PENDING]));
});

test("replaying a waiting event preserves a later reminder", async () => {
  const f = fixture(WAITING);
  f.labels.add("stale");
  await f.run("labeled", { label: { name: WAITING } });
  assert.deepEqual(f.writes, []);
});

const reply = { comment: { user: { login: "author", type: "User" } } };

test("only a reply from the waiting issue's author resumes triage", async () => {
  const f = fixture(WAITING, "stale", "bug");
  for (const user of [
    { login: "other", type: "User" },
    { login: "author", type: "Bot" },
  ]) {
    await f.run("created", { comment: { user } });
  }
  assert.deepEqual(f.writes, []);
  await f.run("created", reply);
  await f.run("created", reply);
  assert.deepEqual(f.labels, new Set([NEEDS, "bug"]));
  assert.equal(f.writes.length, 3);

  const pr = fixture(WAITING);
  pr.issue.pull_request = {};
  await pr.run("created", reply);
  assert.deepEqual(pr.writes, []);

  const accepted = fixture(WAITING, ACCEPTED);
  await accepted.run("created", reply);
  assert.deepEqual(accepted.writes, []);
});

test("delayed events respect the latest maintainer decision and closed issues", async () => {
  for (const action of ["opened", "reopened", "labeled", "created"]) {
    const f = fixture(WAITING);
    f.labels.add(ACCEPTED);
    await f.run(action, { ...reply, label: { name: WAITING } });
    assert.deepEqual(f.writes, []);

    f.labels.delete(ACCEPTED);
    f.live.state = "closed";
    await f.run(action, { ...reply, label: { name: WAITING } });
    assert.deepEqual(f.writes, []);
  }
  const f = fixture(WAITING, "stale");
  f.labels.delete(WAITING);
  await f.run("created", reply);
  await f.run("labeled", { label: { name: WAITING } });
  assert.deepEqual(f.writes, []);
  await f.run("unlabeled", { label: { name: WAITING } });
  assert.deepEqual(f.labels, new Set());
});

test("cleanup tolerates an already removed label but surfaces other failures", async () => {
  for (const status of [404, 403]) {
    const f = fixture(ACCEPTED, BLOCKED);
    f.issues.removeLabel = async () => {
      throw Object.assign(new Error("remove failed"), { status });
    };
    const run = f.run("labeled", { label: { name: ACCEPTED } });
    if (status === 404) await run;
    else await assert.rejects(run, /remove failed/);
  }
});

test("forms enter triage and inactivity checks are scoped to waiting issues", async () => {
  const read = (path) => readFile(new URL(path, import.meta.url), "utf8");
  for (const form of ["bug_report", "feature_request"]) {
    const template = await read(`../ISSUE_TEMPLATE/${form}.yml`);
    assert.match(template, /^labels: .*"status: needs-triage"/m);
  }
  const workflow = await read("../workflows/issue-triage.yml");
  assert.match(workflow, /only-issue-labels: "status: waiting-for-author"/);
  assert.match(workflow, /exempt-issue-labels: .*status: pending-release/);
  assert.match(workflow, /days-before-issue-stale: 14/);
  assert.match(workflow, /days-before-issue-close: 7/);
  assert.match(workflow, /days-before-pr-stale: -1/);
  assert.match(workflow, /days-before-pr-close: -1/);
});
