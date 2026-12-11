import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import {
  LABELS,
  MARKERS,
  STATUS_LABELS,
  evaluateWaitingIssue,
  expireWaitingIssues,
  handleIssueComment,
  handleIssueEvent,
  labelsToRemoveOnAdd,
  markPendingReleaseOnPush,
  notifyReleasedIssues,
  parsePendingReleaseMarkers,
  syncStatusLabels,
} from "./issue-triage.mjs";

const DAY_MS = 24 * 60 * 60 * 1000;
const BASE_TIME = Date.parse("2026-12-01T00:00:00Z");
const SHA_A = "a".repeat(40);
const SHA_B = "b".repeat(40);
const SHA_C = "c".repeat(40);

function isoAfter(days) {
  return new Date(BASE_TIME + days * DAY_MS).toISOString();
}

async function readRepoFile(relativePath) {
  const raw = await readFile(new URL(relativePath, import.meta.url), "utf8");
  return raw.replaceAll("\r\n", "\n");
}

function createFixture({
  issues = [],
  commentsByIssue = {},
  eventsByIssue = {},
  labels = [],
  prsByCommit = {},
  graphqlPrs = {},
  releasesByTag = {},
  compareStatus = {},
  missingLabelsOnRemove = new Set(),
} = {}) {
  const actions = [];
  const logs = [];

  const rest = {
    issues: {
      addLabels: async ({ issue_number, labels: added }) => {
        actions.push({ type: "addLabels", issue_number, labels: added });
      },
      removeLabel: async ({ issue_number, name }) => {
        actions.push({ type: "removeLabel", issue_number, name });
        if (missingLabelsOnRemove.has(`${issue_number}:${name}`)) {
          const error = new Error("Not Found");
          error.status = 404;
          throw error;
        }
      },
      createComment: async ({ issue_number, body }) => {
        actions.push({ type: "createComment", issue_number, body });
      },
      update: async ({ issue_number, state, state_reason }) => {
        actions.push({
          type: "updateIssue",
          issue_number,
          state,
          state_reason,
        });
      },
      listForRepo: async ({ state, labels: filterLabel }) => {
        actions.push({ type: "listForRepo", state, labels: filterLabel });
        return issues.filter((issue) => {
          const stateOk = state === "all" || issue.state === state;
          const labelOk =
            !filterLabel ||
            (issue.labels ?? []).some(
              (l) => (typeof l === "string" ? l : l.name) === filterLabel,
            );
          return stateOk && labelOk;
        });
      },
      listComments: async ({ issue_number }) => {
        actions.push({ type: "listComments", issue_number });
        return commentsByIssue[issue_number] ?? [];
      },
      listEvents: async ({ issue_number }) => {
        actions.push({ type: "listEvents", issue_number });
        return eventsByIssue[issue_number] ?? [];
      },
      listLabelsForRepo: async () => labels,
      createLabel: async ({ name, color, description }) => {
        actions.push({ type: "createLabel", name, color, description });
      },
      updateLabel: async ({ name, new_name, color, description }) => {
        actions.push({
          type: "updateLabel",
          name,
          new_name,
          color,
          description,
        });
      },
    },
    repos: {
      listPullRequestsAssociatedWithCommit: async ({ commit_sha }) => ({
        data: prsByCommit[commit_sha] ?? [],
      }),
      getReleaseByTag: async ({ tag }) => {
        const release = releasesByTag[tag];
        if (!release) {
          const error = new Error(`Release ${tag} not found`);
          error.status = 404;
          throw error;
        }
        return { data: release };
      },
      compareCommitsWithBasehead: async ({ basehead }) => {
        const status = compareStatus[basehead];
        if (status === 404) {
          const error = new Error("Not Found");
          error.status = 404;
          throw error;
        }
        return { data: { status: status ?? "ahead" } };
      },
    },
  };

  const github = {
    rest,
    paginate: async (method, params) => method(params),
    graphql: async (_query, variables) => ({
      repository: {
        pullRequest: graphqlPrs[variables.number] ?? null,
      },
    }),
  };

  const core = {
    info: (message) => logs.push(message),
  };

  const repo = { owner: "zvec-ai", repo: "zvec-grep" };
  return {
    github,
    core,
    repo,
    actions,
    logs,
    makeContext(extra = {}) {
      return {
        repo,
        serverUrl: "https://github.com",
        ...extra,
      };
    },
  };
}

