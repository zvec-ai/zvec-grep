import assert from "node:assert/strict";

export const LABELS = Object.freeze({
  NEEDS_TRIAGE: "status: needs-triage",
  WAITING_FOR_AUTHOR: "status: waiting-for-author",
  ACCEPTED: "status: accepted",
  BLOCKED: "status: blocked",
  PENDING_RELEASE: "status: pending-release",
});

export const STATUS_LABELS = Object.freeze([
  {
    name: LABELS.NEEDS_TRIAGE,
    color: "fbca04",
    description: "New or updated issue awaiting maintainer triage",
  },
  {
    name: LABELS.WAITING_FOR_AUTHOR,
    color: "f29513",
    description:
      "Waiting for more details or verification from the issue author",
  },
  {
    name: LABELS.ACCEPTED,
    color: "1d76db",
    description: "Confirmed bug or accepted feature request",
  },
  {
    name: LABELS.BLOCKED,
    color: "b60205",
    description: "Blocked by an upstream dependency or external prerequisite",
  },
  {
    name: LABELS.PENDING_RELEASE,
    color: "5319e7",
    description: "Fixed on main and waiting for the next release",
  },
]);

export const MARKERS = Object.freeze({
  WAITING_REMINDER: "<!-- zg-triage:waiting-reminder -->",
  WAITING_CLOSED: "<!-- zg-triage:waiting-closed -->",
  pendingRelease(prNumber, sha) {
    return `<!-- zg-triage:pending-release pr=${prNumber} sha=${sha} -->`;
  },
  releaseNotify(tag) {
    return `<!-- zg-triage:release-notify tag=${tag} -->`;
  },
});

const DAY_MS = 24 * 60 * 60 * 1000;
const BOT_LOGIN = "github-actions[bot]";
const MAINTAINER_ASSOCIATIONS = new Set(["OWNER", "MEMBER", "COLLABORATOR"]);
const PENDING_RELEASE_MARKER_RE =
  /^<!-- zg-triage:pending-release pr=(\d+) sha=([a-f0-9]{40}) -->/;

const TRANSITION_REMOVALS = Object.freeze({
  [LABELS.WAITING_FOR_AUTHOR]: [LABELS.NEEDS_TRIAGE],
  [LABELS.ACCEPTED]: [LABELS.NEEDS_TRIAGE, LABELS.WAITING_FOR_AUTHOR],
  [LABELS.BLOCKED]: [LABELS.NEEDS_TRIAGE],
  [LABELS.PENDING_RELEASE]: [LABELS.NEEDS_TRIAGE, LABELS.WAITING_FOR_AUTHOR],
  [LABELS.NEEDS_TRIAGE]: [LABELS.WAITING_FOR_AUTHOR],
});

const PR_CLOSING_ISSUES_QUERY = `
query ($owner: String!, $repo: String!, $number: Int!) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      number
      url
      mergeCommit {
        oid
      }
      closingIssuesReferences(first: 50) {
        nodes {
          number
          state
          stateReason
          repository {
            owner {
              login
            }
            name
          }
          labels(first: 50) {
            nodes {
              name
            }
          }
        }
      }
    }
  }
}
`;

export function isMaintainerAssociation(association) {
  return MAINTAINER_ASSOCIATIONS.has(String(association ?? "").toUpperCase());
}

export function extractLabelNames(labels) {
  return (labels ?? [])
    .map((label) => (typeof label === "string" ? label : label?.name))
    .filter(Boolean);
}

export function hasAnyStatusLabel(labelNames) {
  return labelNames.some((name) => name.startsWith("status: "));
}

export function labelsToRemoveOnAdd(addedLabel, existingLabels) {
  const candidates = TRANSITION_REMOVALS[addedLabel];
  if (!candidates) return [];
  const existing = new Set(existingLabels);
  return candidates.filter((label) => existing.has(label));
}

