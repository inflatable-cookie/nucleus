import { matchesRepository } from "../../shared/project-scope";
import {
  activityItems,
  EXECUTING_TASK_PHASES,
  projectActivityRows,
} from "../../shared/project-activity";
import type { Project, leadBoard } from "../../shared/board-contracts";
import { batchShardViewSchema, batchSummarySchema } from "../../shared/schema/batch";
import {
  useInfiniteQuery,
  useQuery,
  useQueryClient,
  type QueryClient,
  type QueryFilters,
} from "@tanstack/react-query";
import { z } from "zod";
import { readLiveFrames, type LiveFrame } from "./live-channel";
import {
  compareRustTasksForColumn,
  rustColumns,
  sortRustQueueTasks,
  type RustBoardView,
} from "./rust-task-order";
export {
  compareRustTasks,
  compareRustTasksForColumn,
  rustCardAgeAt,
  rustTaskColumn,
} from "./rust-task-order";
export type { RustBoardView } from "./rust-task-order";

const api = "/api/engine";
const root = ["rust-board"];
export const rustTaskListKey = [...root, "list"];
const rustTaskListDiagnosticKey = [...root, "list-diagnostic"];
const taskKey = (id: string) => [...root, "task", id];
const historyPageSize = 30;
const revision = z.number().int().nonnegative();
const timestamp = z.number().int();
const head = z.string().regex(/^[a-f0-9]{40}$/);
const role = z.enum(["worker", "reviewer"]);
const phase = z.enum([
  "queued",
  "working",
  "report_ready",
  "blocked",
  "error",
  "reviewing",
  "merging",
  "closing",
  "done",
  "cancelled",
]);
const repair = z.enum([
  "pull_request_unavailable",
  "workspace_head_mismatch",
  "revision_has_same_head",
  "merge_blocked",
  "merge_unconfirmed",
  "merge_unanswered",
  "merge_receipt_contradicted",
]);

