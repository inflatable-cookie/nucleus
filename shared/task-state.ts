import type { TaskPhase } from "./schema/task-phase";

export type { TaskPhase };

export type HoldKind = "dispatch" | "merge";

/** The operator's own identities, as the board and a host row record them. */
const OPERATOR_IDENTITIES: ReadonlySet<string> = new Set(["operator", "operator (board)"]);

/** Display-only owner text may contain one of the operator identities. */
const OPERATOR_OWNER_IDENTITIES = new Set(
  [...OPERATOR_IDENTITIES, "tom"].map((identity) => identity.toLowerCase()),
);
function isOperatorOwner(owner: string | null | undefined): boolean {
  return Boolean(owner && OPERATOR_OWNER_IDENTITIES.has(owner.trim().toLowerCase()));
}

/** Phases a dispatch fence blocks: the task has not started. */
const DISPATCH_BLOCKED_PHASES: ReadonlySet<TaskPhase> = new Set(["queued", "dispatching"]);

/** Phases a merge fence blocks: the task is ready to merge. */
const MERGE_BLOCKED_PHASES: ReadonlySet<TaskPhase> = new Set(["verifying", "merging"]);

/** The board's one hold reading: parked tasks wait on their live fence, dispatch first. */
export function blockingHoldKind(
  phase: TaskPhase,
  dispatch: boolean,
  merge: boolean,
): HoldKind | null {
  const parked = phase === "blocked" || phase === "needs_attention";
  if (dispatch && (parked || DISPATCH_BLOCKED_PHASES.has(phase))) return "dispatch";
  if (merge && (parked || MERGE_BLOCKED_PHASES.has(phase))) return "merge";
  return null;
}

/** Hold facts accepted by the presentation, including the old single-kind view. */
function taskStateHolds(task: {
  held: boolean;
  holdKind?: HoldKind;
  holds?: { dispatch?: unknown; merge?: unknown };
}) {
  const dispatch = Boolean(task.holds?.dispatch) || task.holdKind === "dispatch";
  const merge = Boolean(task.holds?.merge) || task.holdKind === "merge";
  return { dispatch, merge, any: task.held || dispatch || merge };
}

/** Task numbers are shown zero-filled to at least three digits (004, 049, 1631); storage stays an integer. */
const formatTaskNumber = (number: number) => String(number).padStart(3, "0");

/** The board's reference for a task: its repository-scoped reference, else its own number. */
export const taskNumberLabel = (
  task: { number: number | null; reference?: string | null },
  repositoryNeeded: boolean,
) =>
  task.number
    ? repositoryNeeded
      ? (task.reference ?? `#${formatTaskNumber(task.number)}`)
      : `#${formatTaskNumber(task.number)}`
    : "";

const labels: Record<TaskPhase, string> = {
  queued: "Queued",
  dispatching: "Dispatching",
  working: "Working",
  awaiting_review: "Review",
  report_ready: "Planner",
  blocked: "Blocked",
  error: "Error",
  needs_attention: "Attention",
  cancelled: "Cancelled",
  reviewing: "Reviewing",
  changes_requested: "Changes",
  verifying: "Verifying",
  merging: "Merging",
  syncing: "Syncing",
  closing: "Closing",
  done: "Done",
};
export const isTaskPhase = (phase: string): phase is TaskPhase => phase in labels;

/** The phases a finished task stands in: `done` and `cancelled`. */
export const TERMINAL_PHASES: ReadonlyArray<TaskPhase> = ["done", "cancelled"];

/**
 * Whether the task has finished. One owner for the pair of terminal phases: the
 * board, the task detail and the cleanup records all read this same set.
 */
export const isTerminalPhase = (phase: TaskPhase): boolean => TERMINAL_PHASES.includes(phase);

type StateTask = {
  held: boolean;
  phase: TaskPhase;
  holdKind?: HoldKind;
  holds?: { dispatch?: unknown; merge?: unknown };
  hold?: { owner?: string; reason?: string };
  holdOwner?: string | null;
  waitState?: { owner: string; state?: string };
  waitingOn?: string | null;
  disposition?: { status: string; kind: string } | null;
};

