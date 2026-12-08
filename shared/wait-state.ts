import { z } from "zod";

/**
 * Spec 043 (a): the explicit wait a waiting task is in, with an owner and a next
 * action.
 *
 * The board used to show a generic slot reason for a capacity wait and looked
 * like recovery for every other wait. This module names each declared wait once.
 */
export const waitStates = [
  "waiting_capacity",
  "waiting_prerequisite",
  "needs_operator_input",
  "needs_source_rights",
  "merge_hold",
] as const;
export type WaitState = (typeof waitStates)[number];
const waitStateSchema = z.enum(waitStates);

/** Board labels (Spec 043 (a)): what the Pipeline shows for each state. */
export const waitStateLabels: Record<WaitState, string> = {
  waiting_capacity: "Waiting for capacity",
  waiting_prerequisite: "Waiting for prerequisite",
  needs_operator_input: "Needs operator input",
  needs_source_rights: "Needs source rights",
  merge_hold: "Merge hold",
};

/** The reason `Store.dependencyWait` writes for an unfinished prerequisite. */
const PREREQUISITE_WAIT_PREFIX = "Waiting for prerequisites:";
/** A prerequisite task id, the only token `Store.dependencyWait` writes before a missing status. */
const PREREQUISITE_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/** Facts in the generated prerequisite reason, decoded once for board and wait views. */
function prerequisiteEntryFacts(entry: string): {
  id: string | null;
  title: string;
  status: string;
} {
  const afterId = entry.lastIndexOf("): ");
  if (afterId >= 0) {
    const open = entry.lastIndexOf("(", afterId);
    const id = open >= 0 ? entry.slice(open + 1, afterId) : "";
    if (PREREQUISITE_ID.test(id))
      return {
        id,
        title: entry.slice(0, open).trim(),
        status: entry.slice(afterId + 3).trim(),
      };
  }
  const afterToken = entry.lastIndexOf(": ");
  if (afterToken >= 0) {
    const id = entry.slice(0, afterToken).trim();
    if (PREREQUISITE_ID.test(id))
      return {
        id,
        title: "Prerequisite",
        status: entry.slice(afterToken + 2).trim(),
      };
  }
  return { id: null, title: entry, status: "" };
}
export function prerequisiteReasonEntries(
  reason: string,
): Array<{ id: string | null; title: string; status: string }> {
  const body = reason.startsWith(PREREQUISITE_WAIT_PREFIX)
    ? reason.slice(PREREQUISITE_WAIT_PREFIX.length)
    : reason;
  return body
    .split("; ")
    .map((value) => value.trim())
    .filter(Boolean)
    .map(prerequisiteEntryFacts);
}
/** The one durable bound on a wait's `owner` line, shared by the projection and its declarations. */
const WAIT_OWNER_LIMIT = 240;

/**
 * The Spec 032 decision-link invariant: `needs_operator_input` must name the
 * decision that carries its question, and no other wait state may carry a
 * decision id.
 */
type WaitDecisionLink = { state: WaitState; decisionId?: string | null };
function decisionLinkIssues(
  value: WaitDecisionLink,
): Array<{ code: "custom"; message: string; path: string[] }> {
  const issues: Array<{ code: "custom"; message: string; path: string[] }> = [];
  if (value.state === "needs_operator_input" && !value.decisionId)
    issues.push({
      code: "custom",
      message: "needs_operator_input requires the Spec 032 decisionId",
      path: ["decisionId"],
    });
  if (value.state !== "needs_operator_input" && value.decisionId)
    issues.push({
      code: "custom",
      message: `${value.state} must not carry a decisionId`,
      path: ["decisionId"],
    });
  return issues;
}

/** Queue owns the waits it records; the board names that owner Nucleus. */
export const waitOwnerLabel = (owner: string) =>
  owner === "Queue" ? "Nucleus" : owner === "Queue QA scheduler" ? "Nucleus QA scheduler" : owner;

/** Board wording for a linked operator wait; raw decision IDs stay in task detail. */
export function taskWaitCardLabel(
  waitState: WaitStateView | null | undefined,
  decisionTitle?: string | null,
): string | null {
  if (waitState?.state !== "needs_operator_input") return null;
  return `Waiting on you · ${decisionTitle?.trim() || "operator decision"}`;
}

/** The derived wait view: one state, its owner and the next action that clears it. */
const waitStateViewSchema = z
  .object({
    state: waitStateSchema,
    owner: z.string().min(1).max(WAIT_OWNER_LIMIT),
    nextAction: z.string().min(1).max(600),
    reason: z.string().trim().min(1).max(4000).optional(),
    /** Present exactly for `needs_operator_input`: the Spec 032 decision to answer. */
    decisionId: z.string().min(1).max(160).optional(),
  })
  .strict()
  .superRefine((value, context) => {
    for (const issue of decisionLinkIssues(value)) context.addIssue(issue);
  });
export type WaitStateView = z.infer<typeof waitStateViewSchema>;
