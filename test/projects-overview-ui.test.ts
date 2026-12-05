/**
 * nucleus#1666: the Projects overview, one column per project. The projects and
 * lead board come from the board's real Rust adapter over the planning engine
 * stand-in, and the tasks are captured `/v1/tasks` rows parsed by the board
 * transport, so every count and card is read from the shapes the engine serves.
 */
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { readFileSync } from "node:fs";
import { afterEach, test } from "node:test";
import React from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { PluginRpcProvider } from "./support/board-shell";
import { mount, useNativeStubs, type HostNode } from "./support/render";
import {
  planningEngine,
  type StoredItem,
} from "./support/rust-planning-engine";
import { planningFixture } from "./support/planning-fixture";
import { planningEntry } from "./support/inbox";
import * as api from "../shared/contracts";
import { laneSequenceSchema } from "../shared/schema/lane-sequences";
import { projectSelectorRows } from "../shared/project-scope";
import {
  createRustBoardTransport,
  rustProjectActivity,
  rustSelectorCounts,
  type RustTask,
} from "../client/web/rust-board";

useNativeStubs();
const h = React.createElement;
const colors = {
  accent: "#346cf1",
  accentForeground: "#ffffff",
  surface0: "#000000",
  surface1: "#111111",
  surface2: "#1c1c1c",
  border: "#333333",
  foreground: "#f5f5f5",
  foregroundMuted: "#818181",
  foregroundLabel: "#8f8f8f",
  statusSuccess: "#19bc7d",
  statusWarning: "#e8a33d",
  statusDanger: "#ef5b5b",
} as never;
const textOf = (node: HostNode | string): string =>
  typeof node === "string"
    ? node
    : node.children.map(textOf).join(" ").replace(/\s+/g, " ").trim();

const mounted: Array<() => void> = [];
afterEach(() => {
  for (const unmount of mounted.splice(0)) unmount();
});

const item = (
  over: Partial<StoredItem> & Pick<StoredItem, "id" | "title" | "kind">,
): StoredItem =>
  ({
    author: "planner",
    body: "Fixture body.",
    lanes: [],
    state: "open",
    ...over,
  }) as StoredItem;

async function capturedRows(): Promise<RustTask[]> {
  const raw: unknown = JSON.parse(
    await readFile(
      new URL("./fixtures/rust-task-order-rows.json", import.meta.url),
      "utf8",
    ),
  );
  return createRustBoardTransport(async () => Response.json(raw)).list(
    new AbortController().signal,
  );
}

/** The board's inputs from the Rust adapter: an archived project, leads and papercuts, and tasks in two projects. */
async function boardInputs() {
  const engine = planningEngine();
  engine.setProjectSettings("retired", {
    name: "Retired",
    archived: true,
    repositories: [
      { origin: "example/retired", path: "/work/retired", base: "main" },
    ],
  });
  const at = { actor: "planner", atMs: Date.now() - 60_000 };
  engine.seed(
    "orchard",
    item({ id: "o-lead-1", kind: "lead", title: "Orchard lead one" }),
    at,
  );
  engine.seed(
    "orchard",
    item({ id: "o-lead-2", kind: "lead", title: "Orchard lead two" }),
    at,
  );
  engine.seed(
    "orchard",
    item({ id: "o-cut-1", kind: "papercut", title: "Orchard papercut" }),
    at,
  );
  engine.seed(
    "orchard",
    item({
      id: "o-dropped",
      kind: "lead",
      title: "Dropped lead",
      state: "dropped",
      disposition: "deprecated",
      reason: null,
    } as never),
    at,
  );
  engine.seed(
    "nucleus",
    item({ id: "n-cut-1", kind: "papercut", title: "Nucleus papercut" }),
    at,
  );
  engine.seed(
    "retired",
    item({ id: "r-lead", kind: "lead", title: "Retired lead" }),
    at,
  );
  const { createRustAdapter } = await import("../client/web/rust-adapter");
  const { createRustApi } = await import("../client/web/rust-api");
  const adapter = createRustAdapter(createRustApi(engine.fetcher));
  const board = await adapter.rpc(api.uiSnapshot, {});
  assert.ok(!("unchanged" in board));
  const leadBoard = await adapter.rpc(api.leadBoard, {});
  const rows = await capturedRows();
  const into = (repository: string, id: string) => {
    const row = rows.find(({ identity }) => identity.id === `captured-${id}`)!;
    return {
      ...row,
      identity: {
        ...row.identity,
        id: `${repository}-${id}`,
        repository: `example/${repository}`,
      },
    };
  };
  // Orchard runs one task in every stage, three of them queued (one needs the operator); Nucleus has only a queued task; Acowtancy has none.
  const tasks: RustTask[] = [
    ...[
      "history",
      "closing",
      "merging",
      "review",
      "working",
      "heldQueue",
      "queue",
      "needs",
    ].map((id) => into("orchard-api", id)),
    into("nucleus", "queue"),
  ];
  const queuedCounts = rustSelectorCounts(board.projects, tasks);
  const projectActivity = rustProjectActivity(
    board.projects,
    tasks,
    leadBoard.activity ?? [],
  );
  return {
    projects: board.projects,
    leads: leadBoard.cards,
    tasks,
    selector: {
      tasks: board.tasks,
      leads: leadBoard.cards,
      queuedCounts,
      projectActivity,
    },
  };
}

