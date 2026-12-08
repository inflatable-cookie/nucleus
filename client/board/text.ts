import {
  isTaskPhase,
  phaseStateLabel,
  type HoldKind,
  type TaskPhase,
} from "../../shared/task-state";
import { taskAttention, type AttentionFence } from "../../shared/task-attention";
import type { TaskStopKind, TaskStopRecord } from "../../shared/task-stop";
import { prerequisiteReasonEntries, type WaitStateView } from "../../shared/wait-state";
import { repositoryShortName } from "../../shared/repository-label";

export type { HoldKind, TaskPhase };

export type BudgetFields = {
  effectiveTokens: { used: number; limit: number; evidence: "exact" | "partial" | "none" };
  wallMs: { used: number; limit: number };
  exhausted: "effective_tokens" | "wall_time" | null;
};

export type BudgetDisplay =
  | BudgetFields
  | [
      number,
      number,
      "exact" | "partial" | "none",
      number,
      number,
      "effective_tokens" | "wall_time" | null,
    ];

export type CardTaskActivity = {
  state: "active" | "nucleus" | "recovering" | "needs_person" | "finished" | "unclassified";
  since?: string;
  detail: string;
};

type BoardTaskHoldFence = AttentionFence & {
  owner: string;
  reason: string;
  since: string;
};

export type BoardTaskSummary = {
  id: string;
  title: string;
  repoPath: string;
  updatedAt?: string;
  hostId?: string;
  hostReason?: string;
  hostPending?: true;
  number: number | null;
  reference: string | null;
  entrypoint: "worker" | "review" | "proof";
  questionAgentIds?: string[];
  phase: TaskPhase;
  activity?: CardTaskActivity;
  reason: string;
  held: boolean;
  holdKind?: HoldKind;
  holdOwner?: string | null;
  parked?: boolean;
  prUrl?: string | null;
  resumePrNumber?: number | null;
  completionPrNumber?: number | null;
  completion?: { prNumber?: number | null } | null;
  originError?: string;
  originLookupError?: string;
  disposition?: { kind: "cancel" | "supersede"; status: string; reason: string } | null;
  resolution: {
    attention?: boolean;
    mergedCommit?: string | null;
    archiveRetry?: { error: string };
  };
  hold?: {
    owner: string;
    reason: string;
    since: string | null;
    blockingSince?: string | null;
  };
  stop?: TaskStopKind;
  stopRecord?: TaskStopRecord;
  hostWait?: { hostId: string; since: string };
  headline?: string;
  budget?: BudgetDisplay;
  holds?: { dispatch?: BoardTaskHoldFence; merge?: BoardTaskHoldFence };
  holdDisplayOwner?: string;
  stopDisplayOwner?: string;
  waitState?: WaitStateView;
  waitingOn?: string | null;
  heavyRun?: {
    selector: string;
    state: "queued" | "admitted" | "running";
    position: number | null;
    submittedAt: string;
    launchedAt: string | null;
  };
};

export const projectName = (task: { repoPath: string }) => repositoryShortName(task.repoPath);
const UUID_TEXT = /\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi;
const HASH_TEXT = /\b(?:[0-9a-f]{40}|[0-9a-f]{64})\b/gi;
/** Card content stays readable while identifiers and digests remain available in task detail. */
export function plainCardText(value: string): string {
  return value.replaceAll(UUID_TEXT, "task").replaceAll(HASH_TEXT, "details");
}
export const phaseLabel = (t: {
  held: boolean;
  phase: TaskPhase;
  disposition?: { status: string; kind: string } | null;
}) => {
  return phaseStateLabel(t);
};
// A hold pauses the icon only while it is what the task waits on; otherwise the
// phase's own icon shows the work in progress and the hold chip names the hold.
export type DisplayTask = Pick<
  BoardTaskSummary,
  | "phase"
  | "held"
  | "holds"
  | "holdKind"
  | "resolution"
  | "originError"
  | "originLookupError"
  | "waitState"
  | "waitingOn"
  | "reason"
  | "prUrl"
  | "resumePrNumber"
  | "completionPrNumber"
  | "completion"
>;
/**
 * Whether a person must act now, from the one attention projection the board,
 * `task.next` and a host's own row read (nucleus#1366). A hold that names its
 * release condition is a wait, so it is never attention here.
 */