const question = z.union([
  z.object({
    dirty_review: z.object({ paths: z.string(), recovery: z.string() }),
  }),
  z.object({
    work: z.object({ prompt: z.string(), options: z.array(z.string()) }),
  }),
  z.object({ retry: z.object({ role }) }),
  z.object({ batch_exceptions: z.object({ head, prompt: z.string() }) }),
  z.object({ accept: z.object({ head }) }),
  z.object({ allowance: z.object({ used_ms: revision, limit_ms: revision }) }),
  z.object({ repair }),
]);
// The engine's WaitReason variants, snake_case on the wire.
const waitReason = z.enum([
  "hold",
  "merge_hold",
  "question",
  "operator_declined",
  "host_unknown",
  "host_observation_blocked",
  "parent_binding_blocked",
  "starting",
  "preparing_stalled",
  "running",
  "idle_without_terminal_run",
  "permission",
  "usage_permission",
  "input",
  "stopping",
  "forge_unknown",
  "forge_base_changed",
  "review_publication_blocked",
  "external_merge_blocked",
  "workspace_unknown",
  "workspace_blocked",
  "checks_pending",
  "base_fix_pending",
  "prerequisite",
  "capacity",
  "dispatch_paused",
  "project_archived",
  "workspace_capacity",
  "required_profile_unavailable",
  "no_eligible_profile",
  "profile_paused",
  "assignment_too_large",
  "engine_blocked",
]);
const current = z.object({
  version: revision,
  phase,
  wait: waitReason.nullable(),
  waitDetail: z.string().nullish(),
  attention: z.enum(["finished", "attention", "active", "waiting"]),
  nextCheckAt: timestamp.nullable(),
  question: question.nullable(),
  // The engine's one state wording, shared with the native thread title.
  stateLabel: z.string(),
  // When the state the label names began, if the engine can verify it.
  stateSinceMs: timestamp.nullable(),
});
const participant = z.object({
  thread: z.string(),
  provider: z.string().nullable(),
  providerInstance: z.string().optional(),
  model: z.string().nullable(),
});
const stepVisit = z.object({
  enteredAtMs: timestamp.nullable(),
  leftAtMs: timestamp.nullable(),
});
const transcriptOutcome = z.discriminatedUnion("kind", [
  z.object({
    kind: z.literal("work"),
    url: z.string(),
    summary: z.string().nullish(),
    revision: z.boolean(),
  }),
  z.object({
    kind: z.literal("review"),
    decision: z.enum(["approve", "changes"]),
    summary: z.string(),
    finding_titles: z.array(z.string()),
    change_url: z.string().nullish(),
  }),
  z.object({ kind: z.literal("report"), summary: z.string() }),
  z.object({ kind: z.literal("base_failure"), summary: z.string() }),
  z.object({ kind: z.literal("blocked"), reason: z.string() }),
  z.object({ kind: z.literal("question"), question }),
  z.object({
    kind: z.literal("provider_limit"),
    group: z.string().nullish(),
    reset_at_ms: timestamp.nullish(),
    cause: z.string().nullish(),
  }),
]);
const transcriptCard = z.object({
  instance: z.string(),
  role,
  round: revision.nullish(),
  purpose: z.string(),
  batchLabel: z.string().nullish(),
  // Sent only when true: this card is its task's bound, unrevoked, unreported run.
  active: z.boolean().optional(),
  threadUrl: z.string().nullable(),
  provider: z.string().nullable(),
  providerInstance: z.string().nullish(),
  model: z.string().nullable(),
  modelObserved: z.boolean().optional(),
  startedAtMs: timestamp.nullable(),
  endedAtMs: timestamp.nullish(),
  elapsedMs: revision.nullable(),
  ended: z.boolean(),
  outcome: transcriptOutcome.nullable(),
  activity: z.string().nullable(),
});
const transcript = z.object({
  cards: z.array(transcriptCard),
  completedReviews: revision,
  merged: z.boolean(),
  question: question.nullable(),
  questionUrl: z.string().nullable(),
  questionOwner: z.string().nullable(),
  externalAcceptances: z.array(z.tuple([timestamp, z.string()])),
});
const lifecycle = z.object({
  steps: z.array(
    z.object({
      key: z.enum(["queued", "working", "review", "merge", "close", "report_ready", "done"]),
      label: z.string(),
      state: z.enum(["todo", "current", "done"]),
      tone: z.enum(["accent", "danger", "warning", "success", "muted"]),
      note: z.string().nullable(),
      roundLabel: z.string().nullable(),
      elapsedMs: revision.nullable(),
      activeSinceMs: timestamp.nullable(),
      enteredAtMs: timestamp.nullish(),
      leftAtMs: timestamp.nullish(),
      visits: z.array(stepVisit).optional(),
    }),
  ),
  admittedAtMs: timestamp.nullable(),
  finishedAtMs: timestamp.nullable(),
  reviewRound: revision.nullable(),
  worker: participant.nullable(),
  reviewer: participant.nullable(),
  transcript: transcript.nullish(),
});
const pullRequest = z.object({ url: z.httpUrl(), head });
const summary = current.extend({
  lanes: z.array(z.string()).optional(),
  queuePriority: z.enum(["normal", "promoted"]).optional(),
  lifecycle,
  latestEventAtMs: timestamp.nullish(),
  title: z.string().optional(),
  number: z.number().int().positive().nullish(),
  reference: z.string().optional(),
  identity: z.object({
    id: z.string(),
    reference: z.string(),
    repository: z.string(),
    base: z.string(),
    // The engine always sends it; older cached rows may not carry it yet.
    entry: z.enum(["brief", "review_entry"]).optional(),
  }),
  hold: z
    .object({
      reason: z.string(),
      by: z.enum(["operator", "planner"]).optional().catch(undefined),
    })
    .nullable(),
  pullRequest: pullRequest.nullish(),
  batch: batchSummarySchema.optional(),
});
const verdict = z.union([
  z.object({
    reviewed: z.object({
      head,
      decision: z.enum(["approve", "changes"]),
      summary: z.string(),
    }),
  }),
  z.object({
    accepted: z.object({ head, acceptance: z.object({ reason: z.string() }) }),
  }),
]);
const reportArtifact = z.object({
  key: z.string(),
  version: revision,
  digest: z.string(),
});
const allowance = z.object({
  usedMs: revision,
  limitMs: revision,
  exhausted: z.boolean(),
});
const dependencyFact = z.object({
  taskId: z.string(),
  reference: z.string(),
  title: z.string().nullish(),
  phase: phase.nullish(),
  status: z.enum(["satisfied", "pending", "cancelled", "missing"]),
});
const dependencyStatus = z.object({
  dependencies: z.array(dependencyFact),
  blocking: z.boolean(),
});
const detail = summary.extend({
  sharedModel: z.string().optional(),
  allowance: allowance.optional(),
  dependencyStatus: dependencyStatus.optional().catch(undefined),
  createdAtMs: timestamp.nullable(),
  brief: z.object({ text: z.string(), version: revision }),
  pullRequest: pullRequest.nullable(),
  verdict: verdict.nullable(),
  report: z
    .object({
      lane: z.string().nullable(),
      planningBase: head.nullable(),
      failure: z.string().nullable(),
      delivery: z
        .object({
          artifact: reportArtifact.optional(),
          summary: z.string(),
        })
        .nullable(),
    })
    .optional(),
  run: z
    .object({
      role,
      thread: z.string(),
      instance: z.string(),
      purpose: z.string(),
      reservedAt: timestamp,
      lastSendAt: timestamp.nullable(),
      revoked: z.boolean(),
      activity: z.object({ label: z.string(), startedAt: timestamp.nullable() }).nullable(),
    })
    .nullable(),
  shards: z.array(batchShardViewSchema).default([]),
});
const readiness = z.enum(["ready", "pending", "unavailable"]);
const commandName = z.enum([
  "answer",
  "cancel",
  "amend",
  "hold",
  "release",
  "recheck",
  "promote",
  "demote",
  "done",
  "move_work",
  "set_dependencies",
]);
const nextCommand = z.discriminatedUnion("name", [
  z.object({ name: z.literal("move"), phase, preflight: readiness }),
  z.object({ name: commandName, preflight: readiness }),
]);
const warnedUnknownCommands = new Set<string>();
function warnOnceUnreadable(warned: Set<string>, label: string, message: string) {
  if (warned.has(label)) return;
  warned.add(label);
  console.warn(message, label);
}
const nextCommands = z
  .array(z.looseObject({ name: z.string() }))
  .transform((commands) =>
    commands.filter(({ name }) => {
      if (name === "move" || commandName.safeParse(name).success) return true;
      warnOnceUnreadable(warnedUnknownCommands, name, "Ignoring unknown Rust board command");
      return false;
    }),
  )
  .pipe(z.array(nextCommand));