type Storage = {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
};
/** A synthetic browser store: a map behind the Storage calls the overview makes. */
const memoryStorage = (initial: Record<string, string> = {}) => {
  const values = new Map(Object.entries(initial));
  return {
    values,
    storage: {
      getItem: (key: string) => values.get(key) ?? null,
      setItem: (key: string, value: string) => void values.set(key, value),
    } satisfies Storage,
  };
};

async function mountOverview(
  inputs: Awaited<ReturnType<typeof boardInputs>>,
  storage: () => Storage | undefined = () => memoryStorage().storage,
) {
  const { ProjectsOverview, projectOverviewColumns } = await import(
    "../client/board/projects-overview"
  );
  const { PopoverHost, POPOVER_LAYER_ID } = await import("../client/popover");
  const columns = projectOverviewColumns({ ...inputs, plans: [] });
  const selected: string[] = [];
  const openedItems: Array<[string, string, string]> = [];
  const props = {
    c: colors,
    columns,
    narrowWidth: null,
    badge: () => null,
    storage,
    rust: {
      error: null,
      retry: () => {},
      selected: null,
      onSelect: (id: string) => selected.push(id),
      project: (task: RustTask) => ({
        name: task.identity.repository,
        badge: null,
      }),
    },
    lanes: { selected: null, onSelect: () => {} },
    items: {
      selected: null,
      onSelectLead: (id: string, project: string) =>
        openedItems.push(["lead", id, project]),
      onSelectPapercut: (id: string, project: string) =>
        openedItems.push(["papercut", id, project]),
    },
  };
  const render = (extra: Record<string, unknown> = {}) =>
    h(PopoverHost, { children: h(ProjectsOverview, { ...props, ...extra }) });
  const ui = mount(render());
  mounted.push(() => ui.update(h(React.Fragment)));
  return {
    ui,
    columns,
    selected,
    openedItems,
    render,
    popoverLayerId: POPOVER_LAYER_ID,
  };
}

/** The titles in one column's card list, in order. */
const cardTitles = (
  ui: Awaited<ReturnType<typeof mountOverview>>["ui"],
  label: string,
  titles: readonly string[],
) => {
  const text = textOf(ui.get(label));
  return titles
    .filter((title) => text.includes(title))
    .sort((a, b) => text.indexOf(a) - text.indexOf(b));
};

test("columns follow the project select's order and leave archived projects out", async () => {
  const inputs = await boardInputs();
  const { ui, columns } = await mountOverview(inputs);
  const selectorOrder = projectSelectorRows(
    inputs.projects,
    [],
    "",
    inputs.selector.tasks,
    inputs.selector.leads,
    inputs.selector.queuedCounts,
    inputs.selector.projectActivity,
  ).map(({ name }) => name);
  assert.deepEqual(
    columns.map(({ project }) => project.name),
    selectorOrder.filter((name) => name !== "Acowtancy"),
  );
  assert.deepEqual(
    ui.all(/ column$/).map((node) => node.props.accessibilityLabel),
    selectorOrder
      .filter((name) => name !== "Acowtancy")
      .map((name) => `${name} column`),
  );
  // Orchard has the most open work, so the select lists it first, not in settings order.
  assert.equal(selectorOrder[0], "Orchard");
  assert.deepEqual([...selectorOrder].sort(), [
    "Acowtancy",
    "Nucleus",
    "Orchard",
  ]);
  assert.equal(
    ui.query("Retired column"),
    undefined,
    "an archived project has no column",
  );
});