export function parsePendingReleaseMarkers(comments) {
  const matches = [];
  for (const comment of comments ?? []) {
    if (comment?.user?.login !== BOT_LOGIN) continue;
    const match = PENDING_RELEASE_MARKER_RE.exec(String(comment.body ?? ""));
    if (!match) continue;
    matches.push({
      prNumber: Number(match[1]),
      sha: match[2],
      createdAt: Date.parse(comment.created_at ?? "") || 0,
    });
  }
  return matches;
}

export function hasReleaseNotifyComment(comments, tag) {
  const prefix = MARKERS.releaseNotify(tag);
  return (comments ?? []).some(
    (comment) =>
      comment?.user?.login === BOT_LOGIN &&
      String(comment.body ?? "").startsWith(prefix),
  );
}

function isBotUser(user) {
  return user?.type === "Bot" || user?.login === BOT_LOGIN;
}

export function evaluateWaitingIssue({
  issue,
  comments,
  events,
  now = Date.now(),
  warnDays = 14,
  closeDays = 7,
}) {
  const createdAt = Date.parse(issue.created_at ?? "") || 0;
  let labeledAt = 0;
  for (const event of events ?? []) {
    if (
      event?.event === "labeled" &&
      event?.label?.name === LABELS.WAITING_FOR_AUTHOR
    ) {
      const time = Date.parse(event.created_at ?? "") || 0;
      if (time > labeledAt) labeledAt = time;
    }
  }
  if (labeledAt === 0) labeledAt = createdAt;

  let lastHumanCommentAt = 0;
  for (const comment of comments ?? []) {
    if (isBotUser(comment?.user)) continue;
    const time = Date.parse(comment.created_at ?? "") || 0;
    if (time > lastHumanCommentAt) lastHumanCommentAt = time;
  }

  const waitingSince = Math.max(labeledAt, lastHumanCommentAt);

  let remindedAt = 0;
  for (const comment of comments ?? []) {
    if (
      comment?.user?.login !== BOT_LOGIN ||
      !String(comment.body ?? "").startsWith(MARKERS.WAITING_REMINDER)
    ) {
      continue;
    }
    const time = Date.parse(comment.created_at ?? "") || 0;
    if (time >= waitingSince && time > remindedAt) remindedAt = time;
  }

  if (remindedAt > 0) {
    if (now - remindedAt >= closeDays * DAY_MS) {
      return {
        action: "close",
        reason: "no reply after reminder",
        waitingSince,
        remindedAt,
      };
    }
    return {
      action: "skip",
      reason: "within grace window after reminder",
      waitingSince,
      remindedAt,
    };
  }

  if (now - waitingSince >= warnDays * DAY_MS) {
    return {
      action: "warn",
      reason: "waiting threshold elapsed",
      waitingSince,
    };
  }
  return {
    action: "skip",
    reason: "within initial waiting window",
    waitingSince,
  };
}

async function removeLabelIfPresent(github, repo, issueNumber, name) {
  try {
    await github.rest.issues.removeLabel({
      ...repo,
      issue_number: issueNumber,
      name,
    });
    return true;
  } catch (error) {
    if (error?.status === 404) return false;
    throw error;
  }
}

async function addLabels(github, repo, issueNumber, labels) {
  if (labels.length === 0) return;
  await github.rest.issues.addLabels({
    ...repo,
    issue_number: issueNumber,
    labels,
  });
}

