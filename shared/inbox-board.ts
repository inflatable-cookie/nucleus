import type { BoardLead } from "./schema/leads";
import type { Project } from "./schema/projects";
import type {
  PipelineBoard,
  PipelineCard,
  PipelineColumn,
} from "./pipeline-board";
import { pipelineBoard, triageKind } from "./pipeline-board";


/**
 * The inbox board (Tom, 2026-11-21): a menu, a list and a detail pane replace the
 * kanban columns. Each menu view reads the same one-card-once pipeline projection,
 * so a card's place is still decided by `pipelineColumn`; the inbox only groups the
 * columns under the operator's destinations. Leads and papercuts are separate
 * entries (Tom, 2026-11-21).
 */
export const inboxViews = [
  { id: "planning", label: "Planning", icon: "Map" },
  { id: "needs", label: "Needs you", icon: "TriangleAlert" },
  { id: "leads", label: "Leads", icon: "Lightbulb" },
  { id: "papercuts", label: "Papercuts", icon: "Scissors" },
  { id: "queue", label: "Queue", icon: "ListOrdered" },
  { id: "working", label: "Working", icon: "Hammer", column: "Working" },
  { id: "review", label: "In review", icon: "Eye", column: "Review" },
  { id: "closing", label: "Closing", icon: "Check", column: "Closing" },
] as const;
export type InboxView = (typeof inboxViews)[number]["id"];

export type InboxSection = { id: string; label: string; cards: PipelineCard[] };

export const triageStates = ["All", "Open", "Parked"] as const;
/**
 * The Rust board adds Closed: promoted and dropped items, read on their own so
 * the default list and the menu counts keep the open-plus-parked set.
 */
export const rustTriageStates = [...triageStates, "Closed"] as const;
export type TriageFilter = (typeof rustTriageStates)[number];

/** The original Triage order, narrowed to one record kind and parked state. */
export function triageCards(
  board: PipelineBoard,
  view: "leads" | "papercuts",
  filter: TriageFilter,
): PipelineCard[] {
  const kind = view === "leads" ? "lead" : "papercut";
  // Closed items are not board cards; the Rust list reads them separately.
  if (filter === "Closed") return [];
  return board.cards.Triage.filter(
    (card) =>
      card.kind === "lead" &&
      triageKind(card.value) === kind &&
      (filter === "All" ||
        Boolean(card.value.parked) === (filter === "Parked")),
  );
}

/** Menu counts use the same open-plus-parked set as each list's default view. */
export const leadsCards = (board: PipelineBoard) =>
  triageCards(board, "leads", "All");
export const papercutCards = (board: PipelineBoard) =>
  triageCards(board, "papercuts", "All");

/**
 * One project's open Leads and Papercuts (nucleus#1666, nucleus#1667): the same
 * projection, default set and order the lists read, with the project filter on
 * that project alone.
 */
export function projectTriageCards(
  projects: Project[],
  leads: readonly BoardLead[],
  project: string,
): { leads: BoardLead[]; papercuts: BoardLead[] } {
  const board = pipelineBoard({
    projects,
    selection: [project],
    leads,
    tasks: [],
  });
  const values = (cards: PipelineCard[]) =>
    cards.flatMap((card) => (card.kind === "lead" ? [card.value] : []));
  return {
    leads: values(leadsCards(board)),
    papercuts: values(papercutCards(board)),
  };
}

/**
 * When a Needs you card began to need the operator: a decision's ask, a drained
 * lane's escalation (or its drain start), a task's hold. A task summary carries no
 * general change time, so an attention task with no hold start sorts after the dated
 * cards (0). Milliseconds, so the sources sort together.
 */
export function needsActionAt(card: PipelineCard): number {
  const at =
    card.kind === "decision"
      ? card.value.createdAt
      : card.kind === "task" || card.kind === "raised"
        ? card.value.hold?.since
        : undefined;
  return Date.parse(at ?? "") || 0;
}

/** Needs you: decisions, Nucleus-raised holds, drained-lane prompts and attention tasks in one list, newest needing action first. */
export function needsCards(board: PipelineBoard): PipelineCard[] {
  return [...board.cards.Decisions, ...board.cards.Attention].sort(
    (a, b) => needsActionAt(b) - needsActionAt(a),
  );
}

/** The sections a menu view lists, in order. Planning has its own panes and lists none. */
export function inboxSections(
  board: PipelineBoard,
  view: InboxView,
  triageFilter: TriageFilter = "All",
): InboxSection[] {
  const column = (
    id: string,
    label: string,
    name: PipelineColumn,
  ): InboxSection => ({ id, label, cards: board.cards[name] });
  switch (view) {
    case "needs":
      return [{ id: "needs", label: "Needs you", cards: needsCards(board) }];
    case "leads":
      return [
        {
          id: "leads",
          label: "Leads",
          cards: triageCards(board, view, triageFilter),
        },
      ];
    case "papercuts":
      return [
        {
          id: "papercuts",
          label: "Papercuts",
          cards: triageCards(board, view, triageFilter),
        },
      ];
    case "queue":
      return [column("queued", "Queued", "Queued")];
    case "working":
      return [column("working", "Working", "Working")];
    case "review":
      return [column("review", "In review", "Review")];
    case "closing":
      return [column("closing", "Closing", "Closing")];
    case "planning":
      return [];
  }
}

/**
 * The menu counts. Queue adds the queued tasks the board holds back, so the count is
 * the real total, never the pages the list has read.
 */
export function inboxCounts(board: PipelineBoard, hiddenQueued = 0) {
  const n = (name: PipelineColumn) => board.cards[name].length;
  return {
    needs: needsCards(board).length,
    leads: leadsCards(board).length,
    papercuts: papercutCards(board).length,
    queue: n("Queued") + hiddenQueued,
    working: n("Working"),
    review: n("Review"),
    closing: n("Closing"),
  };
}

/**
 * The layout for a panel width: three panes when wide; menu and list with the
 * detail in a modal when medium; the menu as a drawer when narrow. A host that
 * reports a compact layout is never wide.
 */
export type InboxLayout = "wide" | "medium" | "narrow";
export const inboxWideMin = 1100;
export const inboxMediumMin = 720;
export function inboxLayout(width: number, hostCompact = false): InboxLayout {
  if (width > 0 && width < inboxMediumMin) return "narrow";
  if (hostCompact || (width > 0 && width < inboxWideMin)) return "medium";
  return "wide";
}
/** Pane widths: the menu and the list are fixed; the detail takes the rest. */
export const inboxMenuWidth = { wide: 220, medium: 200 } as const;
export const inboxListWidth = 420;
/** A Projects overview column (nucleus#1666). A narrow board shows one column at its own width. */
export const projectColumnWidth = 320;