test("issue templates automatically apply status: needs-triage", async () => {
  const bugTemplate = await readRepoFile("../ISSUE_TEMPLATE/bug_report.yml");
  const featureTemplate = await readRepoFile(
    "../ISSUE_TEMPLATE/feature_request.yml",
  );
  assert.match(bugTemplate, /^labels: \["bug", "status: needs-triage"\]$/m);
  assert.match(
    featureTemplate,
    /^labels: \["enhancement", "status: needs-triage"\]$/m,
  );
});

test("issue-triage and release-notify workflows enforce least privilege and safe guards", async () => {
  const triageWorkflow = await readRepoFile("../workflows/issue-triage.yml");
  const releaseWorkflow = await readRepoFile("../workflows/release-notify.yml");
  const publishWorkflow = await readRepoFile("../workflows/rust-publish.yml");
  const ciWorkflow = await readRepoFile("../workflows/ci.yml");

  for (const workflow of [triageWorkflow, releaseWorkflow]) {
    assert.match(workflow, /^permissions: \{\}$/m);
    assert.match(workflow, /persist-credentials: false/);
    assert.match(workflow, /timeout-minutes:/);
    assert.doesNotMatch(workflow, /pull_request_target/);
  }

  assert.match(
    triageWorkflow,
    /github\.event_name == 'schedule' && github\.repository == 'zvec-ai\/zvec-grep'/,
  );
  assert.match(
    triageWorkflow,
    /github\.event_name == 'push' && github\.repository == 'zvec-ai\/zvec-grep'/,
  );
  assert.match(releaseWorkflow, /!github\.event\.release\.draft/);
  assert.match(releaseWorkflow, /!github\.event\.release\.prerelease/);
  assert.match(
    publishWorkflow,
    /\n {2}notify-issues:\n[\s\S]*needs: \[source, promote, standalone-publish\][\s\S]*uses: \.\/\.github\/workflows\/release-notify\.yml/,
  );
  assert.match(ciWorkflow, /\.github\/scripts\/issue-triage\.test\.mjs/);
});

test("status label transitions clear superseded labels without removing coexisting ones", () => {
  assert.deepEqual(
    labelsToRemoveOnAdd(LABELS.WAITING_FOR_AUTHOR, [
      "bug",
      LABELS.NEEDS_TRIAGE,
      LABELS.WAITING_FOR_AUTHOR,
    ]),
    [LABELS.NEEDS_TRIAGE],
  );
  assert.deepEqual(
    labelsToRemoveOnAdd(LABELS.ACCEPTED, [
      LABELS.NEEDS_TRIAGE,
      LABELS.WAITING_FOR_AUTHOR,
      LABELS.BLOCKED,
    ]),
    [LABELS.NEEDS_TRIAGE, LABELS.WAITING_FOR_AUTHOR],
  );
  assert.deepEqual(
    labelsToRemoveOnAdd(LABELS.BLOCKED, [LABELS.NEEDS_TRIAGE, LABELS.ACCEPTED]),
    [LABELS.NEEDS_TRIAGE],
  );
  assert.deepEqual(
    labelsToRemoveOnAdd(LABELS.PENDING_RELEASE, [
      LABELS.NEEDS_TRIAGE,
      LABELS.WAITING_FOR_AUTHOR,
      LABELS.ACCEPTED,
    ]),
    [LABELS.NEEDS_TRIAGE, LABELS.WAITING_FOR_AUTHOR],
  );
  assert.deepEqual(labelsToRemoveOnAdd("bug", [LABELS.NEEDS_TRIAGE]), []);
});