export async function handleIssueEvent({ github, context, core }) {
  const issue = context.payload?.issue;
  if (!issue || issue.pull_request) return { changed: false };
  const action = context.payload.action;
  const existing = extractLabelNames(issue.labels);

  if (action === "opened") {
    if (
      hasAnyStatusLabel(existing) ||
      isMaintainerAssociation(issue.author_association)
    ) {
      return { changed: false };
    }
    await addLabels(github, context.repo, issue.number, [LABELS.NEEDS_TRIAGE]);
    core?.info(
      `Added '${LABELS.NEEDS_TRIAGE}' to newly opened issue #${issue.number}.`,
    );
    return { changed: true, added: [LABELS.NEEDS_TRIAGE], removed: [] };
  }

  if (action === "reopened") {
    const toRemove = [LABELS.PENDING_RELEASE, LABELS.WAITING_FOR_AUTHOR].filter(
      (label) => existing.includes(label),
    );
    const removed = [];
    for (const label of toRemove) {
      if (await removeLabelIfPresent(github, context.repo, issue.number, label))
        removed.push(label);
    }
    const added = [];
    if (!existing.includes(LABELS.NEEDS_TRIAGE)) {
      await addLabels(github, context.repo, issue.number, [
        LABELS.NEEDS_TRIAGE,
      ]);
      added.push(LABELS.NEEDS_TRIAGE);
    }
    core?.info(
      `Reopened issue #${issue.number}: added [${added.join(", ")}], removed [${removed.join(", ")}].`,
    );
    return { changed: added.length > 0 || removed.length > 0, added, removed };
  }

  if (action === "labeled") {
    const addedLabel = context.payload.label?.name;
    const toRemove = labelsToRemoveOnAdd(addedLabel, existing);
    if (toRemove.length === 0) return { changed: false };
    const removed = [];
    for (const label of toRemove) {
      if (await removeLabelIfPresent(github, context.repo, issue.number, label))
        removed.push(label);
    }
    core?.info(
      `Transitioned issue #${issue.number} after '${addedLabel}': removed [${removed.join(", ")}].`,
    );
    return { changed: removed.length > 0, added: [], removed };
  }

  return { changed: false };
}

export async function handleIssueComment({ github, context, core }) {
  const issue = context.payload?.issue;
  const comment = context.payload?.comment;
  if (!issue || !comment || issue.pull_request || issue.state !== "open") {
    return { changed: false };
  }
  if (isBotUser(comment.user)) return { changed: false };

  const existing = extractLabelNames(issue.labels);
  if (!existing.includes(LABELS.WAITING_FOR_AUTHOR)) {
    return { changed: false };
  }
  if (comment.user?.login !== issue.user?.login) {
    return { changed: false };
  }

  const removed = [];
  if (
    await removeLabelIfPresent(
      github,
      context.repo,
      issue.number,
      LABELS.WAITING_FOR_AUTHOR,
    )
  ) {
    removed.push(LABELS.WAITING_FOR_AUTHOR);
  }
  const added = [];
  if (!existing.includes(LABELS.NEEDS_TRIAGE)) {
    await addLabels(github, context.repo, issue.number, [LABELS.NEEDS_TRIAGE]);
    added.push(LABELS.NEEDS_TRIAGE);
  }
  core?.info(
    `Author replied on issue #${issue.number}: removed '${LABELS.WAITING_FOR_AUTHOR}', added '${LABELS.NEEDS_TRIAGE}'.`,
  );
  return { changed: added.length > 0 || removed.length > 0, added, removed };
}