const next = current.extend({
  allowance: allowance.optional(),
  commands: nextCommands,
  // The exact CLI answer form for the open question, when the engine offers one.
  answerForm: z
    .enum(["retry", "work TEXT", "extend", "accept HEAD REASON", "accept HEAD REASON | work TEXT"])
    .optional(),
});
// Outcome fields keep the engine's snake_case names; `Milestone` camel-cases only its own fields.
const runOutcome = z.discriminatedUnion("kind", [
  z.object({
    kind: z.literal("work"),
    url: z.string(),
    summary: z.string().nullish(),
    revision: z.boolean(),
  }),
  z.object({
    kind: z.literal("review"),
    decision: z.enum(["approve", "changes"]),
    summary: z.string(),
    finding_titles: z.array(z.string()),
    change_url: z.string().nullish(),
  }),
  z.object({ kind: z.literal("report"), summary: z.string() }),
  z.object({ kind: z.literal("base_failure"), summary: z.string() }),
  z.object({ kind: z.literal("blocked"), reason: z.string() }),
]);
const historyRecord = z.discriminatedUnion("kind", [
  z.object({
    kind: z.literal("run_started"),
    instance: z.string(),
    role,
    purpose: z.string(),
    batchLabel: z.string().nullish(),
    reviewHead: head.nullable(),
    thread: z.string().optional(),
    provider: z.string().optional(),
    model: z.string().optional(),
    startedAtMs: timestamp.optional(),
    round: revision.optional(),
  }),
  z.object({
    kind: z.literal("run_routing"),
    instance: z.string(),
    providerInstance: z.string(),
    provider: z.string().nullish(),
    model: z.string(),
  }),
  z.object({
    kind: z.literal("run_reported"),
    instance: z.string(),
    sentAtMs: timestamp,
    // An outcome from a newer engine must not hide the report itself.
    outcome: runOutcome.nullish().catch(undefined),
  }),
  z.object({ kind: z.literal("run_ended"), instance: z.string() }),
  z.object({ kind: z.literal("pull_request"), url: z.httpUrl() }),
  z.object({ kind: z.literal("verdict"), verdict }),
  z.object({ kind: z.literal("question"), question }),
  z.object({ kind: z.literal("merged"), commit: head }),
  z.object({
    kind: z.literal("finished"),
    phase,
    previousPhase: phase.nullish(),
  }),
]);
const warnedUnknownHistoryRecords = new Set<string>();
// One record the board cannot read is dropped alone, so the page keeps its other entries.
const historyPresentation = z.array(z.unknown()).transform((records) =>
  records.flatMap((record) => {
    const parsed = historyRecord.safeParse(record);
    if (parsed.success) return [parsed.data];
    const kind =
      typeof record === "object" && record !== null && "kind" in record
        ? String(record.kind)
        : "unknown";
    warnOnceUnreadable(warnedUnknownHistoryRecords, kind, "Ignoring Rust board history record");
    return [];
  }),
);
const history = z.array(
  z.object({
    sequence: revision,
    content: z.object({ at: timestamp, kind: z.string().optional() }),
    presentation: historyPresentation,
  }),
);
const MAX_UNREADABLE_TASK_DIAGNOSTICS = 3;
const warnedUnparsedTasks = new Set<string>();

type UnreadableTaskSummary = {
  label: string;
  field: string | null;
};

function nonEmptyLabel(value: unknown): string | undefined {
  return typeof value === "string" && value.trim().length > 0 ? value.trim() : undefined;
}

