import React, { useEffect, useMemo, useRef, useState } from "react";
import { ScrollView, Text, View } from "react-native";
import { useQuery } from "@tanstack/react-query";
import * as api from "../../shared/board-contracts";
import {
  type DecisionView,
  type BoardLead,
  type LaneView,
  type UiQueueState,
} from "../../shared/board-contracts";
import {
  pipelineBoard,
  triageKind,
  triagePageSize,
  withDispatchedTask,
  type PipelineCard,
} from "../../shared/pipeline-board";
import {
  inboxCounts,
  inboxSections,
  triageCards,
  rustTriageStates,
  type TriageFilter,
} from "../../shared/inbox-board";
import { openScopeLanes } from "../../shared/project-scope";
import type { ProjectBadge } from "../../shared/t3/project-badge";
import { useRpc } from "../shell";
import { Button, DropdownSelect, muted, row, type Colors } from "../controls";
import { useTick } from "../use-tick";
import { relativeAge } from "../../shared/pipeline-board";
import { Badge } from "./badges";
import { BoardCard, BoardCardVariantContext, CardProject, DecisionCard } from "./cards";
import { TriageLeadCard } from "./triage-lead-card";
import { PageSentinel, pageLabel } from "./page-sentinel";
import { space, type as typeScale } from "../design";
import type { BoardView } from "./inbox-menu";
import { RustTaskProgress } from "../task/rust-progress";
import {
  compareRustTasks,
  compareRustTasksForColumn,
  emitRustListOrder,
  rustCardAgeAt,
  rustQuestionText,
  rustTaskColumn,
  rustTaskFactsById,
  rustTaskLabel,
  rustWaitDetail,
  type RustBoardView,
  type RustCommand,
  type RustTask,
} from "../web/rust-board";

type Project = UiQueueState["projects"][number];

/** The shell keeps triage filters and page state across views. */
export function usePipelineState() {
  const [triageTag, setTriageTag] = useState<string | null>(null);
  // Leads and papercuts load in pages of eight as the list approaches its end.
  const [triageShown, setTriageShown] = useState(triagePageSize);
  const [papercutShown, setPapercutShown] = useState(triagePageSize);
  return {
    triageTag,
    setTriageTag,
    triageShown,
    setTriageShown,
    papercutShown,
    setPapercutShown,
  };
}
type PipelineState = ReturnType<typeof usePipelineState>;

export type InboxBoardInput = {
  state: UiQueueState | undefined;
  projects?: UiQueueState["projects"];
  selection: string[];
  lanes?: LaneView[];
  boardLeads: readonly BoardLead[];
  decisions: DecisionView[] | undefined;
  triageTag: string | null;
  /** Nucleus#2031: the loaded task list dispatched cards join their live task from. */
  rustTasks?: readonly RustTask[];
};

/**
 * The one card-once projection the menu counts and the list read, derived only
 * when an input changes (a counter-only poll keeps these references). The Leads
 * tag filter applies to a copy, never to the memoised board.
 */