test("handleIssueEvent tags new community issues and skips maintainer issues", async () => {
  const f = createFixture();
  const community = await handleIssueEvent({
    github: f.github,
    core: f.core,
    context: f.makeContext({
      payload: {
        action: "opened",
        issue: { number: 10, author_association: "NONE", labels: [] },
      },
    }),
  });
  assert.equal(community.changed, true);
  assert.deepEqual(f.actions, [
    { type: "addLabels", issue_number: 10, labels: [LABELS.NEEDS_TRIAGE] },
  ]);

  f.actions.length = 0;
  const maintainer = await handleIssueEvent({
    github: f.github,
    core: f.core,
    context: f.makeContext({
      payload: {
        action: "opened",
        issue: { number: 11, author_association: "MEMBER", labels: [] },
      },
    }),
  });
  assert.equal(maintainer.changed, false);
  assert.deepEqual(f.actions, []);

  const templated = await handleIssueEvent({
    github: f.github,
    core: f.core,
    context: f.makeContext({
      payload: {
        action: "opened",
        issue: {
          number: 12,
          author_association: "NONE",
          labels: [{ name: LABELS.NEEDS_TRIAGE }],
        },
      },
    }),
  });
  assert.equal(templated.changed, false);
  assert.deepEqual(f.actions, []);
});

test("handleIssueEvent clears stale status labels on reopen and tolerates 404 on label transitions", async () => {
  const f = createFixture({
    missingLabelsOnRemove: new Set([`20:${LABELS.NEEDS_TRIAGE}`]),
  });

  const reopened = await handleIssueEvent({
    github: f.github,
    core: f.core,
    context: f.makeContext({
      payload: {
        action: "reopened",
        issue: {
          number: 19,
          labels: [
            { name: LABELS.PENDING_RELEASE },
            { name: LABELS.WAITING_FOR_AUTHOR },
          ],
        },
      },
    }),
  });
  assert.equal(reopened.changed, true);
  assert.deepEqual(reopened.removed, [
    LABELS.PENDING_RELEASE,
    LABELS.WAITING_FOR_AUTHOR,
  ]);
  assert.deepEqual(reopened.added, [LABELS.NEEDS_TRIAGE]);

  f.actions.length = 0;
  const labeled = await handleIssueEvent({
    github: f.github,
    core: f.core,
    context: f.makeContext({
      payload: {
        action: "labeled",
        label: { name: LABELS.ACCEPTED },
        issue: {
          number: 20,
          labels: [
            { name: LABELS.NEEDS_TRIAGE },
            { name: LABELS.WAITING_FOR_AUTHOR },
            { name: LABELS.ACCEPTED },
          ],
        },
      },
    }),
  });
  assert.deepEqual(labeled.removed, [LABELS.WAITING_FOR_AUTHOR]);
});

test("handleIssueComment resumes triage only when the issue author replies on an open waiting issue", async () => {
  const f = createFixture();

  const authorReply = await handleIssueComment({
    github: f.github,
    core: f.core,
    context: f.makeContext({
      payload: {
        issue: {
          number: 30,
          state: "open",
          user: { login: "alice" },
          labels: [{ name: LABELS.WAITING_FOR_AUTHOR }],
        },
        comment: { user: { login: "alice", type: "User" } },
      },
    }),
  });
  assert.equal(authorReply.changed, true);
  assert.deepEqual(f.actions, [
    {
      type: "removeLabel",
      issue_number: 30,
      name: LABELS.WAITING_FOR_AUTHOR,
    },
    { type: "addLabels", issue_number: 30, labels: [LABELS.NEEDS_TRIAGE] },
  ]);

  f.actions.length = 0;
  for (const payload of [
    {
      issue: {
        number: 31,
        state: "open",
        user: { login: "alice" },
        labels: [{ name: LABELS.WAITING_FOR_AUTHOR }],
      },
      comment: { user: { login: "maintainer", type: "User" } },
    },
    {
      issue: {
        number: 32,
        state: "open",
        pull_request: { url: "https://example.test/pr/32" },
        user: { login: "alice" },
        labels: [{ name: LABELS.WAITING_FOR_AUTHOR }],
      },
      comment: { user: { login: "alice", type: "User" } },
    },
    {
      issue: {
        number: 33,
        state: "closed",
        user: { login: "alice" },
        labels: [{ name: LABELS.WAITING_FOR_AUTHOR }],
      },
      comment: { user: { login: "alice", type: "User" } },
    },
    {
      issue: {
        number: 34,
        state: "open",
        user: { login: "alice" },
        labels: [{ name: LABELS.WAITING_FOR_AUTHOR }],
      },
      comment: { user: { login: "alice", type: "Bot" } },
    },
  ]) {
    const result = await handleIssueComment({
      github: f.github,
      core: f.core,
      context: f.makeContext({ payload }),
    });
    assert.equal(result.changed, false);
  }
  assert.deepEqual(f.actions, []);
});