test("empty projects hide only after all four tab reads load", async () => {
  const inputs = await boardInputs();
  const { projectOverviewColumns } = await import(
    "../client/board/projects-overview"
  );
  const emptyProject = inputs.projects.find(({ name }) => name === "Acowtancy");
  assert.ok(emptyProject, "fixture includes an empty project");
  const emptyKey = emptyProject.key;
  const baseColumns = projectOverviewColumns({ ...inputs, plans: [] });
  assert.ok(!baseColumns.some(({ project }) => project.key === emptyKey));

  const emptyRepository = {
    path: "/fixture/empty-project",
    origin: "fixture/empty-project",
  };
  const withEmptyRepository = {
    ...inputs,
    projects: inputs.projects.map((project) =>
      project.key === emptyKey
        ? {
            ...project,
            repositories: [emptyRepository],
            primary: emptyRepository,
          }
        : project,
    ),
  };
  const papercut = {
    ...inputs.leads.find(({ id }) => id === "n-cut-1")!,
    project: emptyKey,
    repositories: [emptyRepository],
    id: "only-papercut",
    title: "Only papercut",
  };
  const papercutColumns = projectOverviewColumns({
    plans: [],
    ...withEmptyRepository,
    leads: [...inputs.leads, papercut],
  });
  assert.ok(
    papercutColumns.some(
      ({ project, papercuts }) =>
        project.key === emptyKey &&
        papercuts?.some(({ id }) => id === papercut.id),
    ),
  );

  const queuedBase = inputs.tasks.find(({ phase }) => phase === "queued")!;
  const queued = {
    ...queuedBase,
    identity: {
      ...queuedBase.identity,
      repository: emptyRepository.origin,
      id: "only-queued",
    },
    title: "Only queued task",
  };
  const queuedColumns = projectOverviewColumns({
    plans: [],
    ...inputs,
    projects: withEmptyRepository.projects,
    tasks: [...inputs.tasks, queued],
  });
  assert.ok(
    queuedColumns.some(
      ({ project, queue }) =>
        project.key === emptyKey &&
        queue?.some(({ identity }) => identity.id === queued.identity.id),
    ),
  );

  const loadingColumns = projectOverviewColumns({
    plans: [],
    ...inputs,
    leads: undefined,
    tasks: undefined,
  });
  assert.ok(
    loadingColumns.some(
      ({ project, active, leads, papercuts, queue }) =>
        project.key === emptyKey &&
        active === undefined &&
        leads === undefined &&
        papercuts === undefined &&
        queue === undefined,
    ),
  );
});

test("the header shows the five menu icons with accessible tab labels", async () => {
  const inputs = await boardInputs();
  const { ui } = await mountOverview(inputs);
  // Active counts the five active stages; open leads and papercuts only (the dropped lead is not counted); all three queued tasks.
  assert.match(textOf(ui.get("Orchard overview")), /Orchard 2 1 3 5/);
  assert.match(textOf(ui.get("Nucleus overview")), /Nucleus 0 1 1 0/);
  const tabs = ui.get("Orchard overview");
  assert.equal(tabs.props.accessibilityRole, "tablist");
  const headerRow = tabs.children[0] as HostNode;
  const projectName = headerRow.children[0] as HostNode;
  assert.equal(projectName.props.style.flexDirection, "row");
  assert.equal(projectName.props.style.alignItems, "center");
  assert.equal(
    (headerRow.children[1] as HostNode).props.accessibilityLabel,
    "Plan in Orchard",
  );
  const expectedTabs: readonly [string, string, boolean][] = [
    ["Plan in Orchard", "Map", false],
    ["2 Leads in Orchard", "Lightbulb", false],
    ["1 Papercuts in Orchard", "Scissors", false],
    ["3 Queue in Orchard", "ListOrdered", false],
    ["5 Active in Orchard", "Hammer", true],
  ];
  for (const [label, iconName, selected] of expectedTabs) {
    const tab = ui.get(label);
    assert.equal(tab.props.accessibilityRole, "tab");
    assert.equal(tab.props["aria-selected"], selected);
    assert.equal(tab.props.accessibilityState.selected, selected);
    const icon = tab.children.find(
      (child): child is HostNode =>
        typeof child !== "string" && child.type === "Icon",
    );
    assert.equal(icon?.props.name, iconName, `${label}: menu icon`);
  }
});

