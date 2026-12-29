import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { triage } from "./issue-triage.mjs";

const NEEDS = "status: needs-triage";
const WAITING = "status: waiting-for-author";
const ACCEPTED = "status: accepted";
const BLOCKED = "status: blocked";
const PENDING = "status: pending-release";
const TIMED_OUT = "closed-as-stale";

function fixture(...names) {
  const labels = new Set(names);
  const writes = [];
  const events = [];
  const snapshot = () => [...labels].map((name) => ({ name }));
  const issue = {
    number: 42,
    state: "open",
    user: { login: "author" },
    labels: snapshot(),
  };
  const live = { state: "open", updated_at: "2026-12-01T00:00:00Z" };
  const issues = {
    async get() {
      return { data: { ...live, labels: snapshot() } };
    },
    async listEvents() {
      return { data: events };
    },
    async update({ state, state_reason }) {
      assert.equal(state, "open");
      assert.equal(state_reason, "reopened");
      Object.assign(live, { state, state_reason, closed_at: null });
      writes.push("reopen");
      return this.get();
    },
    async addLabels({ labels: added }) {
      for (const name of added) labels.add(name);
      writes.push(...added);
      return { data: snapshot() };
    },
    async removeLabel({ name }) {
      labels.delete(name);
      writes.push(name);
    },
  };
  const github = {
    rest: { issues },
    paginate: async (method, params) => (await method(params)).data,
  };
  const run = (action, extra) =>
    triage(github, { payload: { issue, action, ...extra } });
  return { run, issue, live, labels, writes, issues, events };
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
  const f = fixture(BLOCKED, WAITING, "stale", TIMED_OUT, PENDING);
  await f.run("reopened");
  assert.deepEqual(f.labels, new Set([NEEDS, PENDING]));
});

test("replaying a waiting event preserves a later reminder", async () => {
  const f = fixture(WAITING);
  f.labels.add("stale");
  await f.run("labeled", { label: { name: WAITING } });
  assert.deepEqual(f.writes, []);
});

const reply = {
  comment: {
    user: { login: "author", type: "User" },
    created_at: "2026-12-01T00:00:00Z",
  },
};

function timedOutIssue() {
  const f = fixture(WAITING, "stale", TIMED_OUT, "bug");
  const closed = {
    state: "closed",
    state_reason: "not_planned",
    closed_at: "2026-11-30T00:00:00Z",
  };
  Object.assign(f.issue, closed);
  Object.assign(f.live, closed, {
    closed_by: { login: "github-actions[bot]" },
  });
  return f;
}

const reopen = { comment: { ...reply.comment, body: "/reopen" } };

test("the author can explicitly reopen a timed-out issue once", async () => {
  for (const body of ["/reopen", "/reopen\r\nHere are the requested logs."]) {
    const f = timedOutIssue();
    const request = { comment: { ...reply.comment, body } };
    await f.run("created", request);
    assert.equal(f.live.state, "open");
    assert.deepEqual(f.labels, new Set([NEEDS, "bug"]));
    const writes = [...f.writes];
    await f.run("created", request);
    assert.deepEqual(f.writes, writes);
  }
});

test("/reopen clears timeout labels while preserving a concurrent maintainer status", async () => {
  for (const name of [ACCEPTED, BLOCKED]) {
    const f = timedOutIssue();
    const update = f.issues.update.bind(f.issues);
    f.issues.update = async (params) => {
      f.labels.add(name);
      return update(params);
    };

    await f.run("created", reopen);
    assert.equal(f.live.state, "open");
    assert.deepEqual(f.labels, new Set(["bug", name]));
  }
});

test("ordinary replies and mentions of the command leave closed issues alone", async () => {
  const f = timedOutIssue();
  for (const body of [
    "Thanks!",
    "How do I use /reopen?",
    "> /reopen",
    "/reopen-later",
    "/reopen please",
    "Example:\n/reopen",
  ]) {
    await f.run("created", { comment: { ...reply.comment, body } });
  }
  assert.deepEqual(f.writes, []);
});

