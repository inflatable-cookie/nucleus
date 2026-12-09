import type { BoardLead, BoardLeadLink } from "./schema/leads";
import type { DecisionView } from "./schema/decisions";
import type { Project } from "./schema/projects";
import { effectiveSelection } from "./project-scope";
import type { TaskPhase } from "./task-state";

/** Spec 026 Board columns as of 87555f7: Attention sits before Queued so it is
 * visible without scrolling when the view opens. Spec 032 adds the Decisions
 * column ahead of Attention for agent decisions and Queue-raised prompts. */
export const pipelineColumns = [
  "Triage",
  "Decisions",
  "Attention",
  "Queued",
  "Working",
  "Review",
  "Closing",
] as const;
export type PipelineColumn = (typeof pipelineColumns)[number];
export type PipelineCard =
  | { kind: "lead"; id: string; lanes: string[]; value: BoardLead }
  | { kind: "decision"; id: string; lanes: string[]; value: DecisionView };

/** Spec 032: a decision card's age, coarse on purpose — the board never
 * re-renders on the minute, so the label avoids minutes-level precision. */
export function decisionAge(createdAt: string, now: number = Date.now()): string {
  return relativeAge(Date.parse(createdAt), now);
}

/** The same coarse age from epoch milliseconds, for records that carry numeric times. */
export function relativeAge(atMs: number, now: number = Date.now()): string {
  const minutes = Math.floor(Math.max(0, now - atMs) / 60_000);
  if (minutes < 1) return "just now";
  if (minutes < 60) return `${minutes}m ago`;
  if (minutes < 1440) return `${Math.floor(minutes / 60)}h ago`;
  return `${Math.floor(minutes / 1440)}d ago`;
}

/** The board's one set of columns: each card once, with per-column totals of the cards loaded. */
export type PipelineBoard = {
  counts: Record<PipelineColumn, number>;
  cards: Record<PipelineColumn, PipelineCard[]>;
};

/** Triage pages (Tom, 2026-11-07; 25 since 2026-11-22): a column shows one page of cards, then an "…and N more" card loads the next. */
export const triagePageSize = 25;
export function triagePage<T>(cards: T[], shown: number): { visible: T[]; hidden: number } {
  return {
    visible: cards.slice(0, shown),
    hidden: Math.max(0, cards.length - shown),
  };
}

/** A Triage card's kind: a lead tagged papercut is a papercut (Spec 024, Spec 026). */
export function triageKind(lead: Pick<BoardLead, "tags">): "papercut" | "lead" {
  return lead.tags.includes("papercut") ? "papercut" : "lead";
}

/**
 * A lead's or papercut's row status (nucleus#1515): a tone, the state in words and one
 * detail. A lead's next step comes from its current check first: approval needs a
 * passing check, and a failed recheck can keep an earlier approval, so a failed or
 * missing check is the state whatever the approval says. A papercut names its area.
 */
export type TriageStatus = {
  tone: "accent" | "success" | "warning" | "muted";
  state: string;
  detail: string | null;
};
/**
 * Nucleus#2031: whether a lead reads as dispatched. Live facts name the task; while
 * the task facts are unknown (list loading or failed) a promoted item with a task
 * id still reads dispatched, without naming a task it cannot verify.
 */
export function isDispatchedLead(lead: BoardLead): boolean {
  return (
    Boolean(lead.dispatchedTask) || (lead.state === "promoted" && Boolean(lead.promotedTaskId))
  );
}

export function triageStatus(lead: BoardLead): TriageStatus {
  // Nucleus#2031: a dispatched item names its live task instead of the Promoted state.
  if (lead.dispatchedTask)
    return {
      tone: "muted",
      state: `${lead.dispatchedTask.reference} · ${lead.dispatchedTask.phaseLabel}`,
      detail: null,
    };
  if (lead.state === "promoted")
    return isDispatchedLead(lead)
      ? { tone: "muted", state: "Promoted", detail: null }
      : { tone: "success", state: "Promoted", detail: null };
  // A parked card keeps its reason in the status hint and detail.
  if (lead.parked)
    return {
      tone: "muted",
      state: "Parked",
      detail: lead.parked.reason,
    };
  if (lead.recheck)
    return {
      tone: "accent",
      state: "Due for a recheck",
      detail: lead.recheck.reason,
    };
  if (triageKind(lead) === "papercut")
    return { tone: "muted", state: "Open", detail: lead.papercutArea };
  if (!lead.check) return { tone: "muted", state: "Unchecked", detail: "awaiting a check" };
  if (!lead.check.ok)
    return {
      tone: "warning",
      state: "Checks failed",
      detail: "brief needs revising",
    };
  return lead.approved
    ? { tone: "accent", state: "Approved", detail: "awaiting promotion" }
    : { tone: "accent", state: "Checked", detail: "awaiting approval" };
}

