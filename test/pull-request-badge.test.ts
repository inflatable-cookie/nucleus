import { test } from "node:test";
import assert from "node:assert/strict";
import {
  pullRequestBadge,
  pullRequestBadgeLabel,
  pullRequestNumberLabel,
} from "../shared/pull-request-badge";
import { repositoryLabel, repositoryShortName } from "../shared/repository-label";

/**
 * nucleus#1313 (Tom, 2026-11-17, live trial poodle-lab#029): the container's PR is the
 * standard icon plus `#39` in the state colour with the state in the label, and the
 * container says what repository the task works on. One shared module owns both
 * mappings so the board and the BB sidebar's `TaskGroupPullRequest` cannot drift.
 */

test("the one PR mapping: open is success, merged accent, closed danger, blocked warning, unknown muted", () => {
  assert.deepEqual(pullRequestBadge({ state: "OPEN" }), {
    icon: "GitPullRequest",
    tone: "success",
    stateLabel: "open",
  });
  assert.deepEqual(pullRequestBadge({ state: "MERGED" }), {
    icon: "GitMerge",
    tone: "accent",
    stateLabel: "merged",
  });
  assert.deepEqual(pullRequestBadge({ state: "CLOSED" }), {
    icon: "GitPullRequestClosed",
    tone: "danger",
    stateLabel: "closed",
  });
  // Terminal state wins over task attention; attention only colours an open PR.
  assert.equal(pullRequestBadge({ state: "OPEN", blocked: true }).tone, "warning");
  assert.equal(pullRequestBadge({ state: "MERGED", blocked: true }).tone, "accent");
  assert.equal(
    pullRequestBadge({ state: "OPEN", blocked: true }).stateLabel,
    "open, task needs attention",
  );
  assert.deepEqual(pullRequestBadge({ state: null }), {
    icon: "GitPullRequest",
    tone: "muted",
    stateLabel: "status unavailable",
  });
  // `#39`, never a padded number, and the state in the label.
  assert.equal(pullRequestNumberLabel(39), "#39");
  assert.equal(pullRequestNumberLabel(null), "#");
  assert.equal(
    pullRequestBadgeLabel(39, pullRequestBadge({ state: "OPEN" })),
    "Pull request #39, open",
  );
});

test("one repository label for every surface: the short name, owner/name only when it is ambiguous", () => {
  assert.equal(repositoryShortName("/synthetic/repos/poodle-lab"), "poodle-lab");
  assert.equal(
    repositoryLabel({ repoPath: "/synthetic/repos/poodle-lab", repository: "tom/poodle-lab" }),
    "poodle-lab",
  );
  // Two different `poodle-lab` origins on one board: both are disambiguated.
  const mine = { repoPath: "/synthetic/repos/poodle-lab", repository: "tom/poodle-lab" };
  const theirs = { repoPath: "/synthetic/forks/poodle-lab", repository: "sam/poodle-lab" };
  assert.equal(repositoryLabel(mine, [mine, theirs]), "tom/poodle-lab");
  assert.equal(repositoryLabel(theirs, [mine, theirs]), "sam/poodle-lab");
  // The same origin twice is not ambiguous.
  assert.equal(repositoryLabel(mine, [mine, { ...mine }]), "poodle-lab");
  // A task with no recorded origin keeps the short name (the board's rule).
  assert.equal(
    repositoryLabel({ repoPath: "/synthetic/repos/poodle-lab" }, [
      mine,
      { repoPath: "/synthetic/forks/poodle-lab" },
    ]),
    "poodle-lab",
  );
});
