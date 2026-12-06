import { PeerTargets } from "../lane-sequence";
import React, { useEffect, useRef, useState } from "react";
import { MilestoneGroup } from "../milestone-group";
import { Pressable, ScrollView, Text, View } from "react-native";
import type {
  BoardLead,
  LeadListFacts,
  Project,
  ProjectPlanWithMilestones,
  LaneView,
  TaskSummary,
} from "../../shared/contracts";
import { sequenceProgress } from "../../shared/lane-sequence";
import { roadmapView, type RoadmapStep } from "../../shared/planning-tab";
import {
  PLAN_HORIZONS,
  horizonTitle,
  laneAttention,
} from "../../shared/planning-read";
import type { ProjectActivity } from "../../shared/project-activity";
import {
  projectHasRepository,
  projectSelectorRows,
} from "../../shared/project-scope";
import {
  inboxViews,
  projectColumnWidth,
  projectTriageCards,
  type InboxView,
} from "../../shared/inbox-board";
import type { ProjectBadge } from "../../shared/t3/project-badge";
import {
  SurfacePress,
  muted,
  noOutline,
  popover,
  type Colors,
} from "../controls";
import { Popover } from "../popover";
import { Icon } from "../shell";
import { localStore, type ScopeStorage } from "../project-scope-controls";
import { useFocusVisible } from "../focus-modality";
import {
  cardTitleColor,
  pillWash,
  cardRow,
  radius,
  roles,
  space,
  toneSurface,
  type as typeScale,
} from "../design";
import {
  compareRustTasks,
  groupRustTasks,
  rustTaskColumn,
  type RustBoardView,
  type RustTask,
} from "../web/rust-board";
import { CardProject } from "./cards";
import { StatusLine } from "./cards";
import { RustListRows, type InboxListProps } from "./inbox-list";
import { TriageLeadCard } from "./triage-lead-card";

/** A column's tabs (nucleus#1667), in header order. Active is the default. */
/** Tab order in each column header. Active sits last but is the default (Tom, 2026-11-28). */
export const projectColumnTabs = [
  "leads",
  "papercuts",
  "queue",
  "active",
] as const;
export type ProjectColumnTab = (typeof projectColumnTabs)[number] | "plan";

/** Active stages, in the order a column lists them: queued and finished tasks stay out. */
const activeStages: readonly RustBoardView[] = [
  "needs",
  "working",
  "review",
  "merging",
  "closing",
];

/** The project selector's inputs. The overview orders its columns with the same call. */
export type ProjectSelectorInputs = {
  tasks: TaskSummary[];
  leads: readonly LeadListFacts[];
  queuedCounts: readonly { repoPath: string; count: number }[];
  projectActivity: readonly ProjectActivity[];
};

export type ProjectOverviewColumn = {
  project: Project;
  plan: ProjectPlanWithMilestones | undefined;
  plansLoaded: boolean;
  lanes: LaneView[];
  /** Active tasks in stage order; undefined until the task list loads. */
  active: RustTask[] | undefined;
  /** Open leads and open papercuts in each list's default order; undefined until the lead read loads. */
  leads: BoardLead[] | undefined;
  papercuts: BoardLead[] | undefined;
  /** Queued tasks in queue order; undefined until the task list loads. */
  queue: RustTask[] | undefined;
};

/**
 * One column per project (nucleus#1666), in the header project select's order.
 * The board state holds only non-archived projects. Each tab's cards are the
 * same set and order as the board list it mirrors, filtered to this project.
 */