test("evaluateWaitingIssue respects 14-day warning, 7-day grace period, and resets on human comments", () => {
  const issue = { number: 40, created_at: isoAfter(0) };
  const labeledEvent = [
    {
      event: "labeled",
      label: { name: LABELS.WAITING_FOR_AUTHOR },
      created_at: isoAfter(1),
    },
  ];

  // Day 14 (13 days after labeling): still within window.
  assert.equal(
    evaluateWaitingIssue({
      issue,
      comments: [],
      events: labeledEvent,
      now: Date.parse(isoAfter(14)),
    }).action,
    "skip",
  );

  // Day 15 (14 days after labeling): warn.
  assert.equal(
    evaluateWaitingIssue({
      issue,
      comments: [],
      events: labeledEvent,
      now: Date.parse(isoAfter(15)),
    }).action,
    "warn",
  );

  // Maintainer posted a follow-up on day 10 -> day 15 is only 5 days later -> skip.
  assert.equal(
    evaluateWaitingIssue({
      issue,
      comments: [
        {
          user: { login: "maintainer", type: "User" },
          created_at: isoAfter(10),
          body: "Could you share the OS version too?",
        },
      ],
      events: labeledEvent,
      now: Date.parse(isoAfter(15)),
    }).action,
    "skip",
  );

  const reminderComment = {
    user: { login: "github-actions[bot]", type: "Bot" },
    created_at: isoAfter(15),
    body: `${MARKERS.WAITING_REMINDER}\nStill waiting.`,
  };

  // Day 21 (6 days after reminder): still in grace window.
  assert.equal(
    evaluateWaitingIssue({
      issue,
      comments: [reminderComment],
      events: labeledEvent,
      now: Date.parse(isoAfter(21)),
    }).action,
    "skip",
  );

  // Day 22 (7 days after reminder): close.
  assert.equal(
    evaluateWaitingIssue({
      issue,
      comments: [reminderComment],
      events: labeledEvent,
      now: Date.parse(isoAfter(22)),
    }).action,
    "close",
  );

  // Human commented on day 20 after the reminder -> reminder invalidated, skip on day 22.
  assert.equal(
    evaluateWaitingIssue({
      issue,
      comments: [
        reminderComment,
        {
          user: { login: "bystander", type: "User" },
          created_at: isoAfter(20),
          body: "I can reproduce this on Linux too.",
        },
      ],
      events: labeledEvent,
      now: Date.parse(isoAfter(22)),
    }).action,
    "skip",
  );
});

test("expireWaitingIssues warns, closes as not_planned, skips recent updates, and honors dryRun", async () => {
  const now = Date.parse(isoAfter(30));
  const fixtureArgs = {
    issues: [
      {
        number: 50,
        state: "open",
        created_at: isoAfter(28),
        updated_at: isoAfter(28),
        labels: [{ name: LABELS.WAITING_FOR_AUTHOR }],
      },
      {
        number: 51,
        state: "open",
        created_at: isoAfter(0),
        updated_at: isoAfter(10),
        labels: [{ name: LABELS.WAITING_FOR_AUTHOR }],
      },
      {
        number: 52,
        state: "open",
        created_at: isoAfter(0),
        updated_at: isoAfter(20),
        labels: [{ name: LABELS.WAITING_FOR_AUTHOR }],
      },
      {
        number: 53,
        state: "open",
        pull_request: {},
        created_at: isoAfter(0),
        updated_at: isoAfter(0),
        labels: [{ name: LABELS.WAITING_FOR_AUTHOR }],
      },
    ],
    eventsByIssue: {
      51: [
        {
          event: "labeled",
          label: { name: LABELS.WAITING_FOR_AUTHOR },
          created_at: isoAfter(10),
        },
      ],
      52: [
        {
          event: "labeled",
          label: { name: LABELS.WAITING_FOR_AUTHOR },
          created_at: isoAfter(5),
        },
      ],
    },
    commentsByIssue: {
      51: [],
      52: [
        {
          user: { login: "github-actions[bot]", type: "Bot" },
          created_at: isoAfter(20),
          body: `${MARKERS.WAITING_REMINDER}\nReminder.`,
        },
      ],
    },
  };

  const dry = createFixture(fixtureArgs);
  const drySummary = await expireWaitingIssues({
    github: dry.github,
    core: dry.core,
    context: dry.makeContext(),
    now,
    dryRun: true,
  });
  assert.deepEqual(drySummary, {
    scanned: 3,
    warned: [51],
    closed: [52],
    skipped: [50],
  });
  assert.equal(
    dry.actions.some(
      (a) => a.type === "createComment" || a.type === "updateIssue",
    ),
    false,
  );
  // Issue #50 was skipped by updated_at pre-filter without fetching comments.
  assert.equal(
    dry.actions.some((a) => a.type === "listComments" && a.issue_number === 50),
    false,
  );

  const live = createFixture(fixtureArgs);
  const liveSummary = await expireWaitingIssues({
    github: live.github,
    core: live.core,
    context: live.makeContext(),
    now,
  });
  assert.deepEqual(liveSummary.warned, [51]);
  assert.deepEqual(liveSummary.closed, [52]);
  assert.ok(
    live.actions.some(
      (a) =>
        a.type === "createComment" &&
        a.issue_number === 51 &&
        a.body.startsWith(MARKERS.WAITING_REMINDER),
    ),
  );
  assert.ok(
    live.actions.some(
      (a) =>
        a.type === "updateIssue" &&
        a.issue_number === 52 &&
        a.state === "closed" &&
        a.state_reason === "not_planned",
    ),
  );
});