export async function expireWaitingIssues({
  github,
  context,
  core,
  now = Date.now(),
  warnDays = 14,
  closeDays = 7,
  dryRun = false,
}) {
  const minWindowMs = Math.min(warnDays, closeDays) * DAY_MS;
  const openIssues = await github.paginate(github.rest.issues.listForRepo, {
    ...context.repo,
    state: "open",
    labels: LABELS.WAITING_FOR_AUTHOR,
    per_page: 100,
  });

  const summary = { scanned: 0, warned: [], closed: [], skipped: [] };

  for (const issue of openIssues) {
    if (issue.pull_request) continue;
    summary.scanned += 1;

    const updatedAt = Date.parse(issue.updated_at ?? "") || 0;
    if (updatedAt > 0 && now - updatedAt < minWindowMs) {
      summary.skipped.push(issue.number);
      continue;
    }

    const [comments, events] = await Promise.all([
      github.paginate(github.rest.issues.listComments, {
        ...context.repo,
        issue_number: issue.number,
        per_page: 100,
      }),
      github.paginate(github.rest.issues.listEvents, {
        ...context.repo,
        issue_number: issue.number,
        per_page: 100,
      }),
    ]);

    const decision = evaluateWaitingIssue({
      issue,
      comments,
      events,
      now,
      warnDays,
      closeDays,
    });

    if (decision.action === "warn") {
      summary.warned.push(issue.number);
      core?.info(
        `${dryRun ? "[dry-run] Would warn" : "Warning"} issue #${issue.number} (${decision.reason}).`,
      );
      if (!dryRun) {
        await github.rest.issues.createComment({
          ...context.repo,
          issue_number: issue.number,
          body: [
            MARKERS.WAITING_REMINDER,
            `This issue has been waiting for additional information or confirmation for ${warnDays} days.`,
            `If you can still reproduce it or have an update, please reply here to resume triage. Otherwise, it will be closed automatically in ${closeDays} days (you can reopen or comment anytime).`,
          ].join("\n"),
        });
      }
    } else if (decision.action === "close") {
      summary.closed.push(issue.number);
      core?.info(
        `${dryRun ? "[dry-run] Would close" : "Closing"} issue #${issue.number} (${decision.reason}).`,
      );
      if (!dryRun) {
        await github.rest.issues.createComment({
          ...context.repo,
          issue_number: issue.number,
          body: [
            MARKERS.WAITING_CLOSED,
            "Closing this issue due to inactivity while waiting for additional information.",
            "Feel free to comment with the requested details or open a new issue if this still affects you.",
          ].join("\n"),
        });
        await github.rest.issues.update({
          ...context.repo,
          issue_number: issue.number,
          state: "closed",
          state_reason: "not_planned",
        });
      }
    } else {
      summary.skipped.push(issue.number);
    }
  }

  core?.info(
    `Waiting-issue sweep complete: scanned=${summary.scanned}, warned=${summary.warned.length}, closed=${summary.closed.length}, skipped=${summary.skipped.length}.`,
  );
  return summary;
}

export async function markPendingReleaseOnPush({ github, context, core }) {
  const rawCommits = (context.payload?.commits ?? [])
    .map((commit) => commit?.id)
    .filter(Boolean);
  const commitShas = [
    ...new Set(rawCommits.length > 0 ? rawCommits : [context.sha]),
  ]
    .filter(Boolean)
    .slice(0, 50);

  const mergedPrs = new Map();
  for (const sha of commitShas) {
    const { data: prs } =
      await github.rest.repos.listPullRequestsAssociatedWithCommit({
        ...context.repo,
        commit_sha: sha,
      });
    for (const pr of prs ?? []) {
      if (pr.merged_at && pr.base?.ref === "main" && !mergedPrs.has(pr.number))
        mergedPrs.set(pr.number, sha);
    }
  }

  const issuesMarked = [];
  for (const [prNumber, pushedSha] of mergedPrs.entries()) {
    const response = await github.graphql(PR_CLOSING_ISSUES_QUERY, {
      owner: context.repo.owner,
      repo: context.repo.repo,
      number: prNumber,
    });
    const pr = response?.repository?.pullRequest;
    if (!pr) continue;
    const fixSha = pr.mergeCommit?.oid ?? pushedSha;
    const shortSha = fixSha.slice(0, 7);

    for (const issue of pr.closingIssuesReferences?.nodes ?? []) {
      if (
        !issue ||
        issue.state !== "CLOSED" ||
        issue.repository?.owner?.login?.toLowerCase() !==
          context.repo.owner.toLowerCase() ||
        issue.repository?.name?.toLowerCase() !==
          context.repo.repo.toLowerCase()
      ) {
        continue;
      }

      const existing = extractLabelNames(issue.labels?.nodes);
      const comments = await github.paginate(github.rest.issues.listComments, {
        ...context.repo,
        issue_number: issue.number,
        per_page: 100,
      });
      const existingMarkers = parsePendingReleaseMarkers(comments);
      const alreadyMarkedForPr = existingMarkers.some(
        (marker) => marker.prNumber === pr.number,
      );

      if (!existing.includes(LABELS.PENDING_RELEASE)) {
        await addLabels(github, context.repo, issue.number, [
          LABELS.PENDING_RELEASE,
        ]);
      }
      for (const staleLabel of labelsToRemoveOnAdd(
        LABELS.PENDING_RELEASE,
        existing,
      )) {
        await removeLabelIfPresent(
          github,
          context.repo,
          issue.number,
          staleLabel,
        );
      }

      if (!alreadyMarkedForPr) {
        await github.rest.issues.createComment({
          ...context.repo,
          issue_number: issue.number,
          body: [
            MARKERS.pendingRelease(pr.number, fixSha),
            `Fixed on \`main\` in #${pr.number} (\`${shortSha}\`). This fix will be included in the next release, and we will post an update here once it is published.`,
          ].join("\n"),
        });
      }

      issuesMarked.push(issue.number);
      core?.info(
        `Marked issue #${issue.number} as '${LABELS.PENDING_RELEASE}' from PR #${pr.number} (${shortSha}).`,
      );
    }
  }

  return { prsChecked: mergedPrs.size, issuesMarked };
}