/** Which holds a task carries, from the per-kind fences or the legacy single kind. */
/**
 * The hold that is what the task is waiting on right now, if any. A dispatch hold
 * blocks a task that has not started; a merge hold blocks only a task ready to
 * merge (the same phases as the `merge_hold` wait state). Any other held task is
 * still doing its own work, so its phase is its state.
 */
export function blockingHold(task: StateTask): "dispatch" | "merge" | "both" | "held" | null {
  const { dispatch, merge, any } = taskStateHolds(task);
  if (!any) return null;
  return (
    blockingHoldKind(task.phase, dispatch, merge) ??
    (task.held && !dispatch && !merge ? "held" : null)
  );
}
/**
 * The dispatch fence a task is waiting on, when it blocks dispatch now (`dispatch`
 * or `both`). The card and detail show its live reason in place of the stored
 * `reason`, which can keep an obsolete message after its cause has cleared.
 */
export function dispatchWaitFence<F>(task: StateTask & { holds?: { dispatch?: F } }): F | null {
  const blocking = blockingHold(task);
  return blocking === "dispatch" || blocking === "both" ? (task.holds?.dispatch ?? null) : null;
}
/** The phase alone, without the hold or wait that may also stand on it: the board card's "what is happening" line. */
export function phaseStateLabel(task: StateTask) {
  if (task.disposition && task.disposition.status !== "complete") return "Cancelling";
  if (task.phase === "cancelled" && task.disposition?.kind === "supersede") return "Superseded";
  return labels[task.phase];
}
function heldLabel(task: StateTask, blocking: "dispatch" | "merge" | "both" | "held") {
  const fence = blocking === "merge" ? task.holds?.merge : task.holds?.dispatch;
  const owner =
    fence && typeof fence === "object" && "owner" in fence
      ? String(fence.owner)
      : (task.hold?.owner ?? task.holdOwner ?? "");
  const operator = isOperatorOwner(owner);
  if (task.waitingOn) return `Waiting on ${task.waitingOn}`;
  if ((task.phase === "blocked" || task.phase === "needs_attention") && operator)
    return "Waiting on Tom";
  if (blocking === "merge") return `Merge held by ${operator ? "Tom" : "planner"}`;
  if (operator) return "Waiting on Tom";
  return "Held by planner";
}
/** Lower-case hold names a non-blocking hold adds after the phase. */
function holdNames(task: StateTask) {
  const { dispatch, merge } = taskStateHolds(task);
  return dispatch && merge
    ? "dispatch and merge held"
    : dispatch
      ? "dispatch held"
      : merge
        ? "merge held"
        : "held";
}
function waitLabel(task: StateTask): string | null {
  if (
    !task.waitState ||
    !["queued", "blocked", "error", "needs_attention", "verifying", "merging"].includes(task.phase)
  )
    return null;
  if (task.waitingOn) return `Waiting on ${task.waitingOn}`;
  if (isOperatorOwner(task.waitState.owner)) return "Waiting on Tom";
  if (task.waitState.state === "waiting_prerequisite") return "Waiting for prerequisite";
  if (task.waitState.state === "waiting_capacity") return "Waiting for capacity";
  if (task.waitState.state === "needs_source_rights") return "Waiting for source rights";
  return null;
}

/**
 * The full state: the hold when it is what the task waits on, otherwise the
 * phase with any hold named after it (`Working · merge held`).
 */
export function taskStateLabel(task: StateTask) {
  const blocking = blockingHold(task);
  if (blocking) return heldLabel(task, blocking);
  const wait = waitLabel(task);
  if (wait) return wait;
  const phase = phaseStateLabel(task);
  return taskStateHolds(task).any && !["done", "cancelled"].includes(task.phase)
    ? `${phase} · ${holdNames(task)}`
    : phase;
}