function unreadableTaskSummary(
  row: unknown,
  index: number,
  issues: readonly { path: readonly PropertyKey[] }[],
): UnreadableTaskSummary {
  const reference =
    typeof row === "object" && row !== null && "reference" in row
      ? nonEmptyLabel(row.reference)
      : undefined;
  const identity =
    typeof row === "object" && row !== null && "identity" in row ? row.identity : undefined;
  const identityReference =
    typeof identity === "object" && identity !== null && "reference" in identity
      ? nonEmptyLabel((identity as { reference?: unknown }).reference)
      : undefined;
  const id =
    typeof identity === "object" && identity !== null && "id" in identity
      ? nonEmptyLabel((identity as { id?: unknown }).id)
      : undefined;
  const shownReference = reference ?? identityReference;
  const label =
    shownReference && id && shownReference !== id
      ? `${shownReference} · ${id}`
      : (shownReference ?? id ?? `row #${index + 1}`);
  const field = issues[0]?.path.map(String).join(".") || null;
  return { label, field };
}

function formatUnreadableTaskDiagnostic(
  unreadable: readonly UnreadableTaskSummary[],
): string | null {
  if (unreadable.length === 0) return null;
  const noun = unreadable.length === 1 ? "unreadable task row" : "unreadable task rows";
  const shown = unreadable
    .slice(0, MAX_UNREADABLE_TASK_DIAGNOSTICS)
    .map(({ label, field }) => (field ? `${label}: ${field}` : label));
  const extra = unreadable.length - shown.length;
  const list = extra > 0 ? [...shown, `+${extra} more`].join(", ") : shown.join(", ");
  return `Task list partial: ${unreadable.length} ${noun} (${list}).`;
}

type RustTaskListResult = {
  tasks: RustTask[];
  unreadable: UnreadableTaskSummary[];
  diagnostic: string | null;
};

// One row the board cannot read is dropped alone, so the list keeps its other tasks and reports a partial list.
const summaryList = z.array(z.unknown()).transform((rows): RustTaskListResult => {
  const tasks: RustTask[] = [];
  const unreadable: UnreadableTaskSummary[] = [];
  rows.forEach((row, index) => {
    const parsed = summary.safeParse(row);
    if (parsed.success) {
      tasks.push(parsed.data);
      return;
    }
    const entry = unreadableTaskSummary(row, index, parsed.error.issues);
    unreadable.push(entry);
    warnOnceUnreadable(warnedUnparsedTasks, entry.label, "Ignoring unreadable Rust board task");
  });
  return {
    tasks,
    unreadable,
    diagnostic: formatUnreadableTaskDiagnostic(unreadable),
  };
});
const applied = z.union([summary, z.object({ status: z.literal("pending"), version: revision })]);
const change = z.object({
  taskId: z.string(),
  version: revision,
  detailOnly: z.boolean().optional(),
});
type BoardRequest = Omit<RequestInit, "headers"> & {
  headers?: Record<string, string>;
};

export type RustPhase = z.infer<typeof phase>;
export type RustWait = z.infer<typeof waitReason>;
export type RustAnswerForm = NonNullable<z.infer<typeof next>["answerForm"]>;
export type RustQuestion = z.infer<typeof question>;
export type RustLifecycle = z.infer<typeof lifecycle>;
export type RustTask = z.infer<typeof summary>;
export type RustTaskDetail = z.infer<typeof detail>;
export type RustNext = z.infer<typeof next>;
export type RustHistoryPage = z.infer<typeof history>;
export type RustDependency = z.infer<typeof dependencyFact>;
export type RustTranscriptCard = z.infer<typeof transcriptCard>;
export type RustTranscriptOutcome = z.infer<typeof transcriptOutcome>;
export type RustCommand =
  | { move: RustPhase }
  | { move_work: { instruction: string } }
  | {
      done: {
        version: number;
        artifact: z.infer<typeof reportArtifact>;
        reason: string;
      };
    }
  | {
      answer: { work: string } | "retry" | "extend" | { accept: { head: string; reason: string } };
    }
  | { amend: string; briefVersion: number }
  | { recheck: number }
  | { set_dependencies: { version: number; depends_on: string[] } }
  | { promote: null }
  | { demote: null }
  | { hold: string }
  | { done: { reason: string } }
  | "cancel"
  | "release";

const taskPath = (id: string) => "/tasks/" + encodeURIComponent(id);

export function isRustHttpError(error: unknown, status: number): boolean {
  return error instanceof Error && "status" in error && error.status === status;
}

/** An engine refusal is an HTTP 4xx: it rejected the request, so nothing was written. */
export function isRustRefusal(error: unknown): boolean {
  return (
    error instanceof Error &&
    "status" in error &&
    typeof error.status === "number" &&
    error.status >= 400 &&
    error.status < 500
  );
}