test("markPendingReleaseOnPush labels closed linked issues, records commit SHA, and stays idempotent", async () => {
  const f = createFixture({
    prsByCommit: {
      [SHA_A]: [
        { number: 477, merged_at: isoAfter(1), base: { ref: "main" } },
        { number: 999, merged_at: isoAfter(1), base: { ref: "other-branch" } },
      ],
    },
    graphqlPrs: {
      477: {
        number: 477,
        url: "https://github.com/zvec-ai/zvec-grep/pull/477",
        mergeCommit: { oid: SHA_A },
        closingIssuesReferences: {
          nodes: [
            {
              number: 470,
              state: "CLOSED",
              stateReason: "COMPLETED",
              repository: { owner: { login: "zvec-ai" }, name: "zvec-grep" },
              labels: { nodes: [{ name: LABELS.NEEDS_TRIAGE }] },
            },
            {
              number: 471,
              state: "OPEN",
              repository: { owner: { login: "zvec-ai" }, name: "zvec-grep" },
              labels: { nodes: [] },
            },
            {
              number: 1,
              state: "CLOSED",
              repository: { owner: { login: "other" }, name: "repo" },
              labels: { nodes: [] },
            },
          ],
        },
      },
    },
    commentsByIssue: { 470: [] },
  });

  const result = await markPendingReleaseOnPush({
    github: f.github,
    core: f.core,
    context: f.makeContext({
      sha: SHA_A,
      payload: { commits: [{ id: SHA_A }] },
    }),
  });
  assert.deepEqual(result, { prsChecked: 1, issuesMarked: [470] });
  assert.ok(
    f.actions.some(
      (a) =>
        a.type === "addLabels" &&
        a.issue_number === 470 &&
        a.labels.includes(LABELS.PENDING_RELEASE),
    ),
  );
  assert.ok(
    f.actions.some(
      (a) =>
        a.type === "removeLabel" &&
        a.issue_number === 470 &&
        a.name === LABELS.NEEDS_TRIAGE,
    ),
  );
  const posted = f.actions.find(
    (a) => a.type === "createComment" && a.issue_number === 470,
  );
  assert.ok(posted);
  assert.deepEqual(
    parsePendingReleaseMarkers([
      {
        user: { login: "github-actions[bot]" },
        body: posted.body,
        created_at: isoAfter(1),
      },
    ]),
    [{ prNumber: 477, sha: SHA_A, createdAt: Date.parse(isoAfter(1)) }],
  );

  // Rerun should not post a second comment for the same PR.
  const rerun = createFixture({
    prsByCommit: {
      [SHA_A]: [{ number: 477, merged_at: isoAfter(1), base: { ref: "main" } }],
    },
    graphqlPrs: {
      477: {
        number: 477,
        mergeCommit: { oid: SHA_A },
        closingIssuesReferences: {
          nodes: [
            {
              number: 470,
              state: "CLOSED",
              repository: { owner: { login: "zvec-ai" }, name: "zvec-grep" },
              labels: { nodes: [{ name: LABELS.PENDING_RELEASE }] },
            },
          ],
        },
      },
    },
    commentsByIssue: {
      470: [
        {
          user: { login: "github-actions[bot]" },
          body: posted.body,
          created_at: isoAfter(1),
        },
      ],
    },
  });
  await markPendingReleaseOnPush({
    github: rerun.github,
    core: rerun.core,
    context: rerun.makeContext({ sha: SHA_A, payload: { commits: [] } }),
  });
  assert.equal(
    rerun.actions.some((a) => a.type === "createComment"),
    false,
  );
});

