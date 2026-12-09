import type { TaskPhase } from "./schema/task-phase";

export type { TaskPhase };

export type HoldKind = "dispatch" | "merge";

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