test("only the author can reopen an issue closed by the inactivity sweep", async () => {
  for (const user of [
    { login: "other", type: "User" },
    { login: "author", type: "Bot" },
  ]) {
    const f = timedOutIssue();
    await f.run("created", { comment: { ...reopen.comment, user } });
    assert.deepEqual(f.writes, []);
  }
  for (const change of [
    (f) => (f.issue.pull_request = {}),
    (f) => (f.live.closed_by = { login: "maintainer" }),
    (f) => (f.live.state_reason = "completed"),
    (f) => (f.live.locked = true),
    (f) => (f.live.closed_at = "2026-12-02T00:00:00Z"),
    (f) => (f.issue.state = "open"),
    (f) => f.labels.delete(TIMED_OUT),
    (f) => f.labels.delete(WAITING),
    (f) => f.labels.add(ACCEPTED),
    (f) => f.labels.add(PENDING),
  ]) {
    const f = timedOutIssue();
    change(f);
    await f.run("created", reopen);
    assert.deepEqual(f.writes, []);
  }
});

test("retrying failed label updates does not reopen an issue twice", async () => {
  const f = timedOutIssue();
  const add = f.issues.addLabels;
  f.issues.addLabels = async () => {
    throw new Error("label update failed");
  };
  await assert.rejects(f.run("created", reopen), /label update failed/);
  f.issues.addLabels = add;
  await f.run("created", reopen);
  assert.equal(f.writes.filter((entry) => entry === "reopen").length, 1);
  assert.deepEqual(f.labels, new Set([NEEDS, "bug"]));
});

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

test("a concurrent maintainer label wins over automatic triage", async () => {
  for (const action of ["created", "opened", "reopened"]) {
    const f = action === "created" ? fixture("bug", WAITING) : fixture("bug");
    const add = f.issues.addLabels;
    let accepted;
    f.issues.addLabels = async (params) => {
      f.labels.add(ACCEPTED);
      accepted = (await f.issues.get()).data;
      return add(params);
    };
    await f.run(action, reply);
    assert.deepEqual(
      f.labels,
      new Set(accepted.labels.map(({ name }) => name)),
    );
    await f.run("labeled", { issue: accepted, label: { name: ACCEPTED } });
    assert.deepEqual(f.labels, new Set(["bug", ACCEPTED]));
  }
});

test("a delayed reply only resumes the waiting period it belongs to", async () => {
  const f = fixture(WAITING, "stale");
  f.live.updated_at = "2026-12-03T00:00:00Z";
  const waiting = { name: WAITING };
  f.events.push(
    { event: "labeled", label: waiting, created_at: "2026-11-30T00:00:00Z" },
    { event: "unlabeled", label: waiting, created_at: "2026-12-01T12:00:00Z" },
    { event: "labeled", label: waiting, created_at: "2026-12-02T00:00:00Z" },
    { event: "labeled", label: { name: "bug" }, created_at: f.live.updated_at },
  );
  await f.run("created", reply);
  assert.deepEqual(f.writes, []);
  await f.run("created", {
    comment: { ...reply.comment, created_at: "2026-12-02T12:00:00Z" },
  });
  assert.deepEqual(f.labels, new Set([NEEDS]));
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
  assert.match(
    workflow,
    /^ +only-issue-labels: "status: waiting-for-author"$/m,
  );
  assert.match(workflow, /^ +days-before-issue-stale: 14$/m);
  assert.match(workflow, /^ +days-before-issue-close: 7$/m);
  assert.match(workflow, /^ +close-issue-label: closed-as-stale$/m);
  assert.match(workflow, /^ +close-issue-reason: not_planned$/m);
  assert.match(
    workflow,
    /startsWith\(github\.event\.comment\.body, '\/reopen'\)/,
  );
  assert.match(
    workflow,
    /contains\(github\.event\.issue\.labels\.\*\.name, 'closed-as-stale'\)/,
  );
  assert.match(workflow, /^ +days-before-pr-stale: -1$/m);
  assert.match(workflow, /^ +days-before-pr-close: -1$/m);
  const exempt = workflow.match(/^ +exempt-issue-labels: "(.+)"$/m);
  assert.deepEqual(
    new Set(exempt[1].split(",")),
    new Set([PENDING, ACCEPTED, BLOCKED, NEEDS]),
  );
  const synced = workflow.matchAll(/^ +sync_label "(status: [^"]+)"/gm);
  assert.deepEqual(
    new Set(Array.from(synced, (match) => match[1])),
    new Set([NEEDS, WAITING, ACCEPTED, BLOCKED]),
  );
});