test("project tabs use borderless surfaces for rest, hover, focus and selection", async () => {
  const { ui } = await mountOverview(await boardInputs());
  const labels = [
    "Plan in Orchard",
    "2 Leads in Orchard",
    "1 Papercuts in Orchard",
    "3 Queue in Orchard",
    "5 Active in Orchard",
  ];
  const surface = (alpha: number) => `rgba(245, 245, 245, ${alpha})`;
  for (const label of labels) {
    const tab = () => ui.get(label);
    const selected = label === "5 Active in Orchard";
    assert.equal(tab().props.style.borderRadius, 8);
    assert.equal(tab().props.style.borderBottomWidth, undefined);
    assert.equal(
      tab().props.style.backgroundColor,
      surface(selected ? 0.145 : 0.045),
    );
    tab().props.onHoverIn();
    assert.equal(
      tab().props.style.backgroundColor,
      surface(selected ? 0.145 : 0.08),
    );
    tab().props.onHoverOut();
    tab().props.onFocus();
    assert.equal(
      tab().props.style.backgroundColor,
      surface(selected ? 0.145 : 0.08),
    );
    tab().props.onBlur();
  }
  const zero = () => ui.get("0 Leads in Nucleus");
  const count = () =>
    zero().children.find(
      (child): child is HostNode =>
        typeof child !== "string" && child.type === "Text",
    );
  assert.equal(count()?.props.style.color, "#818181");
  zero().props.onPress();
  assert.equal(zero().props.style.backgroundColor, surface(0.145));
  assert.equal(count()?.props.style.color, "#f5f5f5");
});

test("all five tabs show their label in hover and keyboard-focus tooltips", async () => {
  const inputs = await boardInputs();
  const { ui, popoverLayerId } = await mountOverview(inputs);
  const popoverText = () => {
    const layer = ui
      .ofType("View")
      .find((node) => node.props.testID === popoverLayerId);
    assert.ok(layer, "the tooltip is hosted outside the column card");
    return textOf(layer);
  };

  const expectedTooltips: readonly [string, string][] = [
    ["Plan in Orchard", "Plan"],
    ["2 Leads in Orchard", "Leads"],
    ["1 Papercuts in Orchard", "Papercuts"],
    ["3 Queue in Orchard", "Queue"],
    ["5 Active in Orchard", "Active"],
  ];
  for (const [accessibleLabel, tooltipLabel] of expectedTooltips) {
    const tab = ui.get(accessibleLabel);
    tab.props.onHoverIn();
    const hoverTooltip = ui
      .ofType("View")
      .find(
        (node) =>
          node.props.role === "tooltip" && textOf(node) === tooltipLabel,
      );
    assert.ok(hoverTooltip, `${tooltipLabel}: hover opens the tooltip`);
    assert.match(popoverText(), new RegExp(tooltipLabel));

    tab.props.onHoverOut();
    assert.equal(
      ui
        .ofType("View")
        .some(
          (node) =>
            node.props.role === "tooltip" && textOf(node) === tooltipLabel,
        ),
      false,
      `${tooltipLabel}: pointer leave closes the tooltip`,
    );
    tab.props.onFocus();
    const focusTooltip = ui
      .ofType("View")
      .find(
        (node) =>
          node.props.role === "tooltip" && textOf(node) === tooltipLabel,
      );
    assert.ok(
      focusTooltip,
      `${tooltipLabel}: keyboard focus opens the tooltip`,
    );
    assert.match(popoverText(), new RegExp(tooltipLabel));
    tab.props.onBlur();
  }
});

test("each tab shows its type's cards in its list's order and marks the selection", async () => {
  const inputs = await boardInputs();
  const { ui, selected } = await mountOverview(inputs);
  const taskTitles = [
    "Needs task",
    "Queued task",
    "Held queued task",
    "Working task",
    "Review task",
    "Merging task",
    "Closing task",
    "History task",
  ];
  // Active: today's cards, in stage order.
  assert.deepEqual(cardTitles(ui, "Orchard active", taskTitles), [
    "Needs task",
    "Working task",
    "Review task",
    "Merging task",
    "Closing task",
  ]);
  // Leads: the Leads list's default order for this project.
  const { pipelineBoard } = await import("../shared/pipeline-board");
  const { leadsCards } = await import("../shared/inbox-board");
  const leadOrder = leadsCards(
    pipelineBoard({
      projects: inputs.projects,
      selection: ["orchard"],
      leads: inputs.leads,
      tasks: [],
    }),
  ).map((card) => (card.value as api.BoardLead).title);
  assert.equal(leadOrder.length, 2);
  ui.press("2 Leads in Orchard");
  assert.equal(
    ui.get("2 Leads in Orchard").props.accessibilityState.selected,
    true,
  );
  assert.equal(
    ui.get("5 Active in Orchard").props.accessibilityState.selected,
    false,
  );
  assert.deepEqual(
    cardTitles(ui, "Orchard leads", [
      "Orchard lead one",
      "Orchard lead two",
      "Orchard papercut",
      "Dropped lead",
    ]),
    leadOrder,
  );
  ui.press("1 Papercuts in Orchard");
  assert.equal(
    textOf(ui.get("Orchard papercuts")).includes("Orchard papercut"),
    true,
  );
  assert.doesNotMatch(textOf(ui.get("Orchard papercuts")), /Orchard lead/);
  // Queue: every queued task, in the Queue list's order.
  const { groupRustTasks } = await import("../client/web/rust-board");
  const queueOrder = groupRustTasks(
    inputs.tasks.filter(({ identity }) =>
      identity.repository.endsWith("orchard-api"),
    ),
  ).queue.map((task) => task.title);
  assert.equal(queueOrder.length, 3);
  ui.press("3 Queue in Orchard");
  assert.deepEqual(cardTitles(ui, "Orchard queue", taskTitles), queueOrder);
  ui.press(/Queued task$/);
  assert.deepEqual(selected, ["orchard-api-queue"]);
  // Another column keeps its own tab.
  assert.equal(
    ui.get("0 Active in Nucleus").props.accessibilityState.selected,
    true,
  );
});