async function isCommitInTag(github, repo, sha, tag) {
  try {
    const { data } = await github.rest.repos.compareCommitsWithBasehead({
      ...repo,
      basehead: `${sha}...${tag}`,
      per_page: 1,
    });
    return data.status === "ahead" || data.status === "identical";
  } catch (error) {
    if (error?.status === 404) return false;
    throw error;
  }
}

export async function notifyReleasedIssues({
  github,
  context,
  core,
  tag,
  dryRun = false,
  allowPrerelease = false,
}) {
  assert.ok(tag, "Release tag is required");
  const { data: release } = await github.rest.repos.getReleaseByTag({
    ...context.repo,
    tag,
  });
  if (release.draft) {
    throw new Error(`Release '${tag}' is still a draft`);
  }
  if (release.prerelease && !allowPrerelease) {
    core?.info(`Skipping prerelease '${release.tag_name}'.`);
    return {
      tag: release.tag_name,
      scanned: 0,
      notifiedClosed: [],
      notifiedOpen: [],
      skippedNotInRelease: [],
      alreadyNotified: [],
      skippedPrerelease: true,
    };
  }

  const tagName = release.tag_name;
  const releaseUrl =
    release.html_url ??
    `${context.serverUrl}/${context.repo.owner}/${context.repo.repo}/releases/tag/${encodeURIComponent(tagName)}`;

  const pendingIssues = await github.paginate(github.rest.issues.listForRepo, {
    ...context.repo,
    state: "all",
    labels: LABELS.PENDING_RELEASE,
    per_page: 100,
  });

  const summary = {
    tag: tagName,
    scanned: 0,
    notifiedClosed: [],
    notifiedOpen: [],
    skippedNotInRelease: [],
    alreadyNotified: [],
    skippedPrerelease: false,
  };

  for (const issue of pendingIssues) {
    if (issue.pull_request) continue;
    summary.scanned += 1;

    const comments = await github.paginate(github.rest.issues.listComments, {
      ...context.repo,
      issue_number: issue.number,
      per_page: 100,
    });

    const existing = extractLabelNames(issue.labels);

    if (hasReleaseNotifyComment(comments, tagName)) {
      summary.alreadyNotified.push(issue.number);
      if (!dryRun) {
        await removeLabelIfPresent(
          github,
          context.repo,
          issue.number,
          LABELS.PENDING_RELEASE,
        );
        if (
          issue.state === "open" &&
          !existing.includes(LABELS.WAITING_FOR_AUTHOR) &&
          !existing.includes(LABELS.NEEDS_TRIAGE)
        ) {
          await addLabels(github, context.repo, issue.number, [
            LABELS.WAITING_FOR_AUTHOR,
          ]);
        }
      }
      continue;
    }

    const markers = parsePendingReleaseMarkers(comments);
    if (markers.length > 0) {
      // Check the most recent fixing commit so a reopened-and-refixed issue
      // is not notified before its latest fix actually ships in this tag.
      const latest = markers.reduce((best, candidate) =>
        candidate.createdAt >= best.createdAt ? candidate : best,
      );
      const included = await isCommitInTag(
        github,
        context.repo,
        latest.sha,
        tagName,
      );
      if (!included) {
        summary.skippedNotInRelease.push(issue.number);
        core?.info(
          `Skipping issue #${issue.number}: commit ${latest.sha.slice(0, 7)} is not in ${tagName}.`,
        );
        continue;
      }
    }

    if (issue.state === "open") {
      summary.notifiedOpen.push(issue.number);
      core?.info(
        `${dryRun ? "[dry-run] Would notify" : "Notifying"} open issue #${issue.number} for ${tagName} and switching to '${LABELS.WAITING_FOR_AUTHOR}'.`,
      );
      if (!dryRun) {
        await github.rest.issues.createComment({
          ...context.repo,
          issue_number: issue.number,
          body: [
            MARKERS.releaseNotify(tagName),
            `Included in [${tagName}](${releaseUrl}). Please upgrade and let us know whether this resolves the issue.`,
          ].join("\n"),
        });
        await removeLabelIfPresent(
          github,
          context.repo,
          issue.number,
          LABELS.PENDING_RELEASE,
        );
        if (!existing.includes(LABELS.WAITING_FOR_AUTHOR)) {
          await addLabels(github, context.repo, issue.number, [
            LABELS.WAITING_FOR_AUTHOR,
          ]);
        }
      }
    } else {
      summary.notifiedClosed.push(issue.number);
      core?.info(
        `${dryRun ? "[dry-run] Would notify" : "Notifying"} closed issue #${issue.number} for ${tagName}.`,
      );
      if (!dryRun) {
        await github.rest.issues.createComment({
          ...context.repo,
          issue_number: issue.number,
          body: [
            MARKERS.releaseNotify(tagName),
            `Included in [${tagName}](${releaseUrl}).`,
          ].join("\n"),
        });
        await removeLabelIfPresent(
          github,
          context.repo,
          issue.number,
          LABELS.PENDING_RELEASE,
        );
      }
    }
  }

  core?.info(
    `Release notification for ${tagName}: scanned=${summary.scanned}, closed=${summary.notifiedClosed.length}, open=${summary.notifiedOpen.length}, skipped=${summary.skippedNotInRelease.length}, already=${summary.alreadyNotified.length}.`,
  );
  return summary;
}