export function useInboxBoard({
  state,
  projects = state?.projects,
  selection,
  lanes = [],
  boardLeads,
  decisions,
  triageTag,
  rustTasks,
}: InboxBoardInput) {
  const selectionKey = selection.join("\n");
  // Nucleus#2031: dispatched cards join their live task here, so a finished task
  // leaves the lists and counts with the same projection that stamps the card.
  const dispatchedLeads = useMemo(() => {
    const facts = rustTaskFactsById(rustTasks);
    return boardLeads.flatMap((lead) => {
      const joined = withDispatchedTask(lead, facts);
      return joined ? [joined] : [];
    });
  }, [boardLeads, rustTasks]);
  const columns = useMemo(
    () =>
      pipelineBoard({
        projects: projects ?? [],
        selection,
        leads: dispatchedLeads,
        // Rust tasks are grouped separately; this projection owns planning cards.
        decisions: decisions ?? [],
      }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [projects, lanes, selectionKey, dispatchedLeads, decisions],
  );
  // The tag filter narrows Leads only: papercuts are their own list with no filter (Tom, 2026-11-21).
  const board = {
    counts: columns.counts,
    cards: {
      ...columns.cards,
      Triage: columns.cards.Triage.filter(
        (card) =>
          card.kind !== "lead" ||
          triageKind(card.value) === "papercut" ||
          !triageTag ||
          card.value.tags.includes(triageTag),
      ),
    },
  };
  const scopeLeads = triageCards(columns, "leads", "All").flatMap((card) =>
    card.kind === "lead" ? [card.value] : [],
  );
  // The tag filter lists only tags on leads in the current scope, with counts;
  // tags from other projects or briefed leads matched nothing (Tom, 2026-10-15).
  // A papercut-tagged lead is never in this list, so the reserved papercut tag is not offered.
  const tagCounts = new Map<string, number>();
  for (const lead of scopeLeads)
    for (const tag of lead.tags) tagCounts.set(tag, (tagCounts.get(tag) ?? 0) + 1);
  if (triageTag && !tagCounts.has(triageTag)) tagCounts.set(triageTag, 0);
  // Reserved tags lead under their display names; free-form tags follow alphabetically.
  const triageTagOptions = [
    { value: "", label: `All tags (${scopeLeads.length})` },
    ...[...tagCounts]
      .sort(
        ([a], [b]) =>
          Number(!api.RESERVED_LEAD_TAGS[a]) - Number(!api.RESERVED_LEAD_TAGS[b]) ||
          a.localeCompare(b),
      )
      .map(([tag, count]) => ({
        value: tag,
        label: `${api.RESERVED_LEAD_TAGS[tag] ?? tag} (${count})`,
        group: api.RESERVED_LEAD_TAGS[tag] ? "Reserved" : "Tags",
      })),
  ];
  // The open-lane count is not cards: every active lane a selected project
  // lists, counted once (nucleus#1546). The tag filter never narrows it,
  // like the rest of the menu counts.
  const planning = useMemo(
    () => openScopeLanes(projects ?? [], lanes ?? [], selection).length,
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [projects, lanes, selectionKey],
  );
  // The menu counts ignore the tag filter: it narrows the list, not the inbox. The list's
  // own header counts what it shows.
  const counts = useMemo(() => ({ ...inboxCounts(columns), planning }), [columns, planning]);
  const listCounts = triageTag ? { ...inboxCounts(board), planning } : counts;
  return { board, counts, listCounts, triageTagOptions };
}
type InboxBoard = ReturnType<typeof useInboxBoard>;

export type InboxListProps = {
  c: Colors;
  state: UiQueueState | undefined;
  stateError: unknown;
  inbox: InboxBoard;
  /** The selected project keys; empty shows every project. Closed rows follow it like the cards. */
  scope?: readonly string[];
  view: Exclude<BoardView, "planning" | "projects">;
  rust?: {
    tasks: RustTask[] | undefined;
    error: unknown;
    retry: () => void;
    selected: string | null;
    onSelect: (id: string) => void;
    project: (task: RustTask) => {
      name: string;
      key?: string;
      badge: ProjectBadge | null;
    };
    busy?: boolean;
    onCommand?: (id: string, command: RustCommand) => void;
  };
  /** Nucleus#2031: every loaded task, so Closed can leave live dispatched items to the default lists. */
  rustTasks?: readonly RustTask[];
  /** Nucleus#2031: a failed task-list read, retried from the Leads and Papercuts lists. */
  rustTasksError?: unknown;
  onRetryRustTasks?: () => void;
  leadsLoading: boolean;
  decisions: DecisionView[] | undefined;
  decisionsError?: unknown;
  projectForRepository: (repoPath: string, origin?: string | null) => Project | undefined;
  recordProject?: string;
  selectedLeadId: string | null;
  openPapercutId: string | null;
  openDecisionId: string | null;
  onSelectDecision: (id: string, project?: string) => void;
  onSelectLead: (id: string, lane: null, project?: string) => void;
  onSelectPapercut: (id: string, project?: string) => void;
  /** The list's view state the shell keeps across views (`usePipelineState`). */
  pipeline: PipelineState;
};

function rustBoardColumn(view: InboxListProps["view"]): RustBoardView | undefined {
  switch (view) {
    case "needs":
    case "queue":
    case "working":
    case "review":
    case "closing":
    case "merging":
    case "history":
      return view;
    default:
      return undefined;
  }
}

const viewTitles: Record<Exclude<BoardView, "planning" | "projects">, string> = {
  needs: "Needs you",
  leads: "Leads",
  papercuts: "Papercuts",
  queue: "Queue",
  working: "Working",
  review: "In review",
  merging: "Merging",
  closing: "Closing",
  history: "History",
};
/**
 * The inbox list (Tom, 2026-11-21): the open menu view's cards in one scrolling
 * list, each card drawn as a row. Every view is one list with no section headers.
 * A card's own content and actions are unchanged from the kanban board.
 */
export function InboxList({
  c,
  state,
  stateError,
  inbox,
  scope = [],
  view,
  rust,
  rustTasks,
  rustTasksError,
  onRetryRustTasks,
  leadsLoading,
  decisions,
  decisionsError,
  projectForRepository,
  recordProject,
  selectedLeadId,
  openPapercutId,
  openDecisionId,
  onSelectDecision,
  onSelectLead,
  onSelectPapercut,
  pipeline,
}: InboxListProps) {
  const { triageTag, setTriageTag, triageShown, setTriageShown, papercutShown, setPapercutShown } =
    pipeline;
  const { board, listCounts: counts, triageTagOptions } = inbox;
  const legacyView = view === "merging" || view === "history" ? null : view;
  const [triageFilters, setTriageFilters] = useState<Record<"leads" | "papercuts", TriageFilter>>({
    leads: "All",
    papercuts: "All",
  });
  const triageView = view === "leads" || view === "papercuts" ? view : null;
  const stateOptions = rustTriageStates;
  // Closed: promoted and dropped items, read apart from the board's cards.
  const closedFilter = triageView !== null && triageFilters[triageView] === "Closed";
  const readClosed = useRpc(api.itemClosed);
  const closedKind = view === "papercuts" ? "papercut" : "lead";
  const closedQuery = useQuery({
    queryKey: ["nucleus", "leads", "closed", closedKind],
    queryFn: () => readClosed({ kind: closedKind }),
    enabled: closedFilter,
  });
  const closedItems = useMemo(() => {
    const facts = rustTaskFactsById(rustTasks);
    return closedQuery.data?.filter((item) => {
      if (scope.length !== 0 && !scope.includes(item.projectKey)) return false;
      // Nucleus#2031: a promoted item reads as a dispatched card in the default
      // lists until a terminal phase is observed, so Closed keeps it only then.
      // Unknown facts (null, or a loaded list that does not carry the task yet)
      // are not evidence of completion: keep it out here too.
      if (item.state !== "promoted" || !item.taskId) return true;
      if (!facts) return false;
      const task = facts.get(item.taskId);
      return Boolean(task?.finished);
    });
  }, [closedQuery.data, scope, rustTasks]);
  const sections = legacyView
    ? inboxSections(board, legacyView, triageView ? triageFilters[triageView] : undefined)
    : [];
  const loadedPage = useRef({ view, count: triagePageSize });
  const isTriageList = triageView !== null;
  const shown = view === "papercuts" ? papercutShown : triageShown;
  const setShown = view === "papercuts" ? setPapercutShown : setTriageShown;
  const totalInList = sections.reduce((total, section) => total + section.cards.length, 0);
  useEffect(() => {
    loadedPage.current = { view, count: triagePageSize };
    setTriageShown(triagePageSize);
    setPapercutShown(triagePageSize);
  }, [view]);
  const loadNextPage = () => {
    const loaded = loadedPage.current;
    if (loaded.view !== view) {
      loadedPage.current = { view, count: triagePageSize };
    }
    const current = loadedPage.current;
    if (current.count >= totalInList) return;
    const next = Math.min(current.count + triagePageSize, totalInList);
    current.count = next;
    setShown(next);
  };
  const boardRead = state ? "loaded" : stateError ? "failed" : "loading";
  const renderCard = (card: PipelineCard) => {
    const projectKey =
      card.kind === "decision" || card.kind === "lead"
        ? (card.value.projectKey ?? undefined)
        : undefined;
    const key = JSON.stringify([card.kind, projectKey, card.id]);
    switch (card.kind) {
      case "decision": {
        const asking = card.value.askedBy.project;
        const project = asking && projectForRepository(asking.path, asking.origin);
        return (
          <DecisionCard
            key={key}
            decision={card.value}
            projectBadge={asking ? (state?.repositoryBadges?.[asking.path] ?? null) : null}
            projectLabel={project?.name}
            projectKey={project?.key}
            c={c}
            selected={openDecisionId === card.id && recordProject === projectKey}
            onPress={() => onSelectDecision(card.id, projectKey)}
          />
        );
      }
      case "lead":
        return (
          <TriageLeadCard
            key={key}
            lead={card.value}
            c={c}
            projectForRepository={projectForRepository}
            repositoryBadges={state?.repositoryBadges}
            selected={
              recordProject === projectKey &&
              (selectedLeadId === card.id || openPapercutId === card.id)
            }
            onSelectLead={(id) => onSelectLead(id, null, projectKey)}
            onSelectPapercut={(id) => onSelectPapercut(id, projectKey)}
            // The Leads and Papercuts views list one kind, so line 1 starts
            // with the project; mixed lists keep the kind word.
            showKindWord={view !== "leads" && view !== "papercuts"}
          />
        );
      default:
        return null;
    }
  };
  // Queue, Working, In review and Closing count Rust tasks only; the projection has no cards for them.
  const projectedCount =
    legacyView === "needs" || legacyView === "leads" || legacyView === "papercuts"
      ? counts[legacyView]
      : 0;
  const viewCount = isTriageList ? totalInList : projectedCount + (rust?.tasks?.length ?? 0);
  const title = viewTitles[view];
  const total = sections.reduce((sum, section) => sum + section.cards.length, 0);
  const readState =
    rust && !rust.tasks
      ? rust.error
        ? "failed"
        : "loading"
      : rust && view === "needs" && state && !decisions
        ? decisionsError
          ? "failed"
          : "loading"
        : legacyView
          ? boardRead
          : "loaded";
  const closedCount = closedItems?.length ?? 0;
  const countText = closedFilter
    ? closedItems
      ? `${closedCount} item${closedCount === 1 ? "" : "s"}`
      : closedQuery.error
        ? "Not loaded"
        : "Loading…"
    : readState === "loaded"
      ? `${viewCount} item${viewCount === 1 ? "" : "s"}`
      : readState === "failed"
        ? "Not loaded"
        : "Loading…";
  return (
    <View accessibilityLabel={`${title} list`} style={{ flex: 1, minHeight: 0 }}>
      <View
        style={{
          gap: space.sm,
          paddingHorizontal: space.md,
          paddingTop: space.md,
          paddingBottom: space.sm,
        }}
      >
        {/* The header row: the title, then the item count, then the Leads tag filter at the row's end. */}
        <View
          style={{
            ...row,
            flexWrap: "nowrap",
            justifyContent: "space-between",
            gap: space.sm,
          }}
        >
          <Text
            accessibilityRole="header"
            numberOfLines={1}
            style={{
              flexShrink: 1,
              color: c.foreground,
              fontSize: typeScale.section.fontSize,
              lineHeight: typeScale.section.lineHeight,
              fontWeight: "600",
            }}
          >
            {title}
          </Text>
          <View style={{ ...row, flexWrap: "nowrap", gap: space.sm, flexShrink: 0 }}>
            <Text style={{ ...muted(c), fontSize: typeScale.metadata.fontSize }}>{countText}</Text>
            {triageView && (
              <DropdownSelect
                compact
                c={c}
                label={
                  triageView === "leads" ? "Filter leads by state" : "Filter papercuts by state"
                }
                value={triageFilters[triageView]}
                options={stateOptions.map((state) => ({
                  value: state,
                  label: state,
                }))}
                onChange={(value) => {
                  const filter = stateOptions.find((state) => state === value);
                  if (!filter) return;
                  setTriageFilters((current) => ({
                    ...current,
                    [triageView]: filter,
                  }));
                  setShown(triagePageSize);
                  loadedPage.current = { view, count: triagePageSize };
                }}
                minWidth={80}
              />
            )}
            {view === "leads" && (
              <DropdownSelect
                compact
                c={c}
                label="Filter leads by tag"
                value={triageTag ?? ""}
                options={triageTagOptions}
                onChange={(value) => {
                  setTriageTag(value || null);
                  setTriageShown(triagePageSize);
                  loadedPage.current = { view: "leads", count: triagePageSize };
                }}
                minWidth={110}
              />
            )}
          </View>
        </View>
      </View>
      <ScrollView
        style={{ flex: 1, minHeight: 0 }}
        contentContainerStyle={{ paddingVertical: space.xs }}
      >
        <BoardCardVariantContext.Provider value="row">
          {rust && (
            <RustListRows key={view} view={view} column={rustBoardColumn(view)} rust={rust} c={c} />
          )}
          {closedFilter && (
            // Closed has no board cards (triageCards returns none), so these rows are the list.
            <View style={{ gap: space.xxs }}>
              {(closedItems ?? []).map((item) => {
                const word = item.kind === "papercut" ? "Papercut" : "Lead";
                const status =
                  item.state === "promoted"
                    ? { tone: "success" as const, state: "Promoted" }
                    : item.disposition === "completed"
                      ? {
                          tone: "success" as const,
                          state: "Dropped · completed",
                        }
                      : {
                          tone: "muted" as const,
                          state: "Dropped · deprecated",
                        };
                const selectedHere =
                  recordProject === item.projectKey &&
                  (item.kind === "papercut" ? openPapercutId : selectedLeadId) === item.id;
                return (
                  <BoardCard
                    key={`${item.projectKey}/${item.id}`}
                    c={c}
                    kind={item.kind}
                    label={`${word}: ${item.title}, Status: ${status.state}`}
                    title={item.title}
                    project={
                      <CardProject c={c} name={item.projectName} projectKey={item.projectKey} />
                    }
                    status={status}
                    age={item.atMs === null ? null : relativeAge(item.atMs)}
                    selected={selectedHere}
                    onPress={() =>
                      item.kind === "papercut"
                        ? onSelectPapercut(item.id, item.projectKey)
                        : onSelectLead(item.id, null, item.projectKey)
                    }
                  />
                );
              })}
              {closedQuery.error ? (
                <BoardCard
                  c={c}
                  selected={false}
                  title="Could not load closed items"
                  label="Retry loading closed items"
                  onPress={() => void closedQuery.refetch()}
                  status={{ state: "Retry", tone: "warning" }}
                />
              ) : null}
            </View>
          )}
          {isTriageList && rustTasksError ? (
            <BoardCard
              c={c}
              selected={false}
              title="Could not load engine tasks"
              label="Retry loading engine tasks"
              onPress={() => onRetryRustTasks?.()}
              status={{ state: "Retry", tone: "warning" }}
            />
          ) : null}
          {sections.map((section) => {
            const visible =
              isTriageList && section.cards.length > shown
                ? section.cards.slice(0, shown)
                : section.cards;
            return (
              <View key={section.id} style={{ gap: space.xxs }}>
                {visible.map(renderCard)}
              </View>
            );
          })}
          {isTriageList && (
            <PageSentinel
              c={c}
              more={shown < totalInList}
              page={shown}
              label={pageLabel(
                Math.min(triagePageSize, totalInList - shown),
                view === "papercuts" ? "papercut" : "lead",
              )}
              onMore={loadNextPage}
            />
          )}
        </BoardCardVariantContext.Provider>
        {/* A loading or failed read is never shown as empty (nucleus-ui finding 1). One list has one empty state. */}
        {closedFilter ? (
          closedItems && closedCount === 0 ? (
            <Text style={{ ...muted(c), textAlign: "center", padding: space.xl }}>
              Nothing here.
            </Text>
          ) : !closedItems && !closedQuery.error ? (
            <Text style={{ ...muted(c), textAlign: "center", padding: space.xl }}>Loading…</Text>
          ) : null
        ) : (
          ((!rust && boardRead !== "loaded") ||
            (readState === "loaded" && total === 0 && !rust?.tasks?.length)) && (
            <Text style={{ ...muted(c), textAlign: "center", padding: space.xl }}>
              {boardRead === "failed"
                ? "The board could not be read; see the error above."
                : boardRead === "loading" ||
                    ((view === "leads" || view === "papercuts") && leadsLoading)
                  ? "Loading…"
                  : view === "leads" && triageTag && triageCards(board, "leads", "All").length === 0
                    ? "No records carry this tag."
                    : "Nothing here."}
            </Text>
          )
        )}
      </ScrollView>
    </View>
  );
}

const rustPageSize = 25;

export function RustListRows({
  c,
  rust,
  view,
  column,
  hideProject = false,
}: {
  c: Colors;
  rust: NonNullable<InboxListProps["rust"]>;
  view: InboxListProps["view"];
  /** The Inbox passes one grouped board column; lane lists omit it and mix columns. */
  column?: RustBoardView;
  /** A project's own column (Projects overview) already names the project. */
  hideProject?: boolean;
}) {
  const [limit, setLimit] = useState(rustPageSize);
  const tasks =
    column === "queue"
      ? [...(rust.tasks ?? [])]
      : [...(rust.tasks ?? [])].sort(
          column ? (a, b) => compareRustTasksForColumn(a, b, column) : compareRustTasks,
        );
  const visible = tasks.slice(0, limit);
  const orderSignature =
    rust.tasks === undefined
      ? null
      : `${view}:${column ?? ""}:${hideProject ? "1" : "0"}:${visible
          .map((task) => `${task.identity.id}:${task.version}:${task.queuePriority ?? "normal"}`)
          .join(",")}`;
  const lastOrderSignature = useRef<string | null>(null);
  useEffect(() => {
    if (orderSignature === null || lastOrderSignature.current === orderSignature) return;
    lastOrderSignature.current = orderSignature;
    emitRustListOrder({
      view,
      column,
      hideProject,
      tasks: visible.map((task) => ({
        id: task.identity.id,
        version: task.version,
        queuePriority: task.queuePriority ?? "normal",
      })),
    });
  }, [orderSignature, view, column, hideProject, visible]);
  const remaining = tasks.length - limit;
  const ageAt = (task: RustTask) => rustCardAgeAt(task, column ?? rustTaskColumn(task));
  // Ages read the clock, as TypeScript cards do; a list without one does not tick.
  useTick(tasks.some((task) => ageAt(task) !== null) ? 30_000 : null);
  return (
    <>
      {visible.map((task) => {
        // The task number alone, as on TypeScript cards; the project shows beside it.
        const reference = task.number == null ? rustTaskLabel(task) : `#${task.number}`;
        const question = view === "needs" ? task.question : null;
        const title = question ? rustQuestionText(question) : task.title || reference;
        const detail = rustWaitDetail(task) ?? task.hold?.reason;
        const cardAgeAt = ageAt(task);
        const project = rust.project(task);
        const canPrioritize = task.phase === "queued" || task.wait === "capacity";
        const promoted = task.queuePriority === "promoted";
        return (
          <BoardCard
            key={task.identity.id}
            c={c}
            kind={question ? "decision" : "task"}
            title={title}
            label={title === reference ? title : `${reference}, ${title}`}
            meta={title === reference ? null : reference}
            project={
              hideProject ? undefined : (
                <CardProject
                  c={c}
                  name={project.name}
                  projectKey={project.key}
                  badge={project.badge}
                />
              )
            }
            status={{
              tone:
                task.phase === "done"
                  ? "success"
                  : task.hold || task.attention === "attention"
                    ? "warning"
                    : "muted",
              state: task.stateLabel,
              detail: question ? null : detail,
            }}
            age={cardAgeAt === null ? null : relativeAge(cardAgeAt)}
            flags={
              canPrioritize && promoted ? (
                <Badge label="Promoted" tone="accent" c={c} a11y="Promoted" />
              ) : undefined
            }
            actions={
              canPrioritize && rust.onCommand ? (
                <View style={{ ...row, gap: space.xs }}>
                  <Button
                    small
                    c={c}
                    disabled={rust.busy}
                    armedTestID={`rust-priority-${task.identity.id}-${promoted ? "demote" : "promote"}-armed`}
                    text={promoted ? "Demote" : "Promote"}
                    label={`${promoted ? "Demote" : "Promote"} ${reference}`}
                    onPress={() =>
                      rust.onCommand?.(
                        task.identity.id,
                        promoted ? { demote: null } : { promote: null },
                      )
                    }
                  />
                </View>
              ) : undefined
            }
            progress={<RustTaskProgress task={task} c={c} />}
            selected={rust.selected === task.identity.id}
            onPress={() => rust.onSelect(task.identity.id)}
          />
        );
      })}
      <PageSentinel
        c={c}
        more={remaining > 0}
        page={limit}
        label={pageLabel(Math.min(rustPageSize, remaining), "task")}
        onMore={() => setLimit((current) => current + rustPageSize)}
      />
      {Boolean(rust.error) && (
        <BoardCard
          c={c}
          selected={false}
          title="Could not load engine tasks"
          label="Retry loading engine tasks"
          onPress={rust.retry}
          status={{ state: "Retry", tone: "warning" }}
        />
      )}
      {!rust.tasks && !rust.error && (
        <Text style={{ ...muted(c), textAlign: "center", padding: space.md }}>
          Loading engine tasks…
        </Text>
      )}
    </>
  );
}