export function createRustBoardTransport(fetcher: typeof fetch = fetch) {
  async function read<T>(schema: z.ZodType<T>, path: string, options?: BoardRequest): Promise<T> {
    const response = await requestRustBoard(path, options, fetcher);
    const body: unknown = await response.json().catch(() => null);
    if (!response.ok) {
      const refusal = z
        .object({
          error: z.union([z.string(), z.object({ message: z.string() })]),
        })
        .safeParse(body);
      const error = refusal.data?.error;
      const message =
        typeof error === "string"
          ? error
          : (error?.message ?? `Engine request failed (${response.status})`);
      throw Object.assign(new Error(message), { status: response.status });
    }
    const result = schema.safeParse(body);
    if (!result.success) throw new Error("The task engine returned an invalid response.");
    return result.data;
  }

  return {
    read,
    list: async (signal: AbortSignal): Promise<RustTask[]> =>
      (await read(summaryList, "/tasks", { signal })).tasks,
    listResult: (signal: AbortSignal): Promise<RustTaskListResult> =>
      read(summaryList, "/tasks", { signal }),
    detail: (id: string, signal: AbortSignal) => read(detail, taskPath(id), { signal }),
    next: (id: string, signal: AbortSignal) => read(next, taskPath(id) + "/next", { signal }),
    history: (id: string, before: number | undefined, signal: AbortSignal) => {
      const search = new URLSearchParams({ limit: String(historyPageSize) });
      if (before !== undefined) search.set("before", String(before));
      return read(history, taskPath(id) + "/history?" + search, { signal });
    },
    command: (id: string, command: RustCommand) =>
      read(applied, taskPath(id) + "/commands", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(command),
      }),
    events: (signal: AbortSignal) => requestRustBoard("/events", { signal }, fetcher),
  };
}

export function requestRustBoard(
  path: string,
  options?: BoardRequest,
  fetcher: typeof fetch = fetch,
) {
  return fetcher(api + path, {
    ...options,
    headers: { ...options?.headers, "x-nucleus-board": "1" },
  });
}

const transport = createRustBoardTransport();
const pushQuery = {
  staleTime: Infinity,
  retry: false,
  refetchOnWindowFocus: false,
  refetchOnReconnect: false,
};

export function rustProjectActivity(
  projects: readonly Project[],
  tasks: readonly RustTask[],
  leads: NonNullable<z.infer<typeof leadBoard.output>["activity"]>,
) {
  const items = activityItems();
  const byProject = new Map(projects.map((project) => [project.key, project.repositories]));
  const repositories = projects.flatMap((project) => project.repositories);
  for (const task of tasks) {
    const origin = task.identity.repository;
    const repo = repositories.find((candidate) => matchesRepository(candidate, origin, origin));
    const at = task.latestEventAtMs ?? task.stateSinceMs ?? task.lifecycle.admittedAtMs;
    items.add(`task:${task.identity.id}`, {
      at: at == null ? null : new Date(at).toISOString(),
      executing: EXECUTING_TASK_PHASES.includes(task.phase),
      repositories: repo ? [repo] : [],
    });
  }
  for (const lead of leads) {
    const key = `lead:${JSON.stringify([lead.project, lead.id])}`;
    items.add(key, {
      at: lead.at,
      executing: false,
      repositories: byProject.get(lead.project) ?? [],
    });
    for (const task of lead.taskIds) {
      const linked = `task:${task}`;
      items.join(key, linked);
    }
  }
  return projectActivityRows(projects, {
    items: [...items.components()].flatMap(([id, item]) =>
      item.at || item.executing ? [{ ...item, id, at: item.at ?? "" }] : [],
    ),
  });
}

/**
 * The project selector's open-task counts on the Rust engine: every task not done
 * or cancelled, keyed by the checkout of the repository it runs in.
 */
export function rustSelectorCounts(
  projects: readonly Project[],
  tasks: readonly RustTask[],
): Array<{ repoPath: string; count: number }> {
  const counts = new Map<string, number>();
  const repositories = projects.flatMap((project) => project.repositories);
  for (const task of tasks) {
    if (task.phase === "done" || task.phase === "cancelled") continue;
    const origin = task.identity.repository;
    const repo = repositories.find((candidate) => matchesRepository(candidate, origin, origin));
    if (repo?.path) counts.set(repo.path, (counts.get(repo.path) ?? 0) + 1);
  }
  return [...counts].map(([repoPath, count]) => ({ repoPath, count }));
}

export type RustBoardTransport = ReturnType<typeof createRustBoardTransport>;