/** A task's card facts, joined by id from the board's task list (nucleus#2031). */
export type LiveTaskFacts = {
  reference: string;
  phaseLabel: string;
  finished: boolean;
};

/**
 * How long a promoted item whose task the board has not observed still reads as
 * dispatched. It covers the gap between a promotion and the task list carrying
 * the task; older unobserved items (the task list failed, or the task predates
 * this store) leave the lists, as promoted items did before nucleus#2031.
 */
export const UNOBSERVED_DISPATCH_MS = 10 * 60_000;

/**
 * Nucleus#2031: join a promoted lead's live task onto its card facts. A live
 * task stamps the card and an observed terminal phase drops it (null). A task
 * not observed (facts null while the list loads or fails, or missing from the
 * loaded list) keeps the lead unstamped only within UNOBSERVED_DISPATCH_MS of
 * its promotion.
 */
export function withDispatchedTask(
  lead: BoardLead,
  tasksById: ReadonlyMap<string, LiveTaskFacts> | null,
  now: number = Date.now(),
): BoardLead | null {
  if (!lead.promotedTaskId) return lead;
  const task = tasksById?.get(lead.promotedTaskId);
  if (!task) return recentlyPromoted(lead, now) ? lead : null;
  if (task.finished) return null;
  return { ...lead, dispatchedTask: { reference: task.reference, phaseLabel: task.phaseLabel } };
}

function recentlyPromoted(lead: BoardLead, now: number): boolean {
  const at = Date.parse(lead.updatedAt ?? lead.createdAt ?? "");
  return Number.isFinite(at) && now - at < UNOBSERVED_DISPATCH_MS;
}

/**
 * Operator order for Triage (Tom, 2026-11-07): checked leads awaiting approval first, then
 * other leads awaiting approval, then approved leads waiting on promotion, then papercuts.
 * The sort is stable, so the board's newest-first order holds within a rank.
 */
function triageRank(lead: BoardLead): number {
  // Nucleus#2031: dispatched items follow open and parked ones in each list.
  if (isDispatchedLead(lead)) return 4;
  if (triageKind(lead) === "papercut") return 3;
  if (lead.approved) return 2;
  return lead.check?.ok ? 0 : 1;
}
const byTriageRank = (a: PipelineCard, b: PipelineCard) =>
  (a.kind === "lead" ? triageRank(a.value) : 0) - (b.kind === "lead" ? triageRank(b.value) : 0);

/**
 * Spec 026 Board phase mapping as of 87555f7. Queued is `queued`; Working is
 * `dispatching`, `working` and `changes_requested` (revision, with its "changes
 * requested" chip); Attention is `blocked`, `error` and `needs_attention`;
 * Review is `awaiting_review` and `reviewing`; Closing is `verifying`,
 * `merging`, `syncing` and `closing`. Every task phase is listed so a new
 * phase cannot fall through silently.
 */
export function pipelinePhaseColumn(phase: TaskPhase): PipelineColumn {
  switch (phase) {
    case "queued":
      return "Queued";
    case "dispatching":
    case "working":
    case "changes_requested":
      return "Working";
    case "blocked":
    case "error":
    case "needs_attention":
      return "Attention";
    case "awaiting_review":
    case "report_ready":
    case "reviewing":
      return "Review";
    case "verifying":
    case "merging":
    case "syncing":
    case "closing":
      return "Closing";
    case "done":
    case "cancelled":
      return "Closing";
  }
}

/** Whether a task phase occupies the board's Attention column. */
export function phaseNeedsAttention(phase: TaskPhase): boolean {
  return pipelinePhaseColumn(phase) === "Attention";
}