export function projectOverviewColumns({
  projects,
  selector,
  leads,
  tasks,
  plans,
  nowMs = Date.now(),
}: {
  projects: Project[];
  selector: ProjectSelectorInputs;
  leads: readonly BoardLead[] | undefined;
  tasks: readonly RustTask[] | undefined;
  plans?: readonly (ProjectPlanWithMilestones & { laneViews?: LaneView[] })[];
  nowMs?: number;
}): ProjectOverviewColumn[] {
  const byKey = new Map(projects.map((project) => [project.key, project]));
  const order = projectSelectorRows(
    projects,
    [],
    "",
    selector.tasks,
    selector.leads,
    selector.queuedCounts,
    selector.projectActivity,
    nowMs,
  );
  return order.flatMap(({ key }) => {
    const project = byKey.get(key);
    if (!project) return [];
    const triage = leads && projectTriageCards(projects, leads, key);
    const own = tasks?.filter(({ identity }) =>
      projectHasRepository(project, identity.repository, identity.repository),
    );
    const plan = plans?.find((item) => item.project === key);
    const column = {
      project,
      plan,
      plansLoaded: plans !== undefined,
      lanes: plan?.laneViews ?? [],
      active: own
        ?.filter((task) => activeStages.includes(rustTaskColumn(task)))
        .sort(compareRustTasks),
      leads: triage?.leads,
      papercuts: triage?.papercuts,
      queue: own && groupRustTasks(own, [project]).queue,
    };
    const empty =
      column.active?.length === 0 &&
      column.leads?.length === 0 &&
      column.papercuts?.length === 0 &&
      column.queue?.length === 0 &&
      plans !== undefined &&
      (plan?.entries.length ?? 0) === 0 &&
      !(plan?.milestones ?? []).some((item) => item.status !== "settled" && item.status !== "cancelled");
    return empty ? [] : [column];
  });
}

type RustRows = Omit<NonNullable<InboxListProps["rust"]>, "tasks">;

/** How lead and papercut cards open their detail and show the open one. */
export type ProjectItemRows = {
  /** The open lead or papercut and its project, to mark its card. */
  selected: { id: string; project?: string } | null;
  repositoryBadges?: Readonly<Record<string, ProjectBadge>>;
  onSelectLead: (id: string, project: string) => void;
  onSelectPapercut: (id: string, project: string) => void;
};

const tabStorageKey = (project: string) =>
  `nucleus.projects-overview.tab.${project}`;

/** A column's stored tab; Active when storage is missing, unreadable or holds something else. */
export function readColumnTab(
  storage: () => ScopeStorage | undefined,
  project: string,
): ProjectColumnTab {
  try {
    const value = storage()?.getItem(tabStorageKey(project));
    return value === "plan"
      ? "plan"
      : (projectColumnTabs.find((tab) => tab === value) ?? "active");
  } catch {
    return "active";
  }
}

function writeColumnTab(
  storage: () => ScopeStorage | undefined,
  project: string,
  tab: ProjectColumnTab,
) {
  try {
    storage()?.setItem(tabStorageKey(project), tab);
  } catch {
    // The tab still works for this visit; it is not remembered.
  }
}

/**
 * The Projects overview (nucleus#1666): a horizontally scrolling board with a
 * fixed-width column per project. Each column pins its header card and scrolls
 * its cards on its own. The header's four counts are the column's tabs
 * (nucleus#1667): Active, Leads, Papercuts and Queue, each remembered per
 * project in browser storage. A narrow board shows one column at a time.
 */
