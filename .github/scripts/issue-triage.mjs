const NEEDS = "status: needs-triage";
const WAITING = "status: waiting-for-author";
const STATUSES = new Set([
  NEEDS,
  WAITING,
  "status: accepted",
  "status: blocked",
]);
const MAINTAINERS = new Set(["OWNER", "MEMBER", "COLLABORATOR"]);

function targetStatus({ action, issue, label, comment }, current) {
  switch (action) {
    case "opened":
      if (
        MAINTAINERS.has(issue.author_association) ||
        issue.labels.some(({ name }) => name.startsWith("status: ")) ||
        [...current].some((name) => name.startsWith("status: "))
      ) {
        return;
      }
      return NEEDS;
    case "reopened":
      return NEEDS;
    case "labeled":
      if (STATUSES.has(label.name) && current.has(label.name)) {
        return label.name;
      }
      return;
    case "created":
      if (
        comment.user.type !== "Bot" &&
        comment.user.login === issue.user.login &&
        issue.labels.some(({ name }) => name === WAITING) &&
        current.has(WAITING)
      ) {
        return NEEDS;
      }
  }
}

async function removeLabel(issues, params, name) {
  try {
    await issues.removeLabel({ ...params, name });
  } catch (error) {
    if (error.status !== 404) throw error;
  }
}

export async function triage(issues, { repo, payload }) {
  const { issue, action, label } = payload;
  if (!issue || issue.pull_request || issue.state !== "open") return;

  const params = { ...repo, issue_number: issue.number };
  const { data: live } = await issues.get(params);
  if (live.state !== "open") return;
  const current = new Set(live.labels.map(({ name }) => name));

  if (action === "unlabeled") {
    if (
      label.name === WAITING &&
      !current.has(WAITING) &&
      current.has("stale")
    ) {
      await removeLabel(issues, params, "stale");
    }
    return;
  }

  const target = targetStatus(payload, current);
  if (!target) return;

  // A newer maintainer decision takes precedence over a queued event.
  const previous = new Set(issue.labels.map(({ name }) => name));
  const superseded = [...current].filter(
    (name) => STATUSES.has(name) && name !== target,
  );
  if (superseded.some((name) => !previous.has(name))) return;
  if (action === "created" && superseded.some((name) => name !== WAITING)) {
    return;
  }

  // Bot writes do not trigger another labeled event. Complete the transition here.
  if (!current.has(target)) {
    await issues.addLabels({ ...params, labels: [target] });
  }
  // Replaying the original waiting event must not erase a later reminder.
  if (current.has("stale") && (target !== WAITING || previous.has("stale"))) {
    await removeLabel(issues, params, "stale");
  }
  for (const name of superseded) {
    await removeLabel(issues, params, name);
  }
}