test("notifyReleasedIssues verifies commit ancestry, transitions open issues, skips prereleases, and avoids duplicates", async () => {
  const f = createFixture({
    releasesByTag: {
      "v0.3.2": {
        tag_name: "v0.3.2",
        html_url: "https://github.com/zvec-ai/zvec-grep/releases/tag/v0.3.2",
        draft: false,
        prerelease: false,
      },
      "v0.3.3-rc.1": {
        tag_name: "v0.3.3-rc.1",
        draft: false,
        prerelease: true,
      },
      "v0.3.4": {
        tag_name: "v0.3.4",
        draft: true,
        prerelease: false,
      },
    },
    issues: [
      // Closed issue whose commit IS in v0.3.2 -> notify & remove pending-release.
      {
        number: 470,
        state: "closed",
        labels: [{ name: LABELS.PENDING_RELEASE }],
      },
      // Closed issue that was reopened & re-fixed after v0.3.2 was cut -> skip!
      {
        number: 471,
        state: "closed",
        labels: [{ name: LABELS.PENDING_RELEASE }],
      },
      // Open issue manually marked pending-release -> notify & move to waiting-for-author.
      {
        number: 472,
        state: "open",
        labels: [{ name: LABELS.PENDING_RELEASE }],
      },
      // Already notified (e.g. partial crash recovery) -> remove label, no duplicate comment.
      {
        number: 473,
        state: "open",
        labels: [{ name: LABELS.PENDING_RELEASE }],
      },
    ],
    commentsByIssue: {
      470: [
        {
          user: { login: "github-actions[bot]" },
          created_at: isoAfter(1),
          body: `${MARKERS.pendingRelease(477, SHA_A)}\nFixed.`,
        },
      ],
      471: [
        {
          user: { login: "github-actions[bot]" },
          created_at: isoAfter(1),
          body: `${MARKERS.pendingRelease(477, SHA_A)}\nInitial fix.`,
        },
        {
          user: { login: "github-actions[bot]" },
          created_at: isoAfter(5),
          body: `${MARKERS.pendingRelease(499, SHA_B)}\nFollow-up fix after tag.`,
        },
      ],
      472: [],
      473: [
        {
          user: { login: "github-actions[bot]" },
          created_at: isoAfter(6),
          body: `${MARKERS.releaseNotify("v0.3.2")}\nIncluded in v0.3.2.`,
        },
      ],
    },
    compareStatus: {
      [`${SHA_A}...v0.3.2`]: "ahead",
      [`${SHA_B}...v0.3.2`]: "behind",
    },
  });

  const summary = await notifyReleasedIssues({
    github: f.github,
    core: f.core,
    context: f.makeContext(),
    tag: "v0.3.2",
  });
  assert.deepEqual(summary, {
    tag: "v0.3.2",
    scanned: 4,
    notifiedClosed: [470],
    notifiedOpen: [472],
    skippedNotInRelease: [471],
    alreadyNotified: [473],
    skippedPrerelease: false,
  });

  // #470: commented + removed pending-release, NOT given waiting-for-author.
  assert.ok(
    f.actions.some(
      (a) =>
        a.type === "createComment" &&
        a.issue_number === 470 &&
        a.body.includes("Included in [v0.3.2]"),
    ),
  );
  assert.ok(
    f.actions.some(
      (a) =>
        a.type === "removeLabel" &&
        a.issue_number === 470 &&
        a.name === LABELS.PENDING_RELEASE,
    ),
  );
  assert.equal(
    f.actions.some((a) => a.type === "addLabels" && a.issue_number === 470),
    false,
  );

  // #471: untouched (commit SHA_B is behind v0.3.2).
  assert.equal(
    f.actions.some(
      (a) =>
        (a.type === "createComment" || a.type === "removeLabel") &&
        a.issue_number === 471,
    ),
    false,
  );

  // #472: commented with verification prompt, removed pending-release, added waiting-for-author.
  assert.ok(
    f.actions.some(
      (a) =>
        a.type === "createComment" &&
        a.issue_number === 472 &&
        a.body.includes("Please upgrade and let us know"),
    ),
  );
  assert.ok(
    f.actions.some(
      (a) =>
        a.type === "addLabels" &&
        a.issue_number === 472 &&
        a.labels.includes(LABELS.WAITING_FOR_AUTHOR),
    ),
  );

  // #473: no duplicate comment, finished label transition.
  assert.equal(
    f.actions.some((a) => a.type === "createComment" && a.issue_number === 473),
    false,
  );
  assert.ok(
    f.actions.some(
      (a) =>
        a.type === "removeLabel" &&
        a.issue_number === 473 &&
        a.name === LABELS.PENDING_RELEASE,
    ),
  );
  assert.ok(
    f.actions.some(
      (a) =>
        a.type === "addLabels" &&
        a.issue_number === 473 &&
        a.labels.includes(LABELS.WAITING_FOR_AUTHOR),
    ),
  );

  // Prerelease skipped by default.
  const pre = await notifyReleasedIssues({
    github: f.github,
    core: f.core,
    context: f.makeContext(),
    tag: "v0.3.3-rc.1",
  });
  assert.equal(pre.skippedPrerelease, true);

  // Draft release rejected.
  await assert.rejects(
    notifyReleasedIssues({
      github: f.github,
      core: f.core,
      context: f.makeContext(),
      tag: "v0.3.4",
    }),
    /still a draft/,
  );
});

