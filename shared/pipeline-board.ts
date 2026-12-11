import type { BoardLead } from "./schema/leads";
import type { DecisionView } from "./schema/decisions";
import type { Project } from "./schema/projects";
import { effectiveSelection } from "./project-scope";

/** The projection's columns. Triage holds leads and papercuts; Decisions holds agent
 * decisions. Task columns come from the Rust task list, never from this projection. */
const pipelineColumns = ["Triage", "Decisions"] as const;
type PipelineColumn = (typeof pipelineColumns)[number];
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

/** A Triage card's kind: a lead tagged papercut is a papercut (Spec 024, Spec 026). */
export function triageKind(lead: Pick<BoardLead, "tags">): "papercut" | "lead" {
  return lead.tags.includes("papercut") ? "papercut" : "lead";
}

/**
 * A lead's or papercut's row status (nucleus#1515): a tone, the state in words and one
 * detail. An open lead or papercut reads plainly as Open (nucleus#2033); a parked item names
 * its reason and a live dispatched task names its task.
 */
type TriageStatus = {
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
  return { tone: "muted", state: "Open", detail: null };
}

/** A task's card facts, joined by id from the board's task list (nucleus#2031). */
export type LiveTaskFacts = {
  reference: string;
  phaseLabel: string;
  finished: boolean;
};

/**
 * How long a promoted item whose task is absent from a loaded task list still
 * reads as dispatched. It covers the gap between a promotion and the task list
 * carrying the task; older absent items (the task predates this store) leave the
 * lists, as promoted items did before nucleus#2031.
 */
const UNOBSERVED_DISPATCH_MS = 10 * 60_000;

/**
 * Join a promoted item's task facts. A null list means the list is unavailable
 * (loading or failed with nothing kept): the card stays neutral until the task
 * can be read. A loaded map carrying the task stamps a live card and drops it
 * on an observed terminal phase. A loaded map missing the task keeps the card
 * only within UNOBSERVED_DISPATCH_MS of its promotion, the gap before the list
 * carries a new task, and otherwise drops it.
 */
export function withDispatchedTask(
  lead: BoardLead,
  tasksById: ReadonlyMap<string, LiveTaskFacts> | null,
  now: number = Date.now(),
): BoardLead | null {
  if (!lead.promotedTaskId) return lead;
  if (tasksById === null) return { ...lead, dispatchedTask: null };
  const task = tasksById.get(lead.promotedTaskId);
  if (!task) return recentlyPromoted(lead, now) ? lead : null;
  if (task.finished) return null;
  return { ...lead, dispatchedTask: { reference: task.reference, phaseLabel: task.phaseLabel } };
}

function recentlyPromoted(lead: BoardLead, now: number): boolean {
  const at = Date.parse(lead.updatedAt ?? lead.createdAt ?? "");
  return Number.isFinite(at) && now - at < UNOBSERVED_DISPATCH_MS;
}

/**
 * Operator order for Triage (Tom, 2026-11-07): leads first, then papercuts. Dispatched
 * items follow both (nucleus#2031). The sort is stable, so the board's newest-first order
 * holds within a rank.
 */
function triageRank(lead: BoardLead): number {
  if (isDispatchedLead(lead)) return 2;
  if (triageKind(lead) === "papercut") return 1;
  return 0;
}
const byTriageRank = (a: PipelineCard, b: PipelineCard) =>
  (a.kind === "lead" ? triageRank(a.value) : 0) - (b.kind === "lead" ? triageRank(b.value) : 0);

function pipelineColumn(card: PipelineCard): PipelineColumn {
  // Spec 032: the Decisions column holds agent decisions.
  return card.kind === "lead" ? "Triage" : "Decisions";
}

type PipelineScope = {
  projects: Project[];
  selection: readonly string[];
  leads: readonly BoardLead[];
  /** Spec 032: open decisions; the caller filters by status. */
  decisions?: readonly DecisionView[];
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
  const leadInScope = (lead: BoardLead) =>
    all ||
    (lead.projectKey !== undefined
      ? selection.includes(lead.projectKey)
      : lead.repositories.some((repo) => inScope(repo.origin, repo.path)));
  const cards: PipelineCard[] = input.leads
    .filter(
      (lead) =>
        (lead.state === "open" ||
          // Nucleus#2031: a promoted item whose task has not finished stays as a dispatched card.
          isDispatchedLead(lead)) &&
        leadInScope(lead),
    )
    .map((value) => ({
      kind: "lead" as const,
      id: value.id,
      lanes: value.lanes,
      value,
    }));
  // Linked work supplies lanes. Native decisions scope by their project key;
  // older decisions scope by links, then the asker's repository. General
  // decisions without a key follow every filter.
  if (input.decisions?.length) {
    const leadById = new Map(input.leads.map((lead) => [lead.id, lead]));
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
        if (leadInScope(lead)) linkedInScope = true;
      }
      if (
        decision.projectKey !== null
          ? all || selection.includes(decision.projectKey)
          : decision.askedBy.project === null ||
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
  const buckets: Record<PipelineColumn, PipelineCard[]> = { Triage: [], Decisions: [] };
  for (const card of collectPipelineCards(input)) buckets[pipelineColumn(card)].push(card);
  buckets.Triage.sort(byTriageRank);
  const counts: Record<PipelineColumn, number> = {
    Triage: buckets.Triage.length,
    Decisions: buckets.Decisions.length,
  };
  return { counts, cards: buckets };
}