export function useRustTasks(boardTransport: RustBoardTransport = transport) {
  const client = useQueryClient();
  const query = useQuery({
    ...pushQuery,
    queryKey: rustTaskListKey,
    queryFn: async ({ signal }) => {
      const result = await boardTransport.listResult(signal);
      if (!signal.aborted) client.setQueryData(rustTaskListDiagnosticKey, result.diagnostic);
      return result.tasks;
    },
  });
  const diagnostic = useQuery<string | null>({
    queryKey: rustTaskListDiagnosticKey,
    queryFn: () => null,
    enabled: false,
    initialData: null,
    staleTime: Infinity,
  });
  return {
    data: query.data,
    error: query.error,
    isLoading: query.isLoading,
    refetch: query.refetch,
    diagnostic: diagnostic.data,
  };
}

export function useRustDetail(id: string, showHistory: boolean) {
  const key = taskKey(id);
  const task = useQuery({
    ...pushQuery,
    queryKey: [...key, "detail"],
    queryFn: ({ signal }) => transport.detail(id, signal),
  });
  const next = useQuery({
    ...pushQuery,
    queryKey: [...key, "next"],
    queryFn: ({ signal }) => transport.next(id, signal),
  });
  const history = useInfiniteQuery({
    ...pushQuery,
    queryKey: [...key, "history"],
    enabled: showHistory,
    initialPageParam: undefined as number | undefined,
    queryFn: ({ pageParam, signal }) => transport.history(id, pageParam, signal),
    getNextPageParam: (page) =>
      page.length === historyPageSize ? page.at(-1)?.sequence : undefined,
  });
  return { task, next, history };
}

export const postRustCommand = transport.command;
export type RustInvalidation = (id?: string, detailOnly?: boolean) => void;

/** Activity and readiness notices can share the stored task revision. */
function rustInvalidationFromFrame(frame: LiveFrame, invalidate: RustInvalidation) {
  if (frame.event === "refresh") {
    invalidate();
  } else if (frame.event === "invalidate" && frame.data !== null) {
    try {
      const parsed = change.safeParse(JSON.parse(frame.data));
      if (parsed.success) invalidate(parsed.data.taskId, parsed.data.detailOnly);
    } catch {
      // Ignore malformed events. A subsequent refresh or invalidation recovers the view.
    }
  }
}

export function createRustInvalidator(client: QueryClient): RustInvalidation {
  const invalidate = createPushInvalidator(client);
  return (id, detailOnly) =>
    invalidate({
      queryKey: root,
      predicate: ({ queryKey }) =>
        id === undefined ||
        (queryKey[1] === "list" && !detailOnly) ||
        (queryKey[2] === id && (!detailOnly || queryKey[3] !== "history")),
    });
}

export function createPushInvalidator(client: QueryClient) {
  const waiting = new Set<string>();
  return (filters: QueryFilters) => {
    const queries = client.getQueryCache().findAll(filters);
    for (const query of queries) {
      if (waiting.has(query.queryHash)) continue;
      // Plans publish project results as they arrive. Restart their aggregate
      // read immediately, coalescing pushes while cancellation settles.
      if (query.queryKey[1] === "plans" && query.state.fetchStatus === "fetching") {
        waiting.add(query.queryHash);
        void client
          .cancelQueries({ queryKey: query.queryKey, exact: true }, { revert: false, silent: true })
          .then(() => {
            waiting.delete(query.queryHash);
            return client.invalidateQueries({
              queryKey: query.queryKey,
              exact: true,
            });
          });
        continue;
      }
      const refresh = () => {
        waiting.delete(query.queryHash);
        void client.invalidateQueries(
          { queryKey: query.queryKey, exact: true },
          { cancelRefetch: false },
        );
      };
      // A read already on the wire may finish with older data. Give it one
      // trailing read without cancelling in-flight reads on a busy board.
      if (query.state.fetchStatus === "fetching" && query.promise) {
        waiting.add(query.queryHash);
        void query.promise.then(refresh, refresh);
      } else {
        refresh();
      }
    }
  };
}

/**
 * Returns a function that confirms the pairing through the session endpoint.
 * One read runs at a time; transient failures retry until `signal` aborts, and
 * a 403 is a permanent refusal that stops here. An expired pairing (401) is
 * left to the stream, which reports it.
 */
export function createSessionConfirmer(
  refreshSession: () => Promise<boolean>,
  signal: AbortSignal,
  outcome: { confirmed: () => void; changed: () => void; refused: () => void },
  retryMs = 2000,
) {
  let retry: ReturnType<typeof setTimeout> | undefined;
  let reading = false;
  const stop = () => clearTimeout(retry);
  signal.addEventListener("abort", stop, { once: true });
  const confirm = () => {
    stop();
    if (reading || signal.aborted) return;
    reading = true;
    void refreshSession().then(
      (changed) => {
        reading = false;
        if (signal.aborted) return;
        if (changed) outcome.changed();
        else outcome.confirmed();
      },
      (error: unknown) => {
        reading = false;
        if (signal.aborted || isRustHttpError(error, 401)) return;
        if (isRustHttpError(error, 403)) outcome.refused();
        else retry = setTimeout(confirm, retryMs);
      },
    );
  };
  return confirm;
}