export function ProjectsOverview({
  c,
  columns,
  narrowWidth,
  badge,
  rust,
  items,
  lanes,
  storage = localStore,
}: {
  c: Colors;
  columns: ProjectOverviewColumn[] | undefined;
  /** On a narrow board, the board's width: one column fills it and the board pages by column. */
  narrowWidth: number | null;
  badge: (projectKey: string) => ProjectBadge | null;
  rust: RustRows;
  items: ProjectItemRows;
  lanes: {
    selected: { key: string; project: string } | null;
    onSelect: (key: string, project: string) => void;
  };
  storage?: () => ScopeStorage | undefined;
}) {
  const narrow = Boolean(narrowWidth);
  const columnWidth = narrowWidth || projectColumnWidth;
  const gap = narrow ? 0 : space.sm;
  return (
    <View
      accessibilityLabel="Projects overview"
      style={{
        flex: 1,
        minWidth: 0,
        minHeight: 0,
        backgroundColor: roles(c).canvas,
      }}
    >
      {!columns ? (
        <Text style={{ ...muted(c), padding: space.md }}>
          Loading projects…
        </Text>
      ) : columns.length === 0 ? (
        <Text style={{ ...muted(c), padding: space.md }}>Nothing to show.</Text>
      ) : (
        <ScrollView
          horizontal
          style={{ flex: 1, minHeight: 0 }}
          contentContainerStyle={{
            gap,
            padding: narrow ? 0 : space.sm,
            alignItems: "stretch",
            minHeight: "100%",
          }}
        >
          {columns.map((column) => (
            <ProjectColumn
              key={column.project.key}
              c={c}
              column={column}
              width={columnWidth}
              inset={narrow ? space.sm : 0}
              badge={badge(column.project.key)}
              rust={rust}
              items={items}
              lanes={lanes}
              storage={storage}
            />
          ))}
        </ScrollView>
      )}
    </View>
  );
}

const tabLabels: Record<ProjectColumnTab, string> = {
  active: "Active",
  leads: "Leads",
  papercuts: "Papercuts",
  queue: "Queue",
  plan: "Plan",
};

const tabInboxViews = {
  plan: "planning",
  leads: "leads",
  papercuts: "papercuts",
  queue: "queue",
  active: "working",
} satisfies Record<ProjectColumnTab, InboxView>;

const tabIcon = (tab: ProjectColumnTab) =>
  inboxViews.find(({ id }) => id === tabInboxViews[tab])?.icon;

const emptyText: Record<ProjectColumnTab, string> = {
  active: "No active tasks",
  leads: "No open leads",
  papercuts: "No open papercuts",
  queue: "Nothing queued",
  plan: "No planned lanes",
};

function ProjectColumn({
  c,
  column,
  width,
  inset,
  badge,
  rust,
  items,
  lanes,
  storage,
}: {
  c: Colors;
  column: ProjectOverviewColumn;
  width: number;
  inset: number;
  badge: ProjectBadge | null;
  rust: RustRows;
  items: ProjectItemRows;
  lanes: {
    selected: { key: string; project: string } | null;
    onSelect: (key: string, project: string) => void;
  };
  storage: () => ScopeStorage | undefined;
}) {
  const { project } = column;
  const [tab, setTab] = useState<ProjectColumnTab>(() =>
    readColumnTab(storage, project.key),
  );
  useEffect(
    () => writeColumnTab(storage, project.key, tab),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [project.key, tab],
  );
  const tasks = tab === "active" || tab === "queue" ? column[tab] : null;
  const triage = tab === "leads" || tab === "papercuts" ? column[tab] : null;
  const cards = tasks ?? triage;
  const empty = cards !== undefined && cards?.length === 0;
  return (
    <View
      accessibilityLabel={`${project.name} column`}
      style={{ width, minHeight: 0, gap: space.xs, padding: inset }}
    >
      <ProjectHeaderCard
        c={c}
        column={column}
        badge={badge}
        tab={tab}
        onTab={setTab}
      />
      <ScrollView
        accessibilityLabel={`${project.name} ${tabLabels[tab].toLowerCase()}`}
        style={{ flex: 1, minHeight: 0 }}
        contentContainerStyle={{ gap: space.xs, paddingBottom: space.sm }}
      >
        {tab === "plan" ? (
          <ProjectPlanRows c={c} column={column} selection={lanes} />
        ) : empty ? (
          <Text style={{ ...muted(c), textAlign: "center", padding: space.md }}>
            {emptyText[tab]}
          </Text>
        ) : tasks !== null ? (
          <RustListRows
            key={tab}
            c={c}
            view={tab === "queue" ? "queue" : "working"}
            column={tab === "queue" ? "queue" : undefined}
            rust={{ ...rust, tasks }}
            hideProject
          />
        ) : triage ? (
          triage.map((lead) => (
            <TriageLeadCard
              key={lead.id}
              lead={lead}
              c={c}
              repositoryBadges={items.repositoryBadges}
              selected={
                items.selected?.id === lead.id &&
                items.selected.project === project.key
              }
              onSelectLead={(id) => items.onSelectLead(id, project.key)}
              onSelectPapercut={(id) => items.onSelectPapercut(id, project.key)}
              showKindWord={false}
              hideProject
            />
          ))
        ) : (
          <Text style={{ ...muted(c), textAlign: "center", padding: space.md }}>
            Loading…
          </Text>
        )}
      </ScrollView>
    </View>
  );
}