export const attention = (t: DisplayTask) =>
  taskAttention({
    phase: t.phase,
    held: t.held,
    holds: t.holds,
    holdKind: t.holdKind,
    attention: t.resolution.attention,
    originFault: Boolean(t.originError || t.originLookupError),
    prerequisiteWait:
      t.waitState?.state === "waiting_prerequisite" && t.waitState.owner !== "operator",
    prerequisiteOperator:
      t.waitState?.state === "waiting_prerequisite" && t.waitState.owner === "operator",
    waitingOn: "waitingOn" in t && typeof t.waitingOn === "string" ? t.waitingOn : null,
    reason: t.reason,
  }).state === "attention";
export const holdKindLabel = (kind: HoldKind) =>
  kind === "dispatch" ? "Dispatch held" : "Merge held";
export function presentHoldKinds(task: {
  holdKind?: HoldKind;
  holds?: { dispatch?: unknown; merge?: unknown };
}): HoldKind[] {
  const kinds: HoldKind[] = [];
  if (task.holds?.dispatch) kinds.push("dispatch");
  if (task.holds?.merge) kinds.push("merge");
  if (!kinds.length && task.holdKind) kinds.push(task.holdKind);
  return kinds;
}
/** Spec 050: card badges name the stop categories no other badge carries; hold and wait stops already have their own Spec 040/043 badges. */
const STOP_BADGE_LABEL = {
  incident: "Incident",
  recovery: "Recovery",
  run: "Stopped run",
  attention: "Attention",
} as const;
export const stopBadgeLabel = (stop: TaskStopKind | undefined) =>
  stop === "incident" || stop === "recovery" || stop === "run" || stop === "attention"
    ? STOP_BADGE_LABEL[stop]
    : null;
export function prerequisiteLine(
  task: Pick<BoardTaskSummary, "waitState" | "reason" | "waitingOn">,
): string | null {
  if (task.waitState?.state !== "waiting_prerequisite") return null;
  const entries = prerequisiteReasonEntries(task.reason);
  const first = entries[0];
  if (!first) return task.waitingOn ? `After ${task.waitingOn}` : "Waiting for prerequisite";
  const { title, status: rawStatus } = first;
  const status = isTaskPhase(rawStatus)
    ? phaseStateLabel({ held: false, phase: rawStatus })
    : rawStatus;
  const reference = task.waitingOn ? `After ${task.waitingOn}` : "After prerequisite";
  const rest = [title, status, entries.length > 1 ? `+${entries.length - 1} more` : ""]
    .filter(Boolean)
    .join(" · ");
  return `${reference} · ${rest}`;
}

/** A card preview uses the first recorded sentence verbatim; the task view retains the full reason. */
export function holdReasonPreview(reason: string): string {
  const sentence = reason
    .trim()
    .match(/^[\s\S]*?[.!?](?=\s|$)/)?.[0]
    ?.trim();
  return sentence || reason.trim();
}
/** Spec 058: a responsible task's budget, used over limit for effective tokens and wall time. */
const budgetCount = (value: number) =>
  value >= 1_000_000
    ? `${(value / 1_000_000).toFixed(1)}M`
    : value >= 1_000
      ? `${Math.round(value / 1_000)}k`
      : String(value);
const budgetDuration = (ms: number) =>
  ms >= 3_600_000 ? `${(ms / 3_600_000).toFixed(1)}h` : `${Math.round(ms / 60_000)}m`;
export function budgetFields(budget: BudgetDisplay): BudgetFields {
  return Array.isArray(budget)
    ? {
        effectiveTokens: { used: budget[0], limit: budget[1], evidence: budget[2] },
        wallMs: { used: budget[3], limit: budget[4] },
        exhausted: budget[5],
      }
    : budget;
}
export const budgetSummary = (budget: BudgetDisplay) => {
  const fields = budgetFields(budget);
  return `${fields.effectiveTokens.evidence === "none" ? "tokens not reported" : `${budgetCount(fields.effectiveTokens.used)} / ${budgetCount(fields.effectiveTokens.limit)} tokens`} · ${budgetDuration(fields.wallMs.used)} / ${budgetDuration(fields.wallMs.limit)}`;
};
export function elapsedRun(at: string) {
  const minutes = Math.max(0, Math.floor((Date.now() - Date.parse(at)) / 60000));
  return minutes >= 60 ? `${Math.floor(minutes / 60)}h ${minutes % 60}m` : `${minutes}m`;
}
export function longShellCommandStart(reason: string): string | null {
  return (
    reason.match(/\(started at (\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\):/)?.[1] ?? null
  );
}