/**
 * "expired" (401) and "refused" (403) are permanent: the engine no longer
 * accepts this pairing, so the stream stops and the reader must pair again.
 */
export type RustConnectionState = "live" | "retrying" | "expired" | "refused";

export async function listenForRustChanges(
  invalidate: RustInvalidation,
  signal: AbortSignal,
  board?: {
    resync: () => void;
    settingsChanged: () => void;
    storageChanged: () => void;
    planningChanged: () => void;
    profileUsageChanged: () => void;
    decisionsChanged?: () => void;
    themeChanged?: () => void;
    catalogChanged?: () => void;
    connection: (state: RustConnectionState) => void;
  },
  boardTransport: RustBoardTransport = transport,
) {
  while (!signal.aborted) {
    const attempt = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const stopped = new Promise<never>((_, reject) => {
      attempt.signal.addEventListener("abort", () => reject(new Error("Stream stopped")), {
        once: true,
      });
    });
    // The race below settles first on a transport that ignores its signal, so
    // keep the rejection observed even when the attempt fails before racing it.
    stopped.catch(() => {});
    const stop = () => attempt.abort();
    const resetDeadline = () => {
      clearTimeout(timer);
      // Axum sends a keepalive every 15 seconds; allow two missed heartbeats.
      timer = setTimeout(stop, 45_000);
    };
    signal.addEventListener("abort", stop, { once: true });
    resetDeadline();
    try {
      const response = await Promise.race([boardTransport.events(attempt.signal), stopped]);
      if (response.status === 401 || response.status === 403) {
        board?.connection(response.status === 401 ? "expired" : "refused");
        return;
      }
      if (!response.ok || !response.body) throw new Error("Task activity stream unavailable");
      board?.connection("live");
      // An opened stream re-reads the session and theme itself, so a missed first
      // frame cannot leave the pairing unconfirmed and every reconnect refreshes.
      // The subscription's own opening marker is then already covered.
      board?.resync();
      board?.themeChanged?.();
      let opening = true;
      const reader = response.body.getReader();
      const decoder = new TextDecoder();
      let pending = "";
      // Abort settles the pending read by cancelling the stream once. Racing
      // every chunk against a shared rejecting promise retains one reaction on
      // that promise per chunk, which grows with the life of the stream.
      const cancelRead = () => void reader.cancel().catch(() => {});
      attempt.signal.addEventListener("abort", cancelRead, { once: true });
      try {
        while (!attempt.signal.aborted) {
          const { value, done } = await reader.read();
          if (done) break;
          const read = readLiveFrames(pending + decoder.decode(value, { stream: true }));
          pending = read.rest;
          if (read.frames.length) resetDeadline();
          for (const frame of read.frames) {
            const marker = opening && frame.event === "refresh";
            opening = false;
            if (marker) continue;
            if (frame.event === "refresh" && board) board.resync();
            else rustInvalidationFromFrame(frame, invalidate);
            if (frame.event === "settings") board?.settingsChanged();
            if (frame.event === "storage") board?.storageChanged();
            if (frame.event === "planning") board?.planningChanged();
            if (frame.event === "profile-usage") board?.profileUsageChanged();
            if (frame.event === "decisions") board?.decisionsChanged?.();
            if (frame.event === "theme" || frame.event === "refresh") board?.themeChanged?.();
            if (frame.event === "catalog") board?.catalogChanged?.();
          }
        }
      } finally {
        attempt.signal.removeEventListener("abort", cancelRead);
        cancelRead();
        reader.releaseLock();
      }
    } catch {
      // The engine emits refresh on every reconnect, including after a restart.
    } finally {
      clearTimeout(timer);
      signal.removeEventListener("abort", stop);
      attempt.abort();
    }
    if (signal.aborted) return;
    board?.connection("retrying");
    await new Promise<void>((resolve) => {
      const resume = () => {
        clearTimeout(timer);
        signal.removeEventListener("abort", resume);
        resolve();
      };
      const timer = setTimeout(resume, 3000);
      signal.addEventListener("abort", resume, { once: true });
    });
  }
}

const RUST_LIST_ORDER_EVENT = "nucleus:rust-list-order";

const rustListOrderDetail = z.object({
  view: z.string(),
  column: z
    .enum(["needs", "queue", "working", "review", "merging", "closing", "history"])
    .optional(),
  hideProject: z.boolean(),
  tasks: z.array(
    z.object({
      id: z.string(),
      version: revision,
      queuePriority: z.enum(["normal", "promoted"]),
    }),
  ),
});