function ProjectHeaderCard({
  c,
  column,
  badge,
  tab,
  onTab,
}: {
  c: Colors;
  column: ProjectOverviewColumn;
  badge: ProjectBadge | null;
  tab: ProjectColumnTab;
  onTab: (tab: ProjectColumnTab) => void;
}) {
  const { project } = column;
  const r = roles(c);
  return (
    <View
      accessibilityRole="tablist"
      accessibilityLabel={`${project.name} overview`}
      style={{
        gap: space.xs,
        padding: space.sm,
        borderRadius: radius.card,
        backgroundColor: r.section,
      }}
    >
      <View
        style={{
          flexDirection: "row",
          alignItems: "center",
          gap: space.xxs,
          minWidth: 0,
        }}
      >
        <View
          style={{
            flex: 1,
            minWidth: 0,
            flexDirection: "row",
            alignItems: "center",
            gap: space.xxs,
          }}
        >
          <CardProject
            c={c}
            name={project.name}
            projectKey={project.key}
            badge={badge}
          />
        </View>
        <PlanTab
          c={c}
          project={project}
          selected={tab === "plan"}
          onPress={() => onTab("plan")}
        />
      </View>
      <View
        accessibilityLabel={`${project.name} tabs`}
        style={{ flexDirection: "row", alignItems: "stretch", gap: space.xs }}
      >
        {projectColumnTabs.map((id) => (
          <CountTab
            key={id}
            c={c}
            project={project}
            tab={id}
            label={tabLabels[id]}
            value={column[id]?.length ?? null}
            selected={tab === id}
            onPress={() => onTab(id)}
          />
        ))}
      </View>
    </View>
  );
}

function ProjectTabTooltip({
  c,
  anchor,
  label,
  open,
}: {
  c: Colors;
  anchor: React.RefObject<View | null>;
  label: string;
  open: boolean;
}) {
  if (!open) return null;
  return (
    <Popover anchor={anchor} pointerEvents="none" maxWidth={280}>
      <View
        role="tooltip"
        style={{
          ...popover(c),
          paddingHorizontal: space.xs,
          paddingVertical: space.xxs,
          borderRadius: radius.control,
        }}
      >
        <Text style={{ ...typeScale.metadata, color: roles(c).foreground }}>
          {label}
        </Text>
      </View>
    </Popover>
  );
}