test("a stored tab is restored, and missing or unreadable storage falls back to Active", async () => {
  const inputs = await boardInputs();
  const store = memoryStorage({
    "nucleus.projects-overview.tab.orchard": "papercuts",
    "nucleus.projects-overview.tab.nucleus": "nonsense",
  });
  const { ui } = await mountOverview(inputs, () => store.storage);
  assert.equal(
    ui.get("1 Papercuts in Orchard").props.accessibilityState.selected,
    true,
  );
  assert.ok(ui.query("Orchard papercuts"));
  assert.equal(
    ui.get("0 Active in Nucleus").props.accessibilityState.selected,
    true,
    "an unknown stored value falls back to Active",
  );
  ui.press("3 Queue in Orchard");
  assert.equal(
    store.values.get("nucleus.projects-overview.tab.orchard"),
    "queue",
  );

  for (const storage of [
    () => undefined,
    () => ({
      getItem: () => {
        throw new Error("blocked");
      },
      setItem: () => {
        throw new Error("blocked");
      },
    }),
    () => {
      throw new Error("no storage");
    },
  ]) {
    for (const unmount of mounted.splice(0)) unmount();
    const { ui: fallback } = await mountOverview(inputs, storage as never);
    assert.equal(
      fallback.get("5 Active in Orchard").props.accessibilityState.selected,
      true,
    );
    fallback.press("2 Leads in Orchard");
    assert.equal(
      fallback.get("2 Leads in Orchard").props.accessibilityState.selected,
      true,
      "the tab still switches without storage",
    );
  }
});

test("Plan tab persists and shows planned lanes in horizon order", async () => {
  const inputs = await boardInputs();
  const { projectOverviewColumns } = await import(
    "../client/board/projects-overview"
  );
  const plan = {
    project: "acowtancy",
    version: 1,
    author: null,
    createdAt: null,
    entries: [
      { lane: "later", horizon: "later" as const, note: "Later note" },
      { lane: "now", horizon: "now" as const, note: "Now note" },
      { lane: "next", horizon: "next" as const, note: "Next note" },
    ],
  };
  const columns = projectOverviewColumns({ ...inputs, plans: [plan] });
  assert.ok(columns.some(({ project }) => project.key === "acowtancy"));
  const store = memoryStorage();
  const { ui, render } = await mountOverview(inputs, () => store.storage);
  const opened: string[] = [];
  ui.update(
    render({
      columns,
      lanes: {
        selected: { key: "now", project: "acowtancy" },
        onSelect: (key: string, project: string) =>
          opened.push(`${project}/${key}`),
      },
    }),
  );
  const header = ui.get("Acowtancy overview");
  assert.match(textOf(header), /Acowtancy 0 0 0 0/);
  ui.press("Plan in Acowtancy");
  assert.equal(
    store.values.get("nucleus.projects-overview.tab.acowtancy"),
    "plan",
  );
  assert.equal(
    ui.get("Plan in Acowtancy").props.accessibilityState.selected,
    true,
  );
  assert.match(
    textOf(ui.get("Acowtancy plan")),
    /Now.*now.*Now note.*Next.*next.*Next note.*Later.*later.*Later note/,
  );
  assert.equal(ui.get("now lane").props.accessibilityState.selected, true);
  ui.press("now lane");
  assert.deepEqual(opened, ["acowtancy/now"]);
  ui.press("Plan in Orchard");
  assert.match(textOf(ui.get("Orchard plan")), /No planned lanes/);
  for (const unmount of mounted.splice(0)) unmount();
  const restored = await mountOverview(inputs, () => store.storage);
  restored.ui.update(restored.render({ columns }));
  assert.equal(
    restored.ui.get("Plan in Acowtancy").props.accessibilityState.selected,
    true,
  );
});