export function pipelineColumn(card: PipelineCard): PipelineColumn {
  // Spec 032: the Decisions column holds agent decisions.
  return card.kind === "lead" ? "Triage" : "Decisions";
}

export type PipelineScope = {
  projects: Project[];
  selection: readonly string[];
  leads: readonly BoardLead[];
  /** Spec 032: open decisions; the caller filters by status. */
  decisions?: readonly DecisionView[];
  /** Promoted leads outside the card set, carried so an open decision they link keeps its lanes and scoping. */
  linkedLeads?: readonly BoardLeadLink[];
};

function collectPipelineCards(input: PipelineScope): PipelineCard[] {
  const { projects } = input;
  const selection = effectiveSelection(projects, input.selection);
  const all = !selection.length;
  const selected = projects.filter((item) => selection.includes(item.key));
  const inScope = (origin: string, path: string) =>
    all ||
    selected.some((item) =>
      item.repositories.some((repo) =>
        origin && repo.origin ? repo.origin === origin : Boolean(repo.path && repo.path === path),
      ),
    );
  const cards: PipelineCard[] = input.leads
    .filter(
      (lead) =>
        (lead.state === "open" ||
          // Nucleus#2031: a promoted item whose task has not finished stays as a dispatched card.
          isDispatchedLead(lead) ||
          lead.targets.some((target) => target.kind === "draft" || target.kind === "task")) &&
        lead.repositories.some(
          (repo) =>
            inScope(repo.origin, repo.path) &&
            !lead.targets.some(
              (target) =>
                target.repository === repo.origin &&
                (target.kind === "draft" || target.kind === "task"),
            ),
        ),
    )
    .map((value) => ({
      kind: "lead" as const,
      id: value.id,
      lanes: value.lanes,
      value,
    }));
  // Spec 032: open decisions join the board through their links. A decision's
  // lanes are the lanes of its linked leads and papercuts, so it surfaces
  // where its work lives; an unresolvable-link decision scopes by the asker's
  // project. A General decision follows every project filter even when its
  // linked work belongs elsewhere.
  if (input.decisions?.length) {
    const leadById = new Map(
      [...input.leads, ...(input.linkedLeads ?? [])].map((lead) => [lead.id, lead]),
    );
    for (const decision of input.decisions) {
      if (decision.status !== "open") continue;
      const lanes = new Set<string>();
      let linked = false,
        linkedInScope = false;
      for (const id of [...decision.links.leads, ...decision.links.papercuts]) {
        const lead = leadById.get(id);
        if (!lead) continue;
        linked = true;
        for (const lane of lead.lanes) lanes.add(lane);
        if (lead.repositories.some((repo) => inScope(repo.origin, repo.path))) linkedInScope = true;
      }
      if (
        decision.askedBy.project === null ||
        (linked
          ? linkedInScope
          : decision.askedBy.project
            ? inScope(decision.askedBy.project.origin, decision.askedBy.project.path)
            : true)
      )
        cards.push({
          kind: "decision",
          id: decision.id,
          lanes: [...lanes],
          value: decision,
        });
    }
  }
  return cards;
}

/**
 * The board (Tom, 2026-11-08: the swim-lane view is retired): one set of columns holding every
 * card in scope, each card once, whatever its lane count. Lane membership stays on the card.
 */
export function pipelineBoard(input: PipelineScope): PipelineBoard {
  const buckets: Record<PipelineColumn, PipelineCard[]> = {
    Triage: [],
    Decisions: [],
    Attention: [],
    Queued: [],
    Working: [],
    Review: [],
    Closing: [],
  };
  for (const card of collectPipelineCards(input)) buckets[pipelineColumn(card)].push(card);
  buckets.Triage.sort(byTriageRank);
  const counts: Record<PipelineColumn, number> = {
    Triage: buckets.Triage.length,
    Decisions: buckets.Decisions.length,
    Attention: buckets.Attention.length,
    Queued: buckets.Queued.length,
    Working: buckets.Working.length,
    Review: buckets.Review.length,
    Closing: buckets.Closing.length,
  };
  return { counts, cards: buckets };
}