/** A count and its icon: one tab that shows that type's cards in the column. */
function CountTab({
  c,
  project,
  tab,
  label,
  value,
  selected,
  onPress,
}: {
  c: Colors;
  project: Project;
  tab: ProjectColumnTab;
  label: string;
  value: number | null;
  selected: boolean;
  onPress: () => void;
}) {
  const [hovered, setHovered] = useState(false);
  const focus = useFocusVisible();
  const anchor = useRef<View | null>(null);
  const highlighted = hovered || focus.visible;
  const color =
    selected || highlighted
      ? c.foreground
      : value === 0
        ? c.foregroundMuted
        : cardTitleColor(c, false);
  const icon = tabIcon(tab);
  return (
    <Pressable
      ref={anchor}
      accessibilityRole="tab"
      accessibilityState={{ selected }}
      aria-selected={selected}
      accessibilityLabel={
        value === null
          ? `${label} in ${project.name}`
          : `${value} ${label} in ${project.name}`
      }
      onPress={onPress}
      onHoverIn={() => setHovered(true)}
      onHoverOut={() => setHovered(false)}
      onFocus={focus.onFocus}
      onBlur={focus.onBlur}
      style={{
        flex: 1,
        minWidth: 0,
        paddingTop: space.xxs,
        flexDirection: "row",
        alignItems: "center",
        justifyContent: "center",
        gap: space.xxs,
        paddingBottom: space.xxs,
        paddingHorizontal: space.xxs,
        borderRadius: radius.control,
        backgroundColor: toneSurface(
          c.foreground,
          c.surface2,
          selected
            ? pillWash.selected
            : highlighted
              ? pillWash.hover
              : pillWash.rest,
        ),
        ...noOutline(),
      }}
    >
      {icon && (
        <Icon
          name={icon}
          size={14}
          color={selected || highlighted ? c.foreground : c.foregroundMuted}
        />
      )}
      <Text
        style={{
          color,
          fontSize: typeScale.section.fontSize,
          lineHeight: typeScale.section.lineHeight,
          fontWeight: "600",
        }}
      >
        {value ?? "–"}
      </Text>
      <ProjectTabTooltip
        c={c}
        anchor={anchor}
        label={label}
        open={hovered || focus.visible}
      />
    </Pressable>
  );
}

function PlanTab({
  c,
  project,
  selected,
  onPress,
}: {
  c: Colors;
  project: Project;
  selected: boolean;
  onPress: () => void;
}) {
  const [hovered, setHovered] = useState(false);
  const focus = useFocusVisible();
  const anchor = useRef<View | null>(null);
  const icon = tabIcon("plan");
  return (
    <Pressable
      ref={anchor}
      accessibilityRole="tab"
      accessibilityState={{ selected }}
      aria-selected={selected}
      accessibilityLabel={`Plan in ${project.name}`}
      onPress={onPress}
      onHoverIn={() => setHovered(true)}
      onHoverOut={() => setHovered(false)}
      onFocus={focus.onFocus}
      onBlur={focus.onBlur}
      style={{
        padding: space.xxs,
        borderRadius: radius.control,
        backgroundColor: toneSurface(
          c.foreground,
          c.surface2,
          selected
            ? pillWash.selected
            : hovered || focus.visible
              ? pillWash.hover
              : pillWash.rest,
        ),
        ...noOutline(),
      }}
    >
      {icon && (
        <Icon
          name={icon}
          size={16}
          color={cardTitleColor(c, selected || hovered || focus.visible)}
        />
      )}
      <ProjectTabTooltip
        c={c}
        anchor={anchor}
        label="Plan"
        open={hovered || focus.visible}
      />
    </Pressable>
  );
}