test("plan cards summarize sequence steps and open lane detail", async () => {
  const inputs = await boardInputs();
  const { projectOverviewColumns } = await import(
    "../client/board/projects-overview"
  );
  const sequence = laneSequenceSchema.parse({
    revision: 1,
    status: "active",
    barrier: "build",
    driftPaused: false,
    redirectPending: false,
    materialDriftWakeupId: null,
    handoff: null,
    authorization: {
      id: "grant",
      revision: 1,
      state: "active",
      startStepId: "build",
      endStepId: "review",
    },
    steps: [
      {
        id: "build",
        type: "stage",
        title: "Build",
        instructions: "",
        status: "active",
        leads: [
          { leadId: "a", taskId: "a" },
          { leadId: "b", taskId: "b" },
        ],
      },
      {
        id: "review",
        type: "checkpoint",
        title: "Review",
        instructions: "",
        status: "pending",
        leads: [],
      },
      {
        id: "ship",
        type: "stage",
        title: "Ship",
        instructions: "",
        status: "pending",
        leads: [{ leadId: "c" }],
      },
    ],
    tasks: {
      a: { reference: "example#1", phase: "done" },
      b: { reference: "example#2", phase: "working" },
    },
  });
  const lane = api.laneViewSchema.parse({
    id: "delivery",
    key: "delivery",
    title: "Delivery",
    aim: "Ship",
    status: "active",
    note: "",
    repositories: [],
    createdAt: "",
    updatedAt: "",
    liveByPhase: {},
    liveByRepository: {},
    terminalCount: 0,
    lastActivityAt: null,
    sequence,
  });
  const plain = api.laneViewSchema.parse({
    ...lane,
    id: "plain",
    key: "plain",
    title: "Plain",
    note: "A short note",
    sequence: undefined,
  });
  const plan = {
    project: "acowtancy",
    version: 1,
    author: "planner",
    createdAt: "",
    updatedAt: null,
    entries: [
      { lane: "delivery", horizon: "now" as const, note: "" },
      { lane: "plain", horizon: "next" as const, note: "" },
    ],
    laneViews: [lane, plain],
  };
  const columns = projectOverviewColumns({ ...inputs, plans: [plan] });
  const { ui, render } = await mountOverview(inputs);
  const opened: string[] = [];
  const show = (updatedColumns: typeof columns) =>
    ui.update(
      render({
        columns: updatedColumns,
        lanes: {
          selected: null,
          onSelect: (key: string, project: string) =>
            opened.push(`${project}/${key}`),
        },
      }),
    );
  show(columns);
  ui.press("Plan in Acowtancy");
  assert.match(
    textOf(ui.get("Delivery lane")),
    /Delivery Stage 1\/2.*Build · 1\/2 done/,
  );
  assert.match(textOf(ui.get("Plain lane")), /Plain.*Active · A short note/);
  assert.equal(
    ui.get("Stage Build: active, 1/2 done").children[0] &&
      (ui.get("Stage Build: active, 1/2 done").children[0] as HostNode).props
        .style.width,
    "50%",
  );
  assert.ok(ui.get("Checkpoint Review: pending, authorized boundary"));
  assert.ok(ui.get("Stage Ship: pending, 0/1 done"));
  ui.press("Delivery lane");
  ui.press("Plain lane");
  assert.deepEqual(opened, ["acowtancy/delivery", "acowtancy/plain"]);
  const reached = {
    ...sequence,
    status: "reached" as const,
    barrier: "review",
    authorization: null,
    steps: sequence.steps.map((step) =>
      step.id === "build"
        ? { ...step, status: "done" as const }
        : step.id === "review"
          ? { ...step, status: "reached" as const }
          : step,
    ),
  };
  show(
    projectOverviewColumns({
      ...inputs,
      plans: [{ ...plan, laneViews: [{ ...lane, sequence: reached }, plain] }],
    }),
  );
  assert.match(
    textOf(ui.get("Delivery lane")),
    /Checkpoint.*Waiting at checkpoint · Review/,
  );
  assert.equal(
    (ui.get("Stage Build: done, 1/2 done").children[0] as HostNode).props.style
      .width,
    "100%",
  );
  assert.ok(ui.get("Checkpoint Review: reached"));
  const halted = {
    ...sequence,
    status: "halted" as const,
    authorization: null,
    steps: sequence.steps.map((step) =>
      step.id === "build" ? { ...step, status: "halted" as const } : step,
    ),
  };
  show(
    projectOverviewColumns({
      ...inputs,
      plans: [{ ...plan, laneViews: [{ ...lane, sequence: halted }, plain] }],
    }),
  );
  assert.match(textOf(ui.get("Delivery lane")), /Halted.*Halted · Build/);
  assert.ok(ui.get("Stage Build: halted, 1/2 done"));
});