export async function syncStatusLabels({
  github,
  context,
  core,
  dryRun = false,
}) {
  const existing = await github.paginate(github.rest.issues.listLabelsForRepo, {
    ...context.repo,
    per_page: 100,
  });
  const byLowerName = new Map(
    existing.map((label) => [label.name.toLowerCase(), label]),
  );

  const summary = { created: [], updated: [], unchanged: [] };
  for (const desired of STATUS_LABELS) {
    const current = byLowerName.get(desired.name.toLowerCase());
    if (!current) {
      summary.created.push(desired.name);
      core?.info(
        `${dryRun ? "[dry-run] Would create" : "Creating"} label '${desired.name}'.`,
      );
      if (!dryRun) {
        await github.rest.issues.createLabel({
          ...context.repo,
          name: desired.name,
          color: desired.color,
          description: desired.description,
        });
      }
      continue;
    }

    const matches =
      current.name === desired.name &&
      String(current.color ?? "").toLowerCase() ===
        desired.color.toLowerCase() &&
      String(current.description ?? "") === desired.description;
    if (matches) {
      summary.unchanged.push(desired.name);
      continue;
    }

    summary.updated.push(desired.name);
    core?.info(
      `${dryRun ? "[dry-run] Would update" : "Updating"} label '${current.name}' -> '${desired.name}'.`,
    );
    if (!dryRun) {
      await github.rest.issues.updateLabel({
        ...context.repo,
        name: current.name,
        new_name: desired.name,
        color: desired.color,
        description: desired.description,
      });
    }
  }

  return summary;
}