function ProjectPlanRows({
  c,
  column,
  selection,
}: {
  c: Colors;
  column: ProjectOverviewColumn;
  selection: {
    selected: { key: string; project: string } | null;
    onSelect: (key: string, project: string) => void;
  };
}) {
  if (!column.plansLoaded)
    return (
      <Text style={{ ...muted(c), textAlign: "center", padding: space.md }}>
        Loading…
      </Text>
    );
  const entries = column.plan?.entries ?? [];
  const roadmap = roadmapView({
    entries,
    unplanned: column.lanes
      .filter(
        (lane) =>
          lane.sequence && !entries.some((entry) => entry.lane === lane.key),
      )
      .map((lane) => ({ lane: lane.key, note: "", horizon: "later" })),
    lanes: column.lanes,
    leads: [],
  });
  const milestones = (column.plan?.milestones ?? []).filter((item) => item.status !== "settled" && item.status !== "cancelled");
  const grouped = new Set(milestones.flatMap((item) => item.members.filter((member) => member.state === "active").map((member) => member.laneKey)));
  if (!entries.length && !roadmap.unplanned.length && !milestones.length)
    return (
      <Text style={{ ...muted(c), textAlign: "center", padding: space.md }}>
        No planned lanes
      </Text>
    );
  const row = (step: RoadmapStep) => {
    const lane = column.lanes.find((item) => item.key === step.lane);
    const selected =
      selection.selected?.key === step.lane &&
      selection.selected.project === column.project.key;
    const sequence = lane?.sequence;
    const stages =
      sequence?.steps.filter((item) => item.type === "stage") ?? [];
    const current = sequence?.steps.find(
      (item) => item.id === sequence.barrier,
    );
    const progress = sequence ? sequenceProgress(sequence) : null;
    const done =
      current?.leads.filter(
        (lead) => lead.taskId && sequence?.tasks[lead.taskId]?.phase === "done",
      ).length ?? 0;
    const attention = lane ? laneAttention(lane) : 0;
    const warning = sequence
      ? sequence.status === "reached" ||
        sequence.status === "halted" ||
        sequence.redirectPending
      : attention > 0 || lane?.status === "paused";
    const tone = warning
      ? "warning"
      : sequence?.status === "active"
        ? "accent"
        : lane?.status === "active" && !sequence
          ? "success"
          : sequence?.status === "complete" || lane?.status === "done"
            ? "success"
            : "muted";
    const color =
      tone === "warning"
        ? c.statusWarning
        : tone === "accent"
          ? c.accent
          : tone === "success"
            ? c.statusSuccess
            : c.foregroundMuted;
    const counter =
      sequence?.status === "complete"
        ? "Done"
        : sequence?.status === "reached"
          ? "Checkpoint"
          : sequence?.status === "halted"
            ? "Halted"
            : current?.type === "stage"
              ? `Stage ${stages.indexOf(current) + 1}/${stages.length}`
              : current?.type === "checkpoint"
                ? "Checkpoint"
                : undefined;
    // The operator reviews the waiting step's instructions here and in lane detail.
    const waitingInstructions =
      sequence &&
      (sequence.status === "reached" || sequence.status === "halted")
        ? (current?.instructions.trim() ?? "")
        : "";
    const summary = sequence
      ? current?.type === "stage" && sequence.status === "active"
        ? `${current.title} · ${done}/${current.leads.length} done`
        : current
          ? `${progress?.wait} · ${current.title}`
          : (progress?.wait ?? "")
      : `${attention ? `${attention} need you` : lane ? lane.status[0].toUpperCase() + lane.status.slice(1) : "Planned"}${lane?.note || step.note || step.doneWhen ? ` · ${lane?.note || step.note || step.doneWhen}` : ""}`;
    return (
      <SurfacePress
        key={step.lane}
        c={c}
        label={`${step.title} lane`}
        selected={selected}
        onPress={() => selection.onSelect(step.lane, column.project.key)}
        style={{
          padding: space.sm,
          gap: space.xs,
          backgroundColor: roles(c).section,
        }}
      >
        <View
          style={{
            flexDirection: "row",
            alignItems: "flex-start",
            gap: space.sm,
          }}
        >
          <View
            accessibilityElementsHidden
            importantForAccessibility="no"
            style={{
              width: cardRow.tile,
              height: cardRow.tile,
              borderRadius: radius.control,
              alignItems: "center",
              justifyContent: "center",
              backgroundColor: toneSurface(color, c.surface2),
              flexShrink: 0,
            }}
          >
            <Icon name="Map" size={cardRow.tileIcon} color={color} />
          </View>
          <View style={{ flex: 1, minWidth: 0, gap: space.xxs }}>
            <View
              style={{
                flexDirection: "row",
                alignItems: "center",
                gap: space.xs,
              }}
            >
              <Text
                numberOfLines={1}
                style={{
                  flex: 1,
                  minWidth: 0,
                  color: cardTitleColor(c, selected),
                  ...typeScale.body,
                }}
              >
                {step.title}
              </Text>
              {counter && (
                <Text
                  numberOfLines={1}
                  style={{ color: c.foregroundMuted, ...typeScale.metadata }}
                >
                  {counter}
                </Text>
              )}
            </View>
            <StatusLine c={c} status={{ tone, state: summary }} />
            {sequence?.steps.map((item) =>
              item.targets && <PeerTargets key={item.id} targets={item.targets} c={c} />,
            )}
            {waitingInstructions !== "" && (
              <Text
                numberOfLines={2}
                style={{ color: c.foregroundMuted, ...typeScale.metadata }}
              >
                {waitingInstructions}
              </Text>
            )}
          </View>
        </View>
        {sequence && (
          <View
            accessibilityLabel="Lane sequence"
            style={{
              marginLeft: cardRow.tile + space.sm,
              flexDirection: "row",
              alignItems: "center",
              gap: space.xxs,
            }}
          >
            {sequence.steps.map((item) => {
              const itemDone = item.leads.filter(
                (lead) =>
                  lead.taskId && sequence.tasks[lead.taskId]?.phase === "done",
              ).length;
              const fraction =
                item.status === "done"
                  ? 1
                  : item.leads.length
                    ? itemDone / item.leads.length
                    : 0;
              const boundary =
                progress?.active &&
                sequence.authorization?.endStepId === item.id;
              const itemColor =
                item.status === "done"
                  ? c.statusSuccess
                  : item.status === "halted" ||
                      item.status === "reached" ||
                      boundary
                    ? c.statusWarning
                    : item.status === "active"
                      ? c.accent
                      : c.foregroundMuted;
              return item.type === "checkpoint" ? (
                <View
                  key={item.id}
                  accessibilityLabel={`Checkpoint ${item.title}: ${item.status}${boundary && item.status === "pending" ? ", authorized boundary" : ""}`}
                  style={{
                    width: cardRow.dot,
                    height: cardRow.dot,
                    borderRadius: radius.full,
                    backgroundColor:
                      item.status === "pending" && !boundary
                        ? toneSurface(c.foregroundMuted, c.surface2)
                        : itemColor,
                  }}
                />
              ) : (
                <View
                  key={item.id}
                  accessibilityLabel={`Stage ${item.title}: ${item.status}, ${itemDone}/${item.leads.length} done`}
                  style={{
                    flex: 1,
                    height: space.xxs,
                    borderRadius: radius.full,
                    overflow: "hidden",
                    backgroundColor: toneSurface(itemColor, c.surface2),
                  }}
                >
                  <View
                    style={{
                      width: `${fraction * 100}%`,
                      height: "100%",
                      backgroundColor: itemColor,
                      borderRadius: radius.full,
                    }}
                  />
                </View>
              );
            })}
          </View>
        )}
      </SurfacePress>
    );
  };
  const groups = [
    ...PLAN_HORIZONS.map((horizon) => ({
      title: horizonTitle(horizon),
      steps: roadmap[horizon].filter((step) => !grouped.has(step.lane)),
    })),
    { title: "Other sequenced lanes", steps: roadmap.unplanned.filter((step) => !grouped.has(step.lane)) },
  ];
  return (
    <>
      {milestones.map((milestone) => {
        const members = milestone.members.filter((member) => member.state === "active");
        const memberSteps = roadmapView({
          entries: members.map((member) => entries.find((entry) => entry.lane === member.laneKey) ?? { lane: member.laneKey, note: "", horizon: "later" as const }),
          unplanned: [], lanes: column.lanes, leads: [],
        });
        return <MilestoneGroup key={milestone.id} milestone={milestone} c={c}>{[...memberSteps.now, ...memberSteps.next, ...memberSteps.later].map(row)}</MilestoneGroup>;
      })}
      {groups
        .filter((group) => group.steps.length > 0)
        .map(({ title, steps }) => (
          <View key={title} style={{ gap: space.xxs }}>
            <Text style={{ ...muted(c), paddingHorizontal: space.xs }}>
              {title}
            </Text>
            {steps.map(row)}
          </View>
        ))}
    </>
  );
}