test("each card type opens its detail and the column keeps its tab", async () => {
  const inputs = await boardInputs();
  const { ui, selected, openedItems, render } = await mountOverview(inputs);
  ui.press(/Working task$/);
  assert.deepEqual(selected, ["orchard-api-working"]);
  ui.press("2 Leads in Orchard");
  ui.press(/^Lead: Orchard lead one/);
  assert.deepEqual(openedItems.at(-1), ["lead", "o-lead-1", "orchard"]);
  // The board marks the open lead, then the detail closes.
  ui.update(
    render({
      items: {
        selected: { id: "o-lead-1", project: "orchard" },
        onSelectLead() {},
        onSelectPapercut() {},
      },
    }),
  );
  ui.update(render());
  assert.equal(
    ui.get("2 Leads in Orchard").props.accessibilityState.selected,
    true,
    "closing the detail keeps the Leads tab",
  );
  ui.press("1 Papercuts in Nucleus");
  ui.press(/^Papercut: Nucleus papercut/);
  assert.deepEqual(openedItems.at(-1), ["papercut", "n-cut-1", "nucleus"]);
  ui.update(render());
  assert.equal(
    ui.get("1 Papercuts in Nucleus").props.accessibilityState.selected,
    true,
  );
  assert.equal(
    ui.get("2 Leads in Orchard").props.accessibilityState.selected,
    true,
  );
});

test("each empty tab says so quietly", async () => {
  const inputs = await boardInputs();
  const { ui } = await mountOverview(inputs);
  assert.ok(ui.query("Nucleus overview"), "Nucleus keeps its header card");
  assert.equal(
    ui.query("Acowtancy overview"),
    undefined,
    "empty projects are hidden",
  );
  const { render } = await mountOverview(inputs);
  const empty = mount(render({ columns: [] }));
  mounted.push(() => empty.update(h(React.Fragment)));
  assert.equal(textOf(empty.get("Projects overview")), "Nothing to show.");
});

test("the Projects entry opens the overview, a tab stays on the board, and a lead opens and closes its detail", async () => {
  const fixture = planningFixture();
  const { MainSurface } = await import("../client/queue");
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const rows: unknown = JSON.parse(
    readFileSync(
      new URL("./fixtures/rust-task-order-rows.json", import.meta.url),
      "utf8",
    ),
  );
  const base = (
    await createRustBoardTransport(async () => Response.json(rows)).list(
      new AbortController().signal,
    )
  )[0]!;
  const boardTransport = createRustBoardTransport(async () =>
    Response.json(
      fixture.tasks.map((task) => ({
        ...base,
        identity: {
          ...base.identity,
          id: task.id,
          reference: task.reference,
          repository: "fixture/roadmap",
        },
        title: task.title,
        number: task.number,
        reference: task.reference,
        lanes: task.lanes,
        phase: task.phase,
        attention: task.phase === "blocked" ? "attention" : "active",
        stateLabel: task.phase[0]!.toUpperCase() + task.phase.slice(1),
      })),
    ),
  );
  const ui = mount(
    h(QueryClientProvider, {
      client,
      children: h(PluginRpcProvider, {
        invoke: fixture.invoke,
        children: h(MainSurface, {
          theme: { colors },
          layout: { compact: false },
          rustBoard: () => {},
          boardTransport,
        }),
      }),
    }),
  );
  mounted.push(() => {
    ui.update(h("View"));
    client.clear();
  });
  const waitFor = async (label: string | RegExp) => {
    for (let i = 0; i < 400 && !ui.query(label); i++)
      await new Promise((resolve) => setTimeout(resolve, 5));
    return ui.get(label);
  };
  await waitFor("Projects");
  assert.equal(
    ui.get("Projects").props.accessibilityState.selected,
    true,
    "the full Rust board starts on Projects",
  );
  await waitFor("roadmap overview");
  ui.press(/^Needs you/);
  assert.equal(
    ui.all(/^Needs you/).find((node) => node.props.accessibilityRole === "tab")
      ?.props.accessibilityState.selected,
    true,
    "the menu still switches views",
  );
  ui.press("Projects");
  await waitFor("roadmap overview");
  assert.deepEqual(
    ui.all(/ column$/).map((node) => node.props.accessibilityLabel),
    ["roadmap column", "idle column"],
    "projects with work or planned lanes remain visible",
  );
  const leads = await waitFor(/^2 Leads in roadmap$/);
  ui.press(leads.props.accessibilityLabel);
  assert.equal(
    ui.get("2 Leads in roadmap").props.accessibilityState.selected,
    true,
  );
  assert.equal(
    ui.get("Projects").props.accessibilityState.selected,
    true,
    "the tab never leaves the Projects board",
  );
  assert.match(
    textOf(ui.get("roadmap leads")),
    /Name the host on the lane page.*Show the stuck cause on every card|Show the stuck cause on every card.*Name the host on the lane page/,
  );
  ui.press(/^Lead: Name the host on the lane page/);
  for (let i = 0; i < 400 && ui.all("Close lead").length === 0; i++)
    await new Promise((resolve) => setTimeout(resolve, 5));
  // The close button and the backdrop share the label; either closes the detail.
  ui.all("Close lead")[0]!.props.onPress();
  for (let i = 0; i < 400 && ui.all("Close lead").length > 0; i++)
    await new Promise((resolve) => setTimeout(resolve, 5));
  assert.equal(ui.all("Close lead").length, 0, "the detail closed");
  assert.equal(
    ui.get("2 Leads in roadmap").props.accessibilityState.selected,
    true,
    "closing the detail keeps the Leads tab",
  );
  assert.ok(ui.query("roadmap overview"), "the board is still open");
  ui.press("Plan in roadmap");
  await waitFor("Queue reliability lane");
  ui.press("Queue reliability lane");
  await waitFor("Lane detail");
  assert.equal(
    ui.get("Queue reliability lane").props.accessibilityState.selected,
    true,
  );
  ui.all("Close")[0]!.props.onPress();
  assert.equal(ui.query("Lane detail"), undefined);
  ui.press("Queue reliability lane");
  await waitFor("Lane detail");
  ui.press(planningEntry);
  await waitFor("Open lane Queue reliability");
  assert.equal(
    ui.query("Lane Queue reliability"),
    undefined,
    "switching views clears the Projects lane",
  );
  ui.press("Open lane Queue reliability");
  await waitFor("Lane Queue reliability");
  ui.press("Projects");
  await waitFor("roadmap overview");
  assert.equal(
    ui.query("Lane detail"),
    undefined,
    "switching views clears the Planning lane",
  );
  ui.press("Plan in roadmap");
  assert.equal(
    ui.get("Queue reliability lane").props.accessibilityState.selected,
    false,
  );
});


