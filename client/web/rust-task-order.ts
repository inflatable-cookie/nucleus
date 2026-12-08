import type { Project } from "../../shared/board-contracts";
import { normalizeRepositoryOrigin } from "../../shared/lanes";
import { projectHasRepository } from "../../shared/project-scope";
import type { RustPhase, RustTask } from "./rust-board";

export type RustBoardView =
  | "needs"
  | "queue"
  | "working"
  | "review"
  | "merging"
  | "closing"
  | "history";

export const rustColumns = {
  queued: "queue",
  working: "working",
  report_ready: "review",
  blocked: "needs",
  error: "needs",
  reviewing: "review",
  merging: "merging",
  closing: "closing",
  done: "history",
  cancelled: "history",
} as const satisfies Record<RustPhase, RustBoardView>;

export function rustTaskColumn(task: RustTask): RustBoardView {
  if (task.attention === "attention") return "needs";
  return rustColumns[task.phase];
}

export function rustCardAgeAt(task: RustTask, column = rustTaskColumn(task)): number | null {
  const admitted = task.lifecycle.admittedAtMs;
  if (column === "needs") return task.stateSinceMs ?? admitted;
  if (column === "queue") return admitted;
  if (column === "history") return task.lifecycle.finishedAtMs ?? task.stateSinceMs ?? admitted;

  const stepKey =
    column === "working"
      ? "working"
      : column === "review"
        ? task.phase === "report_ready"
          ? "report_ready"
          : "review"
        : column === "merging"
          ? "merge"
          : "close";
  return task.lifecycle.steps.find((step) => step.key === stepKey)?.enteredAtMs ?? admitted;
}

function compareNumber(a: number | null, b: number | null, newestFirst = false): number {
  const left = a ?? (newestFirst ? -Infinity : Infinity);
  const right = b ?? (newestFirst ? -Infinity : Infinity);
  return newestFirst ? right - left : left - right;
}

function compareTaskNumber(a: RustTask, b: RustTask): number {
  const byNumber = (a.number ?? Infinity) - (b.number ?? Infinity);
  if (byNumber !== 0) return byNumber;
  return a.identity.id.localeCompare(b.identity.id);
}

function canStart(task: RustTask): boolean {
  return (
    task.phase === "queued" &&
    task.hold === null &&
    task.question === null &&
    task.wait !== "prerequisite" &&
    task.wait !== "question"
  );
}

const ACTIVE_IN_FLIGHT_PHASES: ReadonlySet<RustPhase> = new Set([
  "working",
  "reviewing",
  "merging",
]);

function queueProjectKey(task: RustTask, projects?: readonly Project[]): string {
  const repository = task.identity.repository;
  if (projects) {
    const matched = projects.find((project) =>
      projectHasRepository(project, repository, repository),
    );
    if (matched) return matched.key;
  }
  return normalizeRepositoryOrigin(repository) ?? repository.toLowerCase();
}

function compareQueueAdmission(a: RustTask, b: RustTask): number {
  return (
    compareNumber(a.lifecycle.admittedAtMs, b.lifecycle.admittedAtMs) || compareTaskNumber(a, b)
  );
}

/**
 * Order the Board's Queue column so startable tasks precede blocked/held ones
 * and promoted tasks precede normal ones, interleaving across projects by
 * active task count and round-robin rank while keeping per-project admission order.
 */
export function sortRustQueueTasks(
  queueTasks: readonly RustTask[],
  allTasks: readonly RustTask[] = queueTasks,
  projects?: readonly Project[],
): RustTask[] {
  const activeCounts = new Map<string, number>();
  for (const task of allTasks) {
    if (!ACTIVE_IN_FLIGHT_PHASES.has(task.phase)) continue;
    const key = queueProjectKey(task, projects);
    activeCounts.set(key, (activeCounts.get(key) ?? 0) + 1);
  }

  const buckets: [boolean, boolean][] = [
    [true, true],
    [true, false],
    [false, true],
    [false, false],
  ];
  const ordered: RustTask[] = [];
  for (const [startable, promoted] of buckets) {
    const byProject = new Map<string, RustTask[]>();
    for (const task of queueTasks) {
      if (canStart(task) !== startable || (task.queuePriority === "promoted") !== promoted) {
        continue;
      }
      const key = queueProjectKey(task, projects);
      const list = byProject.get(key);
      if (list) list.push(task);
      else byProject.set(key, [task]);
    }
    if (byProject.size === 0) continue;

    const orderedProjects = [...byProject.entries()].map(([key, list]) => {
      list.sort(compareQueueAdmission);
      return {
        key,
        active: activeCounts.get(key) ?? 0,
        tasks: list,
      };
    });
    orderedProjects.sort((a, b) => {
      const [firstA] = a.tasks;
      const [firstB] = b.tasks;
      const admission =
        firstA !== undefined && firstB !== undefined ? compareQueueAdmission(firstA, firstB) : 0;
      return a.active - b.active || admission || a.key.localeCompare(b.key);
    });
    const maxDepth = Math.max(...orderedProjects.map((entry) => entry.tasks.length));
    for (let rank = 0; rank < maxDepth; rank++) {
      for (const entry of orderedProjects) {
        if (rank < entry.tasks.length) {
          const task = entry.tasks[rank];
          if (task !== undefined) ordered.push(task);
        }
      }
    }
  }
  return ordered;
}

export function compareRustTasksForColumn(a: RustTask, b: RustTask, column: RustBoardView): number {
  if (column === "queue") {
    const startability = Number(!canStart(a)) - Number(!canStart(b));
    if (startability !== 0) return startability;
    const priority =
      Number(b.queuePriority === "promoted") - Number(a.queuePriority === "promoted");
    if (priority !== 0) return priority;
    const admission = compareNumber(a.lifecycle.admittedAtMs, b.lifecycle.admittedAtMs);
    if (admission !== 0) return admission;
  } else {
    const age = compareNumber(
      rustCardAgeAt(a, column),
      rustCardAgeAt(b, column),
      column === "history",
    );
    if (age !== 0) return age;
  }
  return compareTaskNumber(a, b);
}

const columnOrder: RustBoardView[] = [
  "needs",
  "queue",
  "working",
  "review",
  "merging",
  "closing",
  "history",
];

export function compareRustTasks(a: RustTask, b: RustTask): number {
  const aColumn = rustTaskColumn(a);
  const bColumn = rustTaskColumn(b);
  const byColumn = columnOrder.indexOf(aColumn) - columnOrder.indexOf(bColumn);
  return byColumn || compareRustTasksForColumn(a, b, aColumn);
}