test("notifyReleasedIssues treats identical commit as included and skips unknown 404 commits", async () => {
  const f = createFixture({
    releasesByTag: {
      "v0.3.2": { tag_name: "v0.3.2", draft: false, prerelease: false },
    },
    issues: [
      {
        number: 60,
        state: "closed",
        labels: [{ name: LABELS.PENDING_RELEASE }],
      },
      {
        number: 61,
        state: "closed",
        labels: [{ name: LABELS.PENDING_RELEASE }],
      },
    ],
    commentsByIssue: {
      60: [
        {
          user: { login: "github-actions[bot]" },
          created_at: isoAfter(1),
          body: `${MARKERS.pendingRelease(600, SHA_A)}\nFixed.`,
        },
      ],
      61: [
        {
          user: { login: "github-actions[bot]" },
          created_at: isoAfter(1),
          body: `${MARKERS.pendingRelease(601, SHA_C)}\nFixed.`,
        },
      ],
    },
    compareStatus: {
      [`${SHA_A}...v0.3.2`]: "identical",
      [`${SHA_C}...v0.3.2`]: 404,
    },
  });

  const summary = await notifyReleasedIssues({
    github: f.github,
    core: f.core,
    context: f.makeContext(),
    tag: "v0.3.2",
  });
  assert.deepEqual(summary.notifiedClosed, [60]);
  assert.deepEqual(summary.skippedNotInRelease, [61]);
});

test("syncStatusLabels creates missing labels, updates drifted labels, and keeps matching ones unchanged", async () => {
  const [first, second, ...rest] = STATUS_LABELS;
  const f = createFixture({
    labels: [
      { ...first },
      {
        name: second.name.toUpperCase(),
        color: "000000",
        description: "Old description",
      },
    ],
  });

  const summary = await syncStatusLabels({
    github: f.github,
    core: f.core,
    context: f.makeContext(),
  });
  assert.deepEqual(summary.unchanged, [first.name]);
  assert.deepEqual(summary.updated, [second.name]);
  assert.deepEqual(
    summary.created,
    rest.map((l) => l.name),
  );
  assert.ok(
    f.actions.some(
      (a) =>
        a.type === "updateLabel" &&
        a.name === second.name.toUpperCase() &&
        a.new_name === second.name &&
        a.color === second.color,
    ),
  );
  assert.equal(
    f.actions.filter((a) => a.type === "createLabel").length,
    rest.length,
  );
});