test("project Plan groups milestone members alongside ungrouped lanes", async () => {
  const inputs = await boardInputs();
  const { projectOverviewColumns } = await import("../client/board/projects-overview");
  const plan = {
    project: "acowtancy", version: 1, author: null, createdAt: null,
    entries: [{ lane: "member", horizon: "now" as const, note: "" }, { lane: "other", horizon: "next" as const, note: "" }],
    milestones: [{ projectId: "acowtancy", id: "m", revision: 1, title: "Checkpoint", scope: "", targetKind: "checkpoint" as const, status: "check_in" as const, waitingState: "operator_conversation" as const, members: [{ laneKey: "member", state: "active" as const, laneStatus: "done" as const }] }],
  };
  const columns = projectOverviewColumns({ ...inputs, plans: [plan] });
  const { ui, render } = await mountOverview(inputs);
  ui.update(render({ columns }));
  ui.press("Plan in Acowtancy");
  const milestone = textOf(ui.get("Milestone Checkpoint"));
  assert.match(milestone, /1 of 1 lanes done/);
  assert.match(milestone, /Waiting for planner conversation/);
  assert.match(milestone, /member/);
  assert.match(textOf(ui.get("Acowtancy plan")), /Next.*other/);
  const failed = { ...plan.milestones[0]!, status: "qa_failed" as const, waitingState: "qa_failed" as const, currentBarrier: { attempt: 2, state: "closed" as const, phase: "qa" as const, verdict: "fail" as const, pinSha: "123456789abcdef", qaResult: { verdict: "fail" as const, faults: ["Broken test"] } } };
  const terminal = { ...failed, id: "settled", title: "Old milestone", status: "settled" as const };
  const cancelled = { ...failed, id: "cancelled", title: "Cancelled milestone", status: "cancelled" as const };
  ui.update(render({ columns: projectOverviewColumns({ ...inputs, plans: [{ ...plan, milestones: [failed, terminal, cancelled] }] }) }));
  const failure = textOf(ui.get("Milestone Checkpoint"));
  assert.match(failure, /QA needs attention.*Barrier 2.*fail.*123456789abc.*Broken test/);
  assert.equal(ui.query("Milestone Old milestone"), undefined);
  assert.equal(ui.query("Milestone Cancelled milestone"), undefined);
});