type RustListOrderDetail = z.infer<typeof rustListOrderDetail>;

/** Emit a browser signal once a Rust task list commits its ordered visible rows. */
export function emitRustListOrder(detail: RustListOrderDetail): void {
  if (
    typeof window !== "undefined" &&
    typeof window.dispatchEvent === "function" &&
    typeof CustomEvent === "function"
  )
    window.dispatchEvent(new CustomEvent(RUST_LIST_ORDER_EVENT, { detail }));
}

export type RustExtraView = Extract<RustBoardView, "merging" | "history">;

export function groupRustTasks(
  tasks: readonly RustTask[],
  projects?: readonly Project[],
): Record<RustBoardView, RustTask[]> {
  const columns: Record<RustBoardView, RustTask[]> = {
    needs: [],
    queue: [],
    working: [],
    review: [],
    merging: [],
    closing: [],
    history: [],
  };
  for (const task of tasks) {
    const column = rustColumns[task.phase];
    if (task.attention === "attention") columns.needs.push(task);
    if (column !== "needs") columns[column].push(task);
    else if (task.attention !== "attention") columns.working.push(task);
  }
  for (const column of ["needs", "working", "review", "merging", "closing", "history"] as const)
    columns[column].sort((a, b) => compareRustTasksForColumn(a, b, column));
  columns.queue = sortRustQueueTasks(columns.queue, tasks, projects);
  return columns;
}

export const rustPhaseLabels: Record<RustPhase, string> = {
  queued: "Queued",
  working: "Working",
  report_ready: "Report ready",
  blocked: "Blocked",
  error: "Error",
  reviewing: "Reviewing",
  merging: "Merging",
  closing: "Closing",
  done: "Done",
  cancelled: "Cancelled",
};

/** Keep actionable guidance under the engine's state label. */
export function rustWaitDetail({
  wait,
  waitDetail,
  nextCheckAt,
}: Pick<RustTask, "wait" | "waitDetail" | "nextCheckAt">): string | null {
  if (waitDetail) {
    if (nextCheckAt === null) return waitDetail;
    const time = new Date(nextCheckAt).toLocaleTimeString([], {
      hour: "numeric",
      minute: "2-digit",
      second: "2-digit",
    });
    return `${waitDetail} Next check at ${time}.`;
  }
  switch (wait) {
    case "host_observation_blocked":
      return "Open the task thread to check.";
    case "preparing_stalled":
      return "The run stayed in T3 preparing past the startup bound and is recovering.";
    case "operator_declined":
      return "Move or cancel the task.";
    case "assignment_too_large":
      return "The assignment exceeds the T3 message limit.";
    default:
      return null;
  }
}

const repairPrompts: Record<z.infer<typeof repair>, string> = {
  pull_request_unavailable: "The pull request could not be confirmed.",
  workspace_head_mismatch: "The workspace differs from the pull request head.",
  revision_has_same_head: "The revision still has the previously reviewed head.",
  merge_blocked: "GitHub is blocking the merge.",
  merge_unconfirmed: "GitHub has not confirmed the merge.",
  merge_unanswered: "GitHub never answered the merge.",
  merge_receipt_contradicted:
    "GitHub returned a merge receipt, but the pull request still reads as open.",
};

export function rustQuestionText(question: RustQuestion): string {
  if ("dirty_review" in question) {
    const { paths, recovery } = question.dirty_review;
    return `Dirty review checkout. Preserve or clean the changes, then run ${recovery}.\n\n${paths}`;
  }
  if ("work" in question) return question.work.prompt;
  if ("retry" in question) return `The ${question.retry.role} could not finish. Try again?`;
  if ("batch_exceptions" in question) return question.batch_exceptions.prompt;
  if ("accept" in question) return "Accept the external merge?";
  if ("allowance" in question) return "The task needs more allowance before its next run.";
  return repairPrompts[question.repair];
}

export function rustTaskLabel(task: RustTask): string {
  return task.reference || task.identity.reference || task.identity.id;
}

/**
 * Nucleus#2031: card facts for dispatched leads, joined by task id from the loaded
 * task list. Null while the list is unavailable (loading or failed), so callers
 * retain dispatched cards instead of treating unknown facts as a finished task.
 */
export function rustTaskFactsById(
  tasks: readonly RustTask[] | undefined,
): Map<string, { reference: string; phaseLabel: string; finished: boolean }> | null {
  if (!tasks) return null;
  return new Map(
    tasks.map((task) => [
      task.identity.id,
      {
        reference: typeof task.number === "number" ? `#${task.number}` : rustTaskLabel(task),
        phaseLabel: rustPhaseLabels[task.phase],
        finished: task.phase === "done" || task.phase === "cancelled",
      },
    ]),
  );
}
